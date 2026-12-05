//! Local state that is not a session.
//!
//! Two jobs, both of which the API cannot do for us:
//!
//! * remember what we have already announced, so a refresh that returns the
//!   same forty grades every five minutes only speaks when something is new;
//! * remember which homework the user ticked off, because Librus has no such
//!   concept — the list is a wish list, not a checklist.
//!
//! Kept in its own file next to `session.json` rather than in it, so logging
//! out does not wipe the checkboxes and a corrupt state file cannot cost the
//! user their login.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

/// Ids kept per bucket. A student's inbox grows forever; the cap is what stops
/// this file from being rewritten with ten thousand entries on every start.
const MAX_REMEMBERED: usize = 2000;

#[derive(Default, Serialize, Deserialize, Clone, Debug)]
pub struct LocalState {
    #[serde(default)]
    seen_grades: BTreeSet<i64>,
    #[serde(default)]
    seen_messages: BTreeSet<i64>,
    #[serde(default)]
    done_homework: BTreeSet<i64>,
    /// `None` means the user has never chosen, so the platform default applies.
    /// `Some(false)` is a deliberate choice of light and must survive restarts.
    #[serde(default)]
    theme_dark: Option<bool>,
    #[serde(default)]
    onboarding_done: bool,
}

#[derive(Clone, Copy)]
pub enum Bucket {
    Grades,
    Messages,
}

impl LocalState {
    fn bucket(&mut self, bucket: Bucket) -> &mut BTreeSet<i64> {
        match bucket {
            Bucket::Grades => &mut self.seen_grades,
            Bucket::Messages => &mut self.seen_messages,
        }
    }
}

fn path() -> Result<PathBuf> {
    let dirs = ProjectDirs::from("com", "librus_desktop", "librus-front")
        .context("Could not determine project directories")?;
    let dir = dirs.config_dir();
    if !dir.exists() {
        fs::create_dir_all(dir)?;
    }
    Ok(dir.join("state.json"))
}

static STATE: OnceLock<Mutex<LocalState>> = OnceLock::new();

fn state() -> &'static Mutex<LocalState> {
    STATE.get_or_init(|| {
        let loaded = path()
            .and_then(|p| {
                if p.exists() {
                    let text = fs::read_to_string(&p)?;
                    Ok(serde_json::from_str::<LocalState>(&text).unwrap_or_default())
                } else {
                    Ok(LocalState::default())
                }
            })
            .unwrap_or_default();
        Mutex::new(loaded)
    })
}

fn persist(snapshot: &LocalState) {
    let Ok(p) = path() else { return };
    match serde_json::to_string(snapshot) {
        Ok(json) => {
            if let Err(e) = fs::write(&p, json) {
                log::warn!("local state: could not write {}: {e}", p.display());
            }
        }
        Err(e) => log::warn!("local state: could not serialise: {e}"),
    }
}

/// Record everything in `ids` and return the ones that were not known yet.
///
/// `None` means "there was no baseline" — the very first run for this bucket.
/// That is deliberately different from an empty list: without it the app would
/// announce the entire grade book the first time it is started, which is
/// exactly the kind of notification people turn off.
pub fn take_new(bucket: Bucket, ids: &[i64]) -> Option<Vec<i64>> {
    let mut guard = state().lock().ok()?;
    let known = guard.bucket(bucket);

    let had_baseline = !known.is_empty();
    let new: Vec<i64> = ids.iter().copied().filter(|id| !known.contains(id)).collect();

    let before = known.len();
    known.extend(ids.iter().copied());

    // Drop the oldest ids once the bucket grows past the cap. Ids are handed
    // out in increasing order, so the smallest ones are the oldest.
    while known.len() > MAX_REMEMBERED {
        let oldest = *known.iter().next().unwrap();
        known.remove(&oldest);
    }

    let changed = known.len() != before;
    let snapshot = guard.clone();
    drop(guard);

    // A five-minute refresh that found nothing new must not rewrite the file.
    if changed {
        persist(&snapshot);
    }

    if had_baseline {
        Some(new)
    } else {
        None
    }
}

/// Forget a bucket, so the next fetch re-establishes a silent baseline. Used on
/// logout: the next account must not inherit this one's ids.
pub fn reset_seen() {
    if let Ok(mut guard) = state().lock() {
        guard.seen_grades.clear();
        guard.seen_messages.clear();
        let snapshot = guard.clone();
        drop(guard);
        persist(&snapshot);
    }
}

pub fn is_done(homework_id: i64) -> bool {
    state()
        .lock()
        .map(|g| g.done_homework.contains(&homework_id))
        .unwrap_or(false)
}

pub fn set_done(homework_id: i64, done: bool) {
    let Ok(mut guard) = state().lock() else { return };
    if done {
        guard.done_homework.insert(homework_id);
    } else {
        guard.done_homework.remove(&homework_id);
    }
    let snapshot = guard.clone();
    drop(guard);
    persist(&snapshot);
}

/// The whole set, for painting the list in one go.
pub fn done_homework() -> BTreeSet<i64> {
    state()
        .lock()
        .map(|g| g.done_homework.clone())
        .unwrap_or_default()
}

/// `None` until the user picks a side; the caller decides what to do with that.
pub fn theme_dark() -> Option<bool> {
    state().lock().ok().and_then(|g| g.theme_dark)
}

pub fn set_theme_dark(dark: bool) {
    let Ok(mut guard) = state().lock() else { return };
    guard.theme_dark = Some(dark);
    let snapshot = guard.clone();
    drop(guard);
    persist(&snapshot);
}

pub fn onboarding_done() -> bool {
    state().lock().map(|g| g.onboarding_done).unwrap_or(false)
}

pub fn set_onboarding_done() {
    let Ok(mut guard) = state().lock() else { return };
    if guard.onboarding_done {
        return;
    }
    guard.onboarding_done = true;
    let snapshot = guard.clone();
    drop(guard);
    persist(&snapshot);
}
