//! Ties the sim, the sending rules and the connection together.

use std::time::Duration;

use fuel_relay_core::fuel::FuelTracker;
use fuel_relay_core::protocol::{LapUse, Update};
use fuel_relay_core::publish::{MIN_GAP, PublishGate, Reason};
use fuel_relay_core::race::RaceLeft;
use fuel_relay_core::telemetry::Sample;

use crate::sim::Frame;
use crate::uploader::{Event, Failure, Uploader};

const FIRST_RETRY: Duration = Duration::from_secs(10);
const MAX_RETRY: Duration = Duration::from_secs(60);
const REFUSED_RETRY: Duration = Duration::from_secs(120);
/// Keeps a message under the relay's size limit after a long dropout.
const MAX_LAPS_PER_MESSAGE: usize = 50;
/// The relay's limit for a name.
const MAX_NAME_BYTES: usize = 64;

const NOT_DRIVING: Sample = Sample {
    is_on_track: false,
    is_replay: false,
    team_session: false,
    speed: 0.0,
    fuel: 0.0,
    lap_completed: 0,
    session_time: 0.0,
    on_pit_road: false,
};

/// The car this user is driving, or last drove.
#[derive(Clone, Debug)]
struct Stint {
    car: String,
    driver: String,
    sample: Sample,
    race: Option<RaceLeft>,
    tank: Option<f32>,
}

pub struct Client {
    uploader: Uploader,
    /// Also send outside team sessions, for trying things out.
    solo: bool,
    tracker: FuelTracker,
    gate: PublishGate,
    own_name: Option<String>,
    stint: Option<Stint>,
    driving: bool,
    /// Clean laps the relay hasn't confirmed yet.
    laps: Vec<LapUse>,
    /// Why the next message is due. The message itself is built when it is sent, so it always
    /// carries the newest values.
    due: Option<Reason>,
    /// The car in the message that is waiting for an answer.
    in_flight: Option<String>,
    last_reason: Reason,
    next_send: Duration,
    failures: u32,
    last_ack: Option<Duration>,
    problem: Option<String>,
}

impl Client {
    pub fn new(uploader: Uploader, solo: bool) -> Self {
        Self {
            uploader,
            solo,
            tracker: FuelTracker::default(),
            gate: PublishGate::default(),
            own_name: None,
            stint: None,
            driving: false,
            laps: Vec::new(),
            due: None,
            in_flight: None,
            last_reason: Reason::StartedDriving,
            next_send: Duration::ZERO,
            failures: 0,
            last_ack: None,
            problem: None,
        }
    }

    /// Call several times a second. `now` is monotonic time.
    pub fn step(&mut self, now: Duration, frame: Option<Frame>) {
        while let Ok(event) = self.uploader.events.try_recv() {
            self.handle(event, now);
        }

        let mut sample = frame.as_ref().map_or(NOT_DRIVING, |frame| frame.sample);
        sample.team_session |= self.solo;
        self.driving = sample.is_driving();
        if let Some(frame) = frame.filter(|_| self.driving) {
            self.follow(&frame, sample);
        }
        if let Some(lap) = self.tracker.update(&sample)
            && sample.team_session
        {
            self.laps.push(lap);
        }
        let laps_left = self.tracker.laps_left(sample.fuel);
        if let Some(reason) = self.gate.update(now, &sample, laps_left) {
            self.due = Some(reason);
        }

        if self.in_flight.is_none()
            && now >= self.next_send
            && let Some(reason) = self.due.take()
        {
            self.send(reason);
        }
    }

    fn follow(&mut self, frame: &Frame, sample: Sample) {
        let session = &frame.session;
        // Right after a driver swap iRacing can still list the previous driver.
        if session.driver_id == session.user_id {
            self.own_name = Some(session.driver_name.clone());
        }
        let driver = self.own_name.as_ref().unwrap_or(&session.driver_name);
        let owner = if session.team_id > 0 {
            session.team_id
        } else {
            session.user_id
        };
        // Laps start again from 1 in each part of an event, so practice and race must differ.
        let car = format!("{}-{owner}-{}", session.sub_session_id, frame.session_num);
        if self.stint.as_ref().is_some_and(|stint| stint.car != car) {
            self.tracker = FuelTracker::default();
            self.laps.clear();
        }
        self.stint = Some(Stint {
            car,
            driver: shorten(driver),
            sample,
            race: frame.race,
            tank: session.tank,
        });
    }

