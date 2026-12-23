//! The single Durable Object that every team connects to.
//!
//! It can be evicted from memory between messages, so nothing may live only in `self` except
//! what `new` can rebuild. Laps, saved car states and the budget are in SQLite. The newest
//! live state is in the publisher's socket attachment, which costs no row writes.

use std::cell::RefCell;
use std::collections::HashSet;

use fuel_relay_core::budget::Budget;
use fuel_relay_core::fuel::{LONG_WINDOW, RollingAverage};
use fuel_relay_core::protocol::{
    Ack, CLOSE_FULL, CLOSE_REPLACED, CLOSE_UNKNOWN, CarState, Driver, FromClient, Join,
    MAX_MESSAGE_BYTES, Packet, Pick, SUBPROTOCOL, TEAM_SLOTS, TeamState, ToClient, Update, hex,
};
use fuel_relay_core::publish::{MIN_GAP, Reason};
use fuel_relay_core::race;
use serde::{Deserialize, Serialize};
use worker::{
    Date, DurableObject, Env, Request, Response, Result, SqlStorage, SqlStorageValue, State,
    WebSocket, WebSocketIncomingMessage, WebSocketPair, console_error, durable_object,
};

pub const VISITOR_HEADER: &str = "x-fuel-relay-visitor";

const PUBLISHER: &str = "publisher";
const VIEWER: &str = "viewer";
const DAY_MS: u64 = 86_400_000;
/// Cars and laps older than this are deleted.
const KEEP_MS: u64 = 3 * DAY_MS;
/// A team's link stops working when nobody has used it for this long.
const KEEP_TEAM_MS: u64 = 30 * DAY_MS;
/// Network delay can bunch messages up, so allow a few early ones before disconnecting.
const EARLY_TOLERANCE_MS: u64 = 1_000;
const MAX_EARLY: u32 = 5;
/// Drivers' clients each team can have connected at once. iRacing allows 16 drivers in a team.
const MAX_PUBLISHERS: usize = 16;
/// Quicker than this between a viewer's messages isn't someone clicking.
const VIEWER_GAP_MS: u64 = 1_000;
/// How long an address is refused after misbehaving.
const BLOCK_MS: u64 = 10 * 60_000;

#[derive(Clone, Serialize, Deserialize)]
pub struct TeamRef {
    id: String,
    name: String,
}

/// What the Worker tells the hub about a connection.
#[derive(Serialize, Deserialize)]
pub struct Visitor {
    pub ip: String,
    pub ask: Ask,
}

#[derive(Serialize, Deserialize)]
pub enum Ask {
    Join(Join),
    Watch { name: String, keys: Vec<String> },
}

#[derive(Serialize, Deserialize)]
struct Viewer {
    ip: String,
    name: String,
    teams: Vec<TeamRef>,
    last_message: u64,
    early: u32,
}

impl Viewer {
    fn watches(&self, team: &str) -> bool {
        self.teams.iter().any(|watched| watched.id == team)
    }
}

#[derive(Serialize, Deserialize)]
struct Publisher {
    ip: String,
    team: TeamRef,
    driver: Driver,
    picked: bool,
    state: Option<CarState>,
    /// Messages counted in memory but not yet in SQLite.
    unsaved: u32,
    last_message: u64,
    early: u32,
}

#[derive(Deserialize)]
struct StateRow {
    state: String,
}

#[derive(Deserialize)]
struct BlockedRow {
    ip: String,
}

#[derive(Deserialize)]
struct TeamRow {
    key: String,
    picked: Option<i64>,
}

#[derive(Deserialize)]
struct UsedRow<T> {
    used: T,
}

#[durable_object]
pub struct Hub {
    state: State,
    sql: SqlStorage,
    budget: RefCell<Budget>,
    max_teams: usize,
}

