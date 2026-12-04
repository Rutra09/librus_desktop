//! Last-good API payloads on disk.
//!
//! A school app is mostly read at 7:40 on a tram, which is exactly when the
//! connection is worst. When a refresh fails there are two possible outcomes:
//! an empty page with an error, or yesterday's grades with a note saying so.
//! This module is what makes the second one possible.
//!
//! Caching happens at `api_get`, one level below the parsers, so every
//! endpoint is covered by one call site and a new fetch is cached the day it
//! is written. The payload is stored as the server sent it: the parser is the
//! only thing that knows the shape, and duplicating that knowledge here would
//! be a second thing to keep in sync.
//!
//! Two rules keep this from becoming a trap:
//!
//! * stale data is never silently served — whoever reads it also gets
//!   [`stale_since`], and the UI is expected to say so;
//! * entries older than [`MAX_AGE`] are ignored and deleted, because a
//!   two-month-old timetable is worse than an empty one.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

/// Older than this and the entry is not worth showing.
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The mtime of the newest cache entry actually served this session. `None`
/// means every byte on screen came from the network.
static STALE_AT: Mutex<Option<SystemTime>> = Mutex::new(None);

fn dir() -> Option<PathBuf> {
    let dirs = directories::ProjectDirs::from("com", "librus_desktop", "librus-front")?;
    let dir = dirs.config_dir().join("cache");
    if !dir.exists() {
        std::fs::create_dir_all(&dir).ok()?;
    }
    Some(dir)
}

/// Endpoint strings carry `?weekStart=2026-12-01`, and `?` is not a legal
/// filename character on Windows. Everything outside `[a-z0-9]` becomes a
/// dash; collisions are harmless because the endpoint is the whole name.
fn key(endpoint: &str) -> String {
    let mut out = String::with_capacity(endpoint.len());
    for ch in endpoint.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    // Long enough for any real endpoint, short enough to stay under MAX_PATH
    // once the config directory is prepended.
    trimmed.chars().take(80).collect()
}

fn file_for(endpoint: &str) -> Option<PathBuf> {
    let key = key(endpoint);
    if key.is_empty() {
        return None;
    }
    Some(dir()?.join(format!("{key}.json")))
}

/// Write the payload for `endpoint`. Failures are logged and swallowed: a full
/// disk must not turn a successful refresh into a failed one.
pub fn store(endpoint: &str, value: &serde_json::Value) {
    let Some(path) = file_for(endpoint) else {
        return;
    };
    let Ok(body) = serde_json::to_vec(value) else {
        return;
    };
    if let Err(e) = std::fs::write(&path, body) {
        log::warn!("cache: cannot write {}: {e}", path.display());
    }
}

/// Read the payload for `endpoint` if it is recent enough.
///
/// Records the timestamp for [`stale_since`] — a caller that gets `Some` back
/// is showing old data and has to say so.
pub fn load(endpoint: &str) -> Option<serde_json::Value> {
    let path = file_for(endpoint)?;
    let meta = std::fs::metadata(&path).ok()?;
    let modified = meta.modified().ok()?;

    let age = SystemTime::now()
        .duration_since(modified)
        .unwrap_or(Duration::ZERO);
    if age > MAX_AGE {
        // Keep the disk tidy: an expired entry is never going to be useful
        // again, and nothing else deletes these files.
        let _ = std::fs::remove_file(&path);
        return None;
    }

    let body = std::fs::read(&path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&body).ok()?;

    if let Ok(mut slot) = STALE_AT.lock() {
        let newer = slot.map(|current| modified > current).unwrap_or(true);
        if newer {
            *slot = Some(modified);
        }
    }

    Some(value)
}

/// When the data on screen was fetched, if any of it came from the cache.
pub fn stale_since() -> Option<SystemTime> {
    STALE_AT.lock().ok().and_then(|slot| *slot)
}

/// Forget that anything came from the cache. Called at the start of every
/// refresh so a successful one clears the banner.
pub fn reset_stale() {
    if let Ok(mut slot) = STALE_AT.lock() {
        *slot = None;
    }
}

/// The line the banner shows, or `""` when everything is fresh.
///
/// Built here rather than in the UI because the date formatting and the Polish
/// plural are the same problem the rest of the app already solved once.
pub fn stale_note() -> String {
    let Some(at) = stale_since() else {
        return String::new();
    };
    let local: chrono::DateTime<chrono::Local> = at.into();
    let age = SystemTime::now()
        .duration_since(at)
        .unwrap_or(Duration::ZERO);

    let when = if age < Duration::from_secs(90) {
        "przed chwilą".to_string()
    } else if age < Duration::from_secs(3600) {
        let minutes = age.as_secs() / 60;
        format!("{minutes} min temu")
    } else if local.date_naive() == chrono::Local::now().date_naive() {
        format!("dziś o {}", local.format("%H:%M"))
    } else {
        local.format("%d.%m, %H:%M").to_string()
    };

    format!("Dane z pamięci podręcznej · {when}")
}

/// Drop every cached payload. Called on logout: the next account must not
/// inherit this one's grades, even for a single failed request.
pub fn clear() {
    let Some(dir) = dir() else {
        return;
    };
    clear_in(&dir);
    reset_stale();
}

fn clear_in(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_survive_query_strings() {
        assert_eq!(key("Grades"), "grades");
        assert_eq!(key("Timetables?weekStart=2026-12-01"), "timetables-weekstart-2026-12-01");
        // No doubled or trailing dashes: they would make two endpoints that
        // differ only in punctuation collide in a confusing way.
        assert_eq!(key("Grades/"), "grades");
        assert_eq!(key("A//B"), "a-b");
    }

    #[test]
    fn empty_endpoints_have_no_file() {
        assert_eq!(key(""), "");
        assert!(file_for("").is_none());
        assert!(file_for("///").is_none());
    }

    #[test]
    fn keys_are_bounded() {
        let long = "x".repeat(400);
        assert!(key(&long).len() <= 80);
    }

    #[test]
    fn store_then_load_round_trips() {
        // A name nothing else uses, so a parallel test cannot collide with it.
        let endpoint = "SelfTest?round=1";
        let value = serde_json::json!({ "Grades": [{ "Id": 42, "Grade": "5" }] });

        reset_stale();
        store(endpoint, &value);

        let back = load(endpoint).expect("just written");
        assert_eq!(back, value);
        // Serving from the cache is what raises the banner, so the flag has to
        // be set by the read, not by the write.
        assert!(stale_since().is_some());
        assert!(stale_note().starts_with("Dane z pamięci podręcznej"));

        reset_stale();
        assert!(stale_since().is_none());
        assert_eq!(stale_note(), "");

        if let Some(path) = file_for(endpoint) {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn missing_entries_are_none_and_do_not_raise_the_flag() {
        reset_stale();
        assert!(load("SelfTest?never-written=1").is_none());
        assert!(stale_since().is_none());
    }

    #[test]
    fn clear_removes_only_json() {
        let dir = std::env::temp_dir().join(format!("librus-cache-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("grades.json"), b"{}").unwrap();
        std::fs::write(dir.join("notes.txt"), b"keep").unwrap();

        clear_in(&dir);

        assert!(!dir.join("grades.json").exists());
        assert!(dir.join("notes.txt").exists(), "only payloads are ours to delete");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