    fn send(&mut self, reason: Reason) {
        let Some(stint) = &self.stint else { return };
        let sample = &stint.sample;
        let laps = self.laps.iter().take(MAX_LAPS_PER_MESSAGE);
        let update = Update {
            reason,
            car: stint.car.clone(),
            driver: stint.driver.clone(),
            lap: sample.lap_completed,
            fuel: (reason != Reason::StoppedDriving).then_some(sample.fuel),
            on_pit_road: sample.on_pit_road,
            live: self.gate.is_live(),
            laps: laps.copied().collect(),
            race: stint.race.filter(|_| reason != Reason::StoppedDriving),
            lap_time: self.tracker.lap_time().filter(|time| *time >= 1.0),
            tank: stint.tank,
        };
        self.last_reason = reason;
        self.in_flight = Some(update.car.clone());
        if self.uploader.updates.send(update).is_err() {
            self.problem = Some("sending stopped, restart Fuel Relay".into());
        }
    }

    fn handle(&mut self, event: Event, now: Duration) {
        let car = self.in_flight.take();
        match event {
            Event::Acked(ack) => {
                self.gate
                    .set_interval(ack.interval.map(Duration::from_secs));
                // An answer about the previous session says nothing about this one's laps.
                if car.as_ref() == self.stint.as_ref().map(|stint| &stint.car) {
                    self.laps.retain(|lap| !ack.saved_laps.contains(&lap.lap));
                }
                // Counting from the answer means messages can't bunch up on a slow network,
                // which the relay would treat as spam.
                self.next_send = now + MIN_GAP;
                self.last_ack = Some(now);
                self.failures = 0;
                self.problem = None;
            }
            Event::Failed(Failure { message, refused }) => {
                let backoff = FIRST_RETRY * 2u32.pow(self.failures.min(4));
                self.failures += 1;
                let wait = if refused {
                    REFUSED_RETRY
                } else {
                    backoff.min(MAX_RETRY)
                };
                self.next_send = now + wait;
                self.due.get_or_insert(self.last_reason);
                self.problem = Some(message);
            }
        }
    }

    /// One line for the person at this PC.
    pub fn status(&self, now: Duration, sim_running: bool) -> String {
        let stint = self.stint.as_ref().filter(|_| self.driving);
        if let Some(problem) = &self.problem {
            return format!("Not sent: {problem}");
        }
        let Some(stint) = stint else {
            return if sim_running {
                "Not driving, so nothing is sent".into()
            } else {
                "Waiting for iRacing".into()
            };
        };
        let burn = self.tracker.burn();
        let fuel = stint.sample.fuel;
        let sent = match self.last_ack {
            _ if !stint.sample.team_session => "not a team session, not sent".into(),
            Some(at) => format!("sent {} s ago", now.saturating_sub(at).as_secs()),
            None => "sending".into(),
        };
        format!(
            "Fuel {fuel:.1} | {} laps left | per lap {} / {} (3 / 10) | {sent}",
            number(self.tracker.laps_left(fuel), 1),
            number(burn.short(), 2),
            number(burn.long(), 2),
        )
    }
}

fn number(value: Option<f32>, digits: usize) -> String {
    value.map_or("-".into(), |value| format!("{value:.digits$}"))
}

