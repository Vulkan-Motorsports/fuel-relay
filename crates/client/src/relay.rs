//! Where the relay is.

use fuel_relay_core::protocol::encode_name;

/// Used unless `--relay` says otherwise. Release builds set `FUEL_RELAY_URL` to the public address.
pub const DEFAULT: &str = match option_env!("FUEL_RELAY_URL") {
    Some(address) => address,
    None => "http://localhost:8787",
};

#[derive(Clone, Debug, PartialEq)]
pub struct Relay {
    pub host: String,
    pub port: u16,
    pub tls: bool,
}

impl Relay {
    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let (tls, address) = if let Some(address) = text.strip_prefix("https://") {
            (true, address)
        } else if let Some(address) = text.strip_prefix("http://") {
            (false, address)
        } else {
            return Err("The address must start with https://");
        };
        let address = address.trim_end_matches('/');
        let (host, port) = match address.split_once(':') {
            Some((host, port)) => (host, port.parse().map_err(|_| "The port isn't a number")?),
            None => (address, if tls { 443 } else { 80 }),
        };
        let host_ok = |c: char| c.is_ascii_alphanumeric() || ".-".contains(c);
        if host.is_empty() || !host.chars().all(host_ok) {
            return Err("The address isn't valid");
        }
        // Without TLS anyone on the network could read the fuel.
        if !tls && !["localhost", "127.0.0.1"].contains(&host) {
            return Err("The address must start with https://");
        }
        Ok(Self {
            host: host.into(),
            port,
            tls,
        })
    }

    /// The link to a team's page, for anyone in the team.
    pub fn team_link(&self, key: &str) -> String {
        let (scheme, usual) = if self.tls {
            ("https", 443)
        } else {
            ("http", 80)
        };
        let port = if self.port == usual {
            String::new()
        } else {
            format!(":{}", self.port)
        };
        format!("{scheme}://{}{port}/#{key}", self.host)
    }

    /// The same link, with this driver's name filled in.
    pub fn own_link(&self, key: &str, name: &str) -> String {
        format!("{},{}", self.team_link(key), encode_name(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_checked_and_make_links() {
        let relay = Relay::parse("https://fuel.example.dev/").unwrap();
        assert_eq!((relay.port, relay.tls), (443, true));
        assert_eq!(relay.team_link("k"), "https://fuel.example.dev/#k");
        assert_eq!(
            relay.own_link("k", "Al"),
            "https://fuel.example.dev/#k,name.416c"
        );
        assert!(Relay::parse(DEFAULT).is_ok(), "{DEFAULT}");
        let local = Relay::parse("http://localhost:8787").unwrap();
        assert_eq!(local.team_link("k"), "http://localhost:8787/#k");
        for bad in [
            "",
            "fuel.example.dev",
            "http://fuel.example.dev",
            "https://fuel.example.dev/page",
            "https://fuel.example.dev:x",
            "https:///",
        ] {
            assert!(Relay::parse(bad).is_err(), "{bad}");
        }
    }
}
