//! JSON messages between clients, the hub and viewers.
//!
//! Viewers' keys travel in the `Sec-WebSocket-Protocol` header after [`SUBPROTOCOL`], because
//! browsers can't set any other header on a WebSocket. They never appear in a URL. A viewer's
//! name and a client's [`Join`] travel the same way, in hex.

use serde::{Deserialize, Serialize};

use crate::access::{SOLO_PREFIX, is_device};
use crate::publish::Reason;
use crate::race::RaceLeft;

pub const SUBPROTOCOL: &str = "fuel-relay";
pub const PUBLISH_PATH: &str = "/ws/publish";
pub const WATCH_PATH: &str = "/ws/watch";
/// The hub closes a connection that sends a longer message.
pub const MAX_MESSAGE_BYTES: usize = 4096;
/// Laps in one update. The hub saves only this many. Enough to fill the longest average.
pub const MAX_LAPS_PER_MESSAGE: usize = 10;
/// More than any race, so a made-up lap can't sort after every real one for ever.
const MAX_LAP: i32 = 10_000;

/// Viewers each team can have at once.
pub const TEAM_SLOTS: usize = 8;
/// Close code: the same person connected again somewhere else.
pub const CLOSE_REPLACED: u16 = 4001;
/// Close code: every team this viewer asked for is full.
pub const CLOSE_FULL: u16 = 4002;
/// Close code: none of the viewer's keys belong to a team.
pub const CLOSE_UNKNOWN: u16 = 4003;
/// Close code: this idle team made room for another.
pub const CLOSE_IDLE: u16 = 4004;

const NAME_PREFIX: &str = "name.";
pub const MAX_NAME_CHARS: usize = 24;
const JOIN_PREFIX: &str = "join.";
const MAX_LABEL_BYTES: usize = 64;

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Hex, because the header allows only a few characters.
pub fn encode_name(name: &str) -> String {
    format!("{NAME_PREFIX}{}", hex(name.as_bytes()))
}

/// `None` if this isn't an encoded name, or the name isn't fit to show.
pub fn decode_name(text: &str) -> Option<String> {
    let name = decode(text, NAME_PREFIX)?.trim().to_owned();
    let length_ok = (1..=MAX_NAME_CHARS).contains(&name.chars().count());
    (length_ok && !name.chars().any(char::is_control)).then_some(name)
}

fn decode(text: &str, prefix: &str) -> Option<String> {
    let hex = text.strip_prefix(prefix)?;
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|start| u8::from_str_radix(&hex[start..start + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

/// Who a client is, as iRacing reports it. This is what puts a team online.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Join {
    /// iRacing's `TeamID`. Zero outside team sessions, where the driver is their own team.
    pub team_id: i64,
    pub team_name: String,
    /// The driver's `id` here is iRacing's `UserID`.
    pub driver: Driver,
    /// The client's own random secret, in hex. Only the same client can replace a connection, so
    /// someone posing as this driver shows up as a second one instead.
    pub device: String,
}

impl Join {
    pub fn encode(&self) -> String {
        let json = serde_json::to_string(self).expect("plain data");
        format!("{JOIN_PREFIX}{}", hex(json.as_bytes()))
    }

    pub fn decode(text: &str) -> Option<Self> {
        let join: Self = serde_json::from_str(&decode(text, JOIN_PREFIX)?).ok()?;
        let ok =
            label_ok(&join.team_name) && label_ok(&join.driver.name) && is_device(&join.device);
        ok.then_some(join)
    }

    /// The team's ID in the hub.
    pub fn team(&self) -> String {
        match self.team_id {
            0 => format!("{SOLO_PREFIX}{}", self.driver.id),
            id => id.to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Driver {
    /// The client's [`public_id`](crate::access::public_id), except in a [`Join`].
    pub id: i64,
    pub name: String,
    pub in_car: bool,
}

fn label_ok(text: &str) -> bool {
    (1..=MAX_LABEL_BYTES).contains(&text.len()) && !text.chars().any(char::is_control)
}

/// Driver's client to hub.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FromClient {
    Update(Update),
    /// Got in or out of the car while not picked. Sending the name too, because iRacing may
    /// only show it once they drive.
    InCar {
        in_car: bool,
        name: String,
    },
}

impl FromClient {
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Update(update) => update.is_valid(),
            Self::InCar { name, .. } => label_ok(name),
        }
    }
}

/// Hub to driver's client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToClient {
    /// The team's key, for its link. Always the first message.
    Joined { key: String },
    /// Whether this is the driver picked on the page. Only that client sends updates.
    Picked(bool),
    /// Answers every message.
    Ack(Ack),
}

/// Viewer to hub: shows this driver's fuel from now on.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pick {
    pub team: String,
    pub driver: i64,
}

/// Fuel used on one clean lap.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LapUse {
    pub lap: i32,
    pub used: f32,
}

/// The picked driver's fuel.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Update {
    pub reason: Reason,
    /// Identifies the car within the team: `SubSessionID`, `TeamID` and `SessionNum`,
    /// joined by dashes.
    pub car: String,
    pub driver: String,
    pub lap: i32,
    /// Missing when the driver has left the car, because the level is no longer valid.
    pub fuel: Option<f32>,
    pub on_pit_road: bool,
    pub live: bool,
    /// Clean laps the hub hasn't acknowledged yet. Resending one is harmless.
    #[serde(default)]
    pub laps: Vec<LapUse>,
    /// Missing before the start, after the finish, and when the driver has left the car.
    pub race: Option<RaceLeft>,
    /// This driver's average, in seconds.
    pub lap_time: Option<f32>,
    /// The most fuel this car may carry.
    pub tank: Option<f32>,
}

