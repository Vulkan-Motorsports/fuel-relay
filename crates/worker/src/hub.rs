//! The single Durable Object that every team connects to.
//!
//! It can be evicted from memory between messages, so nothing may live only in `self` except
//! what `new` can rebuild. Laps, saved car states and the budget are in SQLite. The newest
//! live state is in the publisher's socket attachment, which costs no row writes.

use std::cell::RefCell;

use fuel_relay_core::access::{
    Admission, DAILY_LAPS_PER_ADDRESS, DAILY_PER_ADDRESS, Online, admit, public_id,
};
use fuel_relay_core::budget::Budget;
use fuel_relay_core::fuel::{LONG_WINDOW, RollingAverage};
use fuel_relay_core::protocol::{
    Ack, CLOSE_FULL, CLOSE_IDLE, CLOSE_REPLACED, CLOSE_UNKNOWN, CarState, Driver, FromClient, Join,
    MAX_MESSAGE_BYTES, Packet, Pick, SUBPROTOCOL, TEAM_SLOTS, TeamState, ToClient, Update, hex,
};
use fuel_relay_core::publish::{MIN_GAP, Reason};
use fuel_relay_core::race;
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;
use worker::js_sys::JsString;
use worker::worker_sys::web_sys;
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
/// Cars kept per team. A car is one part of one event, such as its qualifying.
const MAX_CARS: u64 = 20;
/// Live messages counted only in memory before the count is saved.
const MAX_UNSAVED: u32 = 50;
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
    /// Proves that a new connection comes from the same client.
    device: String,
    /// When it joined or last sent fuel.
    active_at: u64,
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

/// What one address has used today.
#[derive(Default, Deserialize)]
struct Usage {
    used: u32,
    laps: u32,
}

