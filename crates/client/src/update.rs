//! Replaces the app with the newest release.
//!
//! Everything comes over https from the repository that built this copy. A release counts only if a
//! GitHub runner published it and uploaded the app, so a file that a person adds by hand is refused.
//! That doesn't help against someone who can change the repository's workflow or push a tag.

use std::error::Error;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::{env, fmt, fs, io, ptr, thread};

use fuel_relay_core::protocol::hex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CREATE_NO_WINDOW, CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
};

/// Only release builds have this, so a copy someone built themselves never replaces itself.
pub const RELEASES: Option<&str> = option_env!("FUEL_RELAY_RELEASES");

const CHECK_WITHIN: Duration = Duration::from_secs(8);
const DOWNLOAD_WITHIN: Duration = Duration::from_secs(90);
/// The app is under 1 MB.
const MAX_BYTES: u64 = 20 << 20;
const APP: &str = "fuel-relay.exe";
/// Who GitHub says did what a workflow did. People's names can't contain brackets.
const RUNNER: &str = "github-actions[bot]";

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u32, u32, u32);

impl Version {
    pub fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("a plain version")
    }

    /// Only three plain numbers, so nothing else can end up in an address.
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('.').map(|part| {
            let plain = part.bytes().all(|byte| byte.is_ascii_digit());
            part.parse().ok().filter(|_| plain)
        });
        let version = Self(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// `None` if this is the newest version.
pub fn newer(releases: &str, current: Version) -> Result<Option<Version>> {
    let answer = agent(releases, CHECK_WITHIN, 0)
        .get(format!("{releases}/latest"))
        .call()?;
    let link = answer.headers().get("location").ok_or("no release found")?;
    let (_, tag) = link.to_str()?.rsplit_once("/tag/v").ok_or("no release")?;
    let latest = Version::parse(tag).ok_or("unknown version")?;
    Ok((latest > current).then_some(latest))
}

/// Downloads a version and puts it in place of `app`, which may be running.
pub fn install(releases: &str, version: Version, app: &Path) -> Result<()> {
    let bytes = download(releases, version)?;
    let new = app.with_extension("new");
    fs::write(&new, bytes)?;
    let placed = check(&new, version).and_then(|()| swap(app, &new));
    if placed.is_err() {
        let _ = fs::remove_file(new);
    }
    placed
}

/// Starts the installed version in a window of its own. Puts the old one back if that fails.
pub fn restart(app: &Path, arguments: &str) -> Result<()> {
    let started = start(app, arguments);
    if started.is_err() {
        fs::rename(old(app), app)?;
    }
    Ok(started?)
}

/// Rust's own `Command` would hand over this window's input and output, so the new window would
/// stay empty.
fn start(app: &Path, arguments: &str) -> io::Result<()> {
    let wide = |text: &OsStr| text.encode_wide().chain([0]).collect::<Vec<u16>>();
    let mut line = OsStr::new("\"").to_owned();
    line.push(app);
    line.push("\" ");
    line.push(arguments);
    let (app, mut line) = (wide(app.as_os_str()), wide(&line));
    // SAFETY: both strings end in a zero and outlive the call, the line may be written to, and all
    // zeros is a valid value for both structures. The handles are ours to close.
    unsafe {
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..std::mem::zeroed()
        };
        let mut process: PROCESS_INFORMATION = std::mem::zeroed();
        let started = CreateProcessW(
            app.as_ptr(),
            line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_NEW_CONSOLE,
            ptr::null(),
            ptr::null(),
            &startup,
            &mut process,
        );
        if started == 0 {
            return Err(io::Error::last_os_error());
        }
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    }
    Ok(())
}

