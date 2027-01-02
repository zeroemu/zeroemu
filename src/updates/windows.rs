//! Windows locks a running executable. Have PowerShell verify and stage the
//! release before we quit, then wait for this process before swapping files.
use super::*;
use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

pub(super) fn install(update: &Update) -> io::Result<()> {
    let root = std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("missing SystemRoot"))?;
    let ps = PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut helper = Command::new(ps)
        .args(["-NoProfile", "-NonInteractive", "-Command", include_str!("install.ps1")])
        .env_remove("PSModulePath")
        .env("ZEROEMU_UPDATE_PARENT", std::process::id().to_string())
        .env("ZEROEMU_UPDATE_APP", std::env::current_exe()?)
        .env("ZEROEMU_UPDATE_ZIP", &update.path)
        .env("ZEROEMU_UPDATE_HASH", &update.sha256)
        .env("ZEROEMU_UPDATE_VERSION", &update.version)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let mut response = String::new();
    BufReader::new(helper.stdout.take().unwrap()).read_line(&mut response)?;
    if response.trim() != "ready" {
        let _ = helper.wait();
        return Err(io::Error::other(if response.trim().is_empty() {
            "Windows could not prepare the update."
        } else {
            response.trim()
        }));
    }
    Ok(())
}
