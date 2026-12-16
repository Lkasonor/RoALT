use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use zeroize::Zeroizing;

use crate::error::{AppError, Result};
use crate::vault::Secret;

pub const DELETE_AFTER: Duration = Duration::from_secs(10 * 60);
const DIR: &str = "exports";
const PREFIX: &str = "RoALT-cookies-";

static EXPORTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn exports() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    EXPORTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sized once: Zeroizing scrubs only the live allocation, so a regrow would leave cookie copies behind.
pub fn lines(accounts: &[(String, Secret)]) -> Zeroizing<String> {
    let total = accounts.iter().map(|(n, c)| n.len() + c.expose().len() + 3).sum();
    let mut out = Zeroizing::new(String::with_capacity(total));
    for (name, cookie) in accounts {
        out.push_str(name);
        out.push(':');
        out.push_str(cookie.expose());
        out.push_str("\r\n");
    }
    out
}

fn file_name(t: (u16, u16, u16, u16, u16, u16)) -> String {
    format!("{PREFIX}{}.txt", stamp(t))
}

pub(crate) fn stamp((y, mo, d, h, mi, s): (u16, u16, u16, u16, u16, u16)) -> String {
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

#[cfg(windows)]
pub(crate) fn local_now() -> (u16, u16, u16, u16, u16, u16) {
    // SAFETY: GetLocalTime only fills the SYSTEMTIME it returns.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

#[cfg(not(windows))]
pub(crate) fn local_now() -> (u16, u16, u16, u16, u16, u16) {
    let dt = time::OffsetDateTime::now_utc();
    (
        dt.year() as u16,
        u8::from(dt.month()) as u16,
        dt.day() as u16,
        dt.hour() as u16,
        dt.minute() as u16,
        dt.second() as u16,
    )
}

fn is_export(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(PREFIX) && (n.ends_with(".txt") || n.ends_with(".txt.tmp")))
}

pub fn write(data_dir: &Path, text: &str) -> Result<PathBuf> {
    let dir = data_dir.join(DIR);
    if !dir.is_dir() {
        std::fs::create_dir_all(&dir)?;
        crate::restrict_to_user(&dir);
    }
    let mut path = dir.join(file_name(local_now()));
    for n in 2.. {
        if !path.exists() {
            break;
        }
        path = dir.join(file_name(local_now()).replace(".txt", &format!("-{n}.txt")));
    }
    crate::vault::backup::write_atomic(&path, text.as_bytes())?;
    exports().push(path.clone());
    Ok(path)
}

pub fn forget(path: &Path) {
    let mut list = exports();
    if let Some(i) = list.iter().position(|p| p == path) {
        remove(&list.remove(i));
    }
}

pub fn delete_all() -> usize {
    let list = std::mem::take(&mut *exports());
    list.iter().for_each(|p| remove(p));
    list.len()
}

pub fn newest() -> Option<PathBuf> {
    exports().iter().rev().find(|p| p.is_file()).cloned()
}

fn remove(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => log::info!("cookie export deleted"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("could not delete a cookie export: {e}"),
    }
}

pub fn sweep(data_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(data_dir.join(DIR)) else { return };
    for p in entries.filter_map(|e| Some(e.ok()?.path())) {
        if p.is_file() && is_export(&p) {
            remove(&p);
        }
    }
}

pub fn none_to_export() -> AppError {
    AppError::Invalid(tr!("None of these accounts has a cookie to export."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_username_colon_cookie() {
        let accounts = [("bob123".to_owned(), Secret::new("TOKEN-A")), ("alice".to_owned(), Secret::new("TOKEN-B"))];
        assert_eq!(lines(&accounts).as_str(), "bob123:TOKEN-A\r\nalice:TOKEN-B\r\n");
        assert_eq!(lines(&[]).as_str(), "");
    }

    #[test]
    fn names_its_files_and_sweeps_only_those() {
        assert_eq!(file_name((2026, 11, 4, 9, 5, 7)), "RoALT-cookies-20261104-090507.txt");
        let d = std::env::temp_dir().join(format!("roalt-export-{}", uuid::Uuid::new_v4()));
        let dir = d.join(DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let (ours, tmp, other, note) = (
            dir.join("RoALT-cookies-20261104-090507.txt"),
            dir.join("RoALT-cookies-20261104-090508.txt.tmp"),
            dir.join("mine.txt"),
            dir.join("RoALT-cookies-x.log"),
        );
        for p in [&ours, &tmp, &other, &note] {
            std::fs::write(p, b"x").unwrap();
        }
        sweep(&d);
        let left = (ours.exists(), tmp.exists(), other.exists(), note.exists());
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(left, (false, false, true, true));
    }

    #[test]
    fn deletes_only_what_it_wrote() {
        let d = std::env::temp_dir().join(format!("roalt-export-{}", uuid::Uuid::new_v4()));
        let path = write(&d, "a:b\r\n").unwrap();
        let other = d.join(DIR).join("RoALT-cookies-not-ours.txt");
        std::fs::write(&other, b"x").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a:b\r\n");
        assert_eq!(newest().as_ref(), Some(&path));
        forget(&other);
        assert!(other.exists(), "not written by this run");
        assert!(delete_all() >= 1);
        let left = (path.exists(), other.exists());
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(left, (false, true));
    }
}
