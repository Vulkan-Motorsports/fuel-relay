//! Shares one daily request allowance between every team.
//!
//! The hub calls this for everything that counts against the limit: each message from a
//! driver, and each connection. Live updates run at full speed while the day is on pace, and
//! slow down only when it isn't.

use std::collections::HashMap;
use std::time::Duration;

use crate::publish::MIN_GAP;

/// Requests to plan for per UTC day. Cloudflare's free limit is 100,000; the rest is reserve.
pub const DAILY_REQUESTS: u32 = 80_000;
/// How far ahead of an even pace the day may run before live updates slow down.
const HEAD_START: u32 = 10_000;
/// Slower than this isn't worth sending, so cars fall back to events only.
const SLOWEST: u64 = 60;
/// A live car that has been silent for this long is assumed gone.
const LIVE_FOR: u64 = 2 * SLOWEST;
const DAY: u64 = 86_400;

#[derive(Debug, Default)]
pub struct Budget {
    day: u64,
    used: u32,
    live_cars: HashMap<String, u64>,
}

impl Budget {
    /// Continues from a saved count after the hub restarts.
    pub fn resume(now: u64, used: u32) -> Self {
        Self {
            day: Self::day(now),
            used,
            live_cars: HashMap::new(),
        }
    }

    pub fn day(now: u64) -> u64 {
        now / DAY
    }

    /// Counts one connection. `now` is Unix time in seconds, here and below; Cloudflare's
    /// limits also reset at midnight UTC.
    pub fn connection(&mut self, now: u64) {
        if self.day != now / DAY {
            self.day = now / DAY;
            self.used = 0;
        }
        self.used = self.used.saturating_add(1);
    }

    /// Counts one message from `car` and returns its live interval, or `None` for events only.
    pub fn message(&mut self, now: u64, car: &str, live: bool) -> Option<Duration> {
        self.connection(now);
        self.live_cars
            .retain(|_, seen| now.saturating_sub(*seen) < LIVE_FOR);
        if !live {
            self.live_cars.remove(car);
            return None;
        }
        self.live_cars.insert(car.to_owned(), now);
        self.interval(now)
    }

    fn interval(&self, now: u64) -> Option<Duration> {
        let elapsed = now % DAY;
        let on_pace =
            u64::from(HEAD_START) + u64::from(DAILY_REQUESTS - HEAD_START) * elapsed / DAY;
        if u64::from(self.used) <= on_pace {
            return Some(MIN_GAP);
        }
        let remaining = u64::from(DAILY_REQUESTS.saturating_sub(self.used));
        if remaining == 0 {
            return None;
        }
        let seconds = ((DAY - elapsed) * self.live_cars.len() as u64).div_ceil(remaining);
        (seconds <= SLOWEST).then(|| Duration::from_secs(seconds).max(MIN_GAP))
    }

