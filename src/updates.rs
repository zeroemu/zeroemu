//! The device list offers verified desktop releases and applies deferred updates at startup.
//! A closed list must not lose the notification if a download finishes later.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const ZIP_LIMIT: u64 = 64 << 20;
const DAY: Duration = Duration::from_secs(24 * 3600);
const RELEASES: &str = "https://api.github.com/repos/zeroemu/zeroemu/releases?per_page=100";
const MAC: &str = "aarch64-apple-darwin.app.zip";
const WINDOWS: &str = "x86_64-pc-windows.zip";
const SUFFIX: &str = if cfg!(windows) { WINDOWS } else { MAC };

struct Update {
    version: String,
    path: PathBuf,
    sha256: String,
}

pub enum Outcome {
    Continue,
    Restart,
    Waiting,
}

pub const PROMPT: &str = "Update Now restarts zeroemu. Choose Later to install automatically the next time you open zeroemu. Your devices and their data will be kept.";

#[derive(Default)]
pub struct Updates {
    list: Option<crate::app::ListLock>,
    next: Option<Instant>,
    deferred: bool,
    pending: Option<JoinHandle<Option<Update>>>,
}

impl Updates {
    pub fn new(lock: crate::app::ListLock) -> Self {
        Self {
            list: Some(lock),
            ..Self::default()
        }
    }

    pub fn list_closed(self) {
        if let Some(lock) = self.list {
            crate::app::list_closed(lock);
        }
    }

    /// Called between events, outside modal dialogs. Only the device list owns one.
    pub fn poll(&mut self, ask: impl FnOnce(&str) -> Option<bool>) -> io::Result<Outcome> {
        if self.deferred || (self.pending.is_none() && self.next.is_some_and(|next| Instant::now() < next)) {
            return Ok(Outcome::Continue);
        }
        if crate::gpu::in_background() || std::env::var_os("ZEROEMU_LIST_FIFO").is_some() {
            return Ok(Outcome::Continue);
        }
        let Some((data, _)) = crate::data_dirs() else {
            return Ok(Outcome::Continue);
        };
        let dir = data.join("Updates");
        let receipt = || std::env::current_exe().map(|p| receipt_path(&dir, &p));
        // Only the first turn of this list may act on a previous Later choice.
        if self.next.is_none() {
            self.next = Some(Instant::now());
            let receipt = receipt()?;
            if receipt.exists() && !dir.join("disabled").exists() {
                if let Some(update) = deferred_update(&receipt, env!("CARGO_PKG_VERSION"))? {
                    self.deferred = true;
                    if devices_running() {
                        return Ok(Outcome::Continue);
                    }
                    // Consume before relaunch, even if installation fails, to avoid a loop.
                    fs::remove_file(&receipt)?;
                    update.install(&mut self.list)?;
                    return Ok(Outcome::Restart);
                }
                fs::remove_file(receipt)?;
            }
        }
        let Some(update) = self.download(&dir) else {
            return Ok(Outcome::Continue);
        };
        let Some(now) = ask(&update.version) else {
            return Ok(Outcome::Continue);
        };
        if now && !devices_running() {
            update.install(&mut self.list)?;
            return Ok(Outcome::Restart);
        }
        update.defer(&receipt()?)?;
        self.deferred = true;
        Ok(if now { Outcome::Waiting } else { Outcome::Continue })
    }

    fn download(&mut self, dir: &Path) -> Option<Update> {
        if let Some(job) = &self.pending {
            if !job.is_finished() {
                return None;
            }
            return self.pending.take()?.join().ok().flatten();
        }
        let dir = dir.to_owned();
        // The on-disk stamp limits successful checks to once a day. Revisit
        // it sooner so an offline launch doesn't cost a whole day.
        self.next = Some(Instant::now() + Duration::from_secs(3600));
        let job = std::thread::Builder::new().name("updates".into()).spawn(move || {
            check(&dir, env!("CARGO_PKG_VERSION"), SUFFIX, fetch).unwrap_or_else(|e| {
                eprintln!("zeroemu update check: {e}");
                None
            })
        });
        match job {
            Ok(job) => self.pending = Some(job),
            Err(e) => eprintln!("zeroemu update thread: {e}"),
        }
        None
    }
}