/// Removes what the last update left. The old version may need a moment to finish closing.
pub fn tidy(app: &Path) {
    let old = old(app);
    for _ in 0..20 {
        if !old.exists() || fs::remove_file(&old).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn agent(releases: &str, within: Duration, redirects: u32) -> Agent {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(RootCerts::PlatformVerifier)
        .build();
    Agent::config_builder()
        // Redirects can't leave https either. Only the tests use a plain address.
        .https_only(!releases.starts_with("http://127.0.0.1:"))
        .tls_config(tls)
        .timeout_global(Some(within))
        .max_redirects(redirects)
        .user_agent(concat!("fuel-relay/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

fn download(releases: &str, version: Version) -> Result<Vec<u8>> {
    let agent = agent(releases, DOWNLOAD_WITHIN, 5);
    let get = |address: &str, limit| {
        let mut answer = agent.get(address).call()?;
        answer.body_mut().with_config().limit(limit).read_to_vec()
    };
    let release = get(&details(releases, version), 1 << 20)?;
    let expected = made_by_runner(&serde_json::from_slice(&release)?)?;
    let bytes = get(&format!("{releases}/download/v{version}/{APP}"), MAX_BYTES)?;
    if expected != format!("sha256:{}", hex(&Sha256::digest(&bytes))) {
        return Err("the download is damaged".into());
    }
    Ok(bytes)
}

/// Where GitHub describes a release.
fn details(releases: &str, version: Version) -> String {
    let api = releases.replacen("https://github.com/", "https://api.github.com/repos/", 1);
    format!("{api}/tags/v{version}")
}

/// The app's fingerprint, if a runner published the release and uploaded the app.
fn made_by_runner(release: &Value) -> Result<String> {
    let runner = |who: &Value| who["login"] == RUNNER && who["type"] == "Bot";
    let assets = release["assets"].as_array().ok_or("no files")?;
    let app = assets
        .iter()
        .find(|asset| asset["name"] == APP)
        .ok_or("the app is missing")?;
    if !runner(&release["author"]) || !runner(&app["uploader"]) {
        return Err("it wasn't built by GitHub".into());
    }
    let digest = app["digest"].as_str().ok_or("no fingerprint")?;
    Ok(digest.to_owned())
}

/// Makes sure the new version runs on this PC, and really is that version. Otherwise it could
/// update itself for ever.
fn check(new: &Path, version: Version) -> Result<()> {
    let answer = Command::new(new)
        .arg("--version")
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    if answer.stdout.trim_ascii() != version.to_string().as_bytes() {
        return Err("the new version doesn't start".into());
    }
    Ok(())
}

/// Windows lets a running program's file be renamed, but not replaced.
fn swap(app: &Path, new: &Path) -> Result<()> {
    let old = old(app);
    if old.exists() {
        fs::remove_file(&old)?;
    }
    fs::rename(app, &old)?;
    if let Err(error) = fs::rename(new, app) {
        fs::rename(old, app)?;
        return Err(error.into());
    }
    Ok(())
}

fn old(app: &Path) -> PathBuf {
    app.with_extension(OsStr::new("old"))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    use super::*;

    const FILE: &[u8] = b"a new app";

    /// Stands in for GitHub: a release `tag`, and a fingerprint for `checked`.
    fn github(tag: &'static str, checked: &'static [u8]) -> String {
        github_with(tag, checked, RUNNER, RUNNER)
    }

    fn github_with(
        tag: &'static str,
        checked: &'static [u8],
        author: &'static str,
        uploader: &'static str,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let releases = format!("http://{}/releases", listener.local_addr().unwrap());
        let link = format!("{releases}/tag/{tag}");
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let asked = lines.next().unwrap().unwrap();
                while !lines.next().unwrap().unwrap().is_empty() {}
                let path = asked.split(' ').nth(1).unwrap();
                let (status, body) = match path {
                    "/releases/latest" => ("302 Found", vec![]),
                    "/releases/download/v9.0.0/fuel-relay.exe" => ("200 OK", FILE.to_vec()),
                    "/releases/tags/v9.0.0" => {
                        let person = |login: &str| {
                            let kind = if login == RUNNER { "Bot" } else { "User" };
                            serde_json::json!({ "login": login, "type": kind })
                        };
                        let release = serde_json::json!({
                            "author": person(author),
                            "assets": [{
                                "name": APP,
                                "uploader": person(uploader),
                                "digest": format!("sha256:{}", hex(&Sha256::digest(checked))),
                            }],
                        });
                        ("200 OK", release.to_string().into())
                    }
                    _ => ("404 Not Found", vec![]),
                };
                let length = body.len();
                let head = format!(
                    "HTTP/1.1 {status}\r\nLocation: {link}\r\nContent-Length: {length}\r\n\
                     Connection: close\r\n\r\n"
                );
                stream.write_all(head.as_bytes()).unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        releases
    }

    #[test]
    fn only_a_newer_plain_version_counts() {
        let current = Version(1, 9, 0);
        for (tag, expected) in [
            ("v1.10.0", Some(Version(1, 10, 0))),
            ("v1.9.0", None),
            ("v1.8.12", None),
        ] {
            assert_eq!(newer(&github(tag, FILE), current).unwrap(), expected);
        }
        for tag in ["v2.0", "v2.0.0-beta", "v2.0.0/../x", "v+2.0.0", "2.0.0"] {
            assert!(newer(&github(tag, FILE), current).is_err(), "{tag}");
        }
    }

    #[test]
    fn a_damaged_or_missing_download_is_refused() {
        let version = Version(9, 0, 0);
        assert_eq!(download(&github("v9.0.0", FILE), version).unwrap(), FILE);
        assert!(download(&github("v9.0.0", b"something else"), version).is_err());
        assert!(download(&github("v9.0.1", FILE), Version(9, 0, 1)).is_err());
    }

    #[test]
    fn a_file_added_by_a_person_is_refused() {
        for (author, uploader) in [("owner", RUNNER), (RUNNER, "owner"), ("owner", "owner")] {
            let releases = github_with("v9.0.0", FILE, author, uploader);
            let error = download(&releases, Version(9, 0, 0)).unwrap_err();
            assert_eq!(error.to_string(), "it wasn't built by GitHub");
        }
        assert_eq!(
            details("https://github.com/team/app/releases", Version(1, 2, 3)),
            "https://api.github.com/repos/team/app/releases/tags/v1.2.3"
        );
    }

    #[test]
    fn a_download_that_doesnt_run_leaves_the_app_alone() {
        let folder = env::temp_dir().join(format!("fuel-relay-update-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let app = folder.join("fuel-relay.exe");
        fs::write(&app, "the old app").unwrap();
        install(&github("v9.0.0", FILE), Version(9, 0, 0), &app).unwrap_err();
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);

        let new = folder.join("fuel-relay.new");
        fs::write(&new, FILE).unwrap();
        swap(&app, &new).unwrap();
        assert_eq!(fs::read(&app).unwrap(), FILE);
        // This one doesn't start, so the old app comes back.
        restart(&app, "").unwrap_err();
        assert_eq!(fs::read(&app).unwrap(), b"the old app");
        fs::remove_dir_all(folder).unwrap();
    }
}