fn shorten(name: &str) -> String {
    let mut end = name.len().min(MAX_NAME_BYTES);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    match name[..end].trim() {
        "" => "Unknown driver".into(),
        name => name.into(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, Sender, channel};

    use fuel_relay_core::protocol::Ack;

    use super::*;
    use crate::session::Session;

    struct Relay {
        updates: Receiver<Update>,
        events: Sender<Event>,
    }

    impl Relay {
        /// Answers the waiting message at the given second and returns it.
        fn ack(&self, client: &mut Client, second: u64) -> Update {
            let update = self.updates.try_recv().unwrap();
            let ack = Ack {
                interval: Some(5),
                saved_laps: update.laps.iter().map(|lap| lap.lap).collect(),
            };
            client.handle(Event::Acked(ack), Duration::from_secs(second));
            update
        }

        fn fail(&self, refused: bool) {
            let message = "test".into();
            let failure = Failure { message, refused };
            self.events.send(Event::Failed(failure)).unwrap();
        }
    }

    fn start() -> (Client, Relay) {
        let (updates, inbox) = channel();
        let (outbox, events) = channel();
        let relay = Relay {
            updates: inbox,
            events: outbox,
        };
        (Client::new(Uploader { updates, events }, false), relay)
    }

    fn at(lap_completed: i32, fuel: f32) -> Frame {
        Frame {
            sample: Sample {
                is_on_track: true,
                team_session: true,
                speed: 60.0,
                fuel,
                lap_completed,
                ..NOT_DRIVING
            },
            session_num: 0,
            race: None,
            session: Session {
                sub_session_id: 7,
                team_racing: true,
                user_id: 1,
                team_id: 9,
                driver_id: 1,
                driver_name: "Alice".into(),
                tank: None,
            },
        }
    }

    fn step(client: &mut Client, second: u64, frame: &Frame) {
        client.step(Duration::from_secs(second), Some(frame.clone()));
    }

    #[test]
    fn laps_survive_a_dropout_and_values_are_fresh() {
        let (mut client, relay) = start();
        step(&mut client, 0, &at(0, 50.0));
        let first = relay.ack(&mut client, 0);
        assert_eq!((&*first.car, &*first.driver), ("7-9-0", "Alice"));

        step(&mut client, 100, &at(1, 48.0));
        relay.ack(&mut client, 100);
        step(&mut client, 200, &at(2, 46.0));
        assert_eq!(relay.updates.try_recv().unwrap().laps.len(), 1);
        relay.fail(false);

        // Nothing goes out while waiting to retry, then one message with the newest fuel.
        step(&mut client, 201, &at(2, 45.9));
        step(&mut client, 210, &at(2, 45.5));
        assert!(relay.updates.try_recv().is_err());
        step(&mut client, 211, &at(2, 45.4));
        let retry = relay.ack(&mut client, 211);
        assert_eq!((retry.reason, retry.fuel), (Reason::Lap, Some(45.4)));
        assert_eq!(retry.laps, [LapUse { lap: 2, used: 2.0 }]);

        step(&mut client, 300, &at(3, 44.0));
        let next = relay.updates.try_recv().unwrap();
        assert_eq!(next.laps, [LapUse { lap: 3, used: 2.0 }]);
    }

    #[test]
    fn being_refused_means_a_long_wait() {
        let (mut client, relay) = start();
        step(&mut client, 0, &at(0, 50.0));
        relay.updates.try_recv().unwrap();
        relay.fail(true);
        for second in 1..=120 {
            step(&mut client, second, &at(second as i32, 50.0));
            assert!(relay.updates.try_recv().is_err());
        }
        step(&mut client, 121, &at(121, 50.0));
        assert!(relay.updates.try_recv().is_ok());
    }

    #[test]
    fn leaving_the_car_sends_no_fuel_and_a_teammate_sends_nothing() {
        let (mut client, relay) = start();
        step(&mut client, 0, &at(4, 50.0));
        relay.ack(&mut client, 0);

        let mut teammate = at(5, 80.0);
        teammate.sample.is_on_track = false;
        teammate.session.driver_id = 2;
        teammate.session.driver_name = "Bob".into();
        step(&mut client, 10, &teammate);
        let last = relay.ack(&mut client, 10);
        assert_eq!((last.reason, last.fuel), (Reason::StoppedDriving, None));
        assert_eq!((&*last.driver, last.lap), ("Alice", 4));
        for second in 11..5000 {
            step(&mut client, second, &teammate);
        }
        assert!(relay.updates.try_recv().is_err());

        // Back in the car while iRacing still lists Bob.
        teammate.sample.is_on_track = true;
        step(&mut client, 5000, &teammate);
        assert_eq!(relay.updates.try_recv().unwrap().driver, "Alice");
    }

    #[test]
    fn a_new_session_starts_a_new_car_history() {
        let (mut client, relay) = start();
        // The first message is never answered, so the finished lap stays queued.
        step(&mut client, 0, &at(0, 50.0));
        step(&mut client, 100, &at(1, 48.0));
        step(&mut client, 200, &at(2, 46.0));
        assert_eq!(client.laps.len(), 1);

        relay.ack(&mut client, 200);
        let mut race = at(0, 60.0);
        race.session_num = 2;
        step(&mut client, 400, &race);
        step(&mut client, 410, &race);
        let update = relay.updates.try_recv().unwrap();
        assert_eq!((&*update.car, update.laps.len()), ("7-9-2", 0));
        assert_eq!(client.tracker.burn().short(), None);
    }

    #[test]
    fn long_names_are_cut_at_a_character() {
        assert_eq!(shorten(&"é".repeat(40)).len(), 64);
        assert_eq!(shorten(&format!("a{}", "é".repeat(40))).len(), 63);
        assert_eq!(shorten("  "), "Unknown driver");
    }
}
