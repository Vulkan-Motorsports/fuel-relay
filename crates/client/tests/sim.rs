//! Runs the client against a stand-in for the sim: real shared memory in the SDK's layout.

use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use fuel_relay_client::client::Client;
use fuel_relay_client::device::new_secret;
use fuel_relay_client::relay::Relay;
use fuel_relay_client::sim::{Frame, Sim};
use fuel_relay_client::uploader::Uploader;
use fuel_relay_core::access::public_id;
use fuel_relay_core::protocol::{
    CarState, Packet, Pick, SUBPROTOCOL, TeamState, WATCH_PATH, encode_name,
};
use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE,
    UnmapViewOfFile,
};

const SIZE: usize = 64 * 1024;
const VAR_HEADERS: usize = 1024;
const SESSION: usize = 8192;
const SESSION_LEN: usize = 4096;
const ROWS: usize = 32 * 1024;
const ROW_LEN: usize = 64;
/// Name, SDK type and offset in the row.
const VARS: [(&str, i32, usize); 13] = [
    ("Speed", 4, 0),
    ("FuelLevel", 4, 4),
    ("LapCompleted", 2, 8),
    ("SessionNum", 2, 12),
    ("IsOnTrack", 1, 16),
    ("IsReplayPlaying", 1, 17),
    ("OnPitRoad", 1, 18),
    ("SessionTime", 5, 24),
    ("SessionTimeRemain", 5, 32),
    ("SessionLapsTotal", 2, 40),
    ("SessionState", 2, 44),
    ("LapDistPct", 4, 48),
    ("DisplayUnits", 2, 52),
];

struct FakeSim {
    handle: HANDLE,
    base: *mut u8,
    tick: i32,
    session_version: i32,
    /// The person at this PC, and their team.
    user: u32,
    team: u32,
    lap_seconds: f64,
    time_left: f64,
}

impl FakeSim {
    fn start(name: &str, sub_session: u32) -> Self {
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: `name` ends in a zero, and both results are checked.
        let (handle, base) = unsafe {
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                ptr::null(),
                PAGE_READWRITE,
                0,
                SIZE as u32,
                name.as_ptr(),
            );
            assert!(!handle.is_null());
            let base = MapViewOfFile(handle, FILE_MAP_WRITE, 0, 0, SIZE).Value;
            assert!(!base.is_null());
            (handle, base.cast())
        };
        let mut sim = Self {
            handle,
            base,
            tick: 0,
            session_version: 0,
            user: 1,
            team: 9,
            lap_seconds: 90.0,
            time_left: 880.0,
        };
        let header = [
            (0, 2),
            (8, 60),
            (16, SESSION_LEN as i32),
            (20, SESSION as i32),
            (24, VARS.len() as i32),
            (28, VAR_HEADERS as i32),
            (32, 3),
            (36, ROW_LEN as i32),
        ];
        for (offset, value) in header {
            sim.int(offset, value);
        }
        for (i, (name, kind, offset)) in VARS.into_iter().enumerate() {
            let at = VAR_HEADERS + i * 144;
            sim.int(at, kind);
            sim.int(at + 4, offset as i32);
            sim.int(at + 8, 1);
            sim.write(at + 16, name.as_bytes());
        }
        sim.set_driver(sub_session, "Alice", 1);
        sim.drive(0, 50.0);
        sim.int(4, 1);
        sim
    }

    fn write(&mut self, offset: usize, bytes: &[u8]) {
        assert!(offset + bytes.len() <= SIZE);
        for (i, byte) in bytes.iter().enumerate() {
            // SAFETY: just checked to be inside the mapping.
            unsafe { ptr::write_volatile(self.base.add(offset + i), *byte) };
        }
    }

    fn int(&mut self, offset: usize, value: i32) {
        self.write(offset, &value.to_le_bytes());
    }

    fn set_driver(&mut self, sub_session: u32, name: &str, id: u32) {
        let text = format!(
            "---\nWeekendInfo:\n SubSessionID: {sub_session}\n TeamRacing: 1\n\nDriverInfo:\n \
             DriverCarIdx: 3\n DriverUserID: {}\n DriverCarFuelMaxLtr: 60.0\n \
             DriverCarMaxFuelPct: 1.0\n Drivers:\n - CarIdx: 3\n   UserName: {name}\n   \
             UserID: {id}\n   TeamID: {}\n   TeamName: Team - Black  000\n...\n\0",
            self.user, self.team
        );
        self.write(SESSION, text.as_bytes());
        self.session_version += 1;
        self.int(12, self.session_version);
    }

    fn drive(&mut self, lap: i32, fuel: f32) {
        self.row(lap, fuel, true);
    }

    fn row(&mut self, lap: i32, fuel: f32, on_track: bool) {
        self.tick += 1;
        let buffer = (self.tick % 3) as usize;
        let start = ROWS + buffer * ROW_LEN;
        self.write(start, &60f32.to_le_bytes());
        self.write(start + 4, &fuel.to_le_bytes());
        self.int(start + 8, lap);
        self.int(start + 12, 2);
        self.write(start + 16, &[u8::from(on_track), 0, 0]);
        // No lap limit, and the time left never changes.
        let session_time = f64::from(lap) * self.lap_seconds;
        self.write(start + 24, &session_time.to_le_bytes());
        self.write(start + 32, &self.time_left.to_le_bytes());
        self.int(start + 40, 32_767);
        self.int(start + 44, 4);
        self.int(48 + buffer * 16 + 4, start as i32);
        self.int(48 + buffer * 16, self.tick);
    }

    fn stop(&mut self) {
        self.int(4, 0);
    }
}

