//! Creates a team's keys: `cargo run --bin add-team -- <id> <name>`
//!
//! Prints both keys once and adds their hashes to `crates/worker/secrets.json`, which
//! `npm run deploy` uploads as the Worker's `TEAMS` secret.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;
use std::{env, fs};

use fuel_relay_core::access::{Team, hash_key};

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let [id, name] = args.as_slice() else {
        return Err("usage: add-team <id> <name>".into());
    };
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../worker/secrets.json");
    let mut secrets: BTreeMap<String, String> = if path.exists() {
        serde_json::from_str(&fs::read_to_string(&path)?)?
    } else {
        BTreeMap::new()
    };
    let mut teams: Vec<Team> = match secrets.get("TEAMS") {
        Some(teams) => serde_json::from_str(teams)?,
        None => Vec::new(),
    };
    if teams.iter().any(|team| team.id == *id) {
        return Err(format!("team '{id}' already exists").into());
    }

    let (publish, view) = (new_key()?, new_key()?);
    teams.push(Team {
        id: id.clone(),
        name: name.clone(),
        publish: hash_key(&publish),
        view: hash_key(&view),
    });
    secrets.insert("TEAMS".into(), serde_json::to_string(&teams)?);
    fs::write(&path, serde_json::to_string_pretty(&secrets)?)?;

    println!("{name}\n  driver key: {publish}\n  viewer key: {view}");
    println!("Save these now. Only their hashes are stored.");
    Ok(())
}

fn new_key() -> Result<String, Box<dyn Error>> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