fn devices_running() -> bool {
    crate::devices::Store::open().is_some_and(|s| {
        s.list()
            .iter()
            .any(|d| crate::app::starting().has(&d.id) || d.running().is_some())
    })
}

// Several copies can share application data. A choice in one must never upgrade
// another. Neither the installation path nor a command is read from disk.
fn receipt_path(dir: &Path, exe: &Path) -> PathBuf {
    let key = Sha256::digest(exe.as_os_str().as_encoded_bytes());
    dir.join(format!("pending-{key:x}.json"))
}

fn deferred_update(receipt: &Path, current: &str) -> io::Result<Option<Update>> {
    let Ok(data) = serde_json::from_slice::<Value>(&fs::read(receipt)?) else {
        return Ok(None);
    };
    let tag = data["version"].as_str().unwrap_or_default();
    let digest = data["sha256"].as_str().unwrap_or_default();
    if version(tag).is_none() || version(tag) <= version(current) || !valid_digest(digest) {
        return Ok(None);
    }
    Ok(Some(Update {
        version: tag.to_owned(),
        path: receipt.with_file_name(format!("zeroemu-{tag}-{SUFFIX}")),
        sha256: digest.to_owned(),
    }))
}

fn valid_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Update {
    fn defer(&self, receipt: &Path) -> io::Result<()> {
        let data = serde_json::json!({"version": self.version, "sha256": self.sha256});
        let mut file = tempfile::NamedTempFile::new_in(receipt.parent().unwrap())?;
        file.write_all(data.to_string().as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(receipt)?;
        Ok(())
    }

    fn install(&self, list: &mut Option<crate::app::ListLock>) -> io::Result<()> {
        #[cfg(target_os = "macos")]
        {
            let bundle = crate::app::bundle().ok_or_else(|| io::Error::other("Open zeroemu.app to install the update."))?;
            macos::install(self, &bundle, |updated| {
                // The relaunched process needs the list lock straight away.
                drop(list.take());
                let result = crate::app::open_bundle(updated, &[]);
                if result.is_err() {
                    *list = crate::app::hold_list().ok();
                }
                result
            })
        }
        #[cfg(windows)]
        {
            windows::install(self)?;
            // Let the replacement process handle any pending New Device request.
            drop(list.take());
            Ok(())
        }
    }
}

fn version(s: &str) -> Option<[u64; 3]> {
    let mut parts = s.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let part = parts.next()?;
        if !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some(numbers)
}

fn check(dir: &Path, current: &str, suffix: &str, get: impl Fn(&str) -> io::Result<Vec<u8>>) -> io::Result<Option<Update>> {
    let stamp = dir.join("checked");
    if dir.join("disabled").exists()
        || fs::metadata(&stamp)
            .and_then(|m| m.modified()?.elapsed().map_err(io::Error::other))
            .is_ok_and(|age| age < DAY)
    {
        return Ok(None);
    }
    let current = version(current).ok_or_else(|| io::Error::other("invalid local version"))?;
    let releases: Vec<Value> = serde_json::from_slice(&get(RELEASES)?)?;
    // Previews are published releases too. Never downgrade to an older tag,
    // even if it was published more recently.
    let newest = releases
        .iter()
        .filter_map(|r| {
            if r["draft"] != false {
                return None;
            }
            let published = r["published_at"].as_str()?;
            let tag = r["tag_name"].as_str()?.strip_prefix('v')?;
            let number = version(tag)?;
            let name = format!("zeroemu-{tag}-{suffix}");
            let asset = r["assets"].as_array()?.iter().find(|a| a["name"] == name)?;
            Some((published, number, tag, name, asset))
        })
        .filter(|(_, n, ..)| *n > current)
        .max_by_key(|r| r.0);

    fs::create_dir_all(dir)?;
    let Some((_, _, tag, name, asset)) = newest else {
        fs::write(stamp, b"")?;
        return Ok(None);
    };
    let expected = asset["digest"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| valid_digest(s))
        .ok_or_else(|| io::Error::other("missing or invalid release SHA-256"))?;
    let path = dir.join(&name);
    let verified = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes)) == expected;
    let cached = path.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() <= ZIP_LIMIT)
        && fs::read(&path).is_ok_and(|bytes| verified(&bytes));
    if !cached {
        let bytes = get(&format!("https://github.com/zeroemu/zeroemu/releases/download/v{tag}/{name}"))?;
        if !verified(&bytes) {
            return Err(io::Error::other("download SHA-256 mismatch"));
        }
        let partial = dir.join(format!("{name}.{}.part", std::process::id()));
        let mut file = fs::File::create_new(&partial)?;
        let written = file.write_all(&bytes);
        drop(file);
        let result = written.and_then(|()| fs::rename(&partial, &path));
        if result.is_err() {
            let _ = fs::remove_file(&partial);
        }
        result?;
    }
    Ok(Some(Update {
        version: tag.to_string(),
        sha256: expected.to_owned(),
        path,
    }))
}

