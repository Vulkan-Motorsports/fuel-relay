//! End-to-end checks against a running Worker. Every test makes up its own teams:
//! `cargo test -p fuel-relay-tools -- --ignored`

use std::net::TcpStream;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use fuel_relay_core::access::{TEAMS_PER_ADDRESS, public_id};
use fuel_relay_core::protocol::{
    Ack, CLOSE_FULL, CLOSE_REPLACED, CLOSE_UNKNOWN, CarState, Driver, FromClient, Join, LapUse,
    PUBLISH_PATH, Packet, Pick, SUBPROTOCOL, TEAM_SLOTS, TeamState, ToClient, Update, WATCH_PATH,
    encode_name,
};
use fuel_relay_core::publish::Reason;
use fuel_relay_core::race::RaceLeft;
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

const HOST: &str = "127.0.0.1:8787";

type Socket = WebSocket<TcpStream>;

fn unique() -> u128 {
    // The clock alone can give the same answer twice in a row.
    static CALLS: AtomicU32 = AtomicU32::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    u128::from(call) * 1_000
        + SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
}

/// A made-up address, so tests don't share a rate limit. The local server accepts it, while
/// Cloudflare always overwrites this header with the real one.
fn new_ip() -> String {
    let id = unique() / 100;
    format!("10.{}.{}.{}", id >> 16 & 255, id >> 8 & 255, id & 255)
}

fn connect_from(ip: &str, path: &str, protocols: &str) -> Result<Socket, String> {
    let mut request = format!("ws://{HOST}{path}").into_client_request().unwrap();
    let headers = request.headers_mut();
    let protocols = format!("{SUBPROTOCOL}, {protocols}");
    headers.insert("Sec-WebSocket-Protocol", protocols.parse().unwrap());
    headers.insert("CF-Connecting-IP", ip.parse().unwrap());
    let stream = TcpStream::connect(HOST).expect("is `npm run dev` running?");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    tungstenite::client(request, stream)
        .map(|(socket, _)| socket)
        .map_err(|error| error.to_string())
}

fn new_team() -> i64 {
    unique() as i64
}

/// Each made-up driver has one app, with its own secret.
fn device(team: i64, driver: i64) -> String {
    format!("{team:032x}{driver:032x}")
}

/// What stands for that app on the page.
fn id(team: i64, driver: i64) -> i64 {
    public_id(&device(team, driver))
}

fn join(team: i64, driver: i64, name: &str, in_car: bool) -> String {
    Join {
        device: device(team, driver),
        team_id: team,
        team_name: format!("Łódź {team}"),
        driver: Driver {
            id: driver,
            name: name.into(),
            in_car,
        },
    }
    .encode()
}

/// A driver's client that has joined. Returns the team's key and whether it was picked.
fn drive_from(
    ip: &str,
    team: i64,
    driver: i64,
    name: &str,
    in_car: bool,
) -> (Socket, String, bool) {
    let mut socket = connect_from(ip, PUBLISH_PATH, &join(team, driver, name, in_car)).unwrap();
    let ToClient::Joined { key } = hear(&mut socket) else {
        panic!("no key");
    };
    let ToClient::Picked(mut picked) = hear(&mut socket) else {
        panic!("not told whether picked");
    };
    // The first one in the car is picked right after joining.
    if in_car && !picked {
        socket
            .get_mut()
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        if let Some(text) = receive(&mut socket) {
            assert_eq!(
                serde_json::from_str::<ToClient>(&text).unwrap(),
                ToClient::Picked(true)
            );
            picked = true;
        }
        socket
            .get_mut()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
    }
    (socket, key, picked)
}

fn drive(team: i64, driver: i64, name: &str, in_car: bool) -> (Socket, String, bool) {
    drive_from(&new_ip(), team, driver, name, in_car)
}

fn hear(socket: &mut Socket) -> ToClient {
    serde_json::from_str(&receive(socket).expect("a message")).unwrap()
}

fn watch(name: &str, keys: &str) -> Socket {
    let protocols = format!("{}, {keys}", encode_name(name));
    connect_from(&new_ip(), WATCH_PATH, &protocols).unwrap()
}

