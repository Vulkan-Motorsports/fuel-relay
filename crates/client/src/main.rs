//! Fuel Relay for drivers. Leave it running: it sends only while you are in the car.

use std::error::Error;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use std::{env, fs, ptr, thread};

use fuel_relay_client::client::Client;
use fuel_relay_client::link::Link;
use fuel_relay_client::sim::{MAP_NAME, Sim};
use fuel_relay_client::uploader::Uploader;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows_sys::Win32::System::Threading::CreateMutexW;

const POLL_EVERY: Duration = Duration::from_millis(100);
/// A longer line would wrap in a normal terminal and could not be redrawn in place.
const LINE_WIDTH: usize = 79;
const HELP: &str = "fuel-relay [--setup] [--solo]

  --setup  enter a new driver link
  --solo   also send outside team sessions, to try it out";

fn main() -> ExitCode {
    let Err(error) = run() else {
        return ExitCode::SUCCESS;
    };
    eprintln!("{error}");
    ExitCode::FAILURE
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut setup = false;
    let mut solo = false;
    for argument in env::args().skip(1) {
        match argument.as_str() {
            "--setup" => setup = true,
            "--solo" => solo = true,
            _ => {
                println!("{HELP}");
                return Ok(());
            }
        }
    }
    if already_running() {
        return Err("Fuel Relay is already running".into());
    }

    let link = load_link(setup)?;
    println!("Fuel Relay, sending to {}", link.host);
    let mut client = Client::new(Uploader::start(link), solo);
    let mut sim = Sim::new(MAP_NAME);
    let start = Instant::now();
    let mut shown = String::new();
    loop {
        let now = start.elapsed();
        let frame = sim.poll(now);
        let sim_running = frame.is_some();
        client.step(now, frame);
        let status: String = client
            .status(now, sim_running)
            .chars()
            .take(LINE_WIDTH)
            .collect();
        if status != shown {
            print!("\r{status:<LINE_WIDTH$}");
            io::stdout().flush()?;
            shown = status;
        }
        thread::sleep(POLL_EVERY);
    }
}

/// Two copies would send everything twice. Windows frees the name when the program ends.
fn already_running() -> bool {
    let name: Vec<u16> = "Local\\FuelRelayClient\0".encode_utf16().collect();
    // SAFETY: `name` ends in a zero and outlives the call.
    unsafe {
        CreateMutexW(ptr::null(), 0, name.as_ptr());
        GetLastError() == ERROR_ALREADY_EXISTS
    }
}

fn load_link(setup: bool) -> Result<Link, Box<dyn Error>> {
    let folder = PathBuf::from(env::var("APPDATA")?).join("FuelRelay");
    let path = folder.join("driver-link.txt");
    if !setup && let Ok(text) = fs::read_to_string(&path) {
        return Link::parse(&text)
            .map_err(|error| format!("{error}. Run fuel-relay --setup to fix it").into());
    }
    loop {
        print!("Paste your driver link: ");
        io::stdout().flush()?;
        let mut text = String::new();
        if io::stdin().read_line(&mut text)? == 0 {
            return Err("No driver link".into());
        }
        match Link::parse(&text) {
            Ok(link) => {
                fs::create_dir_all(&folder)?;
                fs::write(&path, text.trim())?;
                return Ok(link);
            }
            Err(error) => println!("{error}"),
        }
    }
}
