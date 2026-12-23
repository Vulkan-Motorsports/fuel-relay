//! Runs the client against a stand-in for the sim: real shared memory in the SDK's layout.

use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use fuel_relay_client::client::Client;
use fuel_relay_client::link::Link;
use fuel_relay_client::sim::{Frame, Sim};
use fuel_relay_client::uploader::Uploader;
use fuel_relay_core::protocol::{CarState, Packet, SUBPROTOCOL, WATCH_PATH, encode_name};
use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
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
const VARS: [(&str, i32, usize); 12] = [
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
];

struct FakeSim {
    handle: HANDLE,
    base: *mut u8,
    tick: i32,
    session_version: i32,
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
             DriverCarIdx: 3\n DriverUserID: 1\n DriverCarFuelMaxLtr: 60.0\n \
             DriverCarMaxFuelPct: 1.0\n Drivers:\n - CarIdx: 3\n   UserName: {name}\n   \
             UserID: {id}\n   TeamID: 9\n...\n\0"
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
        // 90-second laps, no lap limit, and always 880 seconds left.
        self.write(start + 24, &(f64::from(lap) * 90.0).to_le_bytes());
        self.write(start + 32, &880f64.to_le_bytes());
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

/// Needs `npm run dev`. Takes about a minute, because it includes a real quiet spell.
#[test]
#[ignore = "needs a running Worker"]
fn a_stint_reaches_a_viewer() {
    let started = Instant::now();
    let sub_session = std::process::id();
    let car = format!("{sub_session}-9-2");
    let mut request = format!("ws://127.0.0.1:8787{WATCH_PATH}")
        .into_client_request()
        .unwrap();
    let protocols = format!("{SUBPROTOCOL}, {}, dev-a-view", encode_name("Client test"));
    request
        .headers_mut()
        .insert("Sec-WebSocket-Protocol", protocols.parse().unwrap());
    let (mut viewer, _) = tungstenite::connect(request).expect("is `npm run dev` running?");
    if let MaybeTlsStream::Plain(stream) = viewer.get_mut() {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
    }
    let mut next = || -> CarState {
        loop {
            let message = viewer.read().expect("a packet");
            let Ok(text) = message.to_text() else {
                continue;
            };
            let Ok(packet) = serde_json::from_str::<Packet>(text) else {
                continue;
            };
            if let Some(state) = packet.cars.into_iter().find(|state| state.car == car) {
                return state;
            }
        }
    };

    let name = "Local\\FuelRelayTestRelay";
    let mut sim = FakeSim::start(name, sub_session);
    let mut reader = Sim::new(name);
    let link = Link::parse("http://127.0.0.1:8787/#dev-a-publish").unwrap();
    let mut client = Client::new(Uploader::start(link), false);
    let mut run = |sim: &mut FakeSim, seconds: f32, lap: i32, fuel: f32, on_track: bool| {
        let until = Instant::now() + Duration::from_secs_f32(seconds);
        while Instant::now() < until {
            sim.row(lap, fuel, on_track);
            let now = started.elapsed();
            client.step(now, reader.poll(now));
            thread::sleep(Duration::from_millis(50));
        }
    };

    run(&mut sim, 6.0, 0, 50.0, true);
    let state = next();
    assert_eq!((&*state.driver, state.fuel), ("Alice", Some(50.0)));
    assert!(state.connected && !state.live);

    run(&mut sim, 6.0, 1, 48.0, true);
    assert_eq!(next().laps_left, None);
    // Longer than the 30 seconds between pings, so this also checks that they are answered.
    run(&mut sim, 33.0, 2, 46.0, true);
    let state = next();
    assert_eq!((state.lap, state.laps_left), (2, Some(23.0)));
    assert_eq!(
        (state.laps_to_go, state.fuel_to_add),
        (Some(10.0), Some(0.0))
    );

    run(&mut sim, 6.0, 2, 8.0, true);
    let state = next();
    assert!(state.live && state.connected);
    assert_eq!(state.laps_left, Some(4.0));

    // The last message still waits its turn, 5 seconds after the one before.
    run(&mut sim, 8.0, 2, 80.0, false);
    // Live updates may come first.
    let last = loop {
        let state = next();
        if !state.connected {
            break state;
        }
    };
    assert_eq!((last.fuel, last.live), (Some(8.0), false));
    // Ten laps and a spare at 2.0 a lap, minus the 8.0 in the tank. Kept for the next driver.
    assert_eq!((last.fuel_to_add, last.stops), (Some(14.0), Some(1)));
}
