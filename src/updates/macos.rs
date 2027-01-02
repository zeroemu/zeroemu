//! Keep the original bundle until LaunchServices accepts the new one.
use super::*;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;

fn swap(a: &Path, b: &Path) -> io::Result<()> {
    let a = CString::new(a.as_os_str().as_bytes())?;
    let b = CString::new(b.as_os_str().as_bytes())?;
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn install(update: &Update, bundle: &Path, launch: impl FnOnce(&Path) -> Result<(), String>) -> io::Result<()> {
    let parent = bundle.parent().ok_or_else(|| io::Error::other("Invalid app location"))?;
    let stage = tempfile::Builder::new().prefix(".zeroemu-").tempdir_in(parent)?;
    let zip = stage.path().join("update.zip");
    let mut bytes = Vec::new();
    fs::File::open(&update.path)?.take(ZIP_LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > ZIP_LIMIT || format!("{:x}", Sha256::digest(&bytes)) != update.sha256 {
        return Err(io::Error::other("The downloaded update failed its SHA-256 check."));
    }
    // Extract only the bytes we verified, even if the cached file changes.
    fs::write(&zip, bytes)?;
    let app = stage.path().join("zeroemu.app");
    if !Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&zip)
        .arg(stage.path())
        .status()?
        .success()
        || !app.symlink_metadata()?.is_dir()
        || !Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(&app)
            .status()?
            .success()
    {
        return Err(io::Error::other("The downloaded app could not be verified."));
    }
    let plist = app.join("Contents/Info.plist");
    for (key, expected) in [
        ("CFBundleIdentifier", "io.github.zeroemu"),
        ("CFBundleShortVersionString", &update.version),
    ] {
        let value = Command::new("/usr/libexec/PlistBuddy")
            .args(["-c", &format!("Print :{key}")])
            .arg(&plist)
            .output()?;
        if !value.status.success() || String::from_utf8_lossy(&value.stdout).trim() != expected {
            return Err(io::Error::other(format!("Unexpected {key} in the downloaded app.")));
        }
    }
    let entitlements = Command::new("/usr/bin/codesign")
        .args(["-d", "--entitlements", "-"])
        .arg(&app)
        .output()?;
    if !entitlements.status.success() || !String::from_utf8_lossy(&entitlements.stdout).contains("com.apple.security.hypervisor")
    {
        return Err(io::Error::other("The downloaded app lacks the hypervisor entitlement."));
    }
    swap(bundle, &app)?;
    if let Err(e) = launch(bundle) {
        if swap(bundle, &app).is_err() {
            let backup = stage.keep();
            return Err(io::Error::other(format!("{e}. The original app is in {}", backup.display())));
        }
        return Err(io::Error::other(e));
    }
    let _ = fs::remove_file(&update.path);
    Ok(())
}
