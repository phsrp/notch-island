//! Self-updater: asks GitHub for the latest release and, if it is newer than
//! this build, swaps the running exe for the new one. Everything fails silently
//! when offline.

use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const REPO: &str = "phsrp/notch-island";
const ASSET: &str = "notch-island.exe";
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const MAX_SIZE: u64 = 64 * 1024 * 1024;

/// Mirrors the "Check for updates automatically" setting.
pub static AUTO: AtomicBool = AtomicBool::new(true);
static BUSY: AtomicBool = AtomicBool::new(false);

pub enum Outcome {
    /// The new exe is in place; the app should restart.
    Installed,
    UpToDate,
    Failed,
}

/// Parses "v1.2.3" or "1.2" into comparable numbers.
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.trim().trim_start_matches(['v', 'V']);
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let mut next = || -> Option<u64> {
        match parts.next() {
            Some(p) => p.parse().ok(),
            None => Some(0),
        }
    };
    let v = (next()?, next()?, next()?);
    if parts.next().is_some() {
        return None;
    }
    Some(v)
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

fn old_path(exe: &std::path::Path) -> PathBuf {
    exe.with_extension("old")
}

/// Removes the exe left behind by the previous update.
pub fn cleanup() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(old_path(&exe));
    }
}

fn run_check() -> Outcome {
    check_inner().unwrap_or(Outcome::Failed)
}

fn check_inner() -> Option<Outcome> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let body = ureq::get(&url)
        .set("User-Agent", "notch-island-updater")
        .set("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .call()
        .ok()?
        .into_string()
        .ok()?;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    let tag = json.get("tag_name")?.as_str()?;
    if !is_newer(tag, env!("CARGO_PKG_VERSION")) {
        return Some(Outcome::UpToDate);
    }
    let asset = json.get("assets")?.as_array()?.iter().find(|a| a.get("name").and_then(|n| n.as_str()) == Some(ASSET))?;
    let download = asset.get("browser_download_url")?.as_str()?;
    // Only ever fetch from this project's own releases.
    if !download.starts_with(&format!("https://github.com/{REPO}/releases/download/")) {
        return None;
    }
    let mut bytes = Vec::new();
    ureq::get(download)
        .set("User-Agent", "notch-island-updater")
        .timeout(Duration::from_secs(300))
        .call()
        .ok()?
        .into_reader()
        .take(MAX_SIZE)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() < 100_000 || &bytes[..2] != b"MZ" {
        return None;
    }
    install(&bytes)?;
    Some(Outcome::Installed)
}

fn install(bytes: &[u8]) -> Option<()> {
    let exe = std::env::current_exe().ok()?;
    let new = exe.with_extension("new");
    let old = old_path(&exe);
    std::fs::write(&new, bytes).ok()?;
    let _ = std::fs::remove_file(&old);
    // A running exe can be renamed but not overwritten.
    if std::fs::rename(&exe, &old).is_err() {
        let _ = std::fs::remove_file(&new);
        return None;
    }
    if std::fs::rename(&new, &exe).is_err() {
        let _ = std::fs::rename(&old, &exe);
        let _ = std::fs::remove_file(&new);
        return None;
    }
    Some(())
}

/// Checks once on a background thread. `done` runs with the outcome.
pub fn check_now(done: impl FnOnce(Outcome) + Send + 'static) {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let outcome = run_check();
        BUSY.store(false, Ordering::SeqCst);
        done(outcome);
    });
}

/// Checks shortly after start and then every few hours while the setting is on.
pub fn spawn_auto(on_installed: impl Fn() + Send + 'static) {
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(20));
        loop {
            if AUTO.load(Ordering::Relaxed) && !BUSY.swap(true, Ordering::SeqCst) {
                let outcome = run_check();
                BUSY.store(false, Ordering::SeqCst);
                if matches!(outcome, Outcome::Installed) {
                    on_installed();
                    return;
                }
            }
            std::thread::sleep(CHECK_EVERY);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(parse_version("v0.1.0"), Some((0, 1, 0)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("v2.0.1-beta"), Some((2, 0, 1)));
        assert_eq!(parse_version("nightly"), None);
        assert_eq!(parse_version("1.2.3.4"), None);
    }

    #[test]
    fn compares_versions() {
        assert!(is_newer("v0.1.1", "0.1.0"));
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(is_newer("v1.0.0", "0.99.99"));
        assert!(is_newer("v0.10.0", "0.9.0"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("v0.0.9", "0.1.0"));
        assert!(!is_newer("garbage", "0.1.0"));
    }
}