impl Drop for FakeSim {
    fn drop(&mut self) {
        // SAFETY: both came from `start` and are released only here.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.base.cast(),
            });
            CloseHandle(self.handle);
        }
    }
}

fn values(frame: Option<Frame>) -> Option<(i32, f32, String)> {
    let frame = frame?;
    let sample = frame.sample;
    assert!(sample.is_driving() && sample.team_session && !sample.on_pit_road);
    assert_eq!((sample.speed, frame.session_num), (60.0, 2));
    assert!(frame.gallons);
    let race = frame.race.unwrap();
    assert_eq!(
        (race.time, race.laps, race.into_lap),
        (Some(880.0), None, 0.0)
    );
    Some((sample.lap_completed, sample.fuel, frame.session.driver_name))
}

#[test]
fn follows_the_sim_as_it_starts_changes_and_stops() {
    let second = Duration::from_secs;
    let name = "Local\\FuelRelayTestReader";
    let mut reader = Sim::new(name);
    assert!(reader.poll(second(0)).is_none());

    let mut sim = FakeSim::start(name, 7);
    assert_eq!(
        values(reader.poll(second(1))),
        Some((0, 50.0, "Alice".into()))
    );
    for lap in 1..5 {
        sim.drive(lap, 50.0 - lap as f32);
        let expected = (lap, 50.0 - lap as f32, "Alice".into());
        assert_eq!(values(reader.poll(second(1))), Some(expected));
    }
    sim.set_driver(7, "Bob", 2);
    sim.drive(5, 45.0);
    assert_eq!(
        values(reader.poll(second(2))),
        Some((5, 45.0, "Bob".into()))
    );

    // Frozen values, as after a crash, don't count as running for long.
    assert!(reader.poll(second(12)).is_some());
    assert!(reader.poll(second(13)).is_none());
    sim.drive(6, 44.0);
    assert!(reader.poll(second(14)).is_some());

    sim.stop();
    assert!(reader.poll(second(15)).is_none());
}

/// `TEST_RELAY` runs these tests against a deployed relay. That uses a little of its allowance.
fn relay_url() -> String {
    std::env::var("TEST_RELAY").unwrap_or("http://127.0.0.1:8787".into())
}

/// One person's PC: iRacing and the app.
struct Pc {
    /// What stands for this PC on the page.
    id: i64,
    sim: FakeSim,
    reader: Sim,
    client: Client,
    /// Lap, fuel, and whether they are in the car.
    now: (i32, f32, bool),
}

impl Pc {
    fn start(user: u32, team: u32, sub_session: u32) -> Self {
        let name = format!("Local\\FuelRelayTest-{sub_session}-{user}");
        let mut sim = FakeSim::start(&name, sub_session);
        sim.user = user;
        sim.team = team;
        let relay = Relay::parse(&relay_url()).unwrap();
        let device = new_secret().unwrap();
        Self {
            id: public_id(&device),
            sim,
            reader: Sim::new(&name),
            client: Client::new(Uploader::start(relay), device, false, None),
            now: (0, 0.0, false),
        }
    }
}

