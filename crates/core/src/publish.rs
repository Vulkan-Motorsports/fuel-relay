//! Decides when a client may send a message to the relay.
//!
//! Every message counts against a daily limit shared by all teams. A client is silent unless
//! its own user is driving the team car and is the driver picked on the page. Then it sends once per lap, and only switches to
//! live updates when the tank is nearly empty. A slow or parked car sends every five minutes.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::telemetry::Sample;

/// Hard minimum between messages. Caps a client at 17,280 messages a day whatever happens.
pub const MIN_GAP: Duration = Duration::from_secs(5);
/// Time between live updates until the relay assigns one. See [`crate::budget`].
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(15);
/// Live updates start with this many laps of fuel left.
pub const LIVE_BELOW_LAPS: f32 = 5.0;
/// Live updates end above this. The difference stops a changing average flipping the mode.
const LIVE_UNTIL_LAPS: f32 = 6.0;
/// Below 10 km/h (this is in m/s), the car sends every [`SLOW_INTERVAL`] whatever its fuel.
pub const SLOW_SPEED: f32 = 10.0 / 3.6;
pub const SLOW_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Why a message should be sent now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reason {
    StartedDriving,
    /// Must not carry the current fuel level, which is no longer valid.
    StoppedDriving,
    Lap,
    PitRoad,
    /// The tank dropped to [`LIVE_BELOW_LAPS`].
    LowFuel,
    Live,
    /// The regular update from a car below [`SLOW_SPEED`].
    Slow,
}

#[derive(Debug)]
struct Driving {
    live: bool,
    lap_completed: i32,
    on_pit_road: bool,
    /// An event waiting for `MIN_GAP`. Later events merge into it, because the message
    /// carries the newest state anyway.
    pending: Option<Reason>,
}

/// Feed this every sample. Send a message only when it returns a reason.
#[derive(Debug)]
pub struct PublishGate {
    /// `None` turns live updates off, leaving events only.
    interval: Option<Duration>,
    last_sent: Option<Duration>,
    /// `Some` from the `StartedDriving` message until the `StoppedDriving` message.
    driving: Option<Driving>,
}

impl Default for PublishGate {
    fn default() -> Self {
        Self {
            interval: Some(DEFAULT_INTERVAL),
            last_sent: None,
            driving: None,
        }
    }
}

impl PublishGate {
    /// Applies the live interval assigned by the relay. `None` turns live updates off.
    pub fn set_interval(&mut self, interval: Option<Duration>) {
        self.interval = interval;
    }

    /// Whether the car is low enough on fuel to need live updates.
    pub fn is_live(&self) -> bool {
        self.driving.as_ref().is_some_and(|driving| driving.live)
    }

    /// `now` is time on any monotonic clock. `laps_left` comes from
    /// [`FuelTracker::laps_left`](crate::fuel::FuelTracker::laps_left).
    pub fn update(
        &mut self,
        now: Duration,
        sample: &Sample,
        laps_left: Option<f32>,
    ) -> Option<Reason> {
        let since_sent = self.last_sent.map(|sent| now.saturating_sub(sent));
        let passed = |wait| since_sent.is_none_or(|elapsed| elapsed >= wait);
        // Teammates practising alone must not use up the allowance.
        let may_publish = sample.is_driving() && sample.team_session;

        let reason = match (&mut self.driving, may_publish) {
            (None, false) => None,
            // The level reads 0 for a moment while a driver gets in.
            (None, true) if sample.fuel <= 0.0 => None,
            (None, true) => passed(MIN_GAP).then(|| {
                self.driving = Some(Driving {
                    live: false,
                    lap_completed: sample.lap_completed,
                    on_pit_road: sample.on_pit_road,
                    pending: None,
                });
                Reason::StartedDriving
            }),
            (Some(_), false) => passed(MIN_GAP).then(|| {
                self.driving = None;
                Reason::StoppedDriving
            }),
            (Some(driving), true) => {
                driving.observe(sample, laps_left);
                let regular = if sample.speed < SLOW_SPEED {
                    passed(SLOW_INTERVAL).then_some(Reason::Slow)
                } else {
                    let due = driving.live && self.interval.is_some_and(passed);
                    due.then_some(Reason::Live)
                };
                if passed(MIN_GAP) {
                    driving.pending.take().or(regular)
                } else {
                    None
                }
            }
        }?;

        self.last_sent = Some(now);
        Some(reason)
    }
}

impl Driving {
    fn observe(&mut self, sample: &Sample, laps_left: Option<f32>) {
        if sample.lap_completed != self.lap_completed {
            self.lap_completed = sample.lap_completed;
            self.queue(Reason::Lap);
        }
        if sample.on_pit_road != self.on_pit_road {
            self.on_pit_road = sample.on_pit_road;
            self.queue(Reason::PitRoad);
        }
        if let Some(laps) = laps_left {
            if !self.live && laps <= LIVE_BELOW_LAPS {
                self.live = true;
                self.queue(Reason::LowFuel);
            } else if laps > LIVE_UNTIL_LAPS {
                self.live = false;
            }
        }
    }

