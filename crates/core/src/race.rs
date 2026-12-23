//! How much fuel the car needs to reach the finish.

use serde::{Deserialize, Serialize};

/// Extra laps in the plan. In a timed race the leader can cross the line just before time runs
/// out, which adds a lap.
pub const SPARE_LAPS: f32 = 1.0;

/// What is left of the session. A race can have a time limit, a lap limit or both.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RaceLeft {
    /// Seconds.
    pub time: Option<f32>,
    /// Laps this car hasn't completed, including the current one.
    pub laps: Option<i32>,
    /// How far round the current lap the car is, from 0 to 1.
    pub into_lap: f32,
}

impl RaceLeft {
    pub fn is_valid(&self) -> bool {
        self.time.is_none_or(|time| (0.0..=1e6).contains(&time))
            && self.laps.is_none_or(|laps| (0..=100_000).contains(&laps))
            && (0.0..=1.0).contains(&self.into_lap)
    }

    /// Laps from here to the finish, ending on the line. `None` if there is no limit, or the
    /// lap time needed to work it out isn't known yet.
    pub fn laps_to_go(&self, lap_time: Option<f32>) -> Option<f32> {
        let by_time = match self.time {
            Some(time) => Some((self.into_lap + time / lap_time?).ceil()),
            None => None,
        };
        let by_laps = self.laps.map(|laps| laps as f32);
        let finish = match (by_time, by_laps) {
            (Some(time), Some(laps)) => time.min(laps),
            (time, laps) => time.or(laps)?,
        };
        Some((finish - self.into_lap).max(0.0))
    }
}

/// Fuel to add over the rest of the race, [`SPARE_LAPS`] included.
pub fn fuel_to_add(laps_to_go: f32, per_lap: f32, fuel: f32) -> f32 {
    ((laps_to_go + SPARE_LAPS) * per_lap - fuel).max(0.0)
}

/// The fewest stops that can add this much, filling the whole tank each time.
pub fn stops(fuel_to_add: f32, tank: f32) -> u32 {
    (fuel_to_add / tank).ceil() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left(time: Option<f32>, laps: Option<i32>, into_lap: f32) -> RaceLeft {
        RaceLeft {
            time,
            laps,
            into_lap,
        }
    }

    #[test]
    fn a_timed_race_ends_on_the_line_after_time_runs_out() {
        let lap = Some(100.0);
        assert_eq!(left(Some(950.0), None, 0.0).laps_to_go(lap), Some(10.0));
        // Half a lap in, time runs out exactly at the line ten laps on.
        assert_eq!(left(Some(950.0), None, 0.5).laps_to_go(lap), Some(9.5));
        // Time is already up: only the current lap is left.
        assert_eq!(left(Some(0.0), None, 0.25).laps_to_go(lap), Some(0.75));
        assert_eq!(left(Some(950.0), None, 0.0).laps_to_go(None), None);
    }

    #[test]
    fn the_first_limit_reached_counts() {
        let lap = Some(100.0);
        assert_eq!(left(None, Some(12), 0.5).laps_to_go(None), Some(11.5));
        assert_eq!(left(Some(950.0), Some(12), 0.0).laps_to_go(lap), Some(10.0));
        assert_eq!(left(Some(950.0), Some(4), 0.0).laps_to_go(lap), Some(4.0));
        assert_eq!(left(None, None, 0.0).laps_to_go(lap), None);
    }

    #[test]
    fn fuel_includes_a_spare_lap_and_stops_round_up() {
        assert_eq!(fuel_to_add(9.0, 3.0, 20.0), 10.0);
        assert_eq!(fuel_to_add(9.0, 3.0, 40.0), 0.0);
        assert_eq!(stops(0.0, 60.0), 0);
        assert_eq!(stops(60.0, 60.0), 1);
        assert_eq!(stops(61.0, 60.0), 2);
    }
}
