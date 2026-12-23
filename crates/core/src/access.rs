//! Team keys. The Worker knows only their hashes.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// One entry in the Worker's `TEAMS` secret.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Team {
    pub id: String,
    pub name: String,
    /// Hash of the key that lets a client send this team's data.
    pub publish: String,
    /// Hash of the key that lets someone watch this team.
    pub view: String,
}

impl Team {
    pub fn can_publish(&self, key: &str) -> bool {
        self.publish == hash_key(key)
    }

    /// The publish key can also watch, so a driver needs only one key.
    pub fn can_watch(&self, key: &str) -> bool {
        let hash = hash_key(key);
        self.view == hash || self.publish == hash
    }
}

/// Keys are long and random, so a plain hash is enough.
pub fn hash_key(key: &str) -> String {
    Sha256::digest(key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_grant_only_their_own_access() {
        let team = Team {
            id: "a".into(),
            name: "A".into(),
            publish: hash_key("p"),
            view: hash_key("v"),
        };
        assert!(team.can_publish("p") && team.can_watch("p") && team.can_watch("v"));
        assert!(!team.can_publish("v") && !team.can_watch("x"));
        assert_eq!(
            hash_key("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