impl DurableObject for Hub {
    fn new(state: State, env: Env) -> Self {
        let sql = state.storage().sql();
        for table in [
            "CREATE TABLE IF NOT EXISTS budget (day INTEGER PRIMARY KEY, used INTEGER NOT NULL)",
            "CREATE TABLE IF NOT EXISTS cars (team TEXT, car TEXT, state TEXT NOT NULL,
                updated_at INTEGER NOT NULL, PRIMARY KEY (team, car)) WITHOUT ROWID",
            "CREATE TABLE IF NOT EXISTS laps (team TEXT, car TEXT, lap INTEGER, used REAL NOT NULL,
                saved_at INTEGER NOT NULL, PRIMARY KEY (team, car, lap)) WITHOUT ROWID",
            "CREATE TABLE IF NOT EXISTS blocked (ip TEXT PRIMARY KEY, until INTEGER NOT NULL)
                WITHOUT ROWID",
            "CREATE TABLE IF NOT EXISTS race_teams (id TEXT PRIMARY KEY, name TEXT NOT NULL,
                key TEXT NOT NULL, picked INTEGER, last_used INTEGER NOT NULL) WITHOUT ROWID",
        ] {
            sql.exec(table, None).expect("create table");
        }

        let max_teams = env
            .var("MAX_TEAMS")
            .ok()
            .and_then(|max| max.to_string().parse().ok())
            .expect("MAX_TEAMS is a number");

        let now = now_ms() / 1000;
        let saved = sql
            .exec(
                "SELECT used FROM budget WHERE day = ?",
                vec![integer(Budget::day(now))],
            )
            .and_then(|rows| rows.to_array::<UsedRow<u32>>())
            .expect("read budget")
            .first()
            .map_or(0, |row| row.used);
        let unsaved: u32 = state
            .get_websockets_with_tag(PUBLISHER)
            .iter()
            .filter_map(|ws| read_attachment::<Publisher>(ws).ok().flatten())
            .map(|publisher| publisher.unsaved)
            .sum();

        Self {
            state,
            sql,
            budget: RefCell::new(Budget::resume(now, saved + unsaved)),
            max_teams,
        }
    }

    async fn fetch(&self, req: Request) -> Result<Response> {
        let Some(visitor) = req.headers().get(VISITOR_HEADER)? else {
            return Response::error("Missing visitor", 400);
        };
        let Visitor { ip, ask } = serde_json::from_str(&visitor)?;
        let now = now_ms();
        self.budget.borrow_mut().connection(now / 1000);
        self.save_used(now, 1)?;
        if self.is_blocked(&ip, now)? {
            return Response::error("Blocked for misbehaving, try again later", 429);
        }

        let WebSocketPair { client, server } = WebSocketPair::new()?;
        match ask {
            Ask::Join(join) => {
                if let Some(refusal) = self.join(&server, ip, join, now)? {
                    return Response::error(refusal, 429);
                }
            }
            Ask::Watch { name, keys } => {
                let teams = self.find_teams(&keys)?;
                if teams.is_empty() {
                    // A page can't read an HTTP error here, but it can read a close code.
                    self.state.accept_websocket_with_tags(&server, &[VIEWER]);
                    server.close(Some(CLOSE_UNKNOWN), Some("unknown key"))?;
                } else {
                    self.admit(&server, ip, name, teams, now)?;
                }
            }
        }
        let response = Response::from_websocket(client)?;
        response
            .headers()
            .set("Sec-WebSocket-Protocol", SUBPROTOCOL)?;
        Ok(response)
    }

    async fn websocket_message(
        &self,
        ws: WebSocket,
        message: WebSocketIncomingMessage,
    ) -> Result<()> {
        log_error("message", self.receive(&ws, &message));
        Ok(())
    }

    async fn websocket_close(
        &self,
        ws: WebSocket,
        _code: usize,
        _reason: String,
        _was_clean: bool,
    ) -> Result<()> {
        log_error("close", self.leave(&ws));
        Ok(())
    }

    async fn websocket_error(&self, ws: WebSocket, _error: worker::Error) -> Result<()> {
        log_error("error", self.leave(&ws));
        Ok(())
    }
}