fn fetch(url: &str) -> io::Result<Vec<u8>> {
    #[cfg(windows)]
    let mut curl = {
        use std::os::windows::process::CommandExt;
        let root = std::env::var_os("SystemRoot").ok_or_else(|| io::Error::other("missing SystemRoot"))?;
        let mut cmd = Command::new(PathBuf::from(root).join("System32").join("curl.exe"));
        cmd.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        cmd
    };
    #[cfg(target_os = "macos")]
    let mut curl = Command::new("/usr/bin/curl");

    let limit = if url == RELEASES { 8 << 20 } else { ZIP_LIMIT };
    let mut child = curl
        .args([
            "-qfsSL",
            "--proto",
            "=https",
            "--connect-timeout",
            "10",
            "--max-time",
            "120",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut bytes = Vec::new();
    let read = child.stdout.take().unwrap().take(limit + 1).read_to_end(&mut bytes);
    let status = child.wait()?;
    read?;
    if bytes.len() as u64 > limit || !status.success() {
        return Err(io::Error::other(format!(
            "download failed or exceeded the size limit ({status})"
        )));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "zeroemu-update-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn release(tag: &str, suffix: &str, date: &str) -> Value {
        json!({
            "tag_name": format!("v{tag}"), "published_at": date, "draft": false, "prerelease": true,
            "assets": [{"name": format!("zeroemu-{tag}-{suffix}"), "digest": format!("sha256:{:x}", Sha256::digest(b"zip"))}]
        })
    }

    #[test]
    fn newer_preview_is_cached_and_later_is_specific_to_one_installation() {
        let dir = Temp::new();
        let mut draft = release("2.0.0", MAC, "2027-04-01");
        draft["draft"] = json!(true);
        let releases = json!([
            release("0.9.0", MAC, "2027-01-01"),
            release("1.0.0", WINDOWS, "2027-03-01"),
            release("0.10.0", MAC, "2027-02-01"),
            draft,
            release("../1.0.0", MAC, "2027-05-01")
        ])
        .to_string();
        let update = check(&dir.0, "0.9.0", MAC, |url| {
            if url == RELEASES {
                return Ok(releases.as_bytes().to_vec());
            }
            assert_eq!(
                url,
                "https://github.com/zeroemu/zeroemu/releases/download/v0.10.0/zeroemu-0.10.0-aarch64-apple-darwin.app.zip"
            );
            Ok(b"zip".to_vec())
        })
        .unwrap()
        .unwrap();
        assert_eq!(update.version, "0.10.0");
        assert_eq!(fs::read(update.path).unwrap(), b"zip");
        let cached = check(&dir.0, "0.9.0", MAC, |url| {
            assert_eq!(url, RELEASES);
            Ok(releases.as_bytes().to_vec())
        })
        .unwrap()
        .unwrap();
        let receipt = receipt_path(&dir.0, Path::new("one"));
        cached.defer(&receipt).unwrap();
        assert!(!receipt_path(&dir.0, Path::new("two")).exists());
        let queued = deferred_update(&receipt, "0.9.0").unwrap().unwrap();
        assert_eq!(queued.version, cached.version);
        assert_eq!(queued.sha256, cached.sha256);
        assert!(deferred_update(&receipt, "0.10.0").unwrap().is_none());
        fs::write(&receipt, b"{").unwrap();
        assert!(deferred_update(&receipt, "0.9.0").unwrap().is_none());
        cached.defer(&receipt).unwrap();
        assert!(deferred_update(&receipt, "0.9.0").unwrap().is_some());
    }

    #[test]
    fn bad_download_or_missing_digest_never_publishes_or_marks_checked() {
        let dir = Temp::new();
        let mut r = release("1.0.0", WINDOWS, "2027-01-01");
        for digest in [r["assets"][0]["digest"].clone(), Value::Null] {
            r["assets"][0]["digest"] = digest.clone();
            let result = check(&dir.0, "0.9.0", WINDOWS, |url| {
                if url == RELEASES {
                    return Ok(json!([r]).to_string().into_bytes());
                }
                assert!(!digest.is_null());
                assert!(url.ends_with("zeroemu-1.0.0-x86_64-pc-windows.zip"));
                Ok(b"corrupted".to_vec())
            });
            assert!(result.is_err());
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
        }
    }

    #[test]
    fn no_downgrades_or_same_version_downloads_and_can_disable() {
        let dir = Temp::new();
        let result = check(&dir.0, "1.0.0", WINDOWS, |url| {
            assert_eq!(url, RELEASES);
            Ok(json!([
                release("1.0.0", WINDOWS, "2027-01-01"),
                release("0.9.0", WINDOWS, "2027-02-01")
            ])
            .to_string()
            .into_bytes())
        });
        assert!(result.unwrap().is_none());
        assert!(dir.0.join("checked").exists());
        fs::remove_file(dir.0.join("checked")).unwrap();
        fs::write(dir.0.join("disabled"), b"").unwrap();
        assert!(check(&dir.0, "0.8.0", WINDOWS, |_| panic!("disabled")).unwrap().is_none());
    }

    #[test]
    #[ignore = "downloads the current Mac app from GitHub"]
    fn live_mac_download() {
        let dir = Temp::new();
        let update = check(&dir.0, "0.0.0", MAC, fetch).unwrap().unwrap();
        assert!(update.path.ends_with(format!("zeroemu-{}-{MAC}", update.version)));
        assert!(fs::read(&update.path).unwrap().starts_with(b"PK"));
        #[cfg(target_os = "macos")]
        {
            let app = dir.0.join("zeroemu.app");
            fs::create_dir(&app).unwrap();
            fs::write(app.join("original"), b"old").unwrap();
            let cli = dir.0.join("zeroemu");
            std::os::unix::fs::symlink(app.join("Contents/MacOS/zeroemu"), &cli).unwrap();
            let error = macos::install(&update, &app, |_| Err("launch refused".into())).unwrap_err();
            assert_eq!(error.to_string(), "launch refused");
            assert_eq!(fs::read(app.join("original")).unwrap(), b"old");
            macos::install(&update, &app, |_| Ok(())).unwrap();
            assert!(cli.is_file() && !update.path.exists());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn tampered_archive_cannot_replace_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("zeroemu.app");
        fs::create_dir(&app).unwrap();
        let path = dir.path().join("update.zip");
        fs::write(&path, b"changed after choosing Later").unwrap();
        let update = Update {
            version: "1.0.0".into(),
            path,
            sha256: "0".repeat(64),
        };
        let error = macos::install(&update, &app, |_| panic!("launched unverified app")).unwrap_err();
        assert!(error.to_string().contains("SHA-256"));
        assert!(app.is_dir());
    }
}
