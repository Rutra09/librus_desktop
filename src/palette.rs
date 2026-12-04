//! Ctrl+K: one query over everything the views already hold.
//!
//! The index is not cached. It is rebuilt from the window's models on every
//! keystroke, because those models are the single source of truth — a cache
//! here would be a second copy of the grades, and the first thing to go stale
//! after a refresh. A student's whole school life is a few hundred short
//! strings; scanning them per key is cheaper than keeping them in sync.

use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::rc::Rc;

use crate::{MainWindow, PaletteHit};

/// The list is a quick jump, not a report. Beyond this the panel scrolls for
/// longer than it takes to retype the query.
const MAX_HITS: usize = 40;

/// Polish diacritics folded away, so "zadania" finds "Zadania domowe" and
/// "srednia" finds "średnia". The keyboard layout makes half of these an extra
/// keystroke; nobody types them into a search box.
///
/// This used to be a private copy of the table. It now lives in
/// `librus_front::search`, shared with the message search box, so the two
/// cannot disagree about what "same letter" means.
use librus_front::search::fold;

/// 0 for a title that starts with the query, 1 for one that contains it,
/// 2 for a match hiding in the subtitle. `None` drops the row.
fn rank(query: &str, title: &str, subtitle: &str) -> Option<u8> {
    if query.is_empty() {
        return Some(0);
    }
    let t = fold(title);
    let s = fold(subtitle);
    if t.starts_with(query) {
        Some(0)
    } else if t.contains(query) {
        Some(1)
    } else if s.contains(query) {
        Some(2)
    } else {
        None
    }
}

struct Candidate {
    kind: &'static str,
    title: String,
    subtitle: String,
    page: i32,
    /// Row to land on once the page is open, or -1.
    target: i32,
}

fn truncate(s: &str, max: usize) -> String {
    let s = s.trim().replace('\n', " ");
    if s.chars().count() <= max {
        return s;
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// Everything the views hold, in the order that matters when the query is
/// empty: messages, then homework, then what is coming up.
fn collect(window: &MainWindow) -> Vec<Candidate> {
    let mut out = Vec::new();

    for m in window.get_messages_list().iter() {
        out.push(Candidate {
            kind: "message",
            title: m.subject.to_string(),
            subtitle: format!("{} · {}", m.sender, m.date),
            page: 6,
            target: -1,
        });
    }

    for h in window.get_homework_list().iter() {
        out.push(Candidate {
            kind: "homework",
            title: h.subject.to_string(),
            subtitle: format!("{} · {}", truncate(&h.content, 60), h.date),
            page: 7,
            target: -1,
        });
    }

    for e in window.get_events_upcoming().iter() {
        out.push(Candidate {
            kind: "event",
            title: if e.content.is_empty() { e.subject.to_string() } else { e.content.to_string() },
            subtitle: format!("{} · {}", e.category, e.date),
            page: 8,
            target: -1,
        });
    }

    for a in window.get_announcements_list().iter() {
        out.push(Candidate {
            kind: "announcement",
            title: truncate(&a.subject, 70),
            subtitle: format!("Ogłoszenia · {} · {}", a.author, a.date),
            page: 4,
            target: -1,
        });
    }

    // The row index is the position in `grades_list`, which is exactly the
    // model the grades page iterates — so the number the palette carries is
    // the number the page can scroll to without either side guessing.
    for (index, s) in window.get_grades_list().iter().enumerate() {
        let average = if s.average.is_empty() { "brak średniej".to_string() } else { format!("średnia {}", s.average) };
        out.push(Candidate {
            kind: "grade",
            title: s.subject_name.to_string(),
            subtitle: format!("Oceny · {}", average),
            page: 3,
            target: index as i32,
        });
    }

    out
}

pub fn search(window: &MainWindow, query: &str) -> Vec<PaletteHit> {
    let q = fold(query.trim());
    let mut scored: Vec<(u8, usize, PaletteHit)> = collect(window)
        .into_iter()
        .enumerate()
        .filter_map(|(i, c)| {
            rank(&q, &c.title, &c.subtitle).map(|r| {
                (
                    r,
                    i,
                    PaletteHit {
                        kind: c.kind.into(),
                        title: c.title.into(),
                        subtitle: c.subtitle.into(),
                        page: c.page,
                        target: c.target,
                    },
                )
            })
        })
        .collect();

    // Stable within a rank: the source order already runs newest-first for
    // messages and homework, so an empty query reads as "what just happened".
    scored.sort_by_key(|(r, i, _)| (*r, *i));
    scored.into_iter().take(MAX_HITS).map(|(_, _, h)| h).collect()
}

/// Backspace: drop the last character and re-run the search.
pub fn install_backspace(window: &MainWindow) {
    let weak = window.as_weak();
    window.on_palette_backspace(move || {
        let Some(w) = weak.upgrade() else { return };
        let mut query = w.get_palette_query().to_string();
        if query.pop().is_none() {
            return;
        }
        w.set_palette_query(query.as_str().into());
        w.set_palette_active(0);
        let hits = search(&w, &query);
        let model: ModelRc<PaletteHit> = Rc::new(VecModel::from(hits)).into();
        w.set_palette_hits(model);
    });
}

/// Install the handler. Kept here so `main` stays a list of wiring.
pub fn install(window: &MainWindow) {
    let weak = window.as_weak();
    window.on_palette_search(move |query| {
        let Some(w) = weak.upgrade() else { return };
        let hits = search(&w, &query);
        let model: ModelRc<PaletteHit> = Rc::new(VecModel::from(hits)).into();
        w.set_palette_hits(model);
    });
}