impl Update {
    pub fn is_valid(&self) -> bool {
        let amount_ok = |amount: f32| (0.0..=1000.0).contains(&amount);
        label_ok(&self.car)
            && label_ok(&self.driver)
            && self.lap <= MAX_LAP
            && self.fuel.is_none_or(amount_ok)
            && self.laps.iter().all(|lap| amount_ok(lap.used))
            && self.race.is_none_or(|race| race.is_valid())
            && self.lap_time.is_none_or(|time| (1.0..=1e5).contains(&time))
            && self.tank.is_none_or(|tank| tank >= 1.0 && amount_ok(tank))
    }
}

impl Update {
    /// The laps worth saving. The rest are made up, or came too many at once.
    pub fn laps_to_save(&self) -> impl Iterator<Item = &LapUse> {
        self.laps
            .iter()
            .filter(|lap| (1..=self.lap).contains(&lap.lap))
            .take(MAX_LAPS_PER_MESSAGE)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ack {
    /// Seconds between live updates. `None` means no live updates.
    pub interval: Option<u64>,
    pub saved_laps: Vec<i32>,
}

/// Hub to viewer. The first packet holds every car the viewer may see; later ones hold only
/// what changed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Packet {
    /// Hub time in Unix milliseconds, for working out how old each car's data is.
    pub now: u64,
    pub cars: Vec<CarState>,
    /// Who is there, for each team where that changed.
    pub teams: Vec<TeamState>,
    /// Names of teams that had no free slot. Only in the first packet.
    pub full: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TeamState {
    pub team: String,
    pub team_name: String,
    /// Everyone whose app is connected. Empty means the team is offline.
    pub drivers: Vec<Driver>,
    /// The driver whose fuel is shown. Their app may have gone.
    pub picked: Option<i64>,
    /// Names of the people with the page open.
    pub watching: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CarState {
    pub team: String,
    pub team_name: String,
    pub car: String,
    pub driver: String,
    /// False between drivers, or if the driver's client lost its connection.
    pub connected: bool,
    pub live: bool,
    pub lap: i32,
    /// Last known level.
    pub fuel: Option<f32>,
    pub on_pit_road: bool,
    /// Fuel used on the last clean lap, then averages over the last 3, 5 and 10.
    pub last_lap: Option<f32>,
    pub short_average: Option<f32>,
    pub middle_average: Option<f32>,
    pub long_average: Option<f32>,
    /// Laps the fuel in the tank will last.
    pub laps_left: Option<f32>,
    pub lap_time: Option<f32>,
    pub tank: Option<f32>,
    /// Laps to the finish.
    pub laps_to_go: Option<f32>,
    /// Fuel to add over the rest of the race, a spare lap included.
    pub fuel_to_add: Option<f32>,
    /// The fewest stops that can add it.
    pub stops: Option<u32>,
    pub updated_at: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_join_survives_the_header_and_bad_ones_are_refused() {
        let join = |team_id, team_name: &str| Join {
            team_id,
            team_name: team_name.into(),
            driver: Driver {
                id: 7,
                name: "José Núñez".into(),
                in_car: false,
            },
            device: "0a".repeat(32),
        };
        let good = join(123456, "Łódź Racing - Team Black  000");
        assert_eq!(Join::decode(&good.encode()), Some(good.clone()));
        assert_eq!(
            (good.team(), join(0, "x").team()),
            ("123456".into(), "solo-7".into())
        );
        for bad in ["", "a\nb", &"x".repeat(65)] {
            assert_eq!(Join::decode(&join(1, bad).encode()), None, "{bad:?}");
        }
        assert_eq!(Join::decode("join.7b7d"), None);
        let no_secret = Join {
            device: String::new(),
            ..good
        };
        assert_eq!(Join::decode(&no_secret.encode()), None);
    }

    #[test]
    fn made_up_laps_are_not_saved() {
        let mut update = Update {
            reason: Reason::Lap,
            car: "1-2-3".into(),
            driver: "Ann".into(),
            lap: 20,
            fuel: None,
            on_pit_road: false,
            live: false,
            laps: [-1, 0, 1, 20, 21, i32::MAX]
                .map(|lap| LapUse { lap, used: 1.0 })
                .into(),
            race: None,
            lap_time: None,
            tank: None,
        };
        let saved: Vec<i32> = update.laps_to_save().map(|lap| lap.lap).collect();
        assert_eq!(saved, [1, 20]);
        update.laps = (1..=20).map(|lap| LapUse { lap, used: 1.0 }).collect();
        assert_eq!(update.laps_to_save().count(), MAX_LAPS_PER_MESSAGE);
        assert!(update.is_valid());
        update.lap = i32::MAX;
        assert!(!update.is_valid());
    }

    #[test]
    fn names_survive_the_header_and_bad_ones_are_refused() {
        assert_eq!(
            decode_name(&encode_name(" Jörg Ø. ")),
            Some("Jörg Ø.".into())
        );
        for bad in ["", "  ", "a\nb", &"x".repeat(25)] {
            assert_eq!(decode_name(&encode_name(bad)), None, "{bad:?}");
        }
        for not_a_name in ["some-key", "name.4", "name.zz", "name.ff", "name.é"] {
            assert_eq!(decode_name(not_a_name), None);
        }
    }
}
