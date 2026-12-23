//! Tells Windows to open this program for `fuel-relay:` addresses, so the page can hand it the
//! team link. Applies to the current user only and needs no admin rights.

use std::{env, io};

use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};

const CLASS: &str = r"Software\Classes\fuel-relay";

/// Done on every start, so it still works after the program is moved.
pub fn register() -> io::Result<()> {
    let program = env::current_exe()?;
    let command = format!("\"{}\" \"%1\"", program.display());
    set(CLASS, "", "URL:Fuel Relay")?;
    set(CLASS, "URL Protocol", "")?;
    set(&format!(r"{CLASS}\shell\open\command"), "", &command)
}

fn set(key: &str, name: &str, value: &str) -> io::Result<()> {
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
    let (key, name, value) = (wide(key), wide(name), wide(value));
    // SAFETY: every string ends in a zero and outlives the call, and the size is the value's
    // size in bytes.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            REG_SZ,
            value.as_ptr().cast(),
            size_of_val(value.as_slice()) as u32,
        )
    };
    match status {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error as i32)),
    }
}
