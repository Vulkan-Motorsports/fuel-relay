//! Who may connect, and how much one address or team may use. These are the limits that keep
//! one person from spoiling the relay for everyone.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr};

use sha2::{Digest, Sha256};

/// Teams one address can have online at once. Teammates may share a house, or go to a LAN event.
pub const TEAMS_PER_ADDRESS: usize = 3;
/// Drivers' clients one address can have connected at once.
pub const CLIENTS_PER_ADDRESS: usize = 8;
/// Messages and connections one address may use per UTC day. A driver who never leaves the car
/// needs about 3,000.
pub const DAILY_PER_ADDRESS: u32 = 8_000;
/// Laps saved per address and UTC day. Each is a database row. Laps of 30 seconds for 24 hours
/// need 2,880.
pub const DAILY_LAPS_PER_ADDRESS: u32 = 3_000;
/// A team that has sent no fuel for this long gives way when the relay is full.
pub const IDLE_MS: u64 = 15 * 60_000;

/// Hex digits in a team key.
pub const KEY_LEN: usize = 48;
/// Hex digits in a client's secret.
pub const DEVICE_LEN: usize = 64;

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_key(text: &str) -> bool {
    is_hex(text, KEY_LEN)
}

pub fn is_device(text: &str) -> bool {
    is_hex(text, DEVICE_LEN)
}

/// The number that stands for a client on the page. It doesn't reveal the client's secret, and
/// JavaScript can hold it exactly.
pub fn public_id(device: &str) -> i64 {
    let hash = Sha256::digest(device);
    let first = hash[..8].try_into().expect("8 bytes");
    (u64::from_be_bytes(first) >> 11) as i64
}

/// What counts as one address. An IPv6 connection usually comes with a whole /64 to choose from.
pub fn address(ip: &str) -> String {
    match ip.parse() {
        Ok(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let [a, b, c, d, ..] = v6.segments();
                format!("{}/64", Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
            }
        },
        _ => ip.to_owned(),
    }
}

/// A connected driver's client.
#[derive(Clone, Copy, Debug)]
pub struct Online<'a> {
    pub team: &'a str,
    pub address: &'a str,
    /// When it joined or last sent fuel, in Unix milliseconds.
    pub active_at: u64,
}

#[derive(Debug, PartialEq)]
pub enum Admission {
    Welcome,
    /// Welcome once this idle team is taken offline.
    Replace(String),
    Refuse(&'static str),
}

/// Whether a client from `address` may join `team`.
pub fn admit(
    team: &str,
    address: &str,
    online: &[Online],
    max_teams: usize,
    team_places: usize,
    now: u64,
) -> Admission {
    let here = || online.iter().filter(|one| one.address == address);
    if here().count() >= CLIENTS_PER_ADDRESS {
        return Admission::Refuse("Too many apps connected from this address");
    }
    let members = online.iter().filter(|one| one.team == team).count();
    if members >= team_places {
        return Admission::Refuse("Too many drivers connected");
    }
    let mine: HashSet<&str> = here().map(|one| one.team).collect();
    if !mine.contains(team) && mine.len() >= TEAMS_PER_ADDRESS {
        return Admission::Refuse("Too many teams from this address");
    }
    if members > 0 {
        return Admission::Welcome;
    }

    let mut teams: HashMap<&str, u64> = HashMap::new();
    for one in online {
        let active = teams.entry(one.team).or_default();
        *active = one.active_at.max(*active);
    }
    if teams.len() < max_teams {
        return Admission::Welcome;
    }
    // Someone trying the app out alone gives way to a real team at once.
    let solo = |team: &str| team.starts_with(SOLO_PREFIX);
    let idle = teams
        .into_iter()
        .filter(|(other, active)| {
            now.saturating_sub(*active) >= IDLE_MS || (solo(other) && !solo(team))
        })
        .min_by_key(|(other, active)| (!solo(other), *active));
    match idle {
        Some((other, _)) => Admission::Replace(other.to_owned()),
        None => Admission::Refuse("Too many teams online"),
    }
}

/// Starts the ID of a "team" that is one driver outside a team session.
pub const SOLO_PREFIX: &str = "solo-";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ipv6_network_is_one_address() {
        for (ip, expected) in [
            ("203.0.113.7", "203.0.113.7"),
            ("::ffff:203.0.113.7", "203.0.113.7"),
            ("2001:db8:1:2:aaaa::1", "2001:db8:1:2::/64"),
            ("2001:db8:1:2::ffff", "2001:db8:1:2::/64"),
            ("2001:db8:1:3::1", "2001:db8:1:3::/64"),
            ("", ""),
        ] {
            assert_eq!(address(ip), expected);
        }
    }

    #[test]
    fn keys_and_secrets_are_plain_hex() {
        assert!(is_key(&"0a".repeat(24)) && is_device(&"f9".repeat(32)));
        for bad in [
            "",
            "fuel-relay",
            &"0A".repeat(24),
            &"é".repeat(24),
            &"0a".repeat(25),
        ] {
            assert!(!is_key(bad), "{bad}");
        }
        let (one, other) = (public_id(&"0a".repeat(32)), public_id(&"0b".repeat(32)));
        assert_ne!(one, other);
        for id in [one, other] {
            assert!((0..1 << 53).contains(&id));
        }
    }

    const NOW: u64 = 100 * IDLE_MS;

    fn one<'a>(team: &'a str, address: &'a str, idle: u64) -> Online<'a> {
        Online {
            team,
            address,
            active_at: NOW - idle,
        }
    }

    fn ask(team: &str, address: &str, online: &[Online]) -> Admission {
        admit(team, address, online, 4, 16, NOW)
    }

    #[test]
    fn one_address_cant_take_every_place() {
        let online = [one("1", "a", 0), one("2", "a", 0), one("3", "a", 0)];
        assert!(matches!(ask("4", "a", &online), Admission::Refuse(_)));
        assert_eq!(ask("3", "a", &online), Admission::Welcome);
        assert_eq!(ask("4", "b", &online), Admission::Welcome);

        let crowd = [one("1", "a", 0); CLIENTS_PER_ADDRESS];
        assert!(matches!(ask("1", "a", &crowd), Admission::Refuse(_)));
        assert_eq!(ask("1", "b", &crowd), Admission::Welcome);
        let full = [one("1", "a", 0); 16];
        assert!(matches!(ask("1", "b", &full), Admission::Refuse(_)));
    }

    #[test]
    fn idle_and_solo_teams_give_way_only_when_the_relay_is_full() {
        let mut online = vec![
            one("1", "a", IDLE_MS),
            // One quiet client doesn't make the team idle.
            one("2", "b", 9 * IDLE_MS),
            one("2", "c", 0),
            one("3", "d", 2 * IDLE_MS),
        ];
        assert_eq!(ask("5", "z", &online), Admission::Welcome);
        online.push(one("4", "e", 0));
        assert_eq!(ask("5", "z", &online), Admission::Replace("3".into()));
        assert_eq!(ask("4", "z", &online), Admission::Welcome);

        let busy = [
            one("1", "a", 0),
            one("2", "b", 0),
            one("3", "c", 0),
            one("solo-7", "d", 0),
        ];
        assert_eq!(ask("5", "z", &busy), Admission::Replace("solo-7".into()));
        assert!(matches!(ask("solo-8", "z", &busy), Admission::Refuse(_)));
    }
}
