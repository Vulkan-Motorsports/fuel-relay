//! JSON messages between clients, the hub and viewers.
//!
//! Keys travel in the `Sec-WebSocket-Protocol` header after [`SUBPROTOCOL`], because browsers
//! can't set any other header on a WebSocket. They never appear in a URL. Viewers send no
//! messages at all.

use serde::{Deserialize, Serialize};

use crate::publish::Reason;

pub const SUBPROTOCOL: &str = "fuel-relay";
pub const PUBLISH_PATH: &str = "/ws/publish";
pub const WATCH_PATH: &str = "/ws/watch";
/// The hub closes a connection that sends a longer message.
pub const MAX_MESSAGE_BYTES: usize = 4096;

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
    /// Identifies the car within the team: `SubSessionID` and `TeamID`.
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
}

impl Update {
    pub fn is_valid(&self) -> bool {
        let text_ok = |text: &str| !text.is_empty() && text.len() <= 64;
        let amount_ok = |amount: f32| (0.0..=1000.0).contains(&amount);
        text_ok(&self.car)
            && text_ok(&self.driver)
            && self.fuel.is_none_or(amount_ok)
            && self.laps.iter().all(|lap| amount_ok(lap.used))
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
    /// Fuel per lap over the last 3 and last 10 clean laps.
    pub short_average: Option<f32>,
    pub long_average: Option<f32>,
    pub laps_left: Option<f32>,
    pub updated_at: u64,
}
