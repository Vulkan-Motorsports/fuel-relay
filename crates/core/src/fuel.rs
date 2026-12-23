//! Fuel use and lap time, averaged over rolling windows.

use std::collections::VecDeque;

use crate::protocol::LapUse;
use crate::telemetry::Sample;

/// Reacts quickly. Decides how many laps are left in the tank.
pub const SHORT_WINDOW: usize = 3;
/// In between. Only shown.
pub const MIDDLE_WINDOW: usize = 5;
/// Steadier. For planning further ahead.
pub const LONG_WINDOW: usize = 10;

/// A rise bigger than this between two samples means fuel was added.
const REFUEL_STEP: f32 = 0.1;

/// Values from the most recent clean laps, such as fuel used.
#[derive(Clone, Debug, Default)]
pub struct RollingAverage {
    laps: VecDeque<f32>,
}

impl RollingAverage {
    pub fn push(&mut self, value: f32) {
        if !(value.is_finite() && value > 0.0) {
            return;
        }
        if self.laps.len() == LONG_WINDOW {
            self.laps.pop_front();
        }
        self.laps.push_back(value);
    }

    /// The latest clean lap.
    pub fn last(&self) -> Option<f32> {
        self.laps.back().copied()
    }

    /// Average of the last [`SHORT_WINDOW`] laps, or of however many there are so far.
    pub fn short(&self) -> Option<f32> {
        self.average(SHORT_WINDOW)
    }

    /// Average of the last [`MIDDLE_WINDOW`] laps, or of however many there are so far.
    pub fn middle(&self) -> Option<f32> {
        self.average(MIDDLE_WINDOW)
    }

    /// Average of the last [`LONG_WINDOW`] laps, or of however many there are so far.
    pub fn long(&self) -> Option<f32> {
        self.average(LONG_WINDOW)
    }

    fn average(&self, window: usize) -> Option<f32> {
        let count = self.laps.len().min(window);
        let sum: f32 = self.laps.iter().rev().take(count).sum();
        (count > 0).then(|| sum / count as f32)
    }
}

/// Measures each lap from one change of `LapCompleted` to the next.
#[derive(Debug, Default)]
pub struct FuelTracker {
    burn: RollingAverage,
    lap_time: RollingAverage,
    lap: Option<LapInProgress>,
}

#[derive(Debug)]
struct LapInProgress {
    lap_completed: i32,
    start_time: f64,
    start_fuel: f32,
    last_fuel: f32,
    /// False if the lap can't be used: joined part-way, touched pit road, or gained fuel.
    clean: bool,
}

impl FuelTracker {
    /// Returns the lap that just finished, if it was clean.
    pub fn update(&mut self, sample: &Sample) -> Option<LapUse> {
        if !sample.is_driving() {
            self.lap = None;
            return None;
        }
        let Some(lap) = &mut self.lap else {
            self.lap = Some(LapInProgress::new(sample, false));
            return None;
        };
        if sample.on_pit_road || sample.fuel > lap.last_fuel + REFUEL_STEP {
            lap.clean = false;
        }
        lap.last_fuel = sample.fuel;

        if sample.lap_completed == lap.lap_completed {
            return None;
        }
        let used = lap.start_fuel - sample.fuel;
        let time = (sample.session_time - lap.start_time) as f32;
        let usable = lap.clean && sample.lap_completed == lap.lap_completed + 1 && used > 0.0;
        // The count jumps from 0 when a driver takes over the car. That isn't a finish line.
        let crossed_line = sample.lap_completed == lap.lap_completed + 1;
        *lap = LapInProgress::new(sample, crossed_line && !sample.on_pit_road);
        usable.then(|| {
            self.burn.push(used);
            self.lap_time.push(time);
            LapUse {
                lap: sample.lap_completed,
                used,
            }
        })
    }

    pub fn burn(&self) -> &RollingAverage {
        &self.burn
    }

    /// Average time of the recent clean laps, in seconds.
    pub fn lap_time(&self) -> Option<f32> {
        self.lap_time.long()
    }

    /// Laps left in the tank, from the short window. `None` until a clean lap is complete.
    pub fn laps_left(&self, fuel: f32) -> Option<f32> {
        self.burn.short().map(|per_lap| fuel / per_lap)
    }
}

impl LapInProgress {
    fn new(sample: &Sample, clean: bool) -> Self {
        Self {
            lap_completed: sample.lap_completed,
            start_time: sample.session_time,
            start_fuel: sample.fuel,
            last_fuel: sample.fuel,
            clean,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(lap_completed: i32, fuel: f32) -> Sample {
        Sample {
            is_on_track: true,
            is_replay: false,
            team_session: true,
            speed: 60.0,
            fuel,
            lap_completed,
            session_time: f64::from(lap_completed) * 90.0,
            on_pit_road: false,
        }
    }

    fn track(samples: &[Sample]) -> FuelTracker {
        let mut tracker = FuelTracker::default();
        for sample in samples {
            tracker.update(sample);
        }
        tracker
    }

    fn assert_close(actual: Option<f32>, expected: f32) {
        assert!(
            actual.is_some_and(|a| (a - expected).abs() < 1e-3),
            "{actual:?} != {expected}"
        );
    }

    #[test]
    fn windows_roll_and_differ() {
        let mut burn = RollingAverage::default();
        assert_eq!(burn.short(), None);
        burn.push(9.0);
        assert_close(burn.short(), 9.0);
        // The 9.0 has left both windows by the end of this.
        for used in [2.0, 2.0, 2.0, 2.0, 2.0, 2.0, 2.0, 3.0, 3.0, 3.0] {
            burn.push(used);
        }
        assert_close(burn.last(), 3.0);
        assert_close(burn.short(), 3.0);
        assert_close(burn.middle(), 2.6);
        assert_close(burn.long(), 2.3);
    }

    #[test]
    fn a_lap_is_measured_between_lap_increments() {
        let tracker = track(&[at(0, 50.0), at(1, 49.0), at(1, 48.0), at(2, 46.5)]);
        // The first lap was joined part-way, so only the second counts.
        assert_close(tracker.burn().short(), 2.5);
        assert_close(tracker.laps_left(25.0), 10.0);
        assert_close(tracker.lap_time(), 90.0);
    }

    #[test]
    fn taking_over_the_car_mid_race_counts_no_false_lap() {
        // iRacing shows 0 laps and no fuel until the new driver is in.
        let stint = [at(0, 0.0), at(0, 80.0), at(84, 80.0), at(85, 77.0)];
        assert_eq!(track(&stint).burn().short(), None);
        let tracker = track(&[&stint[..], &[at(86, 70.0)]].concat());
        assert_close(tracker.burn().short(), 7.0);
    }

    #[test]
    fn unusable_laps_are_skipped() {
        let pit = Sample {
            on_pit_road: true,
            ..at(1, 48.0)
        };
        let out_of_car = Sample {
            is_on_track: false,
            ..at(1, 48.0)
        };
        for middle in [pit, out_of_car, at(1, 80.0)] {
            let tracker = track(&[at(0, 51.0), at(1, 50.0), middle, at(2, 47.0)]);
            assert_eq!(tracker.burn().short(), None);
        }
        let skipped_a_lap = track(&[at(0, 51.0), at(1, 50.0), at(3, 45.0)]);
        assert_eq!(skipped_a_lap.burn().short(), None);
    }
}
