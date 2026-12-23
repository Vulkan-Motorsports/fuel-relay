//! Fuel Relay for drivers. Leave it running: it goes online with your team in iRacing, and
//! sends fuel only while you are the picked driver and in the car.

use std::error::Error;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, fs, ptr, thread};

use fuel_relay_client::client::{Client, OwnName};
use fuel_relay_client::device;
use fuel_relay_client::relay::{self, Relay};
use fuel_relay_client::sim::{MAP_NAME, Sim};
use fuel_relay_client::update::{self, Version};
use fuel_relay_client::uploader::Uploader;
use fuel_relay_core::access::public_id;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const POLL_EVERY: Duration = Duration::from_millis(100);
/// A longer line would wrap in a normal terminal and could not be redrawn in place.
const LINE_WIDTH: usize = 79;
/// How often to look for a new version while iRacing is closed.
const UPDATE_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// The same while the relay refuses this version.
const UPDATE_SOON: Duration = Duration::from_secs(5 * 60);
const HELP: &str = "fuel-relay [--solo] [--relay ADDRESS] [--no-update] [--version]

  --solo   also work outside team sessions, to try it out
  --relay  use another relay, such as http://localhost:8787
  --no-update  don't look for new versions";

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
    let mut releases = update::RELEASES;
    let mut address = relay::DEFAULT.to_owned();
    let mut arguments = env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--solo" => solo = true,
            "--no-update" => releases = None,
            "--version" => {
                println!("{}", Version::current());
                return Ok(());
            }
            "--relay" => address = arguments.next().ok_or("--relay needs an address")?,
            _ => {
                println!("{HELP}");
                return Ok(());
            }
        }
    }
    let relay = Relay::parse(&address)?;
    let mut only_copy = OnlyCopy::claim()?;
    let app = env::current_exe()?;
    update::tidy(&app);
    if let Some(releases) = releases
        && update(releases, &app, &mut only_copy)?
    {
        return Ok(());
    }

    let folder = PathBuf::from(env::var("APPDATA")?).join("FuelRelay");
    let name_path = folder.join("name.txt");
    let device = device::load(&folder, &relay.host)?;
    let tag = public_id(&device) % 1000;
    let mut saved_name = load_name(&name_path);
    let uploader = Uploader::start(relay.clone());
    let mut client = Client::new(uploader, device, solo, saved_name.clone());
    println!("Fuel Relay. Leave this open.");
    println!("In a team session it sends your iRacing name, user ID, team and fuel to");
    println!(
        "{}, where anyone with your team's link can see them.",
        relay.host
    );
    println!("Press Enter to open your team's page, or type c and Enter to copy its link.");
    println!();
    let typed = watch_input();

    let mut sim = Sim::new(MAP_NAME);
    let start = Instant::now();
    let mut checked = Duration::ZERO;
    let mut shown = String::new();
    let mut announced = None;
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
        // The new version opens a window, which must not get in the way of someone driving.
        let (every, free) = if client.is_outdated() {
            (UPDATE_SOON, !client.is_driving())
        } else {
            (UPDATE_EVERY, !sim_running)
        };
        if let Some(releases) = releases
            && free
            && now.saturating_sub(checked) >= every
        {
            if update(releases, &app, &mut only_copy)? {
                return Ok(());
            }
            checked = start.elapsed();
            shown.clear();
        }

        let typed = typed.try_iter().last();
        if let Some((team, key)) = client.team() {
            // Not the link itself, because people stream and share their screens.
            if announced.as_deref() != Some(key) {
                say(&format!("Online as {team}. Your number is #{tag:03}"));
                announced = Some(key.to_owned());
                shown.clear();
            }
            match typed.as_deref().map(str::trim) {
                Some("") => {
                    let name = saved_name.as_ref().map(|own| own.name.as_str());
                    let link = relay.team_link(key);
                    open_page(&name.map_or(link, |name| relay.own_link(key, name)));
                }
                Some("c" | "C") => {
                    say(match copy(&relay.team_link(key)) {
                        Ok(()) => "Link copied. Share it only with your team",
                        Err(_) => "The link couldn't be copied. Try again",
                    });
                    shown.clear();
                }
                _ => {}
            }
        }

        let status: String = client
            .status(now, sim_running)
            .chars()
            .filter(|c| !c.is_control())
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

/// Installs a newer version if there is one. After `true` it is running, so this one must end.
fn update(releases: &str, app: &Path, only_copy: &mut OnlyCopy) -> Result<bool, Box<dyn Error>> {
    // GitHub may be out of reach. That mustn't stop anyone from racing.
    let Ok(Some(version)) = update::newer(releases, Version::current()) else {
        return Ok(false);
    };
    say(&format!("Updating to {version}. A new window will open"));
    let installed = update::install(releases, version, app).and_then(|()| {
        only_copy.release();
        // Checked by `run`, so there are no spaces or quotes in them.
        let arguments: Vec<String> = env::args().skip(1).collect();
        update::restart(app, &arguments.join(" "))
    });
    let Err(error) = installed else {
        return Ok(true);
    };
    say(&format!("The update didn't work: {error}"));
    say(&format!("Get it from {releases}"));
    only_copy.release();
    *only_copy = OnlyCopy::claim()?;
    Ok(false)
}

/// Two copies would send everything twice. Windows frees the name when the program ends.
struct OnlyCopy(HANDLE);

impl OnlyCopy {
    fn claim() -> Result<Self, &'static str> {
        let name = wide("Local\\FuelRelayClient");
        // SAFETY: `name` ends in a zero and outlives the call.
        let (handle, taken) = unsafe {
            let handle = CreateMutexW(ptr::null(), 0, name.as_ptr());
            (handle, GetLastError() == ERROR_ALREADY_EXISTS)
        };
        let claim = Self(handle);
        if taken {
            return Err("Fuel Relay is already running");
        }
        Ok(claim)
    }

    /// Lets another copy start.
    fn release(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the handle is ours, and forgotten right after.
            unsafe { CloseHandle(self.0) };
            self.0 = ptr::null_mut();
        }
    }
}

impl Drop for OnlyCopy {
    fn drop(&mut self) {
        self.release();
    }
}

/// Prints a line that stays, over the status line.
fn say(text: &str) {
    println!("\r{text:<LINE_WIDTH$}");
}

fn watch_input() -> mpsc::Receiver<String> {
    let (sender, typed) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    typed
}

/// Hands the text to Windows' own `clip` tool.
fn copy(text: &str) -> Result<(), Box<dyn Error>> {
    let clip = PathBuf::from(env::var("SystemRoot")?).join("System32/clip.exe");
    let mut clip = Command::new(clip).stdin(Stdio::piped()).spawn()?;
    if let Some(mut input) = clip.stdin.take() {
        input.write_all(text.as_bytes())?;
    }
    clip.wait()?
        .success()
        .then_some(())
        .ok_or("clip failed".into())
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
