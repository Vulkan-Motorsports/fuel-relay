//! Ties the sim, the sending rules and the connection together.

use std::time::Duration;

use fuel_relay_core::fuel::FuelTracker;
use fuel_relay_core::protocol::{
    Ack, Driver, FromClient, Join, LapUse, MAX_LAPS_PER_MESSAGE, ToClient, Update,
};
use fuel_relay_core::publish::{MIN_GAP, PublishGate, Reason};
use fuel_relay_core::race::RaceLeft;
use fuel_relay_core::telemetry::Sample;

use crate::session::Session;
use crate::sim::Frame;
use crate::uploader::{Command, Event, Failure, OUTDATED, Uploader};

const FIRST_RETRY: Duration = Duration::from_secs(10);
const MAX_RETRY: Duration = Duration::from_secs(60);
const REFUSED_RETRY: Duration = Duration::from_secs(120);
/// Without an answer for this long, something is wrong even if the connection still seems fine.
/// Longer than connecting can take.
const ANSWER_WITHIN: Duration = Duration::from_secs(90);
/// The relay's limit for a name.
const MAX_NAME_BYTES: usize = 64;

const LITRES_PER_GALLON: f32 = 3.785_411_8;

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

/// A user's name as iRacing shows it, kept because iRacing hides it while a teammate drives.
#[derive(Clone, Debug, PartialEq)]
pub struct OwnName {
    pub user_id: i64,
    pub name: String,
}

/// The car this user is driving, or last drove.
#[derive(Clone, Debug)]
struct Stint {
    car: String,
    driver: String,
    sample: Sample,
    race: Option<RaceLeft>,
    tank: Option<f32>,
    gallons: bool,
}

#[derive(Debug)]
struct Team {
    /// The team and the user. A change means joining again.
    identity: (i64, i64),
    name: String,
    /// Known once the relay has answered.
    key: Option<String>,
    /// Whether this is the driver picked on the page.
    picked: bool,
    /// What the page currently shows for this driver.
    shown_in_car: bool,
    shown_name: String,
}

pub struct Client {
    uploader: Uploader,
    /// This app's own secret, so that nobody else can take over its connection.
    device: String,
    /// Also join outside team sessions, for trying things out.
    solo: bool,
    tracker: FuelTracker,
    gate: PublishGate,
    own_name: Option<OwnName>,
    team: Option<Team>,
    stint: Option<Stint>,
    driving: bool,
    /// Clean laps the relay hasn't confirmed yet.
    laps: Vec<LapUse>,
    /// Why the next message is due. The message itself is built when it is sent, so it always
    /// carries the newest values.
    due: Option<Reason>,
    /// A message is waiting for its answer. Holds its car, if it was about one.
    in_flight: Option<Option<String>>,
    /// When we last joined or sent something.
    asked_at: Duration,
    next_send: Duration,
    next_join: Duration,
    failures: u32,
    last_ack: Option<Duration>,
    problem: Option<String>,
}

impl Client {
    pub fn new(uploader: Uploader, device: String, solo: bool, own_name: Option<OwnName>) -> Self {
        Self {
            uploader,
            device,
            solo,
            tracker: FuelTracker::default(),
            gate: PublishGate::default(),
            own_name,
            team: None,
            stint: None,
            driving: false,
            laps: Vec::new(),
            due: None,
            in_flight: None,
            asked_at: Duration::ZERO,
            next_send: Duration::ZERO,
            next_join: Duration::ZERO,
            failures: 0,
            last_ack: None,
            problem: None,
        }
    }

    pub fn own_name(&self) -> Option<&OwnName> {
        self.own_name.as_ref()
    }

    /// The team's name and key while connected.
    pub fn team(&self) -> Option<(&str, &str)> {
        let team = self.team.as_ref()?;
        Some((&team.name, team.key.as_deref()?))
    }

    /// Whether the relay has refused this version.
    pub fn is_outdated(&self) -> bool {
        self.problem.as_deref() == Some(OUTDATED)
    }

    pub fn is_driving(&self) -> bool {
        self.driving
    }

