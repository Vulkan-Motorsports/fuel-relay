//! The driver link: `https://<address>/#<driver key>`.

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
        for bad in [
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
}
