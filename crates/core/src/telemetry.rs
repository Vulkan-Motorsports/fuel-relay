//! The iRacing values the rest of the crate works from.

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    /// `IsOnTrack`: this client's user is in the car with physics running. It is false in a
    /// teammate's client, and while spectating or in the garage.
    pub is_on_track: bool,
    /// `IsReplayPlaying`.
    pub is_replay: bool,
    /// `WeekendInfo.TeamRacing`.
    pub team_session: bool,
    /// `Speed`, in m/s.
    pub speed: f32,
    /// `FuelLevel`, in litres or kWh.
    pub fuel: f32,
    /// `LapCompleted`. The sim detects the finish line; we only watch this number change.
    pub lap_completed: i32,
    /// `SessionTime`, in seconds.
    pub session_time: f64,
    /// `OnPitRoad`.
    pub on_pit_road: bool,
}

impl Sample {
    /// Whether this client's user is driving, and so has live fuel data.
    pub fn is_driving(&self) -> bool {
        self.is_on_track && !self.is_replay
    }
}