    /// Call several times a second. `now` is monotonic time.
    pub fn step(&mut self, now: Duration, frame: Option<Frame>) {
        while let Ok(event) = self.uploader.events.try_recv() {
            self.handle(event, now);
        }
        self.give_up_waiting(now);

        let mut sample = frame.as_ref().map_or(NOT_DRIVING, |frame| frame.sample);
        sample.team_session |= self.solo && frame.is_some();
        self.driving = sample.is_driving();
        if let Some(frame) = &frame {
            self.learn_name(&frame.session);
        }
        let session = frame.as_ref().map(|frame| &frame.session);
        self.follow_team(now, session.filter(|_| sample.team_session));
        if let Some(frame) = frame.filter(|_| self.driving) {
            self.follow_car(&frame, sample);
        }
        if let Some(lap) = self.tracker.update(&sample)
            && sample.team_session
        {
            self.laps.push(lap);
        }

        let laps_left = self.tracker.laps_left(sample.fuel);
        if self.team.as_ref().is_some_and(|team| team.picked) {
            if let Some(reason) = self.gate.update(now, &sample, laps_left) {
                self.due = Some(reason);
            }
        } else {
            // Being picked again starts with a fresh message.
            self.gate = PublishGate::default();
            self.due = None;
        }
        if self.in_flight.is_none() && now >= self.next_send {
            self.send_if_due(now);
        }
    }

    /// Connects again if the relay has gone quiet, so one lost answer can't silence the driver.
    fn give_up_waiting(&mut self, now: Duration) {
        let joining = self.team.as_ref().is_some_and(|team| team.key.is_none());
        let waiting = joining || self.in_flight.is_some();
        if waiting && now.saturating_sub(self.asked_at) >= ANSWER_WITHIN {
            self.command(Command::Leave);
            let failure = Failure {
                message: "the relay didn't answer".into(),
                refused: false,
            };
            self.handle(Event::Failed(failure), now);
        }
    }

    fn learn_name(&mut self, session: &Session) {
        if session.driver_id == session.user_id && !session.driver_name.is_empty() {
            let known = self.own_name.as_ref();
            if known.is_none_or(|own| own.name != session.driver_name) {
                self.own_name = Some(OwnName {
                    user_id: session.user_id,
                    name: session.driver_name.clone(),
                });
            }
        }
    }

    /// Never a teammate's name, although that may be the only one iRacing shows.
    fn name_of(&self, user_id: i64) -> String {
        match &self.own_name {
            Some(own) if own.user_id == user_id => shorten(&own.name),
            _ => format!("Driver {user_id}"),
        }
    }

    /// Goes online with the team in iRacing, and offline when the session ends.
    fn follow_team(&mut self, now: Duration, session: Option<&Session>) {
        let identity = session.map(|session| (session.team_id, session.user_id));
        if self.team.as_ref().map(|team| team.identity) == identity {
            return;
        }
        let Some(session) = session else {
            self.command(Command::Leave);
            self.team = None;
            self.in_flight = None;
            self.problem = None;
            return;
        };
        if now < self.next_join {
            return;
        }
        let name = if session.team_id == 0 || session.team_name.is_empty() {
            self.name_of(session.user_id)
        } else {
            shorten(&session.team_name)
        };
        let driver_name = self.name_of(session.user_id);
        self.command(Command::Join(Join {
            team_id: session.team_id,
            team_name: name.clone(),
            driver: Driver {
                id: session.user_id,
                name: driver_name.clone(),
                in_car: self.driving,
            },
            device: self.device.clone(),
        }));
        self.asked_at = now;
        self.in_flight = None;
        self.team = Some(Team {
            identity: (session.team_id, session.user_id),
            name,
            key: None,
            picked: false,
            shown_in_car: self.driving,
            shown_name: driver_name,
        });
    }