impl Hub {
    /// Puts a driver's client online, and its team with it. Returns why not, if refused.
    fn join(
        &self,
        ws: &WebSocket,
        ip: String,
        join: Join,
        now: u64,
    ) -> Result<Option<&'static str>> {
        let team = TeamRef {
            id: join.team(),
            name: join.team_name,
        };
        // The same driver again means their old connection is dead.
        for old in self.state.get_websockets_with_tag(PUBLISHER) {
            let same = read_attachment::<Publisher>(&old)?.is_some_and(|publisher| {
                publisher.team.id == team.id && publisher.driver.id == join.driver.id
            });
            if same {
                self.park(&old, now)?;
                write_attachment(&old, &())?;
                old.close(Some(CLOSE_REPLACED), Some("connected somewhere else"))?;
            }
        }
        let online = self.publishers()?;
        let teams: HashSet<&str> = online.iter().map(|one| one.team.id.as_str()).collect();
        if !teams.contains(team.id.as_str()) && teams.len() >= self.max_teams {
            return Ok(Some("Too many teams online"));
        }
        if online.iter().filter(|one| one.team.id == team.id).count() >= MAX_PUBLISHERS {
            return Ok(Some("Too many drivers connected"));
        }

        self.delete_old(now)?;
        self.sql.exec(
            "INSERT INTO race_teams (id, name, key, last_used) VALUES (?, ?, ?, ?)
             ON CONFLICT DO UPDATE SET name = excluded.name, last_used = excluded.last_used",
            vec![
                team.id.as_str().into(),
                team.name.as_str().into(),
                new_key()?.into(),
                integer(now),
            ],
        )?;
        let row = self.team_row(&team.id)?;
        self.state.accept_websocket_with_tags(ws, &[PUBLISHER]);
        let picked = row.picked == Some(join.driver.id);
        write_attachment(
            ws,
            &Publisher {
                ip,
                team: team.clone(),
                driver: join.driver,
                picked,
                state: None,
                unsaved: 0,
                last_message: 0,
                early: 0,
            },
        )?;
        ws.send(&ToClient::Joined { key: row.key })?;
        ws.send(&ToClient::Picked(picked))?;
        self.pick_first(&team, now)?;
        self.broadcast_team(&team, now)?;
        Ok(None)
    }

    /// Until someone picks a driver, shows whoever is in the car.
    fn pick_first(&self, team: &TeamRef, now: u64) -> Result<()> {
        if self.team_row(&team.id)?.picked.is_some() {
            return Ok(());
        }
        let drivers = self.drivers(&team.id)?;
        match drivers.iter().find(|driver| driver.in_car) {
            Some(driver) => self.pick(&team.id, driver.id, now),
            None => Ok(()),
        }
    }

    /// Makes this driver's client the only one in the team that sends updates.
    fn pick(&self, team: &str, driver: i64, now: u64) -> Result<()> {
        self.sql.exec(
            "UPDATE race_teams SET picked = ? WHERE id = ?",
            vec![SqlStorageValue::Integer(driver), team.into()],
        )?;
        for ws in self.state.get_websockets_with_tag(PUBLISHER) {
            let Some(mut publisher) = read_attachment::<Publisher>(&ws)? else {
                continue;
            };
            let picked = publisher.driver.id == driver;
            if publisher.team.id != team || publisher.picked == picked {
                continue;
            }
            if !picked {
                self.park(&ws, now)?;
                publisher.state = None;
                publisher.unsaved = 0;
            }
            publisher.picked = picked;
            write_attachment(&ws, &publisher)?;
            // A client that just vanished must not stop the pick.
            let _ = ws.send(&ToClient::Picked(picked));
        }
        Ok(())
    }

    fn team_row(&self, team: &str) -> Result<TeamRow> {
        let rows: Vec<TeamRow> = self
            .sql
            .exec(
                "SELECT key, picked FROM race_teams WHERE id = ?",
                vec![team.into()],
            )?
            .to_array()?;
        rows.into_iter()
            .next()
            .ok_or_else(|| worker::Error::RustError(format!("no team {team}")))
    }

    fn drivers(&self, team: &str) -> Result<Vec<Driver>> {
        let mut drivers: Vec<Driver> = self
            .publishers()?
            .into_iter()
            .filter(|publisher| publisher.team.id == team)
            .map(|publisher| publisher.driver)
            .collect();
        drivers.sort_by_key(|driver| driver.name.to_lowercase());
        Ok(drivers)
    }

    /// The teams these keys open.
    fn find_teams(&self, keys: &[String]) -> Result<Vec<TeamRef>> {
        let mut found: Vec<TeamRef> = Vec::new();
        for key in keys {
            let teams: Vec<TeamRef> = self
                .sql
                .exec(
                    "SELECT id, name FROM race_teams WHERE key = ?",
                    vec![key.as_str().into()],
                )?
                .to_array()?;
            for team in teams {
                if found.iter().all(|other| other.id != team.id) {
                    found.push(team);
                }
            }
        }
        Ok(found)
    }

    /// Gives a viewer a slot in each team that has one free.
    fn admit(
        &self,
        ws: &WebSocket,
        ip: String,
        name: String,
        teams: Vec<TeamRef>,
        now: u64,
    ) -> Result<()> {
        // One person holds one slot, so connecting again takes over from the old connection.
        for old in self.state.get_websockets_with_tag(VIEWER) {
            let same = read_attachment::<Viewer>(&old)?.is_some_and(|viewer| {
                viewer.name.to_lowercase() == name.to_lowercase()
                    && teams.iter().any(|team| viewer.watches(&team.id))
            });
            if same {
                self.leave(&old)?;
                old.close(Some(CLOSE_REPLACED), Some("connected somewhere else"))?;
            }
        }

        let mut open = Vec::new();
        let mut full = Vec::new();
        for team in teams {
            if self.watching(&team.id)?.len() < TEAM_SLOTS {
                open.push(team);
            } else {
                full.push(team.name);
            }
        }
        self.state.accept_websocket_with_tags(ws, &[VIEWER]);
        if open.is_empty() {
            return ws.close(Some(CLOSE_FULL), Some("no free slot"));
        }
        let viewer = Viewer {
            ip,
            name,
            teams: open,
            last_message: 0,
            early: 0,
        };
        write_attachment(ws, &viewer)?;

        let mut cars = self.all_cars()?;
        cars.retain(|car| viewer.watches(&car.team));
        ws.send(&Packet {
            now,
            cars,
            teams: vec![],
            full,
        })?;
        for team in &viewer.teams {
            self.broadcast_team(team, now)?;
        }
        Ok(())
    }

    fn receive(&self, ws: &WebSocket, message: &WebSocketIncomingMessage) -> Result<()> {
        let now = now_ms();
        let text = match message {
            WebSocketIncomingMessage::String(text) if text.len() <= MAX_MESSAGE_BYTES => text,
            _ => return self.reject(ws, now),
        };
        if let Some(viewer) = read_attachment::<Viewer>(ws)? {
            return self.receive_pick(ws, viewer, text, now);
        }
        let message = serde_json::from_str::<FromClient>(text)
            .ok()
            .filter(FromClient::is_valid);
        let (Some(mut publisher), Some(message)) = (read_attachment::<Publisher>(ws)?, message)
        else {
            return self.reject(ws, now);
        };

        let min_gap = MIN_GAP.as_millis() as u64 - EARLY_TOLERANCE_MS;
        if now.saturating_sub(publisher.last_message) < min_gap {
            publisher.early += 1;
        }
        publisher.last_message = now;
        let too_often = publisher.early > MAX_EARLY;
        match message {
            FromClient::Update(update) => self.receive_update(ws, publisher, update, now)?,
            FromClient::InCar { in_car, name } => {
                self.budget.borrow_mut().connection(now / 1000);
                self.save_used(now, 1)?;
                publisher.driver.in_car = in_car;
                publisher.driver.name = name;
                write_attachment(ws, &publisher)?;
                ws.send(&ToClient::Ack(Ack {
                    interval: None,
                    saved_laps: vec![],
                }))?;
                self.pick_first(&publisher.team, now)?;
                self.broadcast_team(&publisher.team, now)?;
            }
        }
        if too_often {
            return self.disconnect(ws, "sending too often");
        }
        Ok(())
    }

    /// Counts a message we can't use, then ends the connection.
    fn reject(&self, ws: &WebSocket, now: u64) -> Result<()> {
        self.budget.borrow_mut().connection(now / 1000);
        self.save_used(now, 1)?;
        self.disconnect(ws, "invalid message")
    }

    fn receive_pick(&self, ws: &WebSocket, mut viewer: Viewer, text: &str, now: u64) -> Result<()> {
        let pick = serde_json::from_str::<Pick>(text)
            .ok()
            .filter(|pick| viewer.watches(&pick.team));
        let Some(pick) = pick else {
            return self.reject(ws, now);
        };
        self.budget.borrow_mut().connection(now / 1000);
        self.save_used(now, 1)?;
        if now.saturating_sub(viewer.last_message) < VIEWER_GAP_MS {
            viewer.early += 1;
        }
        viewer.last_message = now;
        write_attachment(ws, &viewer)?;
        if viewer.early > MAX_EARLY {
            return self.disconnect(ws, "sending too often");
        }
        // They may have picked someone whose app disconnected a moment ago.
        if self
            .drivers(&pick.team)?
            .iter()
            .any(|one| one.id == pick.driver)
        {
            self.pick(&pick.team, pick.driver, now)?;
        }
        match viewer.teams.iter().find(|team| team.id == pick.team) {
            Some(team) => self.broadcast_team(team, now),
            None => Ok(()),
        }
    }

    fn receive_update(
        &self,
        ws: &WebSocket,
        mut publisher: Publisher,
        update: Update,
        now: u64,
    ) -> Result<()> {
        let car_key = format!("{}/{}", publisher.team.id, update.car);
        let interval = self
            .budget
            .borrow_mut()
            .message(now / 1000, &car_key, update.live);
        publisher.unsaved += 1;

        self.save_laps(&publisher.team.id, &update, now)?;
        // Someone else may have been picked while this was on its way.
        let changed = if publisher.picked {
            let previous = self.find_car(&publisher.team.id, &update.car)?;
            Some(self.next_state(&publisher.team, &update, previous, now)?)
        } else {
            None
        };
        let driver = Driver {
            id: publisher.driver.id,
            name: update.driver.clone(),
            in_car: update.reason != Reason::StoppedDriving,
        };
        let driver_changed = driver != publisher.driver;
        publisher.driver = driver;
        if let Some(car) = &changed {
            publisher.state = Some(car.clone());
        }
        // Live updates stay in the attachment. Everything else is worth keeping for good.
        if update.reason != Reason::Live {
            if let Some(car) = &changed {
                self.save_car(car)?;
            }
            self.save_used(now, publisher.unsaved)?;
            publisher.unsaved = 0;
        }
        write_attachment(ws, &publisher)?;

        ws.send(&ToClient::Ack(Ack {
            interval: interval.map(|interval| interval.as_secs()),
            saved_laps: update.laps.iter().map(|lap| lap.lap).collect(),
        }))?;
        if let Some(car) = changed {
            self.broadcast_car(car, now)?;
        }
        if driver_changed {
            self.broadcast_team(&publisher.team, now)?;
        }
        Ok(())
    }

    /// Works out a car's new state.
    fn next_state(
        &self,
        team: &TeamRef,
        update: &Update,
        previous: Option<CarState>,
        now: u64,
    ) -> Result<CarState> {
        let leaving = update.reason == Reason::StoppedDriving;
        let burn = self.recent_burn(&team.id, &update.car)?;
        // A driver who just got in, or is getting out, can't fill in everything yet.
        let before = previous.as_ref();
        let fuel = update.fuel.or(before.and_then(|car| car.fuel));
        let lap_time = update.lap_time.or(before.and_then(|car| car.lap_time));
        let tank = update.tank.or(before.and_then(|car| car.tank));
        let laps_to_go = match update.race {
            Some(race) => race.laps_to_go(lap_time),
            None if leaving => before.and_then(|car| car.laps_to_go),
            None => None,
        };
        let short_average = burn.short();
        let long_average = burn.long();
        let fuel_to_add = laps_to_go
            .zip(long_average)
            .zip(fuel)
            .map(|((laps, per_lap), fuel)| race::fuel_to_add(laps, per_lap, fuel));
        Ok(CarState {
            team: team.id.clone(),
            team_name: team.name.clone(),
            car: update.car.clone(),
            driver: update.driver.clone(),
            connected: !leaving,
            live: update.live && !leaving,
            lap: update.lap,
            fuel,
            on_pit_road: update.on_pit_road,
            last_lap: burn.last(),
            short_average,
            middle_average: burn.middle(),
            long_average,
            laps_left: fuel
                .zip(short_average)
                .map(|(fuel, per_lap)| fuel / per_lap),
            lap_time,
            tank,
            laps_to_go,
            fuel_to_add,
            stops: fuel_to_add
                .zip(tank)
                .map(|(add, tank)| race::stops(add, tank)),
            updated_at: now,
        })
    }

    /// Ends a misbehaving connection and refuses its address for a while.
    ///
    /// Clears the attachment too, so messages already on their way are counted but not
    /// answered. Replying on a closed socket is an error.
    fn disconnect(&self, ws: &WebSocket, reason: &str) -> Result<()> {
        let ip = match read_attachment::<Publisher>(ws)? {
            Some(publisher) => Some(publisher.ip),
            None => read_attachment::<Viewer>(ws)?.map(|viewer| viewer.ip),
        };
        if let Some(ip) = ip {
            self.block(&ip, now_ms())?;
        }
        self.leave(ws)?;
        write_attachment(ws, &())?;
        ws.close(Some(1008), Some(reason))
    }

    /// Handles a socket going away. Safe to call twice.
    fn leave(&self, ws: &WebSocket) -> Result<()> {
        let now = now_ms();
        if let Some(viewer) = read_attachment::<Viewer>(ws)? {
            write_attachment(ws, &())?;
            for team in &viewer.teams {
                self.broadcast_team(team, now)?;
            }
            return Ok(());
        }
        let Some(publisher) = read_attachment::<Publisher>(ws)? else {
            return Ok(());
        };
        self.park(ws, now)?;
        write_attachment(ws, &())?;
        if self.drivers(&publisher.team.id)?.is_empty() {
            // The team is offline, so next time starts with whoever is in the car.
            self.sql.exec(
                "UPDATE race_teams SET picked = NULL WHERE id = ?",
                vec![publisher.team.id.as_str().into()],
            )?;
        }
        self.broadcast_team(&publisher.team, now)
    }

    /// Marks the car this client was reporting as no longer updating.
    fn park(&self, ws: &WebSocket, now: u64) -> Result<()> {
        let Some(mut publisher) = read_attachment::<Publisher>(ws)? else {
            return Ok(());
        };
        if publisher.unsaved > 0 {
            self.save_used(now, publisher.unsaved)?;
            publisher.unsaved = 0;
        }
        let state = publisher.state.take();
        write_attachment(ws, &publisher)?;

        let Some(mut car) = state else { return Ok(()) };
        let current = self.find_car(&car.team, &car.car)?;
        if !car.connected || current.is_some_and(|current| current.updated_at > car.updated_at) {
            return Ok(());
        }
        // `updated_at` stays as it is, so viewers see how old the fuel level really is.
        car.connected = false;
        car.live = false;
        self.save_car(&car)?;
        self.broadcast_car(car, now)
    }

    fn broadcast_car(&self, car: CarState, now: u64) -> Result<()> {
        let team = car.team.clone();
        let packet = Packet {
            now,
            cars: vec![car],
            teams: vec![],
            full: vec![],
        };
        self.send_to_viewers(&team, &packet)
    }

    fn broadcast_team(&self, team: &TeamRef, now: u64) -> Result<()> {
        let packet = Packet {
            now,
            cars: vec![],
            teams: vec![self.team_state(team)?],
            full: vec![],
        };
        self.send_to_viewers(&team.id, &packet)
    }

    fn send_to_viewers(&self, team: &str, packet: &Packet) -> Result<()> {
        let packet = serde_json::to_string(packet)?;
        for ws in self.state.get_websockets_with_tag(VIEWER) {
            if read_attachment::<Viewer>(&ws)?.is_some_and(|viewer| viewer.watches(team)) {
                // One viewer dropping out must not stop the others getting the packet.
                let _ = ws.send_with_str(&packet);
            }
        }
        Ok(())
    }

    fn team_state(&self, team: &TeamRef) -> Result<TeamState> {
        Ok(TeamState {
            team: team.id.clone(),
            team_name: team.name.clone(),
            drivers: self.drivers(&team.id)?,
            picked: self.team_row(&team.id)?.picked,
            watching: self.watching(&team.id)?,
        })
    }

    fn watching(&self, team: &str) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for ws in self.state.get_websockets_with_tag(VIEWER) {
            if let Some(viewer) = read_attachment::<Viewer>(&ws)?
                && viewer.watches(team)
            {
                names.push(viewer.name);
            }
        }
        names.sort_by_key(|name| name.to_lowercase());
        Ok(names)
    }

    fn publishers(&self) -> Result<Vec<Publisher>> {
        let mut publishers = Vec::new();
        for ws in self.state.get_websockets_with_tag(PUBLISHER) {
            publishers.extend(read_attachment(&ws)?);
        }
        Ok(publishers)
    }

    /// Every car's newest state, from SQLite and from connected publishers.
    fn all_cars(&self) -> Result<Vec<CarState>> {
        let rows: Vec<StateRow> = self.sql.exec("SELECT state FROM cars", None)?.to_array()?;
        let mut cars: Vec<CarState> = rows
            .iter()
            .filter_map(|row| serde_json::from_str(&row.state).ok())
            .collect();
        // A redeploy or crash drops sockets without a close event, so a saved car counts as
        // connected only if its publisher is still here.
        let mut present = vec![false; cars.len()];
        for publisher in self.publishers()? {
            let Some(live) = publisher.state else {
                continue;
            };
            match cars
                .iter()
                .position(|car| car.team == live.team && car.car == live.car)
            {
                Some(index) => {
                    present[index] |= live.driver == cars[index].driver;
                    if live.updated_at > cars[index].updated_at {
                        cars[index] = live;
                        present[index] = true;
                    }
                }
                None => {
                    cars.push(live);
                    present.push(true);
                }
            }
        }
        for (car, present) in cars.iter_mut().zip(present) {
            car.connected &= present;
            car.live &= present;
        }
        Ok(cars)
    }

    fn find_car(&self, team: &str, car: &str) -> Result<Option<CarState>> {
        let cars = self.all_cars()?;
        Ok(cars
            .into_iter()
            .find(|state| state.team == team && state.car == car))
    }

    fn recent_burn(&self, team: &str, car: &str) -> Result<RollingAverage> {
        let rows: Vec<UsedRow<f32>> = self
            .sql
            .exec(
                "SELECT used FROM laps WHERE team = ? AND car = ? ORDER BY lap DESC LIMIT ?",
                vec![team.into(), car.into(), integer(LONG_WINDOW as u64)],
            )?
            .to_array()?;
        let mut burn = RollingAverage::default();
        rows.iter().rev().for_each(|row| burn.push(row.used));
        Ok(burn)
    }

    fn save_laps(&self, team: &str, update: &Update, now: u64) -> Result<()> {
        for lap in &update.laps {
            self.sql.exec(
                "INSERT INTO laps (team, car, lap, used, saved_at) VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT DO NOTHING",
                vec![
                    team.into(),
                    update.car.as_str().into(),
                    lap.lap.into(),
                    f64::from(lap.used).into(),
                    integer(now),
                ],
            )?;
        }
        Ok(())
    }

    fn save_car(&self, car: &CarState) -> Result<()> {
        self.sql.exec(
            "INSERT INTO cars (team, car, state, updated_at) VALUES (?, ?, ?, ?)
             ON CONFLICT DO UPDATE SET state = excluded.state, updated_at = excluded.updated_at",
            vec![
                car.team.as_str().into(),
                car.car.as_str().into(),
                serde_json::to_string(car)?.into(),
                integer(car.updated_at),
            ],
        )?;
        Ok(())
    }

    fn save_used(&self, now: u64, count: u32) -> Result<()> {
        self.sql.exec(
            "INSERT INTO budget (day, used) VALUES (?, ?)
             ON CONFLICT DO UPDATE SET used = used + excluded.used",
            vec![integer(Budget::day(now / 1000)), integer(count.into())],
        )?;
        Ok(())
    }

    fn block(&self, ip: &str, now: u64) -> Result<()> {
        self.sql.exec(
            "INSERT INTO blocked (ip, until) VALUES (?, ?)
             ON CONFLICT DO UPDATE SET until = excluded.until",
            vec![ip.into(), integer(now + BLOCK_MS)],
        )?;
        Ok(())
    }

    fn is_blocked(&self, ip: &str, now: u64) -> Result<bool> {
        self.sql
            .exec("DELETE FROM blocked WHERE until <= ?", vec![integer(now)])?;
        let rows: Vec<BlockedRow> = self
            .sql
            .exec("SELECT ip FROM blocked WHERE ip = ?", vec![ip.into()])?
            .to_array()?;
        Ok(rows.iter().any(|row| row.ip == ip))
    }

    fn delete_old(&self, now: u64) -> Result<()> {
        let cutoff = now.saturating_sub(KEEP_MS);
        for (query, limit) in [
            ("DELETE FROM cars WHERE updated_at < ?", cutoff),
            ("DELETE FROM laps WHERE saved_at < ?", cutoff),
            (
                "DELETE FROM race_teams WHERE last_used < ?",
                now.saturating_sub(KEEP_TEAM_MS),
            ),
            (
                "DELETE FROM budget WHERE day < ?",
                Budget::day(cutoff / 1000),
            ),
        ] {
            self.sql.exec(query, vec![integer(limit)])?;
        }
        Ok(())
    }
}

/// One connection's failure must not disturb the others, so errors stop here.
fn log_error(event: &str, result: Result<()>) {
    if let Err(error) = result {
        console_error!("{event} handler failed: {error}");
    }
}

fn new_key() -> Result<String> {
    let mut bytes = [0; 24];
    getrandom::fill(&mut bytes).map_err(|error| worker::Error::RustError(error.to_string()))?;
    Ok(hex(&bytes))
}

fn now_ms() -> u64 {
    Date::now().as_millis()
}

fn integer(value: u64) -> SqlStorageValue {
    SqlStorageValue::Integer(value as i64)
}

// Attachments are stored as JSON text, so they have one format everywhere.
fn write_attachment<T: Serialize>(ws: &WebSocket, value: &T) -> Result<()> {
    ws.serialize_attachment(serde_json::to_string(value)?)
}

/// `None` if the socket holds a different kind of attachment.
fn read_attachment<T: for<'de> Deserialize<'de>>(ws: &WebSocket) -> Result<Option<T>> {
    let text: Option<String> = ws.deserialize_attachment()?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
}
