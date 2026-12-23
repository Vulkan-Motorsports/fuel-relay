//! Fuel Relay for drivers. Leave it running: it goes online with your team in iRacing, and
//! sends fuel only while you are the picked driver and in the car.

use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, fs, ptr, thread};

use fuel_relay_client::client::{Client, OwnName};
use fuel_relay_client::relay::{self, Relay};
use fuel_relay_client::sim::{MAP_NAME, Sim};
use fuel_relay_client::uploader::Uploader;
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const POLL_EVERY: Duration = Duration::from_millis(100);
/// A longer line would wrap in a normal terminal and could not be redrawn in place.
const LINE_WIDTH: usize = 79;
const HELP: &str = "fuel-relay [--solo] [--relay ADDRESS]

  --solo   also work outside team sessions, to try it out
  --relay  use another relay, such as http://localhost:8787";

fn main() -> ExitCode {
    let Err(error) = run() else {
        return ExitCode::SUCCESS;
    };
    eprintln!("{error}");
    // Started by double-click, the window would close before anyone could read it.
    eprintln!("Press Enter to close.");
    let _ = io::stdin().read_line(&mut String::new());
    ExitCode::FAILURE
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut solo = false;
    let mut address = relay::DEFAULT.to_owned();
    let mut arguments = env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--solo" => solo = true,
            "--relay" => address = arguments.next().ok_or("--relay needs an address")?,
            _ => {
                println!("{HELP}");
                return Ok(());
            }
        }
    }
    let relay = Relay::parse(&address)?;
    if already_running() {
        return Err("Fuel Relay is already running".into());
    }

    let name_path = PathBuf::from(env::var("APPDATA")?).join("FuelRelay/name.txt");
    let mut saved_name = load_name(&name_path);
    let mut client = Client::new(Uploader::start(relay.clone()), solo, saved_name.clone());
    println!("Fuel Relay. Leave this open, and press Enter to open your team's page.");
    let enter = watch_enter();

    let mut sim = Sim::new(MAP_NAME);
    let start = Instant::now();
    let mut shown = String::new();
    let mut announced = String::new();
    loop {
        let now = start.elapsed();
        let frame = sim.poll(now);
        let sim_running = frame.is_some();
        client.step(now, frame);

        if client.own_name() != saved_name.as_ref() {
            saved_name = client.own_name().cloned();
            if let Some(name) = &saved_name {
                // Only a convenience, so carry on without it.
                let _ = save_name(&name_path, name);
            }
        }
        let pressed = enter.try_iter().count() > 0;
        if let Some((team, key)) = client.team() {
            let link = relay.team_link(key);
            if link != announced {
                println!("\r{:<LINE_WIDTH$}", format!("Online as {team}. Team link:"));
                println!("{link}");
                announced = link;
                shown.clear();
            }
            if pressed {
                let name = saved_name.as_ref().map(|own| own.name.as_str());
                open_page(&name.map_or(announced.clone(), |name| relay.own_link(key, name)));
            }
        }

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
    let name = wide("Local\\FuelRelayClient");
    // SAFETY: `name` ends in a zero and outlives the call.
    unsafe {
        CreateMutexW(ptr::null(), 0, name.as_ptr());
        GetLastError() == ERROR_ALREADY_EXISTS
    }
}

fn watch_enter() -> mpsc::Receiver<()> {
    let (sender, enter) = mpsc::channel();
    thread::spawn(move || {
        for _ in io::stdin().lines().map_while(Result::ok) {
            if sender.send(()).is_err() {
                return;
            }
        }
    });
    enter
}

fn open_page(link: &str) {
    let (verb, link) = (wide("open"), wide(link));
    // SAFETY: both strings end in a zero and outlive the call.
    unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            verb.as_ptr(),
            link.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// The file holds the user ID, a space, and the name.
fn load_name(path: &Path) -> Option<OwnName> {
    let text = fs::read_to_string(path).ok()?;
    let (user_id, name) = text.trim().split_once(' ')?;
    Some(OwnName {
        user_id: user_id.parse().ok()?,
        name: name.into(),
    })
}

fn save_name(path: &Path, own: &OwnName) -> io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(path, format!("{} {}", own.user_id, own.name))
}
