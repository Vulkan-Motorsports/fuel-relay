//! Fuel Relay for drivers. Leave it running: it sends only while you are in the car.

use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{env, ptr, thread};

use fuel_relay_client::client::Client;
use fuel_relay_client::link::{APP_SCHEME, Link};
use fuel_relay_client::protocol_handler;
use fuel_relay_client::sim::{MAP_NAME, Sim};
use fuel_relay_client::uploader::{self, Uploader};
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows_sys::Win32::System::Threading::CreateMutexW;

const POLL_EVERY: Duration = Duration::from_millis(100);
/// How often to look for a new link saved by another copy.
const LINK_EVERY: Duration = Duration::from_secs(2);
/// A longer line would wrap in a normal terminal and could not be redrawn in place.
const LINE_WIDTH: usize = 79;
const HELP: &str = "fuel-relay [--setup] [--solo]

  --setup  join another team
  --solo   also send outside team sessions, to try it out";

fn main() -> ExitCode {
    let Err(error) = run() else {
        return ExitCode::SUCCESS;
    };
    eprintln!("{error}");
    // The page opens this in its own window, which would close before anyone could read it.
    eprintln!("Press Enter to close.");
    let _ = io::stdin().read_line(&mut String::new());
    ExitCode::FAILURE
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut setup = false;
    let mut solo = false;
    let mut offered = None;
    for argument in env::args().skip(1) {
        match argument.as_str() {
            "--setup" => setup = true,
            "--solo" => solo = true,
            link if link.starts_with(APP_SCHEME) => offered = Some(Link::parse(link)?),
            _ => {
                println!("{HELP}");
                return Ok(());
            }
        }
    }
    if let Err(error) = protocol_handler::register() {
        println!("The page's Connect button won't work: {error}");
    }
    let path = PathBuf::from(env::var("APPDATA")?).join("FuelRelay/team-link.txt");
    let running = already_running();
    if let Some(link) = offered {
        join(&link, &path)?;
        if running {
            println!("Your open Fuel Relay window is switching to this team.");
            thread::sleep(Duration::from_secs(4));
            return Ok(());
        }
    } else if running {
        return Err("Fuel Relay is already running".into());
    }

    let saved = if setup { None } else { Link::load(&path) };
    let mut link = match saved {
        Some(link) => link,
        None => wait_for_link(&path)?,
    };
    println!("Fuel Relay, connected to {}. Leave this open.", link.host);
    let mut client = Client::new(Uploader::start(link.clone()), solo);
    let mut next_link_check = LINK_EVERY;
    let mut sim = Sim::new(MAP_NAME);
    let start = Instant::now();
    let mut shown = String::new();
    loop {
        let now = start.elapsed();
        if now >= next_link_check {
            next_link_check = now + LINK_EVERY;
            if let Some(new) = Link::load(&path).filter(|new| *new != link) {
                println!("\nSwitched team, connected to {}", new.host);
                client = Client::new(Uploader::start(new.clone()), solo);
                link = new;
                shown.clear();
            }
        }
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

/// Any website can offer a link, so nothing changes until the person here agrees.
fn join(link: &Link, path: &Path) -> Result<(), Box<dyn Error>> {
    if Link::load(path).as_ref() == Some(link) {
        println!("This PC is already connected to that team.");
        return Ok(());
    }
    println!("Send your fuel to the team at {}?", link.host);
    print!("Press Enter to connect, or close this window to cancel. ");
    io::stdout().flush()?;
    if io::stdin().read_line(&mut String::new())? == 0 {
        return Err("Cancelled".into());
    }
    uploader::check(link).map_err(|failure| format!("Not connected: {}", failure.message))?;
    link.save(path)?;
    println!("Connected.");
    Ok(())
}

/// Takes a pasted link, or one that the page's button hands to another copy meanwhile.
fn wait_for_link(path: &Path) -> Result<Link, Box<dyn Error>> {
    let before = Link::load(path);
    let (sender, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    println!("Open your team link in a browser and press \"Connect the app on this PC\".");
    println!("Or paste the link here and press Enter:");
    loop {
        match lines.recv_timeout(LINK_EVERY) {
            Ok(text) => match Link::parse(&text) {
                Ok(link) => {
                    link.save(path)?;
                    return Ok(link);
                }
                Err(error) => println!("{error}"),
            },
            Err(RecvTimeoutError::Timeout) => {
                if let Some(link) = Link::load(path).filter(|link| Some(link) != before.as_ref()) {
                    return Ok(link);
                }
            }
            Err(RecvTimeoutError::Disconnected) => return Err("No team link".into()),
        }
    }
}