/// `None` if nothing arrives before the read timeout, or the socket closes.
fn receive(socket: &mut Socket) -> Option<String> {
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => return Some(text.to_string()),
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

/// Skips any packets still arriving and returns the close code.
fn close_code(socket: &mut Socket) -> Option<u16> {
    loop {
        match socket.read() {
            Ok(Message::Close(frame)) => return frame.map(|frame| frame.code.into()),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
}

fn receive_packet(viewer: &mut Socket) -> Option<Packet> {
    receive(viewer).map(|text| serde_json::from_str(&text).unwrap())
}

/// The next change to `car`, skipping everything else.
fn next_change(viewer: &mut Socket, car: &str) -> CarState {
    loop {
        let packet = receive_packet(viewer).expect("a packet");
        if let Some(state) = packet.cars.into_iter().find(|state| state.car == car) {
            return state;
        }
    }
}

/// Reads until the team looks as expected.
fn wait_for_team(viewer: &mut Socket, expected: impl Fn(&TeamState) -> bool) {
    let mut last = None;
    while let Some(packet) = receive_packet(viewer) {
        for team in packet.teams {
            if expected(&team) {
                return;
            }
            last = Some(team);
        }
    }
    panic!("last saw {last:?}");
}

fn wait_for_watching(viewer: &mut Socket, expected: &[&str]) {
    wait_for_team(viewer, |team| team.watching == expected);
}

fn pick(viewer: &mut Socket, team: i64, driver: i64) {
    let driver = id(team, driver);
    let team = team.to_string();
    let text = serde_json::to_string(&Pick { team, driver }).unwrap();
    viewer.send(Message::text(text)).unwrap();
}

fn text(update: &Update) -> String {
    serde_json::to_string(&FromClient::Update(update.clone())).unwrap()
}

fn send(publisher: &mut Socket, update: &Update) -> Ack {
    publisher.send(Message::text(text(update))).unwrap();
    loop {
        if let ToClient::Ack(ack) = hear(publisher) {
            return ack;
        }
    }
}

fn update(car: &str, driver: &str, reason: Reason) -> Update {
    Update {
        reason,
        car: car.into(),
        driver: driver.into(),
        lap: 1,
        fuel: Some(50.0),
        on_pit_road: false,
        live: false,
        laps: vec![],
        race: None,
        lap_time: None,
        tank: None,
    }
}

#[test]
#[ignore = "needs a running Worker"]
fn strangers_are_turned_away() {
    for (path, protocols) in [
        (PUBLISH_PATH, "nope"),
        (PUBLISH_PATH, "join.7b7d"),
        (WATCH_PATH, "key-without-a-name"),
    ] {
        let error = connect_from(&new_ip(), path, protocols).unwrap_err();
        assert!(error.contains("400"), "{path} {protocols}: {error}");
    }
    let mut stranger = watch("Guest", "nope");
    assert_eq!(close_code(&mut stranger), Some(CLOSE_UNKNOWN));
}

#[test]
#[ignore = "needs a running Worker"]
fn a_team_is_online_while_someone_is_and_anyone_can_pick() {
    let team = new_team();
    let (mut ann, key, picked) = drive(team, 1, "Zoë Ł", false);
    assert!(!picked);
    let mut viewer = watch("Vic", &key);
    wait_for_team(&mut viewer, |state| {
        state.team_name == format!("Łódź {team}")
            && state.picked.is_none()
            && state.drivers.len() == 1
            && state.drivers[0].name == "Zoë Ł"
    });

    // The first in the car is picked by itself, but later ones aren't.
    let (mut bob, same_key, picked) = drive(team, 2, "Bob", true);
    assert_eq!((&same_key, picked), (&key, true));
    let (_cat, _, picked) = drive(team, 3, "Cat", true);
    assert!(!picked);
    wait_for_team(&mut viewer, |state| {
        state.picked == Some(id(team, 2)) && state.drivers.len() == 3
    });

    pick(&mut viewer, team, 1);
    assert_eq!(hear(&mut bob), ToClient::Picked(false));
    assert_eq!(hear(&mut ann), ToClient::Picked(true));
    wait_for_team(&mut viewer, |state| state.picked == Some(id(team, 1)));
    // Fuel from anyone else is ignored.
    let car = format!("ignored-{team}");
    send(&mut bob, &update(&car, "Bob", Reason::Lap));
    send(&mut ann, &update(&car, "Ann", Reason::StartedDriving));
    assert_eq!(next_change(&mut viewer, &car).driver, "Ann");

    // Nobody by that number is online, so nothing changes.
    pick(&mut viewer, team, 99);
    wait_for_team(&mut viewer, |state| state.picked == Some(id(team, 1)));

    // Reconnecting keeps the pick and replaces the old connection.
    let (again, _, picked) = drive(team, 1, "Ann", false);
    assert!(picked);
    assert_eq!(close_code(&mut ann), Some(CLOSE_REPLACED));

    drop((again, bob, _cat));
    wait_for_team(&mut viewer, |state| {
        state.drivers.is_empty() && state.picked.is_none()
    });
}

#[test]
#[ignore = "needs a running Worker"]
fn a_stint_reaches_only_the_right_viewers() {
    let car = format!("stint-{}", unique());
    let (our_team, rival_team) = (new_team(), new_team());
    let (mut alice, key, _) = drive(our_team, 1, "Alice", true);
    let (_rival, rival_key, _) = drive(rival_team, 1, "Rick", true);
    let mut ours = watch("Ours", &key);
    let mut both = watch("Both", &format!("{key}, {rival_key}"));
    let mut rival = watch("Rival", &rival_key);
    for viewer in [&mut ours, &mut both, &mut rival] {
        receive_packet(viewer).expect("the first packet");
    }

    send(&mut alice, &update(&car, "Alice", Reason::StartedDriving));
    assert_eq!(next_change(&mut ours, &car).driver, "Alice");
    assert_eq!(next_change(&mut both, &car).driver, "Alice");

    // Four laps, with one sent twice as if the first acknowledgement had been lost.
    let laps = [(1, 5.0), (2, 2.0), (3, 2.0), (4, 2.0), (4, 2.0)];
    let low = Update {
        lap: 5,
        fuel: Some(8.0),
        live: true,
        laps: laps.map(|(lap, used)| LapUse { lap, used }).into(),
        race: Some(RaceLeft {
            time: Some(550.0),
            laps: None,
            into_lap: 0.0,
        }),
        lap_time: Some(100.0),
        tank: Some(10.0),
        ..update(&car, "Alice", Reason::LowFuel)
    };
    let expected = Ack {
        interval: Some(5),
        saved_laps: vec![1, 2, 3, 4, 4],
    };
    assert_eq!(send(&mut alice, &low), expected);
    let state = next_change(&mut ours, &car);
    assert_eq!(state.short_average, Some(2.0));
    assert_eq!(state.long_average, Some(2.75));
    assert_eq!(state.laps_left, Some(4.0));
    assert_eq!(
        (state.last_lap, state.middle_average),
        (Some(2.0), Some(2.75))
    );
    // Six laps and a spare at 2.75 a lap, minus the 8.0 in the tank.
    assert_eq!(
        (state.laps_to_go, state.fuel_to_add),
        (Some(6.0), Some(11.25))
    );
    assert_eq!(state.stops, Some(2));

    // A live update isn't written to SQLite, but someone arriving now must still see it.
    let live = Update {
        reason: Reason::Live,
        fuel: Some(7.0),
        laps: vec![],
        ..low
    };
    send(&mut alice, &live);
    assert_eq!(next_change(&mut ours, &car).fuel, Some(7.0));
    let mut late = watch("Late", &key);
    let first = receive_packet(&mut late).unwrap();
    let seen = first.cars.iter().find(|state| state.car == car).unwrap();
    assert_eq!(seen.fuel, Some(7.0));
    assert!(
        first
            .cars
            .iter()
            .all(|state| state.team == our_team.to_string())
    );

    // Bob takes over before Alice's last message arrives. It must not mark the car empty.
    let (mut bob, _, _) = drive(our_team, 2, "Bob", true);
    pick(&mut ours, our_team, 2);
    assert_eq!(hear(&mut bob), ToClient::Picked(true));
    let takeover = Update {
        lap: 5,
        fuel: Some(90.0),
        ..update(&car, "Bob", Reason::StartedDriving)
    };
    send(&mut bob, &takeover);
    let state = next_change(&mut ours, &car);
    assert_eq!((&*state.driver, state.connected), ("Alice", false));
    assert_eq!(next_change(&mut ours, &car).driver, "Bob");
    let farewell = Update {
        fuel: None,
        ..update(&car, "Alice", Reason::StoppedDriving)
    };
    send(&mut alice, &farewell);
    alice.close(None).unwrap();
    receive(&mut alice);

    // Bob's connection drops. The fuel level stays, marked as not connected.
    drop(bob);
    let state = next_change(&mut ours, &car);
    assert_eq!((state.driver.as_str(), state.connected), ("Bob", false));
    assert_eq!((state.fuel, state.short_average), (Some(90.0), Some(2.0)));

    while let Some(packet) = receive_packet(&mut rival) {
        assert!(
            packet
                .cars
                .iter()
                .all(|state| state.team == rival_team.to_string())
        );
        assert!(
            packet
                .teams
                .iter()
                .all(|team| team.team == rival_team.to_string())
        );
    }
}

#[test]
#[ignore = "needs a running Worker"]
fn slots_are_named_limited_and_freed() {
    let names: Vec<String> = (1..=TEAM_SLOTS).map(|n| format!("Mate {n}")).collect();
    let expected: Vec<&str> = names.iter().map(String::as_str).collect();
    let team = new_team();
    let (_app, key, _) = drive(team, 1, "Ann", false);
    let (_other_app, other_key, _) = drive(new_team(), 1, "Ann", false);
    let mut viewers: Vec<Socket> = names.iter().map(|name| watch(name, &key)).collect();
    wait_for_watching(&mut viewers[0], &expected);

    let mut extra = watch("Extra", &key);
    assert_eq!(close_code(&mut extra), Some(CLOSE_FULL));

    // A full team doesn't stop someone watching their other team.
    let mut partly = watch("Partly", &format!("{key}, {other_key}"));
    assert_eq!(
        receive_packet(&mut partly).unwrap().full,
        [format!("Łódź {team}")]
    );

    // The same person in another tab takes over their own slot, even when the team is full.
    let mut second_tab = watch("mate 8", &key);
    assert_eq!(close_code(&mut viewers[7]), Some(CLOSE_REPLACED));
    receive_packet(&mut second_tab).expect("the first packet");

    // Leaving frees a slot.
    viewers[6].close(None).unwrap();
    close_code(&mut viewers[6]);
    let left = [&expected[..6], &["mate 8"]].concat();
    wait_for_watching(&mut viewers[0], &left);
    let mut newcomer = watch("Newcomer", &key);
    receive_packet(&mut newcomer).expect("the first packet");
}

#[test]
#[ignore = "needs a running Worker"]
fn repeated_connections_are_refused() {
    let ip = new_ip();
    let refused = (0..20)
        .filter_map(|_| connect_from(&ip, WATCH_PATH, "nope").err())
        .filter(|error| error.contains("429"))
        .count();
    assert!(refused >= 8, "only {refused} of 20 refused");
}

#[test]
#[ignore = "needs a running Worker"]
fn misbehaving_clients_are_blocked() {
    let assert_blocked = |ip: &str| {
        let error = connect_from(ip, PUBLISH_PATH, &join(1, 1, "Ann", false)).unwrap_err();
        assert!(error.contains("429"), "{error}");
    };

    let team = new_team();
    let (_app, key, _) = drive(team, 1, "Ann", false);
    let ip = new_ip();
    let protocols = format!("{}, {key}", encode_name("Chatty"));
    let mut viewer = connect_from(&ip, WATCH_PATH, &protocols).unwrap();
    viewer.send(Message::text("hello")).unwrap();
    assert_eq!(close_code(&mut viewer), Some(1008));
    assert_blocked(&ip);

    let ip = new_ip();
    let (mut garbage, _, _) = drive_from(&ip, team, 2, "Bob", false);
    garbage.send(Message::text("{}")).unwrap();
    assert_eq!(close_code(&mut garbage), Some(1008));
    assert_blocked(&ip);

    let ip = new_ip();
    let car = format!("spam-{}", unique());
    let (mut spammer, _, _) = drive_from(&ip, team, 3, "Spammer", false);
    let text = text(&update(&car, "Spammer", Reason::Lap));
    let acks = (0..20)
        .take_while(|_| {
            spammer.send(Message::text(text.clone())).is_ok() && receive(&mut spammer).is_some()
        })
        .count();
    assert!((5..=8).contains(&acks), "{acks} messages got through");
    assert_blocked(&ip);

    // Someone clicking wildly on the page.
    let ip = new_ip();
    let protocols = format!("{}, {key}", encode_name("Clicky"));
    let mut viewer = connect_from(&ip, WATCH_PATH, &protocols).unwrap();
    for _ in 0..10 {
        pick(&mut viewer, team, 1);
    }
    assert_eq!(close_code(&mut viewer), Some(1008));
    assert_blocked(&ip);
}

/// Someone with a modified app, who knows the team's ID and a driver's name and iRacing ID.
#[test]
#[ignore = "needs a running Worker"]
fn an_impostor_cant_replace_a_driver_or_change_the_averages() {
    let team = new_team();
    let car = format!("faked-{team}");
    let (mut ann, key, _) = drive(team, 1, "Ann", true);
    let mut viewer = watch("Vic", &key);
    let laps = |laps: &[(i32, f32)]| {
        laps.iter()
            .map(|&(lap, used)| LapUse { lap, used })
            .collect()
    };
    let honest = Update {
        lap: 3,
        laps: laps(&[(1, 3.0), (2, 3.0), (3, 3.0)]),
        ..update(&car, "Ann", Reason::Lap)
    };
    send(&mut ann, &honest);
    assert_eq!(next_change(&mut viewer, &car).long_average, Some(3.0));

    let mut fake = Join::decode(&join(team, 1, "Ann", true)).unwrap();
    fake.device = device(team, 666);
    fake.team_name = "Renamed".into();
    let mut impostor = connect_from(&new_ip(), PUBLISH_PATH, &fake.encode()).unwrap();
    assert!(matches!(hear(&mut impostor), ToClient::Joined { .. }));
    assert_eq!(hear(&mut impostor), ToClient::Picked(false));
    // Both show up, the real one is still picked, and the team keeps its name.
    wait_for_team(&mut viewer, |state| {
        state.drivers.len() == 2
            && state.picked == Some(id(team, 1))
            && state.team_name == format!("Łódź {team}")
    });

    let forged = Update {
        lap: 9_999,
        laps: laps(&[(4, 1.0), (9_998, 1.0)]),
        ..update(&car, "Ann", Reason::Lap)
    };
    assert!(send(&mut impostor, &forged).saved_laps.is_empty());
    // Laps the car hasn't finished are ignored, even from the picked driver.
    let next = Update {
        lap: 4,
        laps: laps(&[(4, 3.0), (5, 1.0)]),
        ..update(&car, "Ann", Reason::Lap)
    };
    assert_eq!(send(&mut ann, &next).saved_laps, [4]);
    let state = next_change(&mut viewer, &car);
    assert_eq!((state.lap, state.long_average), (4, Some(3.0)));
}

#[test]
#[ignore = "needs a running Worker"]
fn one_address_cant_flood_the_relay() {
    let ip = new_ip();
    let teams: Vec<i64> = (0..=TEAMS_PER_ADDRESS).map(|_| new_team()).collect();
    let ask = |team| connect_from(&ip, PUBLISH_PATH, &join(team, 1, "Ann", false));
    let mut held: Vec<Socket> = teams[1..].iter().map(|team| ask(*team).unwrap()).collect();
    assert!(ask(teams[0]).unwrap_err().contains("429"));
    // Leaving makes room.
    held[0].close(None).unwrap();
    close_code(&mut held[0]);
    ask(teams[0]).unwrap();

    // One household's IPv6 addresses count as one.
    let network = unique() as u16;
    let refused = (0..20)
        .filter_map(|n| {
            connect_from(
                &format!("2001:db8:0:{network:x}::{n:x}"),
                WATCH_PATH,
                "nope",
            )
            .err()
        })
        .filter(|error| error.contains("429"))
        .count();
    assert!(refused >= 8, "only {refused} of 20 refused");
}

#[test]
#[ignore = "needs a running Worker"]
fn huge_messages_and_other_websites_are_refused() {
    let team = new_team();
    let (mut ann, key, _) = drive(team, 1, "Ann", false);
    let mut viewer = watch("Vic", &key);
    wait_for_watching(&mut viewer, &["Vic"]);
    // The server may hang up before it has all arrived.
    let _ = ann.send(Message::text("é".repeat(8 << 20)));
    assert!(matches!(close_code(&mut ann), Some(1008) | None));
    wait_for_team(&mut viewer, |state| state.drivers.is_empty());

    let mut request = format!("ws://{HOST}{PUBLISH_PATH}")
        .into_client_request()
        .unwrap();
    let protocols = format!("{SUBPROTOCOL}, {}", join(team, 1, "Ann", false));
    let headers = request.headers_mut();
    headers.insert("Sec-WebSocket-Protocol", protocols.parse().unwrap());
    headers.insert("CF-Connecting-IP", new_ip().parse().unwrap());
    headers.insert("Origin", "https://elsewhere.example".parse().unwrap());
    let stream = TcpStream::connect(HOST).unwrap();
    let error = tungstenite::client(request, stream)
        .unwrap_err()
        .to_string();
    assert!(error.contains("403"), "{error}");
}
