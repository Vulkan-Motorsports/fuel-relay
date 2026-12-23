//! Runs a build command so that the result doesn't contain this PC's folder names, which usually
//! include the user's name: `private-build <command> [arguments]`
//!
//! Rust puts source file paths into its error messages. This swaps the start of each path.

use std::path::Path;
use std::process::{Command, ExitCode};
use std::{env, io};

fn main() -> io::Result<ExitCode> {
    let mut arguments = env::args_os().skip(1);
    let Some(program) = arguments.next() else {
        eprintln!("usage: private-build <command> [arguments]");
        return Ok(ExitCode::FAILURE);
    };

    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // Without the `\\?\` that Windows adds, because the compiler doesn't use it.
    let repo = repo.canonicalize()?.display().to_string();
    let mut flags = vec![remap(repo.trim_start_matches(r"\\?\"), "fuel-relay")];
    // Later flags win, so the more specific cargo folder comes after the home folder.
    for (variable, name) in [
        ("USERPROFILE", "home"),
        ("HOME", "home"),
        ("CARGO_HOME", "cargo"),
    ] {
        if let Ok(folder) = env::var(variable) {
            flags.push(remap(&folder, name));
        }
    }

    // Only the app is built with plain cargo. This lets it run on PCs without Microsoft's C++ runtime.
    if program == "cargo" {
        flags.push("-Ctarget-feature=+crt-static".into());
    }

    let mut command = Command::new(program);
    command
        .args(arguments)
        .env("CARGO_ENCODED_RUSTFLAGS", flags.join("\u{1f}"));
    // These describe this tool, not what is being built.
    for (name, _) in env::vars_os() {
        let text = name.to_string_lossy();
        if text.starts_with("CARGO_PKG_") || text.starts_with("CARGO_MANIFEST_") {
            command.env_remove(&name);
        }
    }
    let ok = command.status()?.success();
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn remap(folder: &str, name: &str) -> String {
    format!("--remap-path-prefix={folder}={name}")
}
