//! End-to-end checks against a running Worker, using the keys in `.dev.vars.example`:
//! `cargo test -p fuel-relay-tools -- --ignored`

use std::net::TcpStream;
use std::time::{Duration, SystemTime};

use fuel_relay_core::protocol::{
    Ack, CarState, LapUse, PUBLISH_PATH, Packet, SUBPROTOCOL, Update, WATCH_PATH,
};
use fuel_relay_core::publish::Reason;
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

const HOST: &str = "127.0.0.1:8787";

type Socket = WebSocket<TcpStream>;

fn connect(path: &str, keys: &str) -> Result<Socket, String> {
    let mut request = format!("ws://{HOST}{path}").into_client_request().unwrap();
    let protocols = format!("{SUBPROTOCOL}, {keys}");
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", protocols.parse().unwrap());
    let stream = TcpStream::connect(HOST).expect("is `npm run dev` running?");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    tungstenite::client(request, stream)
        .map(|(socket, _)| socket)
        .map_err(|error| error.to_string())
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

fn receive_packet(viewer: &mut Socket) -> Option<Packet> {
    receive(viewer).map(|text| serde_json::from_str(&text).unwrap())
}

/// The next change to `car`, skipping cars from tests running at the same time.
fn next_change(viewer: &mut Socket, car: &str) -> CarState {
    loop {
        let packet = receive_packet(viewer).expect("a packet");
        assert_eq!(packet.cars.len(), 1);
        if packet.cars[0].car == car {
            return packet.cars[0].clone();
        }
    }
}

fn send(publisher: &mut Socket, update: &Update) -> Ack {
    let text = serde_json::to_string(update).unwrap();
    publisher.send(Message::text(text)).unwrap();
    serde_json::from_str(&receive(publisher).expect("an ack")).unwrap()
}

fn unique_car(name: &str) -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    format!("{name}-{}", now.as_nanos())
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
    }
}

#[test]
#[ignore = "needs a running Worker"]
fn wrong_keys_are_rejected() {
    for (path, key) in [
        (PUBLISH_PATH, "nope"),
        (WATCH_PATH, "nope"),
        (PUBLISH_PATH, "dev-a-view"),
    ] {
        let error = connect(path, key).unwrap_err();
        assert!(error.contains("401"), "{path} {key}: {error}");
    }
}

#[test]
#[ignore = "needs a running Worker"]
fn a_stint_reaches_only_the_right_viewers() {
    let car = unique_car("stint");
    let mut ours = connect(WATCH_PATH, "dev-a-view").unwrap();
    let mut both = connect(WATCH_PATH, "dev-a-view, dev-b-view").unwrap();
    let mut rival = connect(WATCH_PATH, "dev-b-view").unwrap();
    for viewer in [&mut ours, &mut both, &mut rival] {
        receive_packet(viewer).expect("the first packet");
    }

    let mut alice = connect(PUBLISH_PATH, "dev-a-publish").unwrap();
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

    // A live update isn't written to SQLite, but someone arriving now must still see it.
    let live = Update {
        reason: Reason::Live,
        fuel: Some(7.0),
        laps: vec![],
        ..low
    };
    send(&mut alice, &live);
    assert_eq!(next_change(&mut ours, &car).fuel, Some(7.0));
    let mut late = connect(WATCH_PATH, "dev-a-view").unwrap();
    let first = receive_packet(&mut late).unwrap();
    let seen = first.cars.iter().find(|state| state.car == car).unwrap();
    assert_eq!(seen.fuel, Some(7.0));
    assert!(first.cars.iter().all(|state| state.team == "dev-a"));

    // Bob takes over before Alice's last message arrives. It must not mark the car empty.
    let mut bob = connect(PUBLISH_PATH, "dev-a-publish").unwrap();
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
    }
}

#[test]
#[ignore = "needs a running Worker"]
fn misbehaving_clients_are_disconnected() {
    let mut viewer = connect(WATCH_PATH, "dev-b-view").unwrap();
    receive_packet(&mut viewer).unwrap();
    viewer.send(Message::text("hello")).unwrap();
    assert!(receive(&mut viewer).is_none());

    let mut garbage = connect(PUBLISH_PATH, "dev-b-publish").unwrap();
    garbage.send(Message::text("{}")).unwrap();
    assert!(receive(&mut garbage).is_none());

    let car = unique_car("spam");
    let mut spammer = connect(PUBLISH_PATH, "dev-b-publish").unwrap();
    let text = serde_json::to_string(&update(&car, "Spammer", Reason::Lap)).unwrap();
    let acks = (0..20)
        .take_while(|_| {
            spammer.send(Message::text(text.clone())).is_ok() && receive(&mut spammer).is_some()
        })
        .count();
    assert!((5..=8).contains(&acks), "{acks} messages got through");
}
