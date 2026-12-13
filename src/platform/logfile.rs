//! The persistent diagnostic log: `%LOCALAPPDATA%\NapWallpaper\napwallpaper.log`, capped at
//! `CAP` bytes with one rotated copy (`napwallpaper.log.1`). Only startup, attach, load,
//! first-frame, tray-click and error lines go here, never one per frame.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use windows::Win32::System::SystemInformation::GetLocalTime;

/// Size at which the log is rotated.
pub const CAP: u64 = 256 * 1024;

struct Log {
    path: PathBuf,
    file: File,
    len: u64,
}

static LOG: Mutex<Option<Log>> = Mutex::new(None);

/// Whether a log of `len` bytes must rotate before `add` more bytes are written.
pub fn needs_rotation(len: u64, add: u64, cap: u64) -> bool {
    len > 0 && len + add > cap
}

/// Where the log lives; `None` when `LOCALAPPDATA` is not set.
pub fn log_path() -> Option<PathBuf> {
    let dir = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(dir).join("NapWallpaper").join("napwallpaper.log"))
}

fn open(path: PathBuf) -> Option<Log> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = OpenOptions::new().create(true).append(true).open(&path).ok()?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    Some(Log { path, file, len })
}

/// Appends one timestamped line. Failures are ignored: logging must never break the app.
pub fn write(args: std::fmt::Arguments) {
    if cfg!(debug_assertions) {
        eprintln!("napwallpaper: {args}");
    }
    let t = unsafe { GetLocalTime() };
    let line = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03} {args}\r\n",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    );
    let Ok(mut guard) = LOG.lock() else { return };
    if guard.is_none() {
        *guard = log_path().and_then(open);
    }
    let Some(log) = guard.as_mut() else { return };
    if needs_rotation(log.len, line.len() as u64, CAP) {
        let path = log.path.clone();
        *guard = None;
        let _ = std::fs::rename(&path, path.with_extension("log.1"));
        *guard = open(path);
    }
    if let Some(log) = guard.as_mut()
        && log.file.write_all(line.as_bytes()).is_ok()
    {
        log.len += line.len() as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_only_when_the_line_would_pass_the_cap() {
        assert!(!needs_rotation(100, 50, 256));
        assert!(!needs_rotation(200, 56, 256));
        assert!(needs_rotation(200, 57, 256));
    }

    #[test]
    fn an_empty_log_never_rotates() {
        assert!(!needs_rotation(0, 1000, 256));
    }
}
