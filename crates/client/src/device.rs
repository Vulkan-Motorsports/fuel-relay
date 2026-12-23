//! This app's own secret for a relay. It is made on first use, and shows the relay that a new
//! connection comes from the same app as before.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

use fuel_relay_core::access::{DEVICE_LEN, is_device};
use fuel_relay_core::protocol::hex;

pub fn new_secret() -> io::Result<String> {
    let mut bytes = [0; DEVICE_LEN / 2];
    getrandom::fill(&mut bytes).map_err(io::Error::other)?;
    Ok(hex(&bytes))
}

/// Each relay gets its own, so one relay's owner can't use it to pose as this app on another.
pub fn load(folder: &Path, host: &str) -> io::Result<String> {
    let path = folder.join(format!("device-{host}.txt"));
    if let Ok(saved) = fs::read_to_string(&path) {
        let saved = saved.trim();
        if is_device(saved) {
            return Ok(saved.to_owned());
        }
    }
    let secret = new_secret()?;
    fs::create_dir_all(folder)?;
    File::create(path)?.write_all(secret.as_bytes())?;
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_secret_is_kept_for_each_relay_and_replaced_if_damaged() {
        let folder = std::env::temp_dir().join(format!("fuel-relay-test-{}", std::process::id()));
        let first = load(&folder, "one.example").unwrap();
        assert!(is_device(&first));
        assert_eq!(load(&folder, "one.example").unwrap(), first);
        assert_ne!(load(&folder, "two.example").unwrap(), first);
        fs::write(folder.join("device-one.example.txt"), "damaged").unwrap();
        let second = load(&folder, "one.example").unwrap();
        assert!(is_device(&second) && second != first);
        fs::remove_dir_all(folder).unwrap();
    }
}
