//! End-to-end checks against a running Worker, using the teams in `.dev.vars.example`:
//! `cargo test -p fuel-relay-tools -- --ignored`

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime};

use fuel_relay_core::protocol::{
    Ack, CLOSE_FULL, CLOSE_REPLACED, CLOSE_UNKNOWN, CREATE_PATH, CarState, LapUse, NewTeam,
    PUBLISH_PATH, Packet, REPLACE_PATH, ReplaceKeys, SUBPROTOCOL, TEAM_SLOTS, TeamKeys, Update,
    WATCH_PATH, encode_name,
};
use fuel_relay_core::publish::Reason;
use fuel_relay_core::race::RaceLeft;
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

const HOST: &str = "127.0.0.1:8787";

type Socket = WebSocket<TcpStream>;

fn unique() -> u128 {
    SystemTime::now()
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

fn drive(key: &str) -> Socket {
    connect_from(&new_ip(), PUBLISH_PATH, key).unwrap()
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

/// Reads until the team's slots hold exactly `expected`.
fn wait_for_watchers(viewer: &mut Socket, expected: &[&str]) {
    let mut last = Vec::new();
    while let Some(packet) = receive_packet(viewer) {
        for watchers in packet.watchers {
            last = watchers.names;
        }
        if last == expected {
            return;
        }
    }
    panic!("expected {expected:?}, last saw {last:?}");
}

fn send(publisher: &mut Socket, update: &Update) -> Ack {
    let text = serde_json::to_string(update).unwrap();
    publisher.send(Message::text(text)).unwrap();
    serde_json::from_str(&receive(publisher).expect("an ack")).unwrap()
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
fn wrong_keys_are_rejected() {
    for (path, protocols, status) in [
        (PUBLISH_PATH, "nope".to_owned(), "401"),
        (PUBLISH_PATH, "dev-a-view".to_owned(), "401"),
        (WATCH_PATH, "dev-a-view".to_owned(), "400"),
    ] {
        let error = connect_from(&new_ip(), path, &protocols).unwrap_err();
        assert!(error.contains(status), "{path} {protocols}: {error}");
    }
    let mut stranger = watch("Guest", "nope");
    assert_eq!(close_code(&mut stranger), Some(CLOSE_UNKNOWN));
}

/// Returns the status and body.
fn post(ip: &str, path: &str, content_type: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(HOST).expect("is `npm run dev` running?");
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: {HOST}\r\nConnection: close\r\n\
         CF-Connecting-IP: {ip}\r\nContent-Type: {content_type}\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, body.to_owned())
}

fn create_team(ip: &str, name: &str) -> (u16, String) {
    let body = serde_json::to_string(&NewTeam { name: name.into() }).unwrap();
    post(ip, CREATE_PATH, "application/json", &body)
}

/// The JSON object in a body, which may be sent in chunks.
fn team_keys(body: &str) -> TeamKeys {
    let json = &body[body.find('{').unwrap()..=body.rfind('}').unwrap()];
    serde_json::from_str(json).unwrap()
}

#[test]
#[ignore = "needs a running Worker"]
fn a_new_team_works_until_its_keys_are_replaced() {
    let ip = new_ip();
    let (status, body) = create_team(&ip, " Łódź Racing ");
    assert_eq!(status, 200, "{body}");
    let old = team_keys(&body);
    assert_eq!(old.name, "Łódź Racing");

    let mut viewer = watch("Zoë Ł", &old.viewer_key);
    wait_for_watchers(&mut viewer, &["Zoë Ł"]);
    let mut driver = drive(&old.driver_key);
    send(&mut driver, &update("car-1", "Ann", Reason::StartedDriving));
    assert_eq!(next_change(&mut viewer, "car-1").team_name, "Łódź Racing");
    assert!(connect_from(&new_ip(), PUBLISH_PATH, &old.viewer_key).is_err());

    // A viewer key can't replace anything.
    let replace = |key: &str| {
        let body = serde_json::to_string(&ReplaceKeys { key: key.into() }).unwrap();
        post(&new_ip(), REPLACE_PATH, "application/json", &body)
    };
    assert_eq!(replace(&old.viewer_key).0, 401);
    let (status, body) = replace(&old.driver_key);
    assert_eq!(status, 200, "{body}");
    let new = team_keys(&body);
    assert_eq!(close_code(&mut viewer), Some(1000));
    assert_eq!(close_code(&mut driver), Some(1000));
    assert!(connect_from(&new_ip(), PUBLISH_PATH, &old.driver_key).is_err());
    let mut stale = watch("Zoë Ł", &old.viewer_key);
    assert_eq!(close_code(&mut stale), Some(CLOSE_UNKNOWN));

    // The team keeps its cars.
    let mut viewer = watch("Zoë Ł", &new.viewer_key);
    assert_eq!(receive_packet(&mut viewer).unwrap().cars.len(), 1);
    drive(&new.driver_key);
}

#[test]
#[ignore = "needs a running Worker"]
fn creating_teams_is_limited() {
    let ip = new_ip();
    for bad in ["", "  ", "a\nb", &"x".repeat(33)] {
        assert_eq!(create_team(&ip, bad).0, 400, "{bad:?}");
    }
    let form = post(&new_ip(), CREATE_PATH, "text/plain", r#"{"name":"Sneaky"}"#);
    assert_eq!(form.0, 415);

    let ip = new_ip();
    let statuses = [0; 4].map(|_| create_team(&ip, "Test").0);
    assert_eq!(statuses, [200, 200, 200, 429]);
}

#[test]
#[ignore = "needs a running Worker"]
fn a_stint_reaches_only_the_right_viewers() {
    let car = format!("stint-{}", unique());
    let mut ours = watch("Ours", "dev-a-view");
    let mut both = watch("Both", "dev-a-view, dev-b-view");
    let mut rival = watch("Rival", "dev-b-view");
    for viewer in [&mut ours, &mut both, &mut rival] {
        receive_packet(viewer).expect("the first packet");
    }

    let mut alice = drive("dev-a-publish");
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
    let mut late = watch("Late", "dev-a-view");
    let first = receive_packet(&mut late).unwrap();
    let seen = first.cars.iter().find(|state| state.car == car).unwrap();
    assert_eq!(seen.fuel, Some(7.0));
    assert!(first.cars.iter().all(|state| state.team == "dev-a"));

    // Bob takes over before Alice's last message arrives. It must not mark the car empty.
    let mut bob = drive("dev-a-publish");
    let takeover = Update {
        fuel: Some(90.0),
        ..update(&car, "Bob", Reason::StartedDriving)
    };
    send(&mut bob, &takeover);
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
        assert!(packet.cars.iter().all(|state| state.team == "dev-b"));
        assert!(packet.watchers.iter().all(|team| team.team == "dev-b"));
    }
}

#[test]
#[ignore = "needs a running Worker"]
fn slots_are_named_limited_and_freed() {
    let names: Vec<String> = (1..=TEAM_SLOTS).map(|n| format!("Mate {n}")).collect();
    let expected: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut viewers: Vec<Socket> = names.iter().map(|name| watch(name, "dev-c-view")).collect();
    wait_for_watchers(&mut viewers[0], &expected);

    let mut extra = watch("Extra", "dev-c-view");
    assert_eq!(close_code(&mut extra), Some(CLOSE_FULL));

    // A full team doesn't stop someone watching their other team.
    let mut partly = watch("Partly", "dev-b-view, dev-c-view");
    assert_eq!(receive_packet(&mut partly).unwrap().full, ["dev-c"]);

    // The same person in another tab takes over their own slot, even when the team is full.
    let mut second_tab = watch("mate 8", "dev-c-view");
    assert_eq!(close_code(&mut viewers[7]), Some(CLOSE_REPLACED));
    receive_packet(&mut second_tab).expect("the first packet");

    // Leaving frees a slot.
    viewers[6].close(None).unwrap();
    close_code(&mut viewers[6]);
    let left = [&expected[..6], &["mate 8"]].concat();
    wait_for_watchers(&mut viewers[0], &left);
    let mut newcomer = watch("Newcomer", "dev-c-view");
    receive_packet(&mut newcomer).expect("the first packet");
}

#[test]
#[ignore = "needs a running Worker"]
fn repeated_connections_are_refused() {
    let ip = new_ip();
    let refused = (0..20)
        .filter_map(|_| connect_from(&ip, PUBLISH_PATH, "nope").err())
        .filter(|error| error.contains("429"))
        .count();
    assert!(refused >= 8, "only {refused} of 20 refused");
}

#[test]
#[ignore = "needs a running Worker"]
fn misbehaving_clients_are_blocked() {
    let assert_blocked = |ip: &str| {
        let error = connect_from(ip, PUBLISH_PATH, "dev-b-publish").unwrap_err();
        assert!(error.contains("429"), "{error}");
    };

    let ip = new_ip();
    let protocols = format!("{}, dev-b-view", encode_name("Chatty"));
    let mut viewer = connect_from(&ip, WATCH_PATH, &protocols).unwrap();
    viewer.send(Message::text("hello")).unwrap();
    assert_eq!(close_code(&mut viewer), Some(1008));
    assert_blocked(&ip);

    let ip = new_ip();
    let mut garbage = connect_from(&ip, PUBLISH_PATH, "dev-b-publish").unwrap();
    garbage.send(Message::text("{}")).unwrap();
    assert_eq!(close_code(&mut garbage), Some(1008));
    assert_blocked(&ip);

    let ip = new_ip();
    let car = format!("spam-{}", unique());
    let mut spammer = connect_from(&ip, PUBLISH_PATH, "dev-b-publish").unwrap();
    let text = serde_json::to_string(&update(&car, "Spammer", Reason::Lap)).unwrap();
    let acks = (0..20)
        .take_while(|_| {
            spammer.send(Message::text(text.clone())).is_ok() && receive(&mut spammer).is_some()
        })
        .count();
    assert!((5..=8).contains(&acks), "{acks} messages got through");
    assert_blocked(&ip);
}