// `fetch` leaves out the macro's own message handler. Ours is at the end of this file.
#[durable_object(fetch)]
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
            // Replaced by `usage` in 0.1.1.
            "DROP TABLE IF EXISTS budget",
            "CREATE TABLE IF NOT EXISTS usage (day INTEGER, ip TEXT, used INTEGER NOT NULL,
                laps INTEGER NOT NULL, PRIMARY KEY (day, ip)) WITHOUT ROWID",
            "CREATE TABLE IF NOT EXISTS cars (team TEXT, car TEXT, state TEXT NOT NULL,
                updated_at INTEGER NOT NULL, PRIMARY KEY (team, car)) WITHOUT ROWID",
            "CREATE TABLE IF NOT EXISTS laps (team TEXT, car TEXT, lap INTEGER, used REAL NOT NULL,
                saved_at INTEGER NOT NULL, PRIMARY KEY (team, car, lap)) WITHOUT ROWID",
            "CREATE TABLE IF NOT EXISTS blocked (ip TEXT PRIMARY KEY, until INTEGER NOT NULL)
                WITHOUT ROWID",
            "CREATE TABLE IF NOT EXISTS race_teams (id TEXT PRIMARY KEY, name TEXT NOT NULL,
                key TEXT NOT NULL, picked INTEGER, last_used INTEGER NOT NULL) WITHOUT ROWID",
            "CREATE INDEX IF NOT EXISTS race_teams_by_key ON race_teams (key)",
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
                "SELECT COALESCE(SUM(used), 0) AS used FROM usage WHERE day = ?",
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
        if self.is_new_day(now)? {
            // Tidying up can wait, so a failure here must not turn people away.
            log_error("tidying up", self.delete_old(now));
        }
        // Refused visitors cost no row writes.
        if self.is_blocked(&ip, now)? {
            return Response::error("Blocked for misbehaving, try again later", 429);
        }
        if self.usage(&ip, now)?.used >= DAILY_PER_ADDRESS {
            return Response::error("This address has used its share for today", 429);
        }
        self.save_usage(&ip, now, 1, 0)?;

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
        if let Err(error) = self.receive(&ws, &message) {
            console_error!("message handler failed: {error}");
            // The client is waiting for an answer. This makes it connect again.
            let _ = self.leave(&ws);
            let _ = ws.close(Some(1011), Some("the relay had a problem"));
        }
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
        let mut team = TeamRef {
            id: join.team(),
            name: join.team_name,
        };
        let driver = Driver {
            id: public_id(&join.device),
            ..join.driver
        };
        // The same client again means its old connection is dead.
        for old in self.state.get_websockets_with_tag(PUBLISHER) {
            let same = read_attachment::<Publisher>(&old)?.is_some_and(|publisher| {
                publisher.team.id == team.id && publisher.device == join.device
            });
            if same {
                self.park(&old, now)?;
                write_attachment(&old, &())?;
                old.close(Some(CLOSE_REPLACED), Some("connected somewhere else"))?;
            }
        }
        let online = self.publishers()?;
        let clients: Vec<Online> = online
            .iter()
            .map(|one| Online {
                team: &one.team.id,
                address: &one.ip,
                active_at: one.active_at,
            })
            .collect();
        let (max_teams, places) = (self.max_teams, MAX_PUBLISHERS);
        match admit(&team.id, &ip, &clients, max_teams, places, now) {
            Admission::Welcome => {}
            Admission::Replace(idle) => self.take_offline(&idle)?,
            Admission::Refuse(reason) => return Ok(Some(reason)),
        }

        // Whoever is online already decides the name, so a newcomer can't rename the team.
        let teammate = online.into_iter().find(|one| one.team.id == team.id);
        let query = if let Some(teammate) = teammate {
            team = teammate.team;
            "INSERT INTO race_teams (id, name, key, last_used) VALUES (?, ?, ?, ?)
             ON CONFLICT DO UPDATE SET last_used = excluded.last_used"
        } else {
            // After a redeploy the last pick is still here, although everyone was disconnected.
            "INSERT INTO race_teams (id, name, key, last_used) VALUES (?, ?, ?, ?)
             ON CONFLICT DO UPDATE SET name = excluded.name, last_used = excluded.last_used,
                picked = NULL"
        };
        self.sql.exec(
            query,
            vec![
                team.id.as_str().into(),
                team.name.as_str().into(),
                new_key()?.into(),
                integer(now),
            ],
        )?;
        let row = self.team_row(&team.id)?;
        self.state.accept_websocket_with_tags(ws, &[PUBLISHER]);
        let picked = row.picked == Some(driver.id);
        write_attachment(
            ws,
            &Publisher {
                ip,
                team: team.clone(),
                driver,
                device: join.device,
                active_at: now,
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

    /// Disconnects a whole team, to make room for another.
    fn take_offline(&self, team: &str) -> Result<()> {
        for ws in self.state.get_websockets_with_tag(PUBLISHER) {
            if read_attachment::<Publisher>(&ws)?.is_some_and(|one| one.team.id == team) {
                self.leave(&ws)?;
                ws.close(Some(CLOSE_IDLE), Some("made room for another team"))?;
            }
        }
        Ok(())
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

        let mut cars = Vec::new();
        for team in &viewer.teams {
            cars.extend(self.cars_of(&team.id)?);
        }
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
        } else {
            publisher.early = publisher.early.saturating_sub(1);
        }
        publisher.last_message = now;
        if publisher.early > MAX_EARLY {
            self.budget.borrow_mut().connection(now / 1000);
            self.save_usage(&publisher.ip, now, 1, 0)?;
            return self.disconnect(ws, "sending too often");
        }
        match message {
            FromClient::Update(update) => self.receive_update(ws, publisher, update, now)?,
            FromClient::InCar { in_car, name } => {
                self.budget.borrow_mut().connection(now / 1000);
                let usage = self.save_usage(&publisher.ip, now, 1, 0)?;
                if usage.used >= DAILY_PER_ADDRESS {
                    return self.disconnect(ws, "used too much today");
                }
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
        Ok(())
    }

    /// Counts a message we can't use, then ends the connection.
    fn reject(&self, ws: &WebSocket, now: u64) -> Result<()> {
        self.budget.borrow_mut().connection(now / 1000);
        if let Some(ip) = address_of(ws)? {
            self.save_usage(&ip, now, 1, 0)?;
        }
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
        let usage = self.save_usage(&viewer.ip, now, 1, 0)?;
        if usage.used >= DAILY_PER_ADDRESS {
            return self.disconnect(ws, "used too much today");
        }
        if now.saturating_sub(viewer.last_message) < VIEWER_GAP_MS {
            viewer.early += 1;
        } else {
            viewer.early = viewer.early.saturating_sub(1);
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

        // Someone else may have been picked while this was on its way. Laps from anyone but the
        // picked driver could be made up. Without an answer, an honest client keeps them.
        let mut saved_laps = Vec::new();
        let changed = if publisher.picked {
            publisher.active_at = now;
            saved_laps = self.save_laps(&publisher, &update, now)?;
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
        let saving = update.reason != Reason::Live;
        if saving && let Some(car) = &changed {
            self.save_car(car)?;
        }
        if saving || !saved_laps.is_empty() || publisher.unsaved >= MAX_UNSAVED {
            let laps = saved_laps.len() as u32;
            let usage = self.save_usage(&publisher.ip, now, publisher.unsaved, laps)?;
            publisher.unsaved = 0;
            if usage.used >= DAILY_PER_ADDRESS {
                write_attachment(ws, &publisher)?;
                return self.disconnect(ws, "used too much today");
            }
        }
        write_attachment(ws, &publisher)?;

        ws.send(&ToClient::Ack(Ack {
            interval: interval.map(|interval| interval.as_secs()),
            saved_laps,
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
        let burn = self.recent_burn(&team.id, update)?;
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
        if let Some(ip) = address_of(ws)? {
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
            self.save_usage(&publisher.ip, now, publisher.unsaved, 0)?;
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

    /// The newest state of each of a team's cars, from SQLite and from connected publishers.
    fn cars_of(&self, team: &str) -> Result<Vec<CarState>> {
        let rows: Vec<StateRow> = self
            .sql
            .exec("SELECT state FROM cars WHERE team = ?", vec![team.into()])?
            .to_array()?;
        let mut cars: Vec<CarState> = rows
            .iter()
            .filter_map(|row| serde_json::from_str(&row.state).ok())
            .collect();
        // A redeploy or crash drops sockets without a close event, so a saved car counts as
        // connected only if its publisher is still here.
        let mut present = vec![false; cars.len()];
        for publisher in self.publishers()? {
            let Some(live) = publisher.state.filter(|live| live.team == team) else {
                continue;
            };
            match cars.iter().position(|car| car.car == live.car) {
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
        let cars = self.cars_of(team)?;
        Ok(cars.into_iter().find(|state| state.car == car))
    }

    /// Laps the car hasn't reached yet don't count. Someone must have made them up.
    fn recent_burn(&self, team: &str, update: &Update) -> Result<RollingAverage> {
        let rows: Vec<UsedRow<f32>> = self
            .sql
            .exec(
                "SELECT used FROM laps WHERE team = ? AND car = ? AND lap <= ?
                 ORDER BY lap DESC LIMIT ?",
                vec![
                    team.into(),
                    update.car.as_str().into(),
                    update.lap.into(),
                    integer(LONG_WINDOW as u64),
                ],
            )?
            .to_array()?;
        let mut burn = RollingAverage::default();
        rows.iter().rev().for_each(|row| burn.push(row.used));
        Ok(burn)
    }

    /// Returns the numbers of the laps it saved.
    fn save_laps(&self, publisher: &Publisher, update: &Update, now: u64) -> Result<Vec<i32>> {
        let laps: Vec<_> = update.laps_to_save().collect();
        if laps.is_empty()
            || self.usage(&publisher.ip, now)?.laps + laps.len() as u32 > DAILY_LAPS_PER_ADDRESS
        {
            return Ok(vec![]);
        }
        for lap in &laps {
            self.sql.exec(
                "INSERT INTO laps (team, car, lap, used, saved_at) VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT DO UPDATE SET used = excluded.used, saved_at = excluded.saved_at",
                vec![
                    publisher.team.id.as_str().into(),
                    update.car.as_str().into(),
                    lap.lap.into(),
                    f64::from(lap.used).into(),
                    integer(now),
                ],
            )?;
        }
        Ok(laps.iter().map(|lap| lap.lap).collect())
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
        self.sql.exec(
            "DELETE FROM cars WHERE team = ?1 AND car NOT IN
                (SELECT car FROM cars WHERE team = ?1 ORDER BY updated_at DESC LIMIT ?2)",
            vec![car.team.as_str().into(), integer(MAX_CARS)],
        )?;
        Ok(())
    }

    fn is_new_day(&self, now: u64) -> Result<bool> {
        let rows: Vec<UsedRow<u32>> = self
            .sql
            .exec(
                "SELECT used FROM usage WHERE day = ? LIMIT 1",
                vec![integer(Budget::day(now / 1000))],
            )?
            .to_array()?;
        Ok(rows.is_empty())
    }

    fn usage(&self, ip: &str, now: u64) -> Result<Usage> {
        let rows: Vec<Usage> = self
            .sql
            .exec(
                "SELECT used, laps FROM usage WHERE day = ? AND ip = ?",
                vec![integer(Budget::day(now / 1000)), ip.into()],
            )?
            .to_array()?;
        Ok(rows.into_iter().next().unwrap_or_default())
    }

    /// Adds to what an address has used today, and returns the new total.
    fn save_usage(&self, ip: &str, now: u64, used: u32, laps: u32) -> Result<Usage> {
        let rows: Vec<Usage> = self
            .sql
            .exec(
                "INSERT INTO usage (day, ip, used, laps) VALUES (?, ?, ?, ?)
                 ON CONFLICT DO UPDATE SET used = used + excluded.used, laps = laps + excluded.laps
                 RETURNING used, laps",
                vec![
                    integer(Budget::day(now / 1000)),
                    ip.into(),
                    integer(used.into()),
                    integer(laps.into()),
                ],
            )?
            .to_array()?;
        Ok(rows.into_iter().next().unwrap_or_default())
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
            ("DELETE FROM usage WHERE day < ?", Budget::day(now / 1000)),
        ] {
            self.sql.exec(query, vec![integer(limit)])?;
        }
        Ok(())
    }
}

/// The runtime calls these for each socket. The macro would copy a whole message, up to 32 MiB, into
/// this program's memory before we could look at its size, and Wasm memory never shrinks again.
#[wasm_bindgen(wasm_bindgen_futures = worker::wasm_bindgen_futures, js_sys = worker::js_sys)]
impl Hub {
    #[wasm_bindgen(js_name = webSocketMessage)]
    pub async fn on_message(&self, ws: web_sys::WebSocket, message: JsValue) {
        // Text is never shorter in bytes than in the units JavaScript counts.
        let text = message
            .dyn_ref::<JsString>()
            .filter(|text| text.length() as usize <= MAX_MESSAGE_BYTES)
            .and_then(|text| text.as_string());
        let message = match text {
            Some(text) => WebSocketIncomingMessage::String(text),
            // Too long, or not text. An empty stand-in is refused in the same way.
            None => WebSocketIncomingMessage::Binary(vec![]),
        };
        let _ = self.websocket_message(ws.into(), message).await;
    }

    #[wasm_bindgen(js_name = webSocketClose)]
    pub async fn on_close(&self, ws: web_sys::WebSocket, code: usize, reason: String, clean: bool) {
        let _ = self.websocket_close(ws.into(), code, reason, clean).await;
    }

    #[wasm_bindgen(js_name = webSocketError)]
    pub async fn on_error(&self, ws: web_sys::WebSocket, error: JsValue) {
        let _ = self.websocket_error(ws.into(), error.into()).await;
    }
}

/// One connection's failure must not disturb the others, so errors stop here.
fn log_error(event: &str, result: Result<()>) {
    if let Err(error) = result {
        console_error!("{event} handler failed: {error}");
    }
}

/// Who a socket belongs to, unless it has been dealt with already.
fn address_of(ws: &WebSocket) -> Result<Option<String>> {
    if let Some(publisher) = read_attachment::<Publisher>(ws)? {
        return Ok(Some(publisher.ip));
    }
    Ok(read_attachment::<Viewer>(ws)?.map(|viewer| viewer.ip))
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