    pub fn used(&self) -> u32 {
        self.used
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuel::FuelTracker;
    use crate::publish::PublishGate;
    use crate::telemetry::Sample;

    const DRIVERS: usize = 4;
    const TEAMMATES: u64 = 8;
    /// Each teammate comes back to the page this often, all day. Every return reconnects.
    const RETURN_EVERY: u64 = 10 * 60;
    const LAP: u64 = 90;
    const STOP: u64 = 60;

    /// One team: a car, and four drivers who all have the client open.
    #[derive(Default)]
    struct Team {
        clients: [(FuelTracker, PublishGate); DRIVERS],
        driver: usize,
        lap_second: u64,
        laps: i32,
        fuel: f32,
        stop_left: u64,
    }

    #[derive(Debug, Default)]
    struct Day {
        messages: u32,
        connections: u32,
        live_messages: u32,
        /// Live messages answered with an interval above the minimum, or with none.
        slowed: u32,
    }

    impl Team {
        /// Drives one second. The tank holds `tank` laps, and the car pits on the last one for
        /// fuel and a driver change.
        fn step(&mut self, t: u64, name: &str, tank: f32, budget: &mut Budget, day: &mut Day) {
            if self.stop_left > 0 {
                self.stop_left -= 1;
                self.fuel = tank;
                if self.stop_left == STOP / 2 {
                    self.driver = (self.driver + 1) % DRIVERS;
                }
            } else {
                self.fuel -= 1.0 / LAP as f32;
                self.lap_second += 1;
                if self.lap_second == LAP {
                    self.lap_second = 0;
                    self.laps += 1;
                    if self.fuel < 1.0 {
                        self.stop_left = STOP;
                    }
                }
            }

            for (i, (tracker, gate)) in self.clients.iter_mut().enumerate() {
                let sample = Sample {
                    is_on_track: i == self.driver,
                    is_replay: false,
                    team_session: true,
                    speed: if self.stop_left > 0 { 0.0 } else { 60.0 },
                    fuel: self.fuel,
                    lap_completed: self.laps,
                    session_time: t as f64,
                    on_pit_road: self.stop_left > 0,
                };
                tracker.update(&sample);
                let laps_left = tracker.laps_left(sample.fuel);
                if gate
                    .update(Duration::from_secs(t), &sample, laps_left)
                    .is_some()
                {
                    day.messages += 1;
                    let live = gate.is_live();
                    let interval = budget.message(t, name, live);
                    if live {
                        gate.set_interval(interval);
                        day.live_messages += 1;
                        day.slowed += u32::from(interval != Some(MIN_GAP));
                    }
                }
            }
        }
    }

    fn simulate_day(teams: u64, tank: f32) -> Day {
        let mut budget = Budget::default();
        let mut day = Day::default();
        let mut cars: Vec<Team> = (0..teams)
            .map(|_| Team {
                fuel: tank,
                ..Team::default()
            })
            .collect();
        for t in 0..DAY {
            if t % RETURN_EVERY == 0 {
                for _ in 0..teams * TEAMMATES {
                    budget.connection(t);
                    day.connections += 1;
                }
            }
            for (i, team) in cars.iter_mut().enumerate() {
                team.step(t, &format!("team {i}"), tank, &mut budget, &mut day);
            }
        }
        assert_eq!(budget.used(), day.messages + day.connections);
        println!(
            "{teams} team(s), {tank}-lap tank: {} used, {day:?}",
            budget.used()
        );
        day
    }

    /// Every team pits at the same moment, which is the worst case for live updates.
    #[test]
    fn twelve_teams_race_24_hours_at_the_fastest_rate() {
        let one = simulate_day(1, 40.5);
        let twelve = simulate_day(12, 40.5);
        assert_eq!(twelve.messages, one.messages * 12);
        assert_eq!(twelve.slowed, 0);
        assert!(twelve.messages + twelve.connections < DAILY_REQUESTS);
    }

    /// A tiny tank keeps every car live nearly all the time.
    #[test]
    fn budget_holds_when_every_car_is_nearly_always_live() {
        let day = simulate_day(12, 6.5);
        assert!(day.messages + day.connections <= DAILY_REQUESTS + 2_000);
        assert!(day.slowed > 0);
    }

    #[test]
    fn slowing_down_depends_on_how_many_cars_are_live() {
        let mut budget = Budget {
            used: 40_000,
            ..Budget::default()
        };
        for car in 0..12 {
            budget.message(0, &format!("car {car}"), true);
        }
        assert_eq!(
            budget.message(1, "car 0", true),
            Some(Duration::from_secs(26))
        );
        for car in 1..12 {
            assert_eq!(budget.message(2, &format!("car {car}"), false), None);
        }
        assert_eq!(budget.message(3, "car 0", true), Some(MIN_GAP));
    }

    #[test]
    fn a_car_that_disappears_frees_its_share() {
        let mut budget = Budget {
            used: 40_000,
            ..Budget::default()
        };
        for car in 0..12 {
            budget.message(0, &format!("car {car}"), true);
        }
        assert_eq!(budget.message(LIVE_FOR, "car 0", true), Some(MIN_GAP));
    }

    #[test]
    fn spent_allowance_means_events_only_until_midnight() {
        let mut budget = Budget {
            used: DAILY_REQUESTS,
            ..Budget::default()
        };
        assert_eq!(budget.message(DAY / 2, "car", true), None);
        assert_eq!(budget.message(DAY, "car", true), Some(MIN_GAP));
        assert_eq!(budget.used(), 1);
    }
}