    fn follow_car(&mut self, frame: &Frame, sample: Sample) {
        let session = &frame.session;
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
            driver: self.name_of(session.user_id),
            sample,
            race: frame.race,
            tank: session.tank,
            gallons: frame.gallons,
        });
    }

    fn send_if_due(&mut self, now: Duration) {
        if let Some(reason) = self.due.take() {
            self.send_update(reason, now);
            return;
        }
        let Some(user_id) = self.team.as_ref().map(|team| team.identity.1) else {
            return;
        };
        // iRacing shows a new driver's name a little after they get in.
        let name = self.name_of(user_id);
        let driving = self.driving;
        let Some(team) = &mut self.team else { return };
        // A picked driver's updates already say when they get in or out.
        let in_car = if team.picked {
            team.shown_in_car
        } else {
            driving
        };
        if team.key.is_none() || (team.shown_in_car == in_car && team.shown_name == name) {
            return;
        }
        team.shown_in_car = in_car;
        team.shown_name.clone_from(&name);
        self.in_flight = Some(None);
        self.asked_at = now;
        self.command(Command::Send(FromClient::InCar { in_car, name }));
    }

    fn send_update(&mut self, reason: Reason, now: Duration) {
        let Some(stint) = &self.stint else { return };
        let sample = &stint.sample;
        let leaving = reason == Reason::StoppedDriving;
        // The newest first, because the averages need those. After a long dropout the rest follow.
        let first = self.laps.len().saturating_sub(MAX_LAPS_PER_MESSAGE);
        let update = Update {
            reason,
            car: stint.car.clone(),
            driver: stint.driver.clone(),
            lap: sample.lap_completed,
            fuel: (!leaving).then_some(sample.fuel),
            on_pit_road: sample.on_pit_road,
            live: self.gate.is_live(),
            laps: self.laps[first..].to_vec(),
            race: stint.race.filter(|_| !leaving),
            lap_time: self.tracker.lap_time().filter(|time| *time >= 1.0),
            tank: stint.tank,
        };
        if let Some(team) = &mut self.team {
            team.shown_in_car = !leaving;
            team.shown_name.clone_from(&update.driver);
        }
        self.in_flight = Some(Some(update.car.clone()));
        self.asked_at = now;
        self.command(Command::Send(FromClient::Update(update)));
    }

    fn command(&mut self, command: Command) {
        if self.uploader.commands.send(command).is_err() {
            self.problem = Some("sending stopped, restart Fuel Relay".into());
        }
    }

    fn handle(&mut self, event: Event, now: Duration) {
        match event {
            Event::Message(ToClient::Joined { key }) => {
                if let Some(team) = &mut self.team {
                    team.key = Some(key);
                }
                self.failures = 0;
                self.problem = None;
            }
            Event::Message(ToClient::Picked(picked)) => {
                if let Some(team) = &mut self.team {
                    team.picked = picked;
                }
            }
            Event::Message(ToClient::Ack(ack)) => self.acked(ack, now),
            Event::Failed(Failure { message, refused }) => {
                let backoff = FIRST_RETRY * 2u32.pow(self.failures.min(4));
                self.failures += 1;
                let wait = if refused {
                    REFUSED_RETRY
                } else {
                    backoff.min(MAX_RETRY)
                };
                self.next_join = now + wait;
                self.team = None;
                self.in_flight = None;
                self.problem = Some(message);
            }
        }
    }

    fn acked(&mut self, ack: Ack, now: Duration) {
        // Counting from the answer means messages can't bunch up on a slow network, which the
        // relay would treat as spam.
        self.next_send = now + MIN_GAP;
        let Some(Some(car)) = self.in_flight.take() else {
            return;
        };
        self.gate
            .set_interval(ack.interval.map(Duration::from_secs));
        // An answer about the previous session says nothing about this one's laps.
        if self.stint.as_ref().is_some_and(|stint| stint.car == car) {
            self.laps.retain(|lap| !ack.saved_laps.contains(&lap.lap));
        }
        self.last_ack = Some(now);
    }

    /// One line for the person at this PC.
    pub fn status(&self, now: Duration, sim_running: bool) -> String {
        if let Some(problem) = &self.problem {
            return format!("Offline: {problem}");
        }
        let Some(team) = &self.team else {
            return if sim_running {
                "Waiting for a team session".into()
            } else {
                "Waiting for iRacing".into()
            };
        };
        if team.key.is_none() {
            return "Connecting".into();
        }
        let Some(stint) = self.stint.as_ref().filter(|_| self.driving) else {
            return if team.picked {
                "Online, picked on the page. Sending starts when you're in the car".into()
            } else {
                "Online, not sending".into()
            };
        };
        let burn = self.tracker.burn();
        let fuel = stint.sample.fuel;
        let sent = match self.last_ack {
            _ if !team.picked => "not picked on the page".into(),
            Some(at) => format!("sent {} s ago", now.saturating_sub(at).as_secs()),
            None => "sending".into(),
        };
        let (unit, size) = if stint.gallons {
            ("gal", LITRES_PER_GALLON)
        } else {
            ("L", 1.0)
        };
        format!(
            "Fuel {:.1} {unit} | {} laps left | per lap {} / {} (3 / 10) | {sent}",
            fuel / size,
            number(self.tracker.laps_left(fuel), 1),
            number(burn.short().map(|used| used / size), 2),
            number(burn.long().map(|used| used / size), 2),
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

    use super::*;

    struct Relay {
        commands: Receiver<Command>,
        events: Sender<Event>,
    }

    impl Relay {
        fn say(&self, message: ToClient) {
            self.events.send(Event::Message(message)).unwrap();
        }

        /// Accepts the waiting join and returns it.
        fn accept(&self, picked: bool) -> Join {
            let Ok(Command::Join(join)) = self.commands.try_recv() else {
                panic!("expected a join");
            };
            self.say(ToClient::Joined { key: "k".into() });
            self.say(ToClient::Picked(picked));
            join
        }

        fn sent(&self) -> Option<FromClient> {
            match self.commands.try_recv() {
                Ok(Command::Send(message)) => Some(message),
                Ok(other) => panic!("unexpected {other:?}"),
                Err(_) => None,
            }
        }

        /// Answers the waiting update at the given second and returns it.
        fn update(&self, client: &mut Client, second: u64) -> Update {
            let Some(FromClient::Update(update)) = self.sent() else {
                panic!("expected an update");
            };
            let ack = ToClient::Ack(Ack {
                interval: Some(5),
                saved_laps: update.laps.iter().map(|lap| lap.lap).collect(),
            });
            client.handle(Event::Message(ack), Duration::from_secs(second));
            update
        }

        fn ack(&self) {
            self.say(ToClient::Ack(Ack {
                interval: Some(5),
                saved_laps: vec![],
            }));
        }

        fn fail(&self, refused: bool) {
            let message = "test".into();
            let failure = Failure { message, refused };
            self.events.send(Event::Failed(failure)).unwrap();
        }
    }

    fn start() -> (Client, Relay) {
        let (commands, inbox) = channel();
        let (outbox, events) = channel();
        let relay = Relay {
            commands: inbox,
            events: outbox,
        };
        (
            Client::new(Uploader { commands, events }, "d".into(), false, None),
            relay,
        )
    }

    /// Alice, user 1, in the car.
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
            gallons: false,
            session: Session {
                sub_session_id: 7,
                team_racing: true,
                user_id: 1,
                team_id: 9,
                team_name: "Team Nine".into(),
                driver_id: 1,
                driver_name: "Alice".into(),
                tank: None,
            },
        }
    }

    /// What Alice's PC shows while Bob drives.
    fn bob_driving() -> Frame {
        let mut frame = at(0, 0.0);
        frame.sample.is_on_track = false;
        frame.session.driver_id = 2;
        frame.session.driver_name = "Bob".into();
        frame
    }

    fn step(client: &mut Client, second: u64, frame: &Frame) {
        client.step(Duration::from_secs(second), Some(frame.clone()));
    }

    #[test]
    fn laps_survive_a_dropout_and_values_are_fresh() {
        let (mut client, relay) = start();
        step(&mut client, 0, &at(0, 50.0));
        let join = relay.accept(true);
        assert_eq!((join.team_id, &*join.team_name), (9, "Team Nine"));
        assert_eq!((&*join.driver.name, join.driver.in_car), ("Alice", true));
        step(&mut client, 1, &at(0, 50.0));
        let first = relay.update(&mut client, 1);
        assert_eq!((&*first.car, &*first.driver), ("7-9-0", "Alice"));

        step(&mut client, 100, &at(1, 48.0));
        relay.update(&mut client, 100);
        step(&mut client, 200, &at(2, 46.0));
        let Some(FromClient::Update(lost)) = relay.sent() else {
            panic!("expected an update");
        };
        assert_eq!(lost.laps.len(), 1);
        relay.fail(false);

        // Joins again after a wait, then sends the newest fuel and the lost lap.
        step(&mut client, 201, &at(2, 45.9));
        step(&mut client, 210, &at(2, 45.5));
        assert!(relay.commands.try_recv().is_err());
        step(&mut client, 211, &at(2, 45.4));
        relay.accept(true);
        step(&mut client, 212, &at(2, 45.3));
        let retry = relay.update(&mut client, 212);
        assert_eq!(retry.fuel, Some(45.3));
        assert_eq!(retry.laps, [LapUse { lap: 2, used: 2.0 }]);

        step(&mut client, 300, &at(3, 44.0));
        assert_eq!(
            relay.update(&mut client, 300).laps,
            [LapUse { lap: 3, used: 2.0 }]
        );
    }

    #[test]
    fn being_refused_means_a_long_wait() {
        let (mut client, relay) = start();
        step(&mut client, 0, &at(0, 50.0));
        relay.commands.try_recv().unwrap();
        relay.fail(true);
        for second in 1..=120 {
            step(&mut client, second, &at(second as i32, 50.0));
            assert!(relay.commands.try_recv().is_err());
        }
        step(&mut client, 121, &at(121, 50.0));
        relay.accept(true);
    }

    #[test]
    fn only_the_picked_driver_sends_fuel() {
        let (mut client, relay) = start();
        step(&mut client, 0, &bob_driving());
        // iRacing shows only Bob, so his name must not be used for Alice.
        let join = relay.accept(false);
        assert_eq!(
            (&*join.driver.name, join.driver.in_car),
            ("Driver 1", false)
        );
        for second in 1..5000 {
            step(&mut client, second, &bob_driving());
        }
        assert!(relay.sent().is_none());

        // In the car but not picked: says so once, now with her name.
        for second in 5000..5200 {
            step(&mut client, second, &at((second - 5000) as i32 / 90, 50.0));
            if let Some(message) = relay.sent() {
                assert_eq!(second, 5000);
                let FromClient::InCar { in_car, name } = message else {
                    panic!("sent fuel");
                };
                assert_eq!((in_car, &*name), (true, "Alice"));
                relay.ack();
            }
        }

        // Picked mid-stint: sends straight away, with the lap from before the pick.
        relay.say(ToClient::Picked(true));
        step(&mut client, 5200, &at(2, 46.0));
        let update = relay.update(&mut client, 5200);
        assert_eq!((update.fuel, update.laps.len()), (Some(46.0), 0));

        // Someone else is picked: silent, although still driving on low fuel.
        relay.say(ToClient::Picked(false));
        for second in 5201..6000 {
            step(&mut client, second, &at((second - 5000) as i32 / 90, 1.0));
        }
        assert!(relay.sent().is_none());
    }

    #[test]
    fn leaving_the_car_sends_one_message_without_fuel() {
        let (mut client, relay) = start();
        step(&mut client, 0, &at(4, 50.0));
        relay.accept(true);
        step(&mut client, 1, &at(4, 50.0));
        relay.update(&mut client, 1);
        step(&mut client, 10, &bob_driving());
        let last = relay.update(&mut client, 10);
        assert_eq!((last.reason, last.fuel), (Reason::StoppedDriving, None));
        assert_eq!((&*last.driver, last.lap), ("Alice", 4));
        for second in 11..5000 {
            step(&mut client, second, &bob_driving());
        }
        assert!(relay.sent().is_none());

        // Back in the car while iRacing still lists Bob, with nothing filled in yet.
        let mut entering = bob_driving();
        entering.sample.is_on_track = true;
        step(&mut client, 5000, &entering);
        assert!(relay.sent().is_none());
        entering.sample.fuel = 80.0;
        entering.sample.lap_completed = 84;
        step(&mut client, 5001, &entering);
        let update = relay.update(&mut client, 5001);
        assert_eq!((&*update.driver, update.fuel), ("Alice", Some(80.0)));
    }

    #[test]
    fn the_team_goes_offline_with_the_sim() {
        let (mut client, relay) = start();
        let mut alone = at(0, 50.0);
        alone.sample.team_session = false;
        step(&mut client, 0, &alone);
        assert!(relay.commands.try_recv().is_err());
        step(&mut client, 1, &bob_driving());
        relay.accept(false);
        step(&mut client, 2, &bob_driving());
        assert_eq!(client.team(), Some(("Team Nine", "k")));
        client.step(Duration::from_secs(3), None);
        assert!(matches!(relay.commands.try_recv(), Ok(Command::Leave)));
        assert_eq!(client.team(), None);
    }

    #[test]
    fn a_new_session_starts_a_new_car_history() {
        let (mut client, relay) = start();
        step(&mut client, 0, &at(0, 50.0));
        relay.accept(true);
        step(&mut client, 1, &at(0, 50.0));
        // The first message is never answered, so the finished lap stays queued.
        relay.sent().unwrap();
        step(&mut client, 20, &at(1, 48.0));
        step(&mut client, 40, &at(2, 46.0));
        assert_eq!(client.laps.len(), 1);

        relay.ack();
        let mut race = at(0, 60.0);
        race.session_num = 2;
        step(&mut client, 60, &race);
        step(&mut client, 70, &race);
        let update = relay.update(&mut client, 70);
        assert_eq!((&*update.car, update.laps.len()), ("7-9-2", 0));
        assert_eq!(client.tracker.burn().short(), None);
    }

    #[test]
    fn a_lost_answer_means_connecting_again() {
        let (mut client, relay) = start();
        step(&mut client, 0, &at(0, 50.0));
        relay.accept(true);
        step(&mut client, 1, &at(0, 50.0));
        relay.sent().unwrap();
        // The relay never answers, although the connection stays open.
        step(&mut client, 90, &at(0, 49.0));
        assert!(relay.commands.try_recv().is_err());
        step(&mut client, 91, &at(0, 48.0));
        assert!(matches!(relay.commands.try_recv(), Ok(Command::Leave)));
        step(&mut client, 101, &at(0, 47.0));
        relay.accept(true);
        step(&mut client, 102, &at(0, 46.0));
        assert_eq!(relay.update(&mut client, 102).fuel, Some(46.0));

        // The same goes for joining.
        relay.fail(false);
        step(&mut client, 103, &at(0, 45.0));
        step(&mut client, 113, &at(0, 45.0));
        assert!(matches!(relay.commands.try_recv(), Ok(Command::Join(_))));
        step(&mut client, 203, &at(0, 45.0));
        assert!(matches!(relay.commands.try_recv(), Ok(Command::Leave)));
    }

    #[test]
    fn a_backlog_is_sent_newest_first() {
        let (mut client, relay) = start();
        step(&mut client, 0, &at(0, 100.0));
        relay.accept(true);
        step(&mut client, 1, &at(0, 100.0));
        relay.update(&mut client, 1);
        client.laps = (1..=25).map(|lap| LapUse { lap, used: 2.0 }).collect();
        for (second, lap, laps) in [(20, 30, 16..=25), (40, 40, 6..=15), (60, 50, 1..=5)] {
            step(&mut client, second, &at(lap, 90.0));
            let sent = relay.update(&mut client, second).laps;
            assert!(sent.iter().map(|lap| lap.lap).eq(laps));
        }
        assert!(client.laps.is_empty());
    }

    #[test]
    fn the_status_follows_the_sims_units() {
        let (mut client, relay) = start();
        let mut frame = at(3, 37.854_12);
        step(&mut client, 0, &frame);
        relay.accept(true);
        for (gallons, expected) in [(false, "Fuel 37.9 L |"), (true, "Fuel 10.0 gal |")] {
            frame.gallons = gallons;
            step(&mut client, 1, &frame);
            let status = client.status(Duration::from_secs(1), true);
            assert!(status.starts_with(expected), "{status}");
        }
    }

    #[test]
    fn long_names_are_cut_at_a_character() {
        assert_eq!(shorten(&"é".repeat(40)).len(), 64);
        assert_eq!(shorten(&format!("a{}", "é".repeat(40))).len(), 63);
        assert_eq!(shorten("  "), "Unknown driver");
    }
}
