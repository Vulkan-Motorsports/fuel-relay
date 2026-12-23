//! The team link: `https://<address>/#<team key>`.

use std::path::Path;
use std::{fs, io};

pub const APP_SCHEME: &str = "fuel-relay:";

#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub key: String,
}

impl Link {
    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let text = text.trim();
        // The page's button opens the app with the link behind the app's own scheme.
        let text = text.strip_prefix(APP_SCHEME).unwrap_or(text);
        let (tls, rest) = if let Some(rest) = text.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = text.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err("The link must start with https://");
        };
        let (address, key) = rest.split_once('#').ok_or("The link has no key after #")?;
        let address = address.trim_end_matches('/');
        let (host, port) = match address.split_once(':') {
            Some((host, port)) => (host, port.parse().map_err(|_| "The port isn't a number")?),
            None => (address, if tls { 443 } else { 80 }),
        };
        let host_ok = |c: char| c.is_ascii_alphanumeric() || ".-".contains(c);
        if host.is_empty() || !host.chars().all(host_ok) {
            return Err("The link's address isn't valid");
        }
        // Without TLS anyone on the network could read the key.
        if !tls && !["localhost", "127.0.0.1"].contains(&host) {
            return Err("The link must start with https://");
        }
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err("The link needs exactly one key after #");
        }
        Ok(Self {
            host: host.into(),
            port,
            tls,
            key: key.into(),
        })
    }

    pub fn load(path: &Path) -> Option<Self> {
        Self::parse(&fs::read_to_string(path).ok()?).ok()
    }

    /// Swaps the file in whole, because a running copy may be reading it.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        let scheme = if self.tls { "https" } else { "http" };
        let text = format!("{scheme}://{}:{}/#{}", self.host, self.port, self.key);
        let new = path.with_extension("new");
        fs::write(&new, text)?;
        fs::rename(new, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_checked() {
        let link = Link::parse(" https://fuel.example.dev/#abc-123\n").unwrap();
        assert_eq!((link.host.as_str(), link.port), ("fuel.example.dev", 443));
        assert_eq!((link.key.as_str(), link.tls), ("abc-123", true));
        assert_eq!(Link::parse("http://localhost:8787/#k").unwrap().port, 8787);
        assert_eq!(
            Link::parse("fuel-relay:https://fuel.example.dev/#abc-123").unwrap(),
            link
        );
        for bad in [
            "fuel-relay:",
            "fuel-relay:http://fuel.example.dev/#k",
            "",
            "fuel.example.dev/#k",
            "http://fuel.example.dev/#k",
            "https://fuel.example.dev/",
            "https://fuel.example.dev/#",
            "https://fuel.example.dev/#a,b",
            "https://fuel.example.dev/page#k",
            "https:///#k",
        ] {
            assert!(Link::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_saved_link_comes_back_the_same() {
        let folder = std::env::temp_dir().join(format!("fuel-relay-test-{}", std::process::id()));
        let path = folder.join("team-link.txt");
        assert_eq!(Link::load(&path), None);
        for text in ["https://fuel.example.dev/#a", "http://localhost:8787/#b"] {
            let link = Link::parse(text).unwrap();
            link.save(&path).unwrap();
            assert_eq!(Link::load(&path), Some(link));
        }
        fs::remove_dir_all(folder).unwrap();
    }
}