    fn queue(&mut self, reason: Reason) {
        self.pending.get_or_insert(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RACING: Sample = Sample {
        is_on_track: true,
        is_replay: false,
        team_session: true,
        speed: 60.0,
        fuel: 50.0,
        lap_completed: 3,
        session_time: 0.0,
        on_pit_road: false,
    };
    const WATCHING: Sample = Sample {
        is_on_track: false,
        ..RACING
    };
    const PLENTY: Option<f32> = Some(20.0);
    const LOW: Option<f32> = Some(4.0);

    /// Runs one sample per second over `seconds` and returns what was sent, and when.
    fn run(
        gate: &mut PublishGate,
        seconds: std::ops::Range<u64>,
        input: impl Fn(u64) -> (Sample, Option<f32>),
    ) -> Vec<(u64, Reason)> {
        seconds
            .filter_map(|t| {
                let (sample, laps_left) = input(t);
                let reason = gate.update(Duration::from_secs(t), &sample, laps_left)?;
                Some((t, reason))
            })
            .collect()
    }

    #[test]
    fn clients_that_are_not_driving_send_nothing() {
        for silent in [
            WATCHING,
            Sample {
                is_replay: true,
                ..RACING
            },
            Sample {
                team_session: false,
                ..RACING
            },
        ] {
            assert_eq!(
                run(&mut PublishGate::default(), 0..3600, |_| (silent, LOW)),
                []
            );
        }
    }

    #[test]
    fn nothing_is_sent_until_the_fuel_level_is_known() {
        let sent = run(&mut PublishGate::default(), 0..20, |t| {
            let fuel = if t < 3 { 0.0 } else { 50.0 };
            (Sample { fuel, ..RACING }, PLENTY)
        });
        assert_eq!(sent, [(3, Reason::StartedDriving)]);
    }

    #[test]
    fn with_plenty_of_fuel_only_laps_send() {
        for laps_left in [PLENTY, None] {
            let sent = run(&mut PublishGate::default(), 0..200, |t| {
                (
                    Sample {
                        lap_completed: (t / 90) as i32,
                        ..RACING
                    },
                    laps_left,
                )
            });
            assert_eq!(
                sent,
                [
                    (0, Reason::StartedDriving),
                    (90, Reason::Lap),
                    (180, Reason::Lap)
                ]
            );
        }
    }

    #[test]
    fn low_fuel_starts_live_updates_and_refuelling_ends_them() {
        let mut gate = PublishGate::default();
        let sent = run(&mut gate, 0..200, |t| {
            (RACING, if (60..100).contains(&t) { LOW } else { PLENTY })
        });
        assert_eq!(
            sent,
            [
                (0, Reason::StartedDriving),
                (60, Reason::LowFuel),
                (75, Reason::Live),
                (90, Reason::Live)
            ]
        );
        assert!(!gate.is_live());
    }

    #[test]
    fn a_changing_average_does_not_flip_the_mode() {
        let sent = run(&mut PublishGate::default(), 0..60, |t| {
            (RACING, Some(if t % 2 == 0 { 4.9 } else { 5.5 }))
        });
        let low_fuel = sent.iter().filter(|(_, r)| *r == Reason::LowFuel).count();
        assert_eq!(low_fuel, 1);
    }

    #[test]
    fn a_slow_car_sends_every_five_minutes_whatever_its_fuel() {
        let crawling = Sample {
            speed: 9.0 / 3.6,
            ..RACING
        };
        for laps_left in [PLENTY, None] {
            assert_eq!(
                run(&mut PublishGate::default(), 0..601, |_| (
                    crawling, laps_left
                )),
                [
                    (0, Reason::StartedDriving),
                    (300, Reason::Slow),
                    (600, Reason::Slow)
                ]
            );
        }
        assert_eq!(
            run(&mut PublishGate::default(), 0..601, |_| (crawling, LOW)),
            [
                (0, Reason::StartedDriving),
                (5, Reason::LowFuel),
                (305, Reason::Slow)
            ]
        );
    }

    #[test]
    fn live_updates_run_above_ten_kph_and_can_be_switched_off() {
        let rolling = Sample {
            speed: 11.0 / 3.6,
            ..RACING
        };
        let start = [(0, Reason::StartedDriving), (5, Reason::LowFuel)];
        let mut gate = PublishGate::default();
        let sent = run(&mut gate, 0..36, |_| (rolling, LOW));
        assert_eq!(sent[..2], start);
        assert_eq!(sent[2..], [(20, Reason::Live), (35, Reason::Live)]);

        let mut gate = PublishGate::default();
        gate.set_interval(None);
        assert_eq!(run(&mut gate, 0..600, |_| (rolling, LOW)), start);
    }

    #[test]
    fn events_inside_the_minimum_gap_wait_and_merge() {
        let sent = run(&mut PublishGate::default(), 0..10, |t| {
            let sample = Sample {
                lap_completed: if t < 1 { 3 } else { 4 },
                on_pit_road: t >= 2,
                ..RACING
            };
            (sample, PLENTY)
        });
        assert_eq!(sent, [(0, Reason::StartedDriving), (5, Reason::Lap)]);
    }

    #[test]
    fn leaving_the_car_sends_one_final_message() {
        let mut gate = PublishGate::default();
        run(&mut gate, 0..8, |_| (RACING, PLENTY));
        assert_eq!(
            run(&mut gate, 8..3600, |_| (WATCHING, LOW)),
            [(8, Reason::StoppedDriving)]
        );
    }

    #[test]
    fn worst_case_never_beats_the_minimum_gap() {
        let sent = run(&mut PublishGate::default(), 0..86_400, |t| {
            let sample = Sample {
                is_on_track: t % 7 != 0,
                lap_completed: t as i32,
                on_pit_road: t % 2 == 0,
                ..RACING
            };
            (sample, LOW)
        });
        assert!(
            sent.windows(2)
                .all(|pair| pair[1].0 - pair[0].0 >= MIN_GAP.as_secs())
        );
        assert!(sent.len() <= 17_280);
    }
}
