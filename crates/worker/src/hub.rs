//! The single Durable Object that every team connects to.
//!
//! It can be evicted from memory between messages, so nothing may live only in `self` except
//! what `new` can rebuild. Laps, saved car states and the budget are in SQLite. The newest
//! live state is in the publisher's socket attachment, which costs no row writes.

use std::cell::RefCell;

use fuel_relay_core::access::{hash_key, hex};
use fuel_relay_core::budget::Budget;
use fuel_relay_core::fuel::{LONG_WINDOW, RollingAverage};
use fuel_relay_core::protocol::{
    Ack, CLOSE_FULL, CLOSE_REPLACED, CLOSE_UNKNOWN, CarState, MAX_MESSAGE_BYTES, Packet,
    SUBPROTOCOL, TEAM_SLOTS, TeamKeys, Update, Watchers,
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
/// Teams nobody has connected to for this long make way for new ones.
const KEEP_TEAM_MS: u64 = 30 * DAY_MS;
/// Teams one address can create in a day.
const MAX_CREATED: u64 = 3;
/// Network delay can bunch messages up, so allow a few early ones before disconnecting.
const EARLY_TOLERANCE_MS: u64 = 1_000;
const MAX_EARLY: u32 = 5;
/// Drivers' clients each team can have connected at once.
const MAX_PUBLISHERS: usize = 8;
/// How long an address is refused after misbehaving.
const BLOCK_MS: u64 = 10 * 60_000;

#[derive(Clone, Serialize, Deserialize)]
pub struct TeamRef {
    id: String,
    name: String,
}

/// What the Worker tells the hub about a request. Keys are already hashed.
#[derive(Serialize, Deserialize)]
pub struct Visitor {
    pub ip: String,
    pub ask: Ask,
}

#[derive(Serialize, Deserialize)]
pub enum Ask {
    Publish { keys: Vec<String> },
    Watch { name: String, keys: Vec<String> },
    Create { name: String },
    ReplaceKeys { key: String },
}

#[derive(Serialize, Deserialize)]
struct Viewer {
    ip: String,
    name: String,
    teams: Vec<TeamRef>,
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
struct CountRow {
    count: u64,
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
    max_teams: u64,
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
            "CREATE TABLE IF NOT EXISTS teams (id TEXT PRIMARY KEY, name TEXT NOT NULL,
                publish TEXT NOT NULL, view TEXT NOT NULL, last_used INTEGER NOT NULL)
                WITHOUT ROWID",
            "CREATE TABLE IF NOT EXISTS created (ip TEXT NOT NULL, at INTEGER NOT NULL)",
        ] {
            sql.exec(table, None).expect("create table");
        }

        // Only `.dev.vars` sets this, so local tests have teams with known keys.
        if let Ok(ids) = env.var("DEV_TEAMS") {
            for id in ids.to_string().split(',') {
                sql.exec(
                    "INSERT INTO teams (id, name, publish, view, last_used) VALUES (?, ?, ?, ?, ?)
                     ON CONFLICT DO NOTHING",
                    vec![
                        id.into(),
                        id.into(),
                        hash_key(&format!("{id}-publish")).into(),
                        hash_key(&format!("{id}-view")).into(),
                        integer(now_ms()),
                    ],
                )
                .expect("add test team");
            }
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
            Ask::Create { name } => return self.create_team(&ip, &name, now),
            Ask::ReplaceKeys { key } => return self.replace_keys(&key, now),
            Ask::Publish { keys } => {
                let Some(team) = self.find_teams(&keys, false, now)?.pop() else {
                    return Response::error("Unknown key", 401);
                };
                let connected = self
                    .publishers()?
                    .iter()
                    .filter(|publisher| publisher.team.id == team.id)
                    .count();
                if connected >= MAX_PUBLISHERS {
                    return Response::error("Too many drivers connected", 429);
                }
                self.delete_old(now)?;
                self.state.accept_websocket_with_tags(&server, &[PUBLISHER]);
                write_attachment(
                    &server,
                    &Publisher {
                        ip,
                        team,
                        state: None,
                        unsaved: 0,
                        last_message: 0,
                        early: 0,
                    },
                )?;
            }
            Ask::Watch { name, keys } => {
                let teams = self.find_teams(&keys, true, now)?;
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
    fn create_team(&self, ip: &str, name: &str, now: u64) -> Result<Response> {
        self.sql.exec(
            "DELETE FROM created WHERE at < ?",
            vec![integer(now.saturating_sub(DAY_MS))],
        )?;
        self.sql.exec(
            "DELETE FROM teams WHERE last_used < ?",
            vec![integer(now.saturating_sub(KEEP_TEAM_MS))],
        )?;
        let created = self.count(
            "SELECT count(*) AS count FROM created WHERE ip = ?",
            vec![ip.into()],
        )?;
        if created >= MAX_CREATED {
            return Response::error("You've made enough teams today, try again tomorrow", 429);
        }
        if self.count("SELECT count(*) AS count FROM teams", vec![])? >= self.max_teams {
            return Response::error("All team places are taken", 409);
        }

        let keys = new_keys(name)?;
        self.sql.exec(
            "INSERT INTO teams (id, name, publish, view, last_used) VALUES (?, ?, ?, ?, ?)",
            vec![
                random_hex::<8>()?.into(),
                name.into(),
                hash_key(&keys.driver_key).into(),
                hash_key(&keys.viewer_key).into(),
                integer(now),
            ],
        )?;
        self.sql.exec(
            "INSERT INTO created (ip, at) VALUES (?, ?)",
            vec![ip.into(), integer(now)],
        )?;
        Response::from_json(&keys)
    }

    /// Gives a team new keys and disconnects everyone using the old ones.
    fn replace_keys(&self, driver_key: &str, now: u64) -> Result<Response> {
        let Some(team) = self.find_teams(&[driver_key.into()], false, now)?.pop() else {
            return Response::error("That isn't a working driver link", 401);
        };
        let keys = new_keys(&team.name)?;
        self.sql.exec(
            "UPDATE teams SET publish = ?, view = ? WHERE id = ?",
            vec![
                hash_key(&keys.driver_key).into(),
                hash_key(&keys.viewer_key).into(),
                team.id.as_str().into(),
            ],
        )?;
        for ws in self.state.get_websockets() {
            let uses_team = match read_attachment::<Publisher>(&ws)? {
                Some(publisher) => publisher.team.id == team.id,
                None => {
                    read_attachment::<Viewer>(&ws)?.is_some_and(|viewer| viewer.watches(&team.id))
                }
            };
            if uses_team {
                self.leave(&ws)?;
                write_attachment(&ws, &())?;
                ws.close(Some(1000), Some("links replaced"))?;
            }
        }
        Response::from_json(&keys)
    }

    /// The teams these hashed keys open. A driver key can also watch, so a driver needs only
    /// one link.
    fn find_teams(&self, keys: &[String], watching: bool, now: u64) -> Result<Vec<TeamRef>> {
        let mut found: Vec<TeamRef> = Vec::new();
        for key in keys {
            let view = if watching { key.as_str() } else { "" };
            let teams: Vec<TeamRef> = self
                .sql
                .exec(
                    "SELECT id, name FROM teams WHERE publish = ? OR view = ?",
                    vec![key.as_str().into(), view.into()],
                )?
                .to_array()?;
            for team in teams {
                // Once a day is enough, because writes are limited too.
                self.sql.exec(
                    "UPDATE teams SET last_used = ? WHERE id = ? AND last_used < ?",
                    vec![
                        integer(now),
                        team.id.as_str().into(),
                        integer(now.saturating_sub(DAY_MS)),
                    ],
                )?;
                if found.iter().all(|other| other.id != team.id) {
                    found.push(team);
                }
            }
        }
        Ok(found)
    }

    fn count(&self, query: &str, values: Vec<SqlStorageValue>) -> Result<u64> {
        let rows: Vec<CountRow> = self.sql.exec(query, values)?.to_array()?;
        Ok(rows.first().map_or(0, |row| row.count))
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
            if self.watchers(&team)?.names.len() < TEAM_SLOTS {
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
        };
        write_attachment(ws, &viewer)?;

        let mut cars = self.all_cars()?;
        cars.retain(|car| viewer.watches(&car.team));
        ws.send(&Packet {
            now,
            cars,
            watchers: vec![],
            full,
        })?;
        for team in &viewer.teams {
            self.broadcast_watchers(team, now)?;
        }
        Ok(())
    }

    fn receive(&self, ws: &WebSocket, message: &WebSocketIncomingMessage) -> Result<()> {
        let now = now_ms();
        let update = match message {
            WebSocketIncomingMessage::String(text) if text.len() <= MAX_MESSAGE_BYTES => {
                serde_json::from_str::<Update>(text)
                    .ok()
                    .filter(Update::is_valid)
            }
            _ => None,
        };
        // Viewers have nothing to say, and every message costs a request.
        let (Some(mut publisher), Some(update)) = (read_attachment::<Publisher>(ws)?, update)
        else {
            self.budget.borrow_mut().connection(now / 1000);
            self.save_used(now, 1)?;
            return self.disconnect(ws, "invalid message");
        };

        let min_gap = MIN_GAP.as_millis() as u64 - EARLY_TOLERANCE_MS;
        if now.saturating_sub(publisher.last_message) < min_gap {
            publisher.early += 1;
        }
        publisher.last_message = now;

        let car_key = format!("{}/{}", publisher.team.id, update.car);
        let interval = self
            .budget
            .borrow_mut()
            .message(now / 1000, &car_key, update.live);
        publisher.unsaved += 1;

        self.save_laps(&publisher.team.id, &update, now)?;
        let previous = self.find_car(&publisher.team.id, &update.car)?;
        let changed = self.next_state(&publisher.team, &update, previous, now)?;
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

        ws.send(&Ack {
            interval: interval.map(|interval| interval.as_secs()),
            saved_laps: update.laps.iter().map(|lap| lap.lap).collect(),
        })?;
        if let Some(car) = changed {
            self.broadcast_car(car, now)?;
        }
        if publisher.early > MAX_EARLY {
            return self.disconnect(ws, "sending too often");
        }
        Ok(())
    }

    /// Works out a car's new state, or `None` if the update is from a driver who has already
    /// been replaced.
    fn next_state(
        &self,
        team: &TeamRef,
        update: &Update,
        previous: Option<CarState>,
        now: u64,
    ) -> Result<Option<CarState>> {
        let leaving = update.reason == Reason::StoppedDriving;
        if leaving
            && previous
                .as_ref()
                .is_some_and(|car| car.driver != update.driver)
        {
            return Ok(None);
        }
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
        Ok(Some(CarState {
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
        }))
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
                self.broadcast_watchers(team, now)?;
            }
            return Ok(());
        }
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
            watchers: vec![],
            full: vec![],
        };
        self.send_to_viewers(&team, &packet)
    }

    fn broadcast_watchers(&self, team: &TeamRef, now: u64) -> Result<()> {
        let packet = Packet {
            now,
            cars: vec![],
            watchers: vec![self.watchers(team)?],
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

    fn watchers(&self, team: &TeamRef) -> Result<Watchers> {
        let mut names = Vec::new();
        for ws in self.state.get_websockets_with_tag(VIEWER) {
            if let Some(viewer) = read_attachment::<Viewer>(&ws)?
                && viewer.watches(&team.id)
            {
                names.push(viewer.name);
            }
        }
        names.sort_by_key(|name| name.to_lowercase());
        Ok(Watchers {
            team: team.id.clone(),
            team_name: team.name.clone(),
            names,
        })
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

fn new_keys(name: &str) -> Result<TeamKeys> {
    Ok(TeamKeys {
        name: name.into(),
        driver_key: random_hex::<24>()?,
        viewer_key: random_hex::<24>()?,
    })
}

fn random_hex<const BYTES: usize>() -> Result<String> {
    let mut bytes = [0; BYTES];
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
