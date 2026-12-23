//! JSON messages between clients, the hub and viewers.
//!
//! Keys travel in the `Sec-WebSocket-Protocol` header after [`SUBPROTOCOL`], because browsers
//! can't set any other header on a WebSocket. They never appear in a URL. A viewer's name
//! travels the same way, encoded by [`encode_name`]. Viewers send no messages at all.

use serde::{Deserialize, Serialize};

use crate::access::hex;
use crate::publish::Reason;
use crate::race::RaceLeft;

pub const SUBPROTOCOL: &str = "fuel-relay";
pub const PUBLISH_PATH: &str = "/ws/publish";
pub const WATCH_PATH: &str = "/ws/watch";
/// POST a [`NewTeam`] to get its [`TeamKeys`].
pub const CREATE_PATH: &str = "/api/teams";
/// POST a [`ReplaceKeys`] to get new [`TeamKeys`] and turn off the old ones.
pub const REPLACE_PATH: &str = "/api/teams/replace-keys";
/// The hub closes a connection that sends a longer message.
pub const MAX_MESSAGE_BYTES: usize = 4096;

/// Viewers each team can have at once.
pub const TEAM_SLOTS: usize = 8;
/// Close code: the same person connected again somewhere else.
pub const CLOSE_REPLACED: u16 = 4001;
/// Close code: every team this viewer asked for is full.
pub const CLOSE_FULL: u16 = 4002;
/// Close code: none of the viewer's keys belong to a team.
pub const CLOSE_UNKNOWN: u16 = 4003;

const NAME_PREFIX: &str = "name.";
pub const MAX_NAME_CHARS: usize = 24;
pub const MAX_TEAM_NAME_CHARS: usize = 32;

/// `None` if the name isn't fit to show.
pub fn clean_name(name: &str, max_chars: usize) -> Option<String> {
    let name = name.trim();
    let length_ok = (1..=max_chars).contains(&name.chars().count());
    (length_ok && !name.chars().any(char::is_control)).then(|| name.to_owned())
}

/// Hex, because the header allows only a few characters.
pub fn encode_name(name: &str) -> String {
    format!("{NAME_PREFIX}{}", hex(name.as_bytes()))
}

/// `None` if this isn't an encoded name, or the name isn't fit to show.
pub fn decode_name(text: &str) -> Option<String> {
    let hex = text.strip_prefix(NAME_PREFIX)?;
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|start| u8::from_str_radix(&hex[start..start + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    clean_name(&String::from_utf8(bytes).ok()?, MAX_NAME_CHARS)
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NewTeam {
    pub name: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ReplaceKeys {
    /// The team's current driver key.
    pub key: String,
}

/// Shown once. The hub keeps only hashes.
#[derive(Debug, Serialize, Deserialize)]
pub struct TeamKeys {
    pub name: String,
    pub driver_key: String,
    pub viewer_key: String,
}

/// Fuel used on one clean lap.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct LapUse {
    pub lap: i32,
    pub used: f32,
}

/// Driver's client to hub.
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
        let text_ok = |text: &str| !text.is_empty() && text.len() <= 64;
        let amount_ok = |amount: f32| (0.0..=1000.0).contains(&amount);
        text_ok(&self.car)
            && text_ok(&self.driver)
            && self.fuel.is_none_or(amount_ok)
            && self.laps.iter().all(|lap| amount_ok(lap.used))
            && self.race.is_none_or(|race| race.is_valid())
            && self.lap_time.is_none_or(|time| (1.0..=1e5).contains(&time))
            && self.tank.is_none_or(|tank| tank >= 1.0 && amount_ok(tank))
    }
}

/// Hub to driver's client, after every update.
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
    /// Who is watching, for each team where that changed.
    pub watchers: Vec<Watchers>,
    /// Names of teams that had no free slot. Only in the first packet.
    pub full: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Watchers {
    pub team: String,
    pub team_name: String,
    pub names: Vec<String>,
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