fn run(pcs: &mut [&mut Pc], started: Instant, seconds: f32) {
    let until = Instant::now() + Duration::from_secs_f32(seconds);
    while Instant::now() < until {
        for pc in pcs.iter_mut() {
            let (lap, fuel, on_track) = pc.now;
            pc.sim.row(lap, fuel, on_track);
            let now = started.elapsed();
            pc.client.step(now, pc.reader.poll(now));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

struct Page {
    socket: WebSocket<MaybeTlsStream<std::net::TcpStream>>,
    team: Option<TeamState>,
    car: Option<CarState>,
}

impl Page {
    fn open(key: &str) -> Self {
        // http becomes ws, and https becomes wss.
        let url = relay_url().replacen("http", "ws", 1);
        let mut request = format!("{url}{WATCH_PATH}").into_client_request().unwrap();
        let protocols = format!("{SUBPROTOCOL}, {}, {key}", encode_name("Client test"));
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", protocols.parse().unwrap());
        let (socket, _) = tungstenite::connect(request).expect("is `npm run dev` running?");
        let stream = match socket.get_ref() {
            MaybeTlsStream::Plain(stream) => stream,
            MaybeTlsStream::NativeTls(stream) => stream.get_ref(),
            _ => panic!("unknown connection type"),
        };
        stream
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        Self {
            socket,
            team: None,
            car: None,
        }
    }

    /// Takes in everything that has arrived.
    fn refresh(&mut self) {
        while let Ok(message) = self.socket.read() {
            let Ok(packet) = serde_json::from_str::<Packet>(message.to_text().unwrap()) else {
                continue;
            };
            self.team = packet.teams.into_iter().next_back().or(self.team.take());
            self.car = packet.cars.into_iter().next_back().or(self.car.take());
        }
    }

    fn car(&mut self) -> CarState {
        self.refresh();
        self.car.clone().expect("a car")
    }

    /// Each driver's name and whether they are in the car, then who is picked.
    fn team(&mut self) -> (Vec<(String, bool)>, Option<i64>) {
        self.refresh();
        let team = self.team.clone().expect("a team");
        assert_eq!(team.team_name, "Team - Black  000");
        let drivers = team.drivers.into_iter();
        (
            drivers.map(|one| (one.name, one.in_car)).collect(),
            team.picked,
        )
    }

    fn pick(&mut self, team: u32, driver: i64) {
        let pick = Pick {
            team: team.to_string(),
            driver,
        };
        let text = serde_json::to_string(&pick).unwrap();
        self.socket.send(Message::text(text)).unwrap();
    }
}

/// Needs `npm run dev`. Takes about a minute, because it includes a real quiet spell.
#[test]
#[ignore = "needs a running Worker"]
fn a_stint_reaches_a_viewer() {
    let started = Instant::now();
    let id = std::process::id();
    let mut pc = Pc::start(1, id, id);
    pc.sim.set_driver(id, "Alice", 1);
    let mut drive = |seconds: f32, lap: i32, fuel: f32, on_track: bool| {
        pc.now = (lap, fuel, on_track);
        run(&mut [&mut pc], started, seconds);
        pc.client.team().map(|(_, key)| key.to_owned())
    };

    let key = drive(6.0, 0, 50.0, true).expect("a key");
    let mut page = Page::open(&key);
    let state = page.car();
    assert_eq!((&*state.driver, state.fuel), ("Alice", Some(50.0)));
    assert!(state.connected && !state.live);

    drive(6.0, 1, 48.0, true);
    assert_eq!(page.car().laps_left, None);
    // Longer than the 30 seconds between pings, so this also checks that they are answered.
    drive(33.0, 2, 46.0, true);
    let state = page.car();
    assert_eq!((state.lap, state.laps_left), (2, Some(23.0)));
    assert_eq!(
        (state.laps_to_go, state.fuel_to_add),
        (Some(10.0), Some(0.0))
    );

    drive(6.0, 2, 8.0, true);
    let state = page.car();
    assert!(state.live && state.connected);
    assert_eq!(state.laps_left, Some(4.0));

    // The last message still waits its turn, 5 seconds after the one before.
    drive(8.0, 2, 80.0, false);
    let last = page.car();
    assert!(!last.connected && !last.live);
    assert_eq!(last.fuel, Some(8.0));
    // Ten laps and a spare at 2.0 a lap, minus the 8.0 in the tank. Kept for the next driver.
    assert_eq!((last.fuel_to_add, last.stops), (Some(14.0), Some(1)));
}

/// Two PCs in one team, with values like those recorded in a real 24-hour race: a teammate's PC
/// shows 0 laps, no fuel, and only the current driver's name.
#[test]
#[ignore = "needs a running Worker"]
fn a_driver_swap_follows_the_pick() {
    let started = Instant::now();
    let team = std::process::id() + 1_000_000;
    let mut alice = Pc::start(1, team, team);
    let mut bob = Pc::start(2, team, team);
    for pc in [&mut alice, &mut bob] {
        pc.sim.lap_seconds = 490.0;
        pc.sim.time_left = 39_311.5;
        pc.sim.set_driver(team, "Alice", 1);
    }

    // Alice drives. Nobody has picked yet, so the page shows whoever is in the car.
    alice.now = (84, 30.0, true);
    run(&mut [&mut alice, &mut bob], started, 6.0);
    let (_, key) = alice.client.team().expect("online");
    assert_eq!(bob.client.team().map(|(_, key)| key), Some(key));
    let mut page = Page::open(key);
    let drivers =
        |bob: &str, who: [bool; 2]| vec![("Alice".to_owned(), who[0]), (bob.to_owned(), who[1])];
    assert_eq!(
        page.team(),
        (drivers("Driver 2", [true, false]), Some(alice.id))
    );
    alice.now = (85, 23.0, true);
    run(&mut [&mut alice, &mut bob], started, 6.0);
    alice.now = (86, 16.0, true);
    run(&mut [&mut alice, &mut bob], started, 6.0);
    let car = page.car();
    assert_eq!((&*car.driver, car.last_lap), ("Alice", Some(7.0)));

    // The swap. Bob's PC fills in his lap and fuel a moment after he gets in.
    alice.now = (0, 0.0, false);
    bob.now = (0, 0.0, true);
    run(&mut [&mut alice, &mut bob], started, 1.0);
    for pc in [&mut alice, &mut bob] {
        pc.sim.set_driver(team, "Bob", 2);
    }
    bob.now = (86, 100.0, true);
    run(&mut [&mut alice, &mut bob], started, 7.0);
    assert_eq!(page.team(), (drivers("Bob", [false, true]), Some(alice.id)));
    // Alice is still the picked driver, so Bob's fuel isn't sent.
    let car = page.car();
    assert_eq!(
        (&*car.driver, car.connected, car.fuel),
        ("Alice", false, Some(16.0))
    );

    // Someone picks Bob. His fuel appears, worked out with the laps Alice drove.
    page.pick(team, bob.id);
    run(&mut [&mut alice, &mut bob], started, 2.0);
    let car = page.car();
    assert_eq!(
        (&*car.driver, car.connected, car.fuel),
        ("Bob", true, Some(100.0))
    );
    assert_eq!(car.laps_left, Some(100.0 / 7.0));
    // 80.2 laps of 490 seconds, so 81 to the line.
    assert_eq!(car.laps_to_go.map(f32::round), Some(81.0));
    // His first lap started part-way, so it doesn't count. The next one does.
    bob.now = (87, 97.0, true);
    run(&mut [&mut alice, &mut bob], started, 6.0);
    assert_eq!(page.car().last_lap, Some(7.0));
    bob.now = (88, 89.0, true);
    run(&mut [&mut alice, &mut bob], started, 6.0);
    let car = page.car();
    assert_eq!((car.lap, car.last_lap), (88, Some(8.0)));

    // Picking someone who isn't driving stops the fuel.
    page.pick(team, alice.id);
    run(&mut [&mut alice, &mut bob], started, 2.0);
    assert!(!page.car().connected);
    assert_eq!(page.team().1, Some(alice.id));

    // The team is online until the last PC leaves.
    bob.sim.stop();
    let now = started.elapsed();
    bob.client.step(now, bob.reader.poll(now));
    run(&mut [&mut alice], started, 1.0);
    assert_eq!(page.team(), (vec![("Alice".into(), false)], Some(alice.id)));
    alice.sim.stop();
    let now = started.elapsed();
    alice.client.step(now, alice.reader.poll(now));
    thread::sleep(Duration::from_secs(1));
    assert_eq!(page.team(), (vec![], None));
}
