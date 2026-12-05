#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::Result;
use slint::{ComponentHandle, Model};
use std::sync::Arc;
// Trigger rebuild
use tokio::sync::Mutex;
use chrono::{Datelike, Duration, NaiveDate};
use std::collections::{HashMap, HashSet};

use librus_front::app_state::AppState;
use librus_front::api::client::LibrusClient;
use librus_front::api::auth::AuthState;
use librus_front::api::models::{Grade, Lesson, Message};
use librus_front::grades_math::{parse_grade_value, required_grade};
use librus_front::session;
use librus_front::store;
use librus_front::updater;
use librus_front::perf;

slint::include_modules!();

mod toast;
mod tray;
mod autostart;
mod palette;

fn session_to_auth(s: session::Session) -> AuthState {
    AuthState {
        access_token: s.access_token,
        expires_at: s.expires_at,
        refresh_token: s.refresh_token,
        portal_access_token: s.portal_access_token,
        portal_refresh_token: s.portal_refresh_token,
        portal_expires_at: s.portal_expires_at,
        user_id: s.user_id,
        synergia_login: s.synergia_login,
        portal_email: s.portal_email,
        portal_password: s.portal_password,
        synergia_username: s.synergia_username,
        synergia_password: s.synergia_password,
        messages_session_id: s.messages_session_id,
        messages_session_expiry: s.messages_session_expiry,
        synergia_cookie: s.synergia_cookie,
    }
}

fn auth_to_session(a: AuthState) -> session::Session {
    session::from_auth(&a)
}

async fn fetch_metadata(client: LibrusClient, state: AppState) {
    // Seven lookups that do not depend on each other. They used to be awaited one
    // after another (~1.9 s of dead time), and because every other fetch waits for
    // metadata, that serialisation delayed the whole startup. Issued together the
    // wall clock is bounded by the slowest single response instead of their sum.
    let (subjects, teachers, cats, comments, types, rooms, hw_cats) = tokio::join!(
        client.fetch_subjects(),
        client.fetch_teachers(),
        client.fetch_grade_categories(),
        client.fetch_grade_comments(),
        client.fetch_attendance_types(),
        client.fetch_classrooms(),
        client.fetch_homework_categories(),
    );

    // 1. Subjects
    if let Ok(subjects) = subjects {
        let mut map = state.subjects.lock().await;
        for s in subjects {
            if let Some(id) = s.id {
                map.insert(id, s.name.unwrap_or("?".into()));
            }
        }
    }
    // 2. Teachers
    if let Ok(teachers) = teachers {
        let mut map = state.teachers.lock().await;
        for t in teachers {
            if let Some(id) = t.id {
                let first = t.first_name.unwrap_or_default();
                let last = t.last_name.unwrap_or_default();
                let name = format!("{} {}", first, last);
                map.insert(id, name);
            }
        }
    }
    // 3. Grade Categories
    if let Ok(cats) = cats {
        let mut map = state.grade_categories.lock().await;
        for c in cats {
            if let Some(id) = c.id {
                map.insert(id, c);
            }
        }
    }
    // 3.5 Grade Comments
    match comments {
        Ok(comments) => {
            log::info!("Successfully fetched {} grade comments!", comments.len());
            let mut map = state.grade_comments.lock().await;
            for c in comments {
                if let Some(id) = c.id {
                    let text = c.text.unwrap_or_default();
                    map.insert(id, text);
                }
            }
        }
        Err(e) => {
            log::info!("Failed to fetch grade comments: {:?}", e);
        }
    }
    // 4. Attendance Types
    if let Ok(types) = types {
        let mut map = state.attendance_types.lock().await;
        for t in types {
            if let Some(id) = t.id {
                map.insert(id, t);
            }
        }
    }
    // 5. Classrooms
    if let Ok(rooms) = rooms {
        let mut map = state.classrooms.lock().await;
        for r in rooms {
            if let Some(id) = r.id {
                map.insert(id, r);
            }
        }
    }
    // 6. Event/Homework Categories (For Timetable & Homework)
    if let Ok(cats) = hw_cats {
        let mut hw_map = state.homework_categories.lock().await;
        let mut ev_map = state.event_categories.lock().await;
        for c in cats {
            if let Some(id) = c.id {
                let name = c.name.clone().unwrap_or("?".into());
                hw_map.insert(id, c);
                ev_map.insert(id, name);
            }
        }
    }
}

async fn fetch_dashboard_data(client: LibrusClient, window_weak: slint::Weak<MainWindow>) {
    let me_res = client.fetch_me().await;
    let lucky_res = client.fetch_lucky_number().await;

    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = window_weak.upgrade() {
            if let Ok(me) = me_res {
                let first = me.me.user.as_ref().and_then(|u| u.first_name.as_deref()).unwrap_or("");
                let last = me.me.user.as_ref().and_then(|u| u.last_name.as_deref()).unwrap_or("");
                let name = format!("{} {}", first, last);
                window.set_user_name(name.clone().into());
                window.set_user_first_name(first.trim().into());
                window.set_window_subtitle(name.into());
            }
            if let Ok(Some(lucky)) = lucky_res {
                 if let Some(num) = lucky.lucky_number {
                     window.set_lucky_number(format!("{}", num).into());
                 } else {
                     window.set_lucky_number("-".into());
                 }
                 window.set_lucky_number_day(lucky.lucky_number_day.unwrap_or_default().into());
            }
        }
    });
}

fn get_current_monday() -> NaiveDate {
    let today = chrono::Local::now().date_naive();
    let weekday = today.weekday().num_days_from_monday();
    today - Duration::days(weekday as i64)
}

/// "1.2 MB" / "340 KB" / "12 B" — the attachment list is a size hint, not a
/// measurement, so one decimal is plenty.
fn human_size(bytes: Option<u64>) -> String {
    match bytes {
        Some(b) if b >= 1024 * 1024 => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
        Some(b) if b >= 1024 => format!("{:.0} KB", b as f64 / 1024.0),
        Some(b) => format!("{} B", b),
        None => String::new(),
    }
}

fn downloads_dir() -> std::path::PathBuf {
    directories::UserDirs::new()
        .and_then(|dirs| dirs.download_dir().map(|p| p.to_path_buf()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default()
}

/// `Pobrane/umowa.pdf` → `Pobrane/umowa (1).pdf` when the first one exists.
/// Keeps the teacher's filename (the user asked for the file, not our naming).
fn unique_path(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    // A filename from a remote server must not be able to escape the folder.
    let safe: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let safe = if safe.trim().is_empty() {
        "zalacznik".to_string()
    } else {
        safe.trim().to_string()
    };

    let candidate = dir.join(&safe);
    if !candidate.exists() {
        return candidate;
    }

    let path = std::path::Path::new(&safe);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("zalacznik");
    let ext = path.extension().and_then(|s| s.to_str());

    for i in 1..1000 {
        let name = match ext {
            Some(ext) => format!("{} ({}).{}", stem, i, ext),
            None => format!("{} ({})", stem, i),
        };
        let candidate = dir.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }

    dir.join(safe)
}


fn hex_to_color(hex: &str) -> slint::Color {
    if hex.len() == 6 {
         let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(0);
         let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(0);
         let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(0);
         return slint::Color::from_rgb_u8(r, g, b);
    }
    slint::Color::from_rgb_u8(100, 100, 100)
}

// fn int_to_color(val: i32) -> slint::Color {
//     let r = ((val >> 16) & 0xFF) as u8;
//     let g = ((val >> 8) & 0xFF) as u8;
//     let b = (val & 0xFF) as u8;
//     slint::Color::from_rgb_u8(r, g, b)
// }

// ── Notifications ───────────────────────────────────────────────────────────
//
// The card itself is drawn by `toast.rs`; all it needs is a heading and one
// line. Deciding *what* is new lives here because this is where the fetches
// already are, and `store` is what remembers the previous answer.

/// Polish counted nouns take three forms, and the rule keys off the last two
/// digits: 1 ocena, 2–4 oceny, 5+ ocen — but 12–14 take the third form again.
fn plural(n: usize, one: &str, few: &str, many: &str) -> String {
    let last = n % 10;
    let tens = n % 100;
    if n == 1 {
        one.to_string()
    } else if (2..=4).contains(&last) && !(12..=14).contains(&tens) {
        format!("{n} {few}")
    } else {
        format!("{n} {many}")
    }
}

fn announce_new_grades(grades: &[Grade], subjects: &HashMap<i64, String>) {
    let ids: Vec<i64> = grades.iter().filter_map(|g| g.id).collect();

    // `None` is "no baseline yet": the first fetch of a session records what
    // exists and says nothing. Announcing forty grades on first start is the
    // fastest way to make someone turn notifications off.
    let Some(fresh) = store::take_new(store::Bucket::Grades, &ids) else {
        return;
    };
    if fresh.is_empty() {
        return;
    }

    let mut items: Vec<String> = Vec::new();
    for id in &fresh {
        let Some(grade) = grades.iter().find(|g| g.id == Some(*id)) else {
            continue;
        };
        let subject = grade
            .subject
            .as_ref()
            .and_then(|s| s.id)
            .and_then(|sid| subjects.get(&sid).cloned())
            .unwrap_or_else(|| "Ocena".to_string());
        let value = grade.grade.clone().unwrap_or_default();
        items.push(format!("{subject} {value}"));
    }
    if items.is_empty() {
        return;
    }

    let count = items.len();
    let heading = plural(count, "Nowa ocena", "nowe oceny", "nowych ocen");
    items.truncate(3);
    let mut body = items.join("  ·  ");
    if count > 3 {
        body.push_str(&format!("  ·  i {} więcej", count - 3));
    }

    let _ = slint::invoke_from_event_loop(move || {
        toast::show(toast::Kind::Grade, &heading, &body);
    });
}

fn announce_new_messages(messages: &[Message]) {
    let ids: Vec<i64> = messages.iter().map(|m| m.id).collect();
    let Some(fresh) = store::take_new(store::Bucket::Messages, &ids) else {
        return;
    };

    // A message that is already marked read was opened somewhere else; the
    // inbox returns the last 60 regardless, so only the unread ones are news.
    let unread: Vec<&Message> = messages
        .iter()
        .filter(|m| fresh.contains(&m.id) && m.read_date.is_none())
        .collect();
    if unread.is_empty() {
        return;
    }

    let heading = plural(
        unread.len(),
        "Nowa wiadomość",
        "nowe wiadomości",
        "nowych wiadomości",
    );
    let body = if unread.len() == 1 {
        format!("{} — {}", unread[0].sender_name, unread[0].subject)
    } else {
        format!("Najnowsza: {}", unread[0].subject)
    };

    let _ = slint::invoke_from_event_loop(move || {
        toast::show(toast::Kind::Message, &heading, &body);
    });
}

/// The cheap check used while the window is hidden. Two requests, not a full
/// refresh: the point of a background check is to be told something changed,
/// not to rebuild the whole UI nobody is looking at.
async fn check_for_news(client: LibrusClient, state: AppState) {
    if let Ok(grades) = client.fetch_grades().await {
        let subjects = state.subjects.lock().await.clone();
        announce_new_grades(&grades, &subjects);
    }
    if let Ok(messages) = client.fetch_inbox_rest(30).await {
        announce_new_messages(&messages);
    }
}

async fn fetch_grades_data(client: LibrusClient, window_weak: slint::Weak<MainWindow>, state: AppState) {
    if let Ok(grades_res) = client.fetch_grades().await {
        {
            let subjects = state.subjects.lock().await.clone();
            announce_new_grades(&grades_res, &subjects);
        }
        {
            let mut g_lock = state.grades.lock().await;
            *g_lock = grades_res;
        }
        update_grades_ui(window_weak, state).await;
    }
}

/// Cleared after the first grades load, so the semester auto-selection below
/// runs exactly once and never overrides a choice the user made afterwards.
static FIRST_GRADES_LOAD: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

/// Σ(value × weight), Σweight and the grade count per semester, cached so the
/// target calculator can answer on a keystroke without re-walking the book.
///
/// A plain `std` mutex on purpose: the callback runs on the Slint event loop,
/// which cannot `.await`, and `blocking_lock()` on a tokio mutex would panic if
/// the loop ever runs inside the runtime.
static GRADE_SUMMARY: std::sync::Mutex<([(f32, f32); 2], [usize; 2])> =
    std::sync::Mutex::new(([(0.0, 0.0); 2], [0; 2]));

/// Everything the .ics export needs, kept beside the UI models.
///
/// The models are what the pages render; this is the same data in the shape
/// the calendar writer wants. Rebuilding it from the Slint models on click
/// would work too, but then the export would silently lose anything the pages
/// filter out (past events are shown, but a hidden tab is not a reason to drop
/// a date from an export).
static CAL_EVENTS: std::sync::Mutex<Vec<librus_front::ics::CalEvent>> =
    std::sync::Mutex::new(Vec::new());

/// The grade book flattened for the CSV export.
///
/// Same reasoning as `CAL_EVENTS`: the page models only carry what the rows
/// render (a combined "kategoria (nauczyciel)" string, a formatted weight), and
/// the export should keep those columns separate. A plain `std` mutex because
/// the click handler runs on the Slint event loop and `state.grades` is a
/// tokio mutex.
static GRADE_CSV_ROWS: std::sync::Mutex<Vec<Vec<String>>> = std::sync::Mutex::new(Vec::new());

/// Polish counts have three forms and a trap: 12–14 take the "many" one.
fn event_count_label(n: usize) -> String {
    let tail = n % 100;
    let last = n % 10;
    if n == 1 {
        "1 wydarzenie".to_string()
    } else if (2..=4).contains(&last) && !(12..=14).contains(&tail) {
        format!("{n} wydarzenia")
    } else {
        format!("{n} wydarzeń")
    }
}

/// Polish counts have three forms and a trap: 12–14 take the "many" one.
fn grade_count_label(n: usize) -> String {
    let tail = n % 100;
    let last = n % 10;
    if n == 1 {
        "1 ocena".to_string()
    } else if (2..=4).contains(&last) && !(12..=14).contains(&tail) {
        format!("{n} oceny")
    } else {
        format!("{n} ocen")
    }
}

/// Everything the summary card shows, for one semester and one target.
///
/// Returns `(average, count, needed_value, needed_note, tone)`. The note is
/// what makes the number readable: "6.50" on its own is a puzzle, "nawet
/// szóstka tego nie dźwignie" is an answer.
fn summary_for(
    totals: (f32, f32),
    count: usize,
    target: f32,
) -> (String, String, String, String, slint::Color) {
    let (sum, weight) = totals;
    let average = if weight > 0.0 {
        format!("{:.2}", sum / weight)
    } else {
        "—".to_string()
    };
    let count_label = grade_count_label(count);

    if weight <= 0.0 {
        return (
            average,
            count_label,
            "—".to_string(),
            "brak ocen w tym semestrze".to_string(),
            slint::Color::from_rgb_u8(0x5a, 0x5a, 0x5e),
        );
    }

    // One more grade at weight 1 — the common case, and the one a student can
    // act on. Anything cleverer (weighted by what is actually coming) would
    // need a timetable of tests we do not have.
    let new_weight = 1.0;
    let needed = required_grade(sum, weight, target, new_weight).unwrap_or(f32::NAN);

    if !needed.is_finite() {
        return (
            average,
            count_label,
            "—".to_string(),
            "nie da się policzyć".to_string(),
            slint::Color::from_rgb_u8(0x5a, 0x5a, 0x5e),
        );
    }

    if needed > 6.0 {
        (
            average,
            count_label,
            format!("{needed:.2}"),
            "nawet szóstka tego nie dźwignie".to_string(),
            slint::Color::from_rgb_u8(0xff, 0x45, 0x3a),
        )
    } else if needed < 1.0 {
        (
            average,
            count_label,
            "1".to_string(),
            "już masz więcej niż cel".to_string(),
            slint::Color::from_rgb_u8(0x30, 0xd1, 0x58),
        )
    } else {
        (
            average,
            count_label,
            format!("{needed:.2}"),
            format!("na następnej ocenie (waga 1), żeby mieć {target:.2}"),
            slint::Color::from_rgb_u8(0x4f, 0xa8, 0xff),
        )
    }
}

/// Push the card for `semester` (1 or 2) at `target_index` into the window.
fn apply_summary(window: &MainWindow, totals: [(f32, f32); 2], counts: [usize; 2], semester: i32, target_index: i32) {
    const TARGETS: [f32; 4] = [4.00, 4.50, 4.75, 5.00];
    let idx = (target_index.clamp(0, 3)) as usize;
    let sem = if semester == 1 { 0 } else { 1 };
    let (avg, count, needed, note, tone) = summary_for(totals[sem], counts[sem], TARGETS[idx]);
    window.set_summary_average(avg.as_str().into());
    window.set_summary_count(count.as_str().into());
    window.set_needed_value(needed.as_str().into());
    window.set_needed_note(note.as_str().into());
    window.set_needed_tone(tone);
}

async fn update_grades_ui(window_weak: slint::Weak<MainWindow>, state: AppState) {
    let categories_map = state.grade_categories.lock().await;
    let comments_map = state.grade_comments.lock().await;
    let subjects_map = state.subjects.lock().await;
    let teachers_map = state.teachers.lock().await;
    let grades_list = state.grades.lock().await;

    let mut grades_s1: HashMap<i64, Vec<UIGrade>> = HashMap::new();
    let mut grades_s2: HashMap<i64, Vec<UIGrade>> = HashMap::new();
    let mut sums_s1: HashMap<i64, (f32, f32)> = HashMap::new();
    let mut sums_s2: HashMap<i64, (f32, f32)> = HashMap::new();
    let mut flat_dashboard_grades: Vec<DashboardGrade> = Vec::new();
    let mut csv_rows: Vec<Vec<String>> = Vec::new();

    for g in grades_list.iter() {
            let subj_id = g.subject.as_ref().and_then(|s| s.id).unwrap_or(0);
            let cat_id = g.category.as_ref().and_then(|c| c.id).unwrap_or(0);
            
            let cat_opt = categories_map.get(&cat_id);
            let cat_name = cat_opt.and_then(|c| c.name.clone()).unwrap_or("?".into());
            let weight = cat_opt.and_then(|c| c.weight).unwrap_or(0.0);
            
            let teacher_id = g.added_by.as_ref().and_then(|u| u.id).unwrap_or(0);
            let teacher_name = teachers_map.get(&teacher_id).cloned().unwrap_or("?".into());

            let val_str = g.grade.clone().unwrap_or("?".into());
            let semester = g.semester.unwrap_or(0); // 1 or 2 usually
            
            // Calculate value for average
            if let Some(val) = parse_grade_value(&val_str) {
                if weight > 0.0 {
                    let entry = if semester == 1 { 
                    sums_s1.entry(subj_id).or_insert((0.0, 0.0)) 
                    } else { 
                    sums_s2.entry(subj_id).or_insert((0.0, 0.0)) 
                    };
                    entry.0 += val * weight;
                    entry.1 += weight;
                }
            }

            // Color logic
            let is_simulated = cat_id < 0; // Negative ID used for simulation
            let color = if is_simulated {
                 slint::Color::from_rgb_u8(100, 100, 255) // distinct blue/purple for simulated
            } else if let Some(v) = parse_grade_value(&val_str) {
                if v >= 5.0 { slint::Color::from_rgb_u8(34, 197, 94) }
                else if v >= 4.0 { slint::Color::from_rgb_u8(59, 130, 246) }
                else if v >= 3.0 { slint::Color::from_rgb_u8(234, 179, 8) }
                else if v >= 2.0 { slint::Color::from_rgb_u8(249, 115, 22) }
                else { slint::Color::from_rgb_u8(239, 68, 68) }
            } else {
                slint::Color::from_rgb_u8(107, 114, 128)
            };
            
            let mut grade_comment_texts = Vec::new();
            if let Some(comment_refs) = &g.comments {
                for comment_ref in comment_refs {
                    let comment_id = comment_ref.id.unwrap_or(0);
                    if let Some(comment_text) = comments_map.get(&comment_id) {
                        grade_comment_texts.push(comment_text.clone());
                    } else {
                        log::info!("Grade has comment ID {}, but it was not found in comments map!", comment_id);
                    }
                }
            }
            

            let comment_text = grade_comment_texts.join(", ");
            let combined_desc = format!("{} ({})", cat_name, teacher_name);
            
            // Format weight (check if integer)
            let weight_str = if (weight % 1.0).abs() < 0.01 {
                format!("{:.0}", weight)
            } else {
                format!("{:.1}", weight)
            };

            let ui_grade = UIGrade {
                value: val_str.clone().into(),
                color: color.into(),
                desc: combined_desc.into(), 
                date: g.add_date.clone().unwrap_or("-".into()).into(),
                weight: weight_str.clone().into(),
                comment: comment_text.clone().into(),
            };
            
            // If simulated, assume semester 2 (current)
            let sem_final = if semester == 0 { 2 } else { semester };

            if sem_final == 1 {
                grades_s1.entry(subj_id).or_insert(Vec::new()).push(ui_grade);
            } else {
                grades_s2.entry(subj_id).or_insert(Vec::new()).push(ui_grade);
            }

            let subj_name = subjects_map.get(&subj_id).cloned().unwrap_or(format!("Subject {}", subj_id));

            // Both semesters land in the file, each row labelled with the one
            // it came from — the export is the whole book, not the page.
            csv_rows.push(vec![
                subj_name.clone(),
                sem_final.to_string(),
                val_str.clone(),
                weight_str.clone(),
                cat_name.clone(),
                g.add_date.clone().unwrap_or_default(),
                teacher_name.clone(),
                comment_text.clone(),
            ]);
            flat_dashboard_grades.push(DashboardGrade {
                subject: subj_name.into(),
                grade: val_str.clone().into(),
                date: g.add_date.clone().unwrap_or("-".into()).into(),
                tone: color.into(),
            });
    }

    // Sorted the way a person reads the file: subject, then semester, then
    // date. The API order is by id, which looks like noise in Excel.
    csv_rows.sort_by(|a, b| {
        a[0].to_lowercase()
            .cmp(&b[0].to_lowercase())
            .then_with(|| a[1].cmp(&b[1]))
            .then_with(|| a[5].cmp(&b[5]))
    });
    if let Ok(mut slot) = GRADE_CSV_ROWS.lock() {
        *slot = csv_rows;
    }

    flat_dashboard_grades.sort_by(|a, b| b.date.cmp(&a.date));
    flat_dashboard_grades.truncate(5);

    let grades_per_semester = (
        grades_s1.values().map(|v| v.len()).sum::<usize>(),
        grades_s2.values().map(|v| v.len()).sum::<usize>(),
    );

    let mut all_subjects: HashSet<i64> = HashSet::new();
    all_subjects.extend(grades_s1.keys());
    all_subjects.extend(grades_s2.keys());

    let mut ui_list_raw = Vec::new();
    for subj_id in all_subjects {
            let subj_name = subjects_map.get(&subj_id).cloned().unwrap_or(format!("Subject {}", subj_id));
            
            // Helper for average
            let get_avg = |sums: &HashMap<i64, (f32, f32)>| -> String {
                if let Some((w_sum, w_total)) = sums.get(&subj_id) {
                    if *w_total > 0.0 { format!("{:.2}", w_sum / w_total) } else { "-".to_string() }
                } else { "-".to_string() }
            };

            let avg_s1 = get_avg(&sums_s1);
            let avg_s2 = get_avg(&sums_s2);
            
            let list_s1 = grades_s1.remove(&subj_id).unwrap_or_default();
            let list_s2 = grades_s2.remove(&subj_id).unwrap_or_default();

            // Default to S2
            let avg_current = avg_s2.clone();
            let list_current = list_s2.clone();

            ui_list_raw.push((subj_id, subj_name, avg_current, list_current, avg_s1, list_s1, avg_s2, list_s2));
    }
    
    // Sort by subject name
    ui_list_raw.sort_by(|a, b| a.0.cmp(&b.0));

    // Per-subject sums collapse into one pair per semester — the whole book,
    // weighted, which is what the summary card and the target calculator need.
    let totals: [(f32, f32); 2] = [
        sums_s1.values().fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1)),
        sums_s2.values().fold((0.0, 0.0), |a, b| (a.0 + b.0, a.1 + b.1)),
    ];
    let counts: [usize; 2] = [grades_per_semester.0, grades_per_semester.1];

    // Cached so the target calculator can answer on a keystroke instead of
    // re-walking the grade book.
    if let Ok(mut slot) = GRADE_SUMMARY.lock() {
        *slot = (totals, counts);
    }

    // Update UI
    let _ = slint::invoke_from_event_loop(move || {
            let mut final_list = Vec::new();
            for (subject_id, name, avg, grades, avg1, grades1, avg2, grades2) in ui_list_raw {
                final_list.push(UISubjectGrades {
                    id: subject_id as i32,
                    subject_name: name.into(),
                    average: avg.into(),
                    grades: std::rc::Rc::new(slint::VecModel::from(grades)).into(),
                    average_s1: avg1.into(),
                    grades_s1: std::rc::Rc::new(slint::VecModel::from(grades1)).into(),
                    average_s2: avg2.into(),
                    grades_s2: std::rc::Rc::new(slint::VecModel::from(grades2)).into(),
                });
            }
            let model = std::rc::Rc::new(slint::VecModel::from(final_list));
            let db_model = std::rc::Rc::new(slint::VecModel::from(flat_dashboard_grades));

            if let Some(window) = window_weak.upgrade() {
                // The view opens on semester 2 because that is the one that is
                // current for most of the year — but in the autumn every subject
                // then reads "brak ocen w tym semestrze" and the page looks
                // broken. On the first load, open on the semester that actually
                // has something in it; after that the user's choice stands.
                if FIRST_GRADES_LOAD.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    let s1: usize = grades_per_semester.0;
                    let s2: usize = grades_per_semester.1;
                    if s2 == 0 && s1 > 0 {
                        window.set_grades_semester(1);
                    }
                }

                window.set_grades_list(model.into());
                window.set_dashboard_recent_grades(db_model.into());
                apply_summary(
                    &window,
                    totals,
                    counts,
                    window.get_grades_semester(),
                    window.get_grades_target(),
                );
            }
    });
}
 

async fn fetch_timetable_data(client: LibrusClient, window_weak: slint::Weak<MainWindow>, week_start_str: String, state: AppState) {
    let timetable_json_res = client.fetch_timetable(&week_start_str).await;
    let events_res = client.fetch_events().await;

    if let Ok(json) = timetable_json_res {
        let parsed_days = LibrusClient::parse_timetable(&json);
        
        // Process events
        let mut events_map: HashMap<(String, i32), Vec<(String, String)>> = HashMap::new();
        if let Ok(events) = events_res {
            let event_cats = state.event_categories.lock().await;
            for e in events {
                if let Some(date) = &e.date {
                    let l_no = e.lesson_no.unwrap_or(0);
                    let cat_id = e.category.as_ref().and_then(|c| c.id).unwrap_or(0);
                    let cat_name = event_cats.get(&cat_id).cloned().unwrap_or("?".to_string());
                    let content = e.content.clone().unwrap_or("".to_string());
                    
                    if !content.is_empty() {
                         events_map.entry((date.clone(), l_no)).or_insert(Vec::new()).push((cat_name, content));
                    }
                }
            }
        }
        
        // Cache locks
        let subjects_map = state.subjects.lock().await;
        let teachers_map = state.teachers.lock().await;
        let classrooms_map = state.classrooms.lock().await;

        // Helper closures
        let resolve_subject = |id_ref: &Option<librus_front::api::models::IdRef>| -> String {
            id_ref.as_ref().map(|s| {
                let id = s.id.unwrap_or(0);
                subjects_map.get(&id).cloned().unwrap_or(format!("Subject {}", id))
            }).unwrap_or("?".into())
        };
        let resolve_teacher = |id_ref: &Option<librus_front::api::models::IdRef>| -> String {
            id_ref.as_ref().map(|t| {
                let id = t.id.unwrap_or(0);
                teachers_map.get(&id).cloned().unwrap_or(format!("Teacher {}", id))
            }).unwrap_or("?".into())
        };
        let resolve_room = |id_ref: &Option<librus_front::api::models::IdRef>| -> String {
            id_ref.as_ref().and_then(|c| c.id).map(|id| {
                classrooms_map.get(&id).and_then(|r| r.name.clone().or(r.symbol.clone()))
                    .unwrap_or(format!("{}", id))
            }).unwrap_or("-".into())
        };

        // Build grid: slot_no -> day_index -> UIGridCell
        // day_index is 0=Mon .. 4=Fri based on parsed date position
        let mut day_headers: Vec<String> = Vec::new();
        let mut date_to_day_idx: HashMap<String, usize> = HashMap::new();

        // Sort dates and assign day indices, filtering empty weekends
        let mut sorted_dates: Vec<String> = parsed_days.iter().map(|(d, _)| d.clone()).collect();
        sorted_dates.sort();
        
        // Filter out Sat/Sun that have no lessons
        sorted_dates.retain(|date_str| {
            if let Ok(d) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
                let weekday = d.weekday();
                if weekday == chrono::Weekday::Sat || weekday == chrono::Weekday::Sun {
                    // Keep only if this day has actual lessons
                    parsed_days.iter()
                        .find(|(ds, _)| ds == date_str)
                        .map(|(_, lessons)| !lessons.is_empty())
                        .unwrap_or(false)
                } else {
                    true // Always keep weekdays
                }
            } else {
                true
            }
        });

        for (i, date_str) in sorted_dates.iter().enumerate() {
            date_to_day_idx.insert(date_str.clone(), i);
            let header = if let Ok(d) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
                let day_name = match d.weekday() {
                    chrono::Weekday::Mon => "Pon",
                    chrono::Weekday::Tue => "Wt",
                    chrono::Weekday::Wed => "Śr",
                    chrono::Weekday::Thu => "Czw",
                    chrono::Weekday::Fri => "Pt",
                    chrono::Weekday::Sat => "Sob",
                    chrono::Weekday::Sun => "Nd",
                };
                format!("{} {}", day_name, d.format("%d.%m"))
            } else {
                format!("Dzień {}", i + 1)
            };
            day_headers.push(header);
        }

        let today_str = chrono::Local::now().format("%Y-%m-%d").to_string();
        
        let mut next_day_date = String::new();
        let mut next_day_lessons: Vec<DashboardLesson> = Vec::new();
        
        for (d, lessons) in &parsed_days {
            if d >= &today_str && !lessons.is_empty() {
                next_day_date = d.clone();
                for l in lessons {
                     if l.is_canceled.unwrap_or(false) { continue; }
                     let subj = resolve_subject(&l.subject);
                     let h_from = l.hour_from.clone().unwrap_or_default();
                     let h_to = l.hour_to.clone().unwrap_or_default();
                     let time = format!("{} - {}", h_from, h_to);
                     next_day_lessons.push(DashboardLesson {
                         time: time.into(),
                         subject: subj.into(),
                     });
                }
                break;
            }
        }

        let num_days = day_headers.len();
        // slot_no -> (hour_from, hour_to, [UIGridCell; num_days])
        let mut grid: HashMap<i32, (String, String, Vec<UIGridCell>)> = HashMap::new();

        for (date_str, lessons) in &parsed_days {
            let day_idx = *date_to_day_idx.get(date_str).unwrap_or(&0);

            for l in lessons {
                let lesson_no = l.lesson_no.unwrap_or(0);
                let is_sub = l.is_substitution_class.unwrap_or(false);
                let is_can = l.is_canceled.unwrap_or(false);

                let subject_name = resolve_subject(&l.subject);
                let teacher_name = resolve_teacher(&l.teacher);
                let room_name = resolve_room(&l.classroom);
                let hour_from = l.hour_from.clone().unwrap_or_default();
                let hour_to = l.hour_to.clone().unwrap_or_default();

                // Classify lesson type (Szkolny logic)
                let (lesson_type, change_info) = if is_sub && is_can {
                    // Shifted source: lesson moved away from this slot
                    let info = if let Some(new_date) = &l.new_date {
                        let new_no = l.new_lesson_no.unwrap_or(0);
                        format!("→ {} #{}", new_date, new_no)
                    } else {
                        String::new()
                    };
                    (3i32, info) // TYPE_SHIFTED_SOURCE
                } else if is_sub && !is_can {
                    // Check if it's a change (same slot) or shifted target (different slot)
                    let org_date = l.org_date.as_deref().unwrap_or("");
                    let org_lesson_no = l.org_lesson_no.unwrap_or(lesson_no);
                    
                    if org_date == date_str.as_str() && org_lesson_no == lesson_no {
                        // TYPE_CHANGE: same slot, teacher/subject changed
                        let mut parts = Vec::new();
                        if let Some(oid) = l.org_subject.as_ref().and_then(|x| x.id) {
                            if let Some(name) = subjects_map.get(&oid) {
                                parts.push(name.clone());
                            }
                        }
                        if let Some(tid) = l.org_teacher.as_ref().and_then(|x| x.id) {
                            if let Some(t) = teachers_map.get(&tid) {
                                parts.push(format!("({})", t));
                            }
                        }
                        let info = if !parts.is_empty() {
                            format!("było: {}", parts.join(" "))
                        } else {
                            String::new()
                        };
                        (2, info) // TYPE_CHANGE
                    } else {
                        // TYPE_SHIFTED_TARGET: lesson moved here from another slot
                        let info = if !org_date.is_empty() {
                            format!("← {} #{}", org_date, org_lesson_no)
                        } else {
                            // Fallback: just show original info
                            let mut parts = Vec::new();
                            if let Some(oid) = l.org_subject.as_ref().and_then(|x| x.id) {
                                if let Some(name) = subjects_map.get(&oid) {
                                    parts.push(name.clone());
                                }
                            }
                            if let Some(tid) = l.org_teacher.as_ref().and_then(|x| x.id) {
                                if let Some(t) = teachers_map.get(&tid) {
                                    parts.push(format!("({})", t));
                                }
                            }
                            if !parts.is_empty() {
                                format!("było: {}", parts.join(" "))
                            } else {
                                String::new()
                            }
                        };
                        (4, info) // TYPE_SHIFTED_TARGET
                    }
                } else if is_can {
                    // TYPE_CANCELLED: plain cancellation
                    (1, String::new())
                } else {
                    // TYPE_NORMAL
                    (0, String::new())
                };

                // Lookup event
                let (event_content, event_category) = if let Some(evs) = events_map.get(&(date_str.clone(), lesson_no)) {
                    let contents = evs.iter().map(|(_, c)| c.clone()).collect::<Vec<_>>().join("\n");
                    let categories = evs.iter().map(|(c, _)| c.clone()).collect::<Vec<_>>().join(", ");
                    (contents, format!("Wydarzenie • {}", categories))
                } else {
                    ("".to_string(), "".to_string())
                };

                let cell = UIGridCell {
                    has_lesson: true,
                    subject: subject_name.into(),
                    teacher: teacher_name.into(),
                    room: room_name.into(),
                    hour_from: hour_from.clone().into(),
                    hour_to: hour_to.clone().into(),
                    lesson_type: lesson_type,
                    event_content: event_content.into(),
                    event_category: event_category.into(),
                    change_info: change_info.into(),
                };

                let entry = grid.entry(lesson_no).or_insert_with(|| {
                    let empty_cells: Vec<UIGridCell> = (0..num_days).map(|_| UIGridCell {
                        has_lesson: false,
                        subject: "".into(),
                        teacher: "".into(),
                        room: "".into(),
                        hour_from: "".into(),
                        hour_to: "".into(),
                        lesson_type: 0,
                        event_content: "".into(),
                        event_category: "".into(),
                        change_info: "".into(),
                    }).collect();
                    (hour_from.clone(), hour_to.clone(), empty_cells)
                });

                // Update hour range if needed
                if entry.0.is_empty() && !hour_from.is_empty() {
                    entry.0 = hour_from;
                    entry.1 = hour_to;
                }

                if day_idx < entry.2.len() {
                    entry.2[day_idx] = cell;
                }
            }
        }
        
        // Sort by slot number and collect raw data (no ModelRc yet – those are not Send)
        let mut slot_numbers: Vec<i32> = grid.keys().cloned().collect();
        slot_numbers.sort();

        let mut raw_rows: Vec<(i32, String, String, Vec<UIGridCell>)> = Vec::new();
        for slot_no in slot_numbers {
            if let Some((hour_from, hour_to, cells)) = grid.remove(&slot_no) {
                raw_rows.push((slot_no, hour_from, hour_to, cells));
            }
        }

        // Build day headers as plain strings (Send)
        let ui_day_headers: Vec<slint::SharedString> = day_headers.into_iter().map(|s| s.into()).collect();

        // Determine today's column index
        let today_str = chrono::Local::now().format("%Y-%m-%d").to_string();
        let today_col: i32 = sorted_dates.iter()
            .position(|d| d == &today_str)
            .map(|p| p as i32)
            .unwrap_or(-1);

        // Update UI – construct ModelRc on the UI thread
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = window_weak.upgrade() {
                let ui_rows: Vec<UIGridRow> = raw_rows.into_iter().map(|(no, hf, ht, cells)| {
                    UIGridRow {
                        no,
                        hour_from: hf.into(),
                        hour_to: ht.into(),
                        cells: std::rc::Rc::new(slint::VecModel::from(cells)).into(),
                    }
                }).collect();

                let rows_model = std::rc::Rc::new(slint::VecModel::from(ui_rows));
                let headers_model = std::rc::Rc::new(slint::VecModel::from(ui_day_headers));
                let db_tt_model = std::rc::Rc::new(slint::VecModel::from(next_day_lessons));

                window.set_timetable_grid_rows(rows_model.into());
                window.set_timetable_day_headers(headers_model.into());
                window.set_timetable_week_range(week_start_str.into());
                window.set_timetable_today_col(today_col);
                window.set_dashboard_next_day_timetable(db_tt_model.into());
                window.set_dashboard_next_day_timetable_date(next_day_date.into());
            }
        });
    }
}

/// Silently prefetch adjacent weeks to warm cache for smooth navigation
fn prefetch_adjacent_weeks(client: LibrusClient, week_start_str: &str) {
    if let Ok(base_date) = NaiveDate::parse_from_str(week_start_str, "%Y-%m-%d") {
        for offset in &[-14i64, -7, 7, 14] {
            let adj_date = base_date + Duration::days(*offset);
            let adj_str = adj_date.format("%Y-%m-%d").to_string();
            let client_clone = client.clone();
            tokio::spawn(async move {
                let _ = client_clone.fetch_timetable(&adj_str).await;
            });
        }
    }
}

async fn fetch_announcements_data(client: LibrusClient, window_weak: slint::Weak<MainWindow>, state: AppState) {
    if let Ok(notices) = client.fetch_announcements().await {
        let teachers_map = state.teachers.lock().await;

        let mut ui_notices = Vec::new();
        for n in notices {
            let author_id = n.added_by.as_ref().and_then(|id| id.id).unwrap_or(0);
            let author = teachers_map.get(&author_id).cloned().unwrap_or("?".to_string());
            
            ui_notices.push(UIAnnouncement {
                subject: n.subject.unwrap_or("No Subject".into()).into(),
                content: n.content.unwrap_or("".into()).into(),
                author: author.into(),
                date: n.creation_date.unwrap_or(n.start_date.unwrap_or("-".into())).into(),
            });
        }
        
        // Sort by date desc
        ui_notices.sort_by(|a, b| b.date.cmp(&a.date));

        let mut db_notices = Vec::new();
        for n in ui_notices.iter().take(3) {
            db_notices.push(DashboardAnnouncement {
                title: n.subject.clone(),
                date: n.date.clone(),
            });
        }

        let _ = slint::invoke_from_event_loop(move || {
             let model = std::rc::Rc::new(slint::VecModel::from(ui_notices));
             let db_model = std::rc::Rc::new(slint::VecModel::from(db_notices));
             if let Some(window) = window_weak.upgrade() {
                 window.set_announcements_list(model.into());
                 window.set_dashboard_recent_announcements(db_model.into());
             }
        });
    }
}

async fn fetch_attendances_data(client: LibrusClient, window_weak: slint::Weak<MainWindow>, state: AppState) {
    if let Ok(atts) = client.fetch_attendances().await {
        // Cloned, not borrowed: these guards used to be held across the lesson
        // requests below, so every other fetch that needed `subjects` waited for
        // a network round trip it had nothing to do with. The maps hold a few
        // dozen entries; copying them costs less than one HTTP round trip.
        let types_map = state.attendance_types.lock().await.clone();
        // subjects_map is used if lesson fetching fails or for fallback
        let subjects_map = state.subjects.lock().await.clone();
        let classrooms_map = state.classrooms.lock().await.clone();

        // 1. Collect Lesson IDs
        let mut lesson_ids: Vec<i64> = atts.iter()
            .filter_map(|a| a.lesson.as_ref().and_then(|l| l.id))
            .collect();
        lesson_ids.sort();
        lesson_ids.dedup();

        // 2. Fetch Lessons in Chunks
        let mut lesson_details: HashMap<i64, Lesson> = HashMap::new();
        for chunk in lesson_ids.chunks(20) { // Fetch 20 at a time
            if let Ok(lessons) = client.fetch_lessons(chunk.to_vec()).await {
                for l in lessons {
                    if let Some(id) = l.id {
                        lesson_details.insert(id, l);
                    }
                }
            }
        }

        let mut ui_atts = Vec::new();
        let mut present_count = 0;
        let mut total_count = 0;
        
        for a in atts {
            let date = a.date.clone().unwrap_or("-".into());
            let lesson_no = a.lesson_no.unwrap_or(0);
            
            // Resolve Type
            let type_id = a.attendance_type.as_ref().and_then(|t| t.id).unwrap_or(0);
            let type_entry = types_map.get(&type_id);
            let type_name = type_entry.and_then(|t| t.name.clone()).unwrap_or("?".into());
            let type_short = type_entry.and_then(|t| t.short.clone()).unwrap_or("?".into());
            let color_hex = type_entry.and_then(|t| t.color_rgb.clone()).unwrap_or("888888".into());
            let color = hex_to_color(&color_hex);
            
            // Resolve Stats
            if let Some(t) = type_entry {
                if t.is_presence_kind.unwrap_or(false) {
                    present_count += 1;
                }
                total_count += 1;
            }
            
            // Resolve Subject & Topic & Classroom
            let mut subject_name = "-".to_string();
            let topic = "".to_string(); // Not available in Attendance or Lesson?
            // Wait, Lesson has Topic? No, Lesson has Subject, Teacher, Class.
            
            if let Some(l_id) = a.lesson.as_ref().and_then(|l| l.id) {
                if let Some(details) = lesson_details.get(&l_id) {
                    // Get Subject
                   if let Some(s_id) = details.subject.as_ref().and_then(|s| s.id) {
                        subject_name = subjects_map.get(&s_id).cloned().unwrap_or(format!("Subject {}", s_id));
                   }
                   // Append Classroom
                   if let Some(c_id) = details.classroom.as_ref().and_then(|c| c.id) {
                       if let Some(c_obj) = classrooms_map.get(&c_id) {
                           let c_name = c_obj.name.as_ref().or(c_obj.symbol.as_ref()).cloned().unwrap_or("?".into());
                           subject_name = format!("{} [{}]", subject_name, c_name);
                       }
                   }
                }
            }
            
             ui_atts.push(UIAttendance {
                 id: format!("{}", a.id.as_ref().map(|v| v.to_string()).unwrap_or("0".into())).into(),
                 date: date.into(),
                 type_name: type_name.into(),
                 subject: subject_name.into(),
                 lesson_no: lesson_no,
                 color: color.into(),
                 symbol: type_short.into(),
                 topic: topic.into(),
             });
        }
        
        // Sort by date desc
        ui_atts.sort_by(|a, b| b.date.cmp(&a.date));

        let freq = if total_count > 0 {
            format!("{:.1}%", (present_count as f32 / total_count as f32) * 100.0)
        } else {
            "0%".into()
        };
        
        // Calculate Stats
        let mut subject_stats: HashMap<String, (i32, i32, i32, i32, i32)> = HashMap::new(); // Name -> (Pres, Unexc, Exc, Late, Total)
        
        for a in &ui_atts {
             let subj = a.subject.to_string();
             let type_short = a.symbol.to_string().to_lowercase();
             let type_name = a.type_name.to_string().to_lowercase();
             
             let entry = subject_stats.entry(subj).or_insert((0, 0, 0, 0, 0));
             entry.4 += 1; // Total
             
             // Logic: Check specific traits first
             
             // 1. Excused (Usprawiedliwione / Zwolnienie)
             if type_short == "u" || type_short == "zw" || type_name.contains("uspraw") || type_name.contains("zwoln") {
                 entry.2 += 1; // Excused
             } 
             // 2. Unexcused Absence (Nieobecność - must check this BEFORE "obecn")
             else if type_short == "nb" || type_name.contains("nieobecn") {
                 entry.1 += 1; // Unexcused
             } 
             // 3. Late (Spóźnienie)
             else if type_short == "sp" || type_name.contains("spóźn") {
                 entry.3 += 1; // Late
                 entry.0 += 1; // Late counts as present in most stats
             }
             // 4. Present (Obecność)
             else if type_short == "ob" || type_name.contains("obecn") || type_name.contains("wycieczka") || type_name.contains("delegacja") {
                 entry.0 += 1; // Pres
             }
        }
        
        let mut ui_stats = Vec::new();
        for (name, (pres, unexc, exc, late, total)) in subject_stats {
             let freq_val = if total > 0 { (pres as f32 / total as f32) * 100.0 } else { 0.0 };
             let freq_str = format!("{:.0}%", freq_val);
             
             ui_stats.push(UIAttendanceSubject {
                 id: 0,
                 name: name.into(),
                 presence_count: pres,
                 absence_unexcused_count: unexc,
                 absence_excused_count: exc,
                 late_count: late,
                 total_count: total,
                 frequency: freq_str.into(),
             });
        }
        ui_stats.sort_by(|a, b| a.name.cmp(&b.name));

        // The statute's line is 50% of a subject's lessons. Anything at or over
        // it means the teacher may refuse to classify, so it is worth saying
        // before the term ends rather than after.
        let mut over: Vec<String> = Vec::new();
        let mut near: Vec<String> = Vec::new();
        for s in &ui_stats {
            let pct = librus_front::attendance::unexcused_share(
                s.absence_unexcused_count,
                s.total_count,
            ) * 100.0;
            let label = format!("{} ({:.0}%)", s.name, pct);
            match librus_front::attendance::risk(s.absence_unexcused_count, s.total_count) {
                librus_front::attendance::Risk::Over => over.push(label),
                librus_front::attendance::Risk::Near => near.push(label),
                librus_front::attendance::Risk::Safe => {}
            }
        }
        let over_count = over.len() as i32;
        let over_text = if over.is_empty() {
            String::new()
        } else {
            format!(
                "Nieusprawiedliwione przekraczają 50% lekcji: {}. Nauczyciel może nie sklasyfikować.",
                over.join(", ")
            )
        };
        let near_text = if near.is_empty() {
            String::new()
        } else {
            format!("Blisko progu 50%: {}.", near.join(", "))
        };

        let _ = slint::invoke_from_event_loop(move || {
             let model = std::rc::Rc::new(slint::VecModel::from(ui_atts));
             let stats_model = std::rc::Rc::new(slint::VecModel::from(ui_stats));
             if let Some(window) = window_weak.upgrade() {
                 window.set_attendances_list(model.into());
                 window.set_attendance_stats(stats_model.into());
                 window.set_attendance_frequency(freq.into());
                 window.set_attendance_risk_count(over_count);
                 window.set_attendance_risk_text(over_text.as_str().into());
                 window.set_attendance_near_text(near_text.as_str().into());
             }
        });
    }
}

/// Short, human-readable reason for a failed messages handshake. The raw error
/// carries HTTP statuses and XML fragments; the user needs to know whether to
/// retry or to log in again.
fn friendly_messages_error(e: &anyhow::Error) -> String {
    let raw = format!("{e:#}");
    let lower = raw.to_lowercase();

    if lower.contains("no saved credentials") {
        return "Brak zapisanych danych logowania. Wyloguj się i zaloguj ponownie.".to_string();
    }
    if lower.contains("przerwa") {
        return "Librus ma przerwę techniczną. Spróbuj później.".to_string();
    }
    if lower.contains("captcha") {
        return "Librus poprosił o captchę — zaloguj się w przeglądarce i wróć tutaj.".to_string();
    }
    if lower.contains("timeout") || lower.contains("timed out") || lower.contains("connect") {
        return "Brak połączenia z Librusem. Sprawdź internet.".to_string();
    }

    raw.chars().take(160).collect()
}

fn set_messages_loading(window_weak: &slint::Weak<MainWindow>, loading: bool) {
    let window_weak = window_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = window_weak.upgrade() {
            window.set_messages_loading(loading);
            if loading {
                window.set_messages_error("".into());
            }
        }
    });
}

/// Inbox, unread counter and the tray badge.
///
/// Uses the JSON API (`/api/inbox/...`): one request instead of the XML
/// handshake, and it carries the attachment flag the list view needs.
async fn fetch_messages_data(client: LibrusClient, window_weak: slint::Weak<MainWindow>) {
    set_messages_loading(&window_weak, true);

    match client.fetch_inbox_rest(60).await {
        Ok(messages) => {
            announce_new_messages(&messages);

            let mut ui_messages = Vec::with_capacity(messages.len());
            let mut unread = 0i32;

            for msg in messages {
                let date_str = msg
                    .send_date
                    .split('T')
                    .next()
                    .unwrap_or(&msg.send_date)
                    .to_string();
                let is_read = msg.read_date.is_some();
                if !is_read {
                    unread += 1;
                }

                ui_messages.push(UIMessage {
                    id: msg.id as i32,
                    subject: msg.subject.into(),
                    sender: msg.sender_name.into(),
                    date: date_str.into(),
                    read: is_read,
                    has_attachments: msg.has_attachments,
                });
            }

            // The API already answers newest-first, which is what the list wants.
            log::info!("[messages] {} wiadomości, {} nieprzeczytanych", ui_messages.len(), unread);
            tray::update(|t| t.unread = unread);

            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = window_weak.upgrade() {
                    let model = std::rc::Rc::new(slint::VecModel::from(ui_messages));
                    window.set_messages_list(model.clone().into());
                    // A fresh inbox clears whatever was typed before: the
                    // filter would otherwise hide the new mail that the
                    // notification just announced.
                    window.set_visible_messages_list(model.into());
                    window.set_messages_search("".into());
                    window.set_messages_unread_only(false);
                    window.set_messages_loading(false);
                    window.set_messages_error("".into());
                    window.set_unread_count(unread);
                }
            });
        }
        Err(e) => {
            log::error!("Failed to fetch messages: {e:?}");
            let msg = friendly_messages_error(&e);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = window_weak.upgrade() {
                    window.set_messages_loading(false);
                    window.set_messages_error(msg.into());
                }
            });
        }
    }
}

async fn fetch_homework_data(client: LibrusClient, window_weak: slint::Weak<MainWindow>, state: AppState) {
    // 1. Fetch Categories (if empty)
    {
        let is_empty = state.homework_categories.lock().await.is_empty();
        if is_empty {
            if let Ok(new_cats) = client.fetch_homework_categories().await {
                // Re-acquire only to write, so the request above is not made
                // while holding the lock other tasks need.
                let mut cats = state.homework_categories.lock().await;
                for c in new_cats {
                    if let Some(id) = c.id {
                        cats.insert(id, c);
                    }
                }
            }
        }
    }
    
    // 2. Fetch Homework
    // Calculate start of the school year (Sept 1st)
    let today = chrono::Local::now().date_naive();
    let current_year = today.year();
    let start_year = if today.month() >= 9 {
        current_year
    } else {
        current_year - 1
    };
    
    let from = format!("{}-09-01", start_year);
    let to = (today + chrono::Duration::days(30)).format("%Y-%m-%d").to_string();

    // Use Synergia Scraping for Homework
    match client.fetch_homework_via_synergia(Some(&from), Some(&to)).await {
        Ok(homeworks) => {
            log::info!("Fetched {} homework entries via Synergia scraping.", homeworks.len());
            let subjects_map = state.subjects.lock().await;
            // let cats_map = state.homework_categories.lock().await;
            let teachers_map = state.teachers.lock().await;
            
            let mut ui_homeworks = Vec::new();
            
            for hw in homeworks {
                 // For scraped data, we check transient fields first
                 
                 let subject_name: slint::SharedString = if let Some(name) = &hw.scraped_subject {
                     name.clone().into()
                 } else {
                     let subj_id = hw.subject.as_ref().and_then(|s| s.id).unwrap_or(0);
                     subjects_map.get(&subj_id).cloned().unwrap_or("?".into()).into()
                 };

                 let category: slint::SharedString = if let Some(cat) = &hw.scraped_category {
                     cat.clone().into()
                 } else {
                     let cat_id = hw.category.as_ref().and_then(|c| c.id).unwrap_or(0);
                     // cats_map is not locked here currently, assumed default or fixed
                     if cat_id == -1 {
                         "Zadanie domowe".into()
                     } else {
                         // cats_map.get(&cat_id)...
                         "Zadanie domowe".into()
                     }
                 };
                 
                 let author: slint::SharedString = if let Some(teacher) = &hw.scraped_teacher {
                     teacher.clone().into()
                 } else {
                     let author_id = hw.created_by.as_ref().and_then(|u| u.id).unwrap_or(0);
                     teachers_map.get(&author_id).cloned().unwrap_or("?".into()).into()
                 };
                 
                 let date = hw.date.clone().unwrap_or("-".into());
                 
                 ui_homeworks.push(UIHomework {
                     id: hw.id.unwrap_or(0) as i32,
                     subject: subject_name,
                     content: hw.content.unwrap_or("".into()).into(),
                     date: date.into(),
                     category: category,
                     author: author,
                     done: false,
                 });
            }

            // The ticks are ours, not Librus's — stamp them in from the local
            // state file so a refresh does not silently untick everything.
            let done_ids = store::done_homework();
            for hw in ui_homeworks.iter_mut() {
                hw.done = done_ids.contains(&(hw.id as i64));
            }
            let done_count = ui_homeworks.iter().filter(|h| h.done).count() as i32;
            
            // Sort by date desc
            ui_homeworks.sort_by(|a, b| b.date.cmp(&a.date));

            let today_str = chrono::Local::now().format("%Y-%m-%d").to_string();
            let mut db_hw = ui_homeworks.clone();
            // Upcomming means date >= today
            db_hw.retain(|h| h.date.as_str() >= today_str.as_str());
            db_hw.sort_by(|a, b| a.date.cmp(&b.date)); // ascending for upcoming
            db_hw.truncate(3);
            
            let mut db_hw_final = Vec::new();
            for h in db_hw {
                db_hw_final.push(DashboardHomework {
                     subject: h.subject.clone(),
                     content: h.content.clone(),
                     date: h.date.clone(),
                });
            }
            
            let _ = slint::invoke_from_event_loop(move || {
                 let model = std::rc::Rc::new(slint::VecModel::from(ui_homeworks));
                 let db_model = std::rc::Rc::new(slint::VecModel::from(db_hw_final));
                 if let Some(window) = window_weak.upgrade() {
                     window.set_homework_list(model.into());
                     window.set_homework_done_count(done_count);
                     window.set_dashboard_upcoming_homework(db_model.into());
                 }
            });
        }
        Err(e) => {
            log::error!("Failed to fetch homework via Synergia: {:?}", e);
            // Fallback to API if sync fails? 
            // For now just error is enough debug info.
        }
    }
}

async fn fetch_events_data(client: LibrusClient, window_weak: slint::Weak<MainWindow>, state: AppState) {
    if let Ok(events) = client.fetch_events().await {
        let subjects_map = state.subjects.lock().await;
        let event_cats = state.event_categories.lock().await;
        let teachers_map = state.teachers.lock().await;
        
        let mut upcoming_events = Vec::new();
        let mut today_events = Vec::new();
        let mut past_events = Vec::new();
        let mut cal_events: Vec<librus_front::ics::CalEvent> = Vec::new();
        
        let today_str = chrono::Local::now().format("%Y-%m-%d").to_string();
        
        for e in events {
             let subj_id = e.subject.as_ref().and_then(|s| s.id).unwrap_or(0);
             let subject_name = if let Some(name) = &e.scraped_subject {
                 name.clone()
             } else {
                 subjects_map.get(&subj_id).cloned().unwrap_or("?".to_string())
             };
             
             let cat_id = e.category.as_ref().and_then(|c| c.id).unwrap_or(0);
             let category_name = if let Some(cat) = &e.scraped_category {
                 cat.clone()
             } else {
                 event_cats.get(&cat_id).cloned().unwrap_or("?".to_string())
             };
             
             let teacher_id = e.created_by.as_ref().and_then(|t| t.id).unwrap_or(0);
             let teacher_name = if let Some(teacher) = &e.scraped_teacher {
                 teacher.clone()
             } else {
                 teachers_map.get(&teacher_id).cloned().unwrap_or("?".to_string())
             };
             
             let content = e.content.clone().unwrap_or_default();
             let date = e.date.clone().unwrap_or_default();
             let lesson_no = e.lesson_no.map(|l| l.to_string()).unwrap_or_default();

             // Built before the fields move into the UI struct below.
             cal_events.push(librus_front::ics::CalEvent {
                 date: date.clone(),
                 summary: if subject_name == "?" || subject_name.is_empty() {
                     category_name.clone()
                 } else {
                     format!("{} — {}", category_name, subject_name)
                 },
                 description: {
                     let mut d = content.clone();
                     if !lesson_no.is_empty() {
                         d.push_str(&format!("\nLekcja {lesson_no}"));
                     }
                     d
                 },
                 category: category_name.clone(),
             });

             let ui_event = UIEvent {
                 subject: subject_name.into(),
                 content: content.into(),
                 category: category_name.into(),
                 date: date.clone().into(),
                 lesson_no: lesson_no.into(),
                 teacher: teacher_name.into(),
             };
             
             if date < today_str {
                 past_events.push(ui_event);
             } else if date == today_str {
                 today_events.push(ui_event);
             } else {
                 upcoming_events.push(ui_event);
             }
        }
        
        // Sorting:
        // Upcoming: ascending (closest first)
        upcoming_events.sort_by(|a, b| a.date.cmp(&b.date));
        
        // Today: ascending
        today_events.sort_by(|a, b| a.date.cmp(&b.date));
        
        // Past: descending (most recent first)
        past_events.sort_by(|a, b| b.date.cmp(&a.date));

        // The export keeps past events too: importing a terminarz that stops
        // today makes last week's test look like it never happened.
        cal_events.sort_by(|a, b| a.date.cmp(&b.date));
        if let Ok(mut slot) = CAL_EVENTS.lock() {
            *slot = cal_events;
        }

        let _ = slint::invoke_from_event_loop(move || {
             let upcoming_model = std::rc::Rc::new(slint::VecModel::from(upcoming_events));
             let today_model = std::rc::Rc::new(slint::VecModel::from(today_events));
             let past_model = std::rc::Rc::new(slint::VecModel::from(past_events));
             
             if let Some(window) = window_weak.upgrade() {
                 window.set_events_upcoming(upcoming_model.into());
                 window.set_events_today(today_model.into());
                 window.set_events_past(past_model.into());
             }
        });
    }
}

async fn fetch_jakdojade_commute(
    client: LibrusClient,
    window_weak: slint::Weak<MainWindow>,
    state: AppState,
) {
    use chrono::Datelike;

    let config = match librus_front::api::jakdojade::load_config() {
        Ok(c) => c,
        Err(e) => {
            log::error!("Failed to load Jakdojade config: {:?}", e);
            return;
        }
    };

    let config_clone = config.clone();

    // Update UI fields for settings view
    let _ = slint::invoke_from_event_loop({
        let window_weak = window_weak.clone();
        let cfg = config_clone.clone();
        move || {
            if let Some(window) = window_weak.upgrade() {
                window.set_jd_enabled(cfg.enabled);
                window.set_jd_city(cfg.start_location.city_symbol.clone().into());
                window.set_jd_start_name(cfg.start_location.location_name.clone().into());
                window.set_jd_start_type(cfg.start_location.location_type.clone().into());
                window.set_jd_start_lat(cfg.start_location.y_lat.to_string().into());
                window.set_jd_start_lon(cfg.start_location.x_lon.to_string().into());
                window.set_jd_start_code(cfg.start_location.location_code.clone().into());

                window.set_jd_dest_name(cfg.dest_location.location_name.clone().into());
                window.set_jd_dest_type(cfg.dest_location.location_type.clone().into());
                window.set_jd_dest_lat(cfg.dest_location.y_lat.to_string().into());
                window.set_jd_dest_lon(cfg.dest_location.x_lon.to_string().into());
                window.set_jd_dest_code(cfg.dest_location.location_code.clone().into());

                window.set_jd_buffer(cfg.buffer_minutes.to_string().into());
            }
        }
    });

    if !config.enabled {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = window_weak.upgrade() {
                window.set_jd_leave_time("".into());
                window.set_jd_status("Integracja wyłączona".into());
            }
        });
        tray::update(|t| {
            t.departure_clock.clear();
            t.departure_at = None;
            t.lines.clear();
            t.status = "Dojazd wyłączony".to_string();
        });
        tray::refresh_now();
        return;
    }

    let window_weak_loading = window_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = window_weak_loading.upgrade() {
            window.set_jd_status("Szukanie trasy...".into());
        }
    });

    let now = chrono::Local::now();
    let today = now.date_naive();
    let monday = get_current_monday();
    let monday_str = monday.format("%Y-%m-%d").to_string();

    // Cloned: the guard would otherwise be held across the two timetable
    // requests below, and those are the ones every other fetch queues behind.
    let subjects_map = state.subjects.lock().await.clone();
    let resolve_subject = |id_ref: &Option<librus_front::api::models::IdRef>| -> String {
        id_ref.as_ref().and_then(|s| s.id).and_then(|id| subjects_map.get(&id)).cloned().unwrap_or_else(|| "Lekcja".to_string())
    };

    let mut all_lessons: Vec<(chrono::NaiveDate, String, String)> = Vec::new();

    if let Ok(json) = client.fetch_timetable(&monday_str).await {
        let parsed_days = LibrusClient::parse_timetable(&json);
        for (date_str, lessons) in parsed_days {
            if let Ok(date) = chrono::NaiveDate::parse_from_str(&date_str, "%Y-%m-%d") {
                for l in lessons {
                    if l.is_canceled.unwrap_or(false) {
                        continue;
                    }
                    if let Some(h_from) = &l.hour_from {
                        if !h_from.is_empty() {
                            let subj = resolve_subject(&l.subject);
                            all_lessons.push((date, h_from.clone(), subj));
                        }
                    }
                }
            }
        }
    }

    // Check if next week is needed
    if all_lessons.iter().all(|(d, t, _)| {
        if *d < today {
            return true;
        }
        if *d == today {
            if let Ok(t_parsed) = chrono::NaiveTime::parse_from_str(t, "%H:%M") {
                return now.time() >= t_parsed;
            }
        }
        false
    }) {
        let next_monday = monday + chrono::Duration::days(7);
        let next_monday_str = next_monday.format("%Y-%m-%d").to_string();
        if let Ok(json) = client.fetch_timetable(&next_monday_str).await {
            let parsed_days = LibrusClient::parse_timetable(&json);
            for (date_str, lessons) in parsed_days {
                if let Ok(date) = chrono::NaiveDate::parse_from_str(&date_str, "%Y-%m-%d") {
                    for l in lessons {
                        if l.is_canceled.unwrap_or(false) {
                            continue;
                        }
                        if let Some(h_from) = &l.hour_from {
                            if !h_from.is_empty() {
                                let subj = resolve_subject(&l.subject);
                                all_lessons.push((date, h_from.clone(), subj));
                            }
                        }
                    }
                }
            }
        }
    }



    // Determine nearest first lesson
    let today_lessons: Vec<_> = all_lessons.iter().filter(|(d, _, _)| *d == today).collect();
    let mut target_info: Option<(chrono::NaiveDate, String, String, String)> = None;

    if !today_lessons.is_empty() {
        let mut today_sorted = today_lessons;
        today_sorted.sort_by(|a, b| a.1.cmp(&b.1));
        let earliest_today = today_sorted[0];

        if let Ok(t_parsed) = chrono::NaiveTime::parse_from_str(&earliest_today.1, "%H:%M") {
            let today_lesson_dt = chrono::NaiveDateTime::new(today, t_parsed);
            if now.naive_local() < today_lesson_dt {
                target_info = Some((today, earliest_today.1.clone(), earliest_today.2.clone(), "Dziś".to_string()));
            }
        }
    }

    if target_info.is_none() {
        let mut future_lessons: Vec<_> = all_lessons.iter().filter(|(d, _, _)| *d > today).collect();
        future_lessons.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        if let Some(next_lesson) = future_lessons.first() {
            let day_label = if next_lesson.0 == today + chrono::Duration::days(1) {
                "Jutro".to_string()
            } else {
                match next_lesson.0.weekday() {
                    chrono::Weekday::Mon => "Poniedziałek".to_string(),
                    chrono::Weekday::Tue => "Wtorek".to_string(),
                    chrono::Weekday::Wed => "Środa".to_string(),
                    chrono::Weekday::Thu => "Czwartek".to_string(),
                    chrono::Weekday::Fri => "Piątek".to_string(),
                    _ => next_lesson.0.format("%d.%m").to_string(),
                }
            };
            target_info = Some((next_lesson.0, next_lesson.1.clone(), next_lesson.2.clone(), day_label));
        }
    }

    let (target_date, lesson_time_str, subject_name, day_label) = match target_info {
        Some(t) => t,
        None => {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = window_weak.upgrade() {
                    window.set_jd_leave_time("".into());
                    window.set_jd_status("Brak nadchodzących lekcji".into());
                }
            });
            tray::update(|t| {
                t.departure_clock.clear();
                t.departure_at = None;
                t.lines.clear();
                t.status = "Brak nadchodzących lekcji".to_string();
            });
            tray::refresh_now();
            return;
        }
    };

    let lesson_time = match chrono::NaiveTime::parse_from_str(&lesson_time_str, "%H:%M") {
        Ok(t) => t,
        Err(_) => {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = window_weak.upgrade() {
                    window.set_jd_status("Błąd godziny lekcji".into());
                }
            });
            return;
        }
    };

    use chrono::TimeZone;
    let lesson_dt = chrono::NaiveDateTime::new(target_date, lesson_time);
    let arrival_dt = lesson_dt - chrono::Duration::minutes(config.buffer_minutes as i64);
    let local_arrival_dt = match chrono::Local.from_local_datetime(&arrival_dt) {
        chrono::LocalResult::Single(dt) => dt,
        chrono::LocalResult::Ambiguous(dt, _) => dt,
        chrono::LocalResult::None => chrono::Local::now(),
    };
    let utc_arrival_dt: chrono::DateTime<chrono::Utc> = local_arrival_dt.into();
    let arrival_iso = utc_arrival_dt.format("%Y-%m-%dT%H:%M:%S.000Z").to_string();


    let mut jd_client = librus_front::api::jakdojade::JakdojadeClient::new(config.clone());
    match jd_client.find_route(&arrival_iso).await {
        Ok(route) => {
            let window_weak_ok = window_weak.clone();
            let arr_info = format!("Dojazd na {} ({})", lesson_time_str, subject_name);
            let summary = format!("{} ({} min)", route.summary_text, route.total_minutes);

            // Tray model. The departure is stored as a real datetime, so the
            // countdown next to the clock is pure arithmetic — no request.
            let departure_at = chrono::NaiveTime::parse_from_str(&route.departure_time, "%H:%M")
                .ok()
                .map(|t| chrono::NaiveDateTime::new(target_date, t));
            let tray_lesson = format!("{} · {} {}", day_label, lesson_time_str, subject_name);
            tray::update(|t| {
                t.departure_clock = route.departure_time.clone();
                t.departure_at = departure_at;
                t.lines = route.lines_text.clone();
                t.duration = format!("{} min", route.total_minutes);
                t.summary = summary.clone();
                t.lesson = tray_lesson;
                t.status.clear();
            });
            tray::refresh_now();

            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = window_weak_ok.upgrade() {
                    window.set_jd_leave_time(route.departure_time.into());
                    window.set_jd_arrival_info(arr_info.into());
                    window.set_jd_lesson_day(day_label.into());
                    window.set_jd_route_lines(route.lines_text.into());
                    window.set_jd_route_summary(summary.into());
                    window.set_jd_status("".into());
                }
            });

        }
        Err(e) => {
            log::error!("Failed to fetch Jakdojade route: {:?}", e);
            // The label is one line wide. An upstream error page arriving here
            // would render as a wall of markup, so flatten and cap it.
            let raw = format!("{}", e).replace(['\r', '\n'], " ");
            let err_msg = if raw.chars().count() > 160 {
                format!("Błąd trasy: {}…", raw.chars().take(160).collect::<String>())
            } else {
                format!("Błąd trasy: {}", raw)
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = window_weak.upgrade() {
                    window.set_jd_leave_time("".into());
                    window.set_jd_status(err_msg.into());
                }
            });
            tray::update(|t| {
                t.departure_clock.clear();
                t.departure_at = None;
                t.lines.clear();
                t.status = "Błąd trasy".to_string();
            });
            tray::refresh_now();
        }
    }
}

/// Wrap a fetch future so its wall-clock cost lands in the log. The refresh runs
/// nine of these concurrently, so this is what tells us which source is slow.
async fn timed<F: std::future::Future>(label: &'static str, fut: F) -> F::Output {
    let started = std::time::Instant::now();
    let at = perf::since_boot_ms();
    let out = fut.await;
    log::info!(
        "[perf] fetch {:>6} ms  {} (started @{} ms)",
        started.elapsed().as_millis(),
        label,
        at
    );
    out
}

async fn refresh_all_data(client: LibrusClient, window_weak: slint::Weak<MainWindow>, state: AppState, week_start: String) {
    // A refresh is an attempt to be current; if it succeeds, whatever the last
    // one had to serve from disk is no longer the truth.
    librus_front::cache::reset_stale();

    // 1. Metadata (fast, sync-ish)
    fetch_metadata(client.clone(), state.clone()).await;
    perf::mark("metadata ready");

    // 2. Data fetching.
    // Spawned, not merely joined: `tokio::join!` polls every future on this one
    // task, so the parsing and model building inside each fetch (seconds of CPU
    // across all of them) ran one after another and the tail was the sum, not the
    // slowest. Separate tasks spread that work over the worker threads.
    let t1 = tokio::spawn(timed("dashboard", fetch_dashboard_data(client.clone(), window_weak.clone())));
    let t2 = tokio::spawn(timed("grades", fetch_grades_data(client.clone(), window_weak.clone(), state.clone())));
    let t3 = tokio::spawn(timed("timetable", fetch_timetable_data(client.clone(), window_weak.clone(), week_start, state.clone())));
    let t4 = tokio::spawn(timed("announcements", fetch_announcements_data(client.clone(), window_weak.clone(), state.clone())));
    let t5 = tokio::spawn(timed("attendance", fetch_attendances_data(client.clone(), window_weak.clone(), state.clone())));
    let t6 = tokio::spawn(timed("messages", fetch_messages_data(client.clone(), window_weak.clone())));
    let t7 = tokio::spawn(timed("homework", fetch_homework_data(client.clone(), window_weak.clone(), state.clone())));
    let t8 = tokio::spawn(timed("events", fetch_events_data(client.clone(), window_weak.clone(), state.clone())));
    let t9 = tokio::spawn(timed("commute", fetch_jakdojade_commute(client.clone(), window_weak.clone(), state.clone())));

    
    // Wait for all. Failures are already logged by `timed`'s callers; the join
    // handles only report panics, which we deliberately ignore here so one bad
    // source cannot abort the refresh.
    let _ = tokio::join!(t1, t2, t3, t4, t5, t6, t7, t8, t9);

    perf::mark("all data ready");
    log::info!("[perf] {} HTTP requests this process", librus_front::api::client::request_count());
    log::info!("Refresh complete.");

    // Every fetch has reported by now, so this is the point where "did any of
    // it come from disk" has a final answer.
    let note = librus_front::cache::stale_note();
    let weak_note = window_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = weak_note.upgrade() {
            window.set_offline_note(note.as_str().into());
        }
    });

    // The tray reads the same model the views do; push it once the refresh has
    // landed instead of letting it wait for the next tick.
    tray::refresh_now();
}


#[tokio::main]
async fn main() -> Result<()> {
    perf::boot();

    // Setup file logging. Info on purpose: `Debug` also un-mutes third-party
    // crates (the HTML parser logs every selector match with the whole DOM —
    // megabytes per page), which turns logging into the bottleneck it measures.
    if let Ok(log_file) = std::fs::File::create("librus.log") {
        let _ = simplelog::WriteLogger::init(
            simplelog::LevelFilter::Info,
            simplelog::Config::default(),
            log_file,
        );
    }
    perf::mark("logging ready");

    // Force Skia backend if not already set
    if std::env::var("SLINT_BACKEND").is_err() {
        std::env::set_var("SLINT_BACKEND", "skia");
    }

    // Initialize UI
    let main_window = MainWindow::new()?;
    perf::mark("window created");

    // Ctrl+K. The handler lives in `src/palette.rs`; all that is registered
    // here is the wire between the Slint callback and the search itself.
    palette::install(&main_window);
    palette::install_backspace(&main_window);

    // ── Homework ticks ──────────────────────────────────────────────────────
    // Librus has no "done" flag, so the tick is ours: written to the local
    // state file and stamped back onto the row. Rebuilding the model keeps the
    // strike-through and the header counter in step without a second copy of
    // the list living in Rust.
    let mw_hw = main_window.as_weak();
    main_window.on_homework_done_toggled(move |id, done| {
        let Some(w) = mw_hw.upgrade() else { return };
        store::set_done(id as i64, done);
        let model = w.get_homework_list();
        let mut items: Vec<UIHomework> = (0..model.row_count())
            .filter_map(|i| model.row_data(i))
            .collect();
        for it in items.iter_mut() {
            if it.id == id {
                it.done = done;
            }
        }
        let done_count = items.iter().filter(|h| h.done).count() as i32;
        w.set_homework_list(std::rc::Rc::new(slint::VecModel::from(items)).into());
        w.set_homework_done_count(done_count);
    });


    // ── Target calculator ───────────────────────────────────────────────────
    // Pure arithmetic over the cached totals — the lock is taken, the pair is
    // copied and released before any formatting happens.
    let mw_sum = main_window.as_weak();
    main_window.on_summary_request(move |semester, target_index| {
        if let Some(w) = mw_sum.upgrade() {
            let (totals, counts) = GRADE_SUMMARY
                .lock()
                .map(|g| *g)
                .unwrap_or(([(0.0, 0.0); 2], [0; 2]));
            apply_summary(&w, totals, counts, semester, target_index);
        }
    });

    // ── Export .ics ─────────────────────────────────────────────────────────
    // The dialog is modal and blocks, which is what a save dialog is supposed
    // to do; it runs its own message loop, so the window behind it keeps
    // painting. The file itself is a few kilobytes and writes instantly.
    let mw_ics = main_window.as_weak();
    main_window.on_export_ics(move || {
        let Some(w) = mw_ics.upgrade() else {
            return;
        };

        let events = CAL_EVENTS.lock().map(|g| g.clone()).unwrap_or_default();
        if events.is_empty() {
            toast::show(
                toast::Kind::Done,
                "Nie ma czego eksportować",
                "Terminarz jest pusty — odśwież i spróbuj jeszcze raz.",
            );
            return;
        }

        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let body = librus_front::ics::build(&events, &stamp);

        let suggested = format!(
            "librus-terminarz-{}.ics",
            chrono::Local::now().format("%Y-%m-%d")
        );
        // Win32 filter shape: description/pattern pairs, closed by an empty pair.
        const FILTER: &str = "Kalendarz iCalendar (*.ics)\0*.ics\0Wszystkie pliki (*.*)\0*.*\0\0";

        let owner = librus_front::platform::hwnd_of(w.window());
        let Some(path) = librus_front::platform::pick_save_path(
            owner,
            "Zapisz terminarz",
            &suggested,
            FILTER,
            "ics",
        ) else {
            return; // cancelled — silence is the right answer
        };

        match std::fs::write(&path, body.as_bytes()) {
            Ok(()) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "terminarz.ics".into());
                toast::show(
                    toast::Kind::Done,
                    "Terminarz zapisany",
                    &format!("{} · {}", name, event_count_label(events.len())),
                );
            }
            Err(e) => {
                log::error!("ics export failed for {}: {e}", path.display());
                toast::show(
                    toast::Kind::Done,
                    "Nie udało się zapisać",
                    &e.to_string(),
                );
            }
        }
    });

    // ── Export grades to CSV ────────────────────────────────────────────────
    let mw_csv = main_window.as_weak();
    main_window.on_export_csv(move || {
        let Some(w) = mw_csv.upgrade() else {
            return;
        };

        let rows = GRADE_CSV_ROWS.lock().map(|g| g.clone()).unwrap_or_default();
        if rows.is_empty() {
            toast::show(
                toast::Kind::Done,
                "Nie ma czego eksportować",
                "Dziennik jest pusty — odśwież oceny i spróbuj jeszcze raz.",
            );
            return;
        }

        const HEADERS: [&str; 8] = [
            "Przedmiot",
            "Semestr",
            "Ocena",
            "Waga",
            "Kategoria",
            "Data",
            "Nauczyciel",
            "Komentarz",
        ];
        let body = librus_front::csv::build(&HEADERS, &rows);
        let count = rows.len();

        let suggested = format!(
            "librus-oceny-{}.csv",
            chrono::Local::now().format("%Y-%m-%d")
        );
        const FILTER: &str = "Arkusz CSV (*.csv)\0*.csv\0Wszystkie pliki (*.*)\0*.*\0\0";

        let owner = librus_front::platform::hwnd_of(w.window());
        let Some(path) = librus_front::platform::pick_save_path(
            owner,
            "Zapisz oceny",
            &suggested,
            FILTER,
            "csv",
        ) else {
            return; // cancelled — silence is the right answer
        };

        match std::fs::write(&path, body.as_bytes()) {
            Ok(()) => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "oceny.csv".into());
                toast::show(
                    toast::Kind::Done,
                    "Oceny zapisane",
                    &format!("{} · {}", name, grade_count_label(count)),
                );
            }
            Err(e) => {
                log::error!("csv export failed for {}: {e}", path.display());
                toast::show(
                    toast::Kind::Done,
                    "Nie udało się zapisać",
                    &e.to_string(),
                );
            }
        }
    });

    // ── Autostart ───────────────────────────────────────────────────────────
    // One registry read on a worker thread, so a slow or locked-down key
    // cannot hold up the first frame. The switch is corrected a moment after
    // it appears rather than the window waiting on advapi32.
    {
        let weak = main_window.as_weak();
        std::thread::spawn(move || {
            let enabled = autostart::is_enabled();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    w.set_autostart(enabled);
                }
            });
        });
    }

    let mw_prefs = main_window.as_weak();
    main_window.on_apply_prefs(move |enabled, minimized| {
        let weak = mw_prefs.clone();
        // advapi32 is fast but it can still block on a roaming profile or an
        // antivirus filter; the switch settles when the write comes back.
        std::thread::spawn(move || {
            autostart::set_enabled(enabled, minimized);
            // Re-read rather than trust the write: if the key is locked down
            // the switch has to fall back to what is actually there.
            let actual = autostart::is_enabled();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    w.set_autostart(actual);
                    if !actual {
                        w.set_start_minimized(false);
                    }
                }
            });
        });
    });

    // Frameless window: give Win32 back the caption/resize hit-test, otherwise
    // the window can be neither dragged nor resized (see src/platform.rs).
    // Deferred: the HWND only exists once the backend has realised the window.
    librus_front::platform::install_when_ready(main_window.as_weak());

    // ── Title bar ───────────────────────────────────────────────────────────
    let mw_min = main_window.as_weak();
    main_window.on_window_minimize(move || {
        if let Some(window) = mw_min.upgrade() {
            window.window().set_minimized(true);
        }
    });

    let mw_max = main_window.as_weak();
    main_window.on_window_maximize(move || {
        if let Some(window) = mw_max.upgrade() {
            let next = !window.window().is_maximized();
            window.window().set_maximized(next);
            window.set_is_maximized(next);
        }
    });

    // ── Tray ────────────────────────────────────────────────────────────────
    // Created before the first refresh so the icon is there from the start.
    let refresh_weak = main_window.as_weak();
    let on_tray_refresh = move || {
        let weak = refresh_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                window.invoke_request_refresh();
            }
        });
    };
    let on_tray_quit = move || {
        let _ = slint::invoke_from_event_loop(|| {
            let _ = slint::quit_event_loop();
        });
    };
    let tray_ready = tray::install(&main_window, on_tray_refresh, on_tray_quit);
    if !tray_ready {
        log::warn!("tray unavailable — closing the window will exit the app");
    }
    #[cfg(debug_assertions)]
    tray::debug_show_flyout();

    // The toast window is created from the event loop, not here: Slint only
    // hands out the Win32 handle once the backend has realised the window, and
    // `make_no_activate` has to run before the first frame is ever visible.
    slint::Timer::single_shot(std::time::Duration::from_millis(1200), toast::install);
    #[cfg(debug_assertions)]
    toast::debug_show_sample();

    // Closing hides to the tray. Quitting is an explicit action in its menu.
    let mw_close = main_window.as_weak();
    main_window.on_window_close(move || {
        if !tray_ready {
            let _ = slint::quit_event_loop();
            return;
        }
        if let Some(window) = mw_close.upgrade() {
            let _ = window.hide();
        }
    });

    // Alt+F4 / the shell's close button go through the same decision.
    if tray_ready {
        main_window
            .window()
            .on_close_requested(|| slint::CloseRequestResponse::HideWindow);
    }

    let app_state = Arc::new(Mutex::new(AppState::new()));

    if let Ok(jd_cfg) = librus_front::api::jakdojade::load_config() {
        main_window.set_jd_enabled(jd_cfg.enabled);
        main_window.set_jd_city(jd_cfg.start_location.city_symbol.into());
        main_window.set_jd_start_name(jd_cfg.start_location.location_name.into());
        main_window.set_jd_start_type(jd_cfg.start_location.location_type.into());
        main_window.set_jd_start_lat(jd_cfg.start_location.y_lat.to_string().into());
        main_window.set_jd_start_lon(jd_cfg.start_location.x_lon.to_string().into());
        main_window.set_jd_start_code(jd_cfg.start_location.location_code.into());

        main_window.set_jd_dest_name(jd_cfg.dest_location.location_name.into());
        main_window.set_jd_dest_type(jd_cfg.dest_location.location_type.into());
        main_window.set_jd_dest_lat(jd_cfg.dest_location.y_lat.to_string().into());
        main_window.set_jd_dest_lon(jd_cfg.dest_location.x_lon.to_string().into());
        main_window.set_jd_dest_code(jd_cfg.dest_location.location_code.into());

        main_window.set_jd_buffer(jd_cfg.buffer_minutes.to_string().into());
        main_window.set_jd_avoid_lines(jd_cfg.avoid_lines.into());
        main_window.set_jd_avoid_changes(jd_cfg.avoid_changes);
        main_window.set_jd_prefer_metro(jd_cfg.prefer_metro);
        main_window.set_jd_preferred_lines(jd_cfg.preferred_lines.into());

    }

    
    // State for timetable
    let current_week_start: Arc<Mutex<String>> = Arc::new(Mutex::new(get_current_monday().format("%Y-%m-%d").to_string()));

    // Check for updates
    let mw_weak = main_window.as_weak();
    tokio::spawn(async move {
        if let Ok(Some(version)) = updater::check_for_updates().await {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = mw_weak.upgrade() {
                    window.set_update_version(version.into());
                    window.set_show_update_dialog(true);
                }
            });
        }
    });

    // Try to load session
    if let Ok(Some(session)) = session::load_session() {
        let auth = session_to_auth(session);
        
        // Check if Synergia credentials are set
        let has_credentials = auth.synergia_username.is_some() && auth.synergia_password.is_some();
        main_window.set_has_synergia_credentials(has_credentials);
        
        let client = LibrusClient::new(auth);
        
        let mut app_state_lock = app_state.lock().await;
        app_state_lock.set_client(client.clone());
        let app_state_clone_for_meta = app_state_lock.clone();
        drop(app_state_lock);
        
        main_window.set_active_page(1);
        
        let client_clone = client.clone();
        let window_weak = main_window.as_weak();
        let week_start_clone = current_week_start.clone();
        tokio::spawn(async move {
            // fetch_metadata(client_clone.clone(), app_state_clone_for_meta.clone()).await;
            // fetch_dashboard_data(client_clone.clone(), window_weak.clone()).await;
            // fetch_attendances_data(client_clone, window_weak, app_state_clone_for_meta).await;
            refresh_all_data(client_clone, window_weak, app_state_clone_for_meta, week_start_clone.lock().await.clone()).await;

        });
    }

    // Login Callback
    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    
    main_window.on_request_login(move |email, password| {
        let main_window_weak = main_window_weak.clone();
        let app_state_clone = app_state_clone.clone();
        let email = email.to_string();
        let password = password.to_string();

        tokio::spawn(async move {
            let window_weak_start = main_window_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = window_weak_start.upgrade() {
                    window.set_is_logging_in(true);
                    window.set_login_error("".into());
                }
            });

            match LibrusClient::login(&email, &password).await {
                Ok(client) => {
                    let auth = client.get_auth_state().await;
                    let session_data = auth_to_session(auth);
                    let _ = session::save_session(&session_data);

                    let mut state = app_state_clone.lock().await;
                    state.set_client(client.clone());
                    let app_state_copy = state.clone();
                    drop(state);

                    let window_weak_success = main_window_weak.clone();
                    let window_weak_success_clone = window_weak_success.clone();
                    let client_clone = client.clone();
                    
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = window_weak_success_clone.upgrade() {
                            window.set_is_logging_in(false);
                            window.set_active_page(1);
                        }
                    });

                    tokio::spawn(async move {
                        refresh_all_data(client_clone, window_weak_success, app_state_copy, get_current_monday().format("%Y-%m-%d").to_string()).await;
                    });
                }
                Err(e) => {
                    let msg = format!("Login failed: {}", e);
                    let window_weak_fail = main_window_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = window_weak_fail.upgrade() {
                            window.set_is_logging_in(false);
                            window.set_login_error(msg.into());
                        }
                    });
                }
            }
        });
    });

    // Logout
    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    main_window.on_request_logout(move || {
        let _ = session::clear_session();
        // Cached payloads belong to the account that fetched them. Dropping
        // them here means a failed login for the next account shows nothing
        // rather than someone else's grades.
        librus_front::cache::clear();
        let main_window_weak = main_window_weak.clone();
        let app_state_clone = app_state_clone.clone();
        
        tokio::spawn(async move {
            let mut state = app_state_clone.lock().await;
            state.client = None;
            drop(state);
            
             let _ = slint::invoke_from_event_loop(move || {
                 if let Some(window) = main_window_weak.upgrade() {
                     window.set_active_page(0);
                     window.set_user_name("...".into());
                     window.set_user_first_name("".into());
                     window.set_lucky_number("-".into());
                     window.set_offline_note("".into());
                     window.set_timetable_grid_rows(std::rc::Rc::new(slint::VecModel::from(vec![] as Vec<UIGridRow>)).into());
                     window.set_timetable_day_headers(std::rc::Rc::new(slint::VecModel::from(vec![] as Vec<slint::SharedString>)).into());
                 }
             });
        });
    });

    // Timetable Callbacks



    // removed on_request_timetable

    // Grades Callbacks
    // removed on_request_grades

    // Simulated Grade Callback
    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    main_window.on_add_simulated_grade(move |subject_id, value: slint::SharedString, weight, semester| {
        let main_window_weak = main_window_weak.clone();
        let app_state_clone = app_state_clone.clone();
        let val_str = value.to_string();
        
        tokio::spawn(async move {
            let state = app_state_clone.lock().await;
            let state_copy = state.clone();
            
            // The id comes straight from the row the user pressed "+" on.
            // Looking it up by index here used to land on a different subject:
            // this list is sorted by name and the id map was sorted again,
            // independently, so the two orders disagreed from the first entry
            // that differed.
            let subj_id = subject_id as i64;
            
            if subj_id != 0 {
                // 2. Create Fake Grade
                let timestamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros() as i64;
                let neg_id = -timestamp; // Unique negative ID
                
                // 3. Register Fake Category
                {
                    let mut cats = state.grade_categories.lock().await;
                    cats.insert(neg_id, librus_front::api::models::GradeCategory {
                        id: Some(neg_id),
                        name: Some("Symulacja".into()),
                        weight: Some(weight),
                        color: None,
                    });
                }
               
                // 4. Add Grade
                {
                    let mut grades = state.grades.lock().await;
                    grades.push(librus_front::api::models::Grade {
                        id: Some(neg_id),
                        grade: Some(val_str),
                        subject: Some(librus_front::api::models::IdRef{id: Some(subj_id)}),
                        category: Some(librus_front::api::models::IdRef{id: Some(neg_id)}),
                        semester: Some(semester), 
                        add_date: Some("Teraz".into()),
                        is_constituent: None, is_semester: None, is_semester_proposition: None, 
                        is_final: None, is_final_proposition: None, 
                        added_by: None, comments: None, improvement: None,
                    });
                }
                
                // 5. Update UI
                drop(state);
                update_grades_ui(main_window_weak, state_copy).await;
            }
        });
    });

// ... main ...


    // removed on_request_announcements

    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    let week_start_mutex = current_week_start.clone();
    main_window.on_request_prev_week(move || {
        let main_window_weak = main_window_weak.clone();
        let app_state_clone = app_state_clone.clone();
        let week_start_mutex = week_start_mutex.clone();

        tokio::spawn(async move {
            let state = app_state_clone.lock().await;
            if let Some(client) = &state.client {
                let client_clone = client.clone();
                let state_copy = state.clone();
                drop(state);

                let mut date_lock = week_start_mutex.lock().await;
                if let Ok(d) = NaiveDate::parse_from_str(&date_lock, "%Y-%m-%d") {
                    let new_date = d - Duration::days(7);
                    let new_date_str = new_date.format("%Y-%m-%d").to_string();
                    date_lock.clear();
                    date_lock.push_str(&new_date_str);
                    drop(date_lock); // unlock

                    fetch_timetable_data(client_clone.clone(), main_window_weak.clone(), new_date_str.clone(), state_copy).await;
                    prefetch_adjacent_weeks(client_clone, &new_date_str);
                }
            }
        });
    });

    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    let week_start_mutex = current_week_start.clone();
    main_window.on_request_next_week(move || {
        let main_window_weak = main_window_weak.clone();
        let app_state_clone = app_state_clone.clone();
        let week_start_mutex = week_start_mutex.clone();

        tokio::spawn(async move {
            let state = app_state_clone.lock().await;
            if let Some(client) = &state.client {
                let client_clone = client.clone();
                let state_copy = state.clone();
                drop(state);

                let mut date_lock = week_start_mutex.lock().await;
                if let Ok(d) = NaiveDate::parse_from_str(&date_lock, "%Y-%m-%d") {
                    let new_date = d + Duration::days(7);
                    let new_date_str = new_date.format("%Y-%m-%d").to_string();
                    date_lock.clear();
                    date_lock.push_str(&new_date_str);
                    drop(date_lock);

                    fetch_timetable_data(client_clone.clone(), main_window_weak.clone(), new_date_str.clone(), state_copy).await;
                    prefetch_adjacent_weeks(client_clone, &new_date_str);
                }
            }
        });
    });


    // removed on_request_attendances


    // removed on_request_messages

    // Message Details Callback
    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    main_window.on_request_message_details(move |id| {
        let main_window_weak = main_window_weak.clone();
        let app_state_clone = app_state_clone.clone();

        tokio::spawn(async move {
            let state = app_state_clone.lock().await;
            if let Some(client) = &state.client {
                let client_clone = client.clone();
                drop(state);

                match client_clone.fetch_message_detail(id as i64).await {
                    Ok(detail) => {
                        let message_id = detail.id.clone();
                        let attachments: Vec<UIAttachment> = detail
                            .attachments
                            .iter()
                            .map(|a| UIAttachment {
                                id: a.id.as_str().into(),
                                message_id: message_id.as_str().into(),
                                name: a.name.as_str().into(),
                                size: human_size(a.size).into(),
                            })
                            .collect();

                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = main_window_weak.upgrade() {
                                window.set_selected_message_body(detail.body.into());
                                window.set_message_attachments(
                                    std::rc::Rc::new(slint::VecModel::from(attachments)).into(),
                                );
                                window.set_download_status("".into());
                                window.set_showing_details(true);
                            }
                        });
                    }
                    Err(e) => {
                        log::error!("Failed to fetch message details: {:?}", e);
                        let msg = friendly_messages_error(&e);
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = main_window_weak.upgrade() {
                                window.set_selected_message_body(msg.into());
                                window.set_message_attachments(
                                    std::rc::Rc::new(slint::VecModel::from(
                                        Vec::<UIAttachment>::new(),
                                    ))
                                    .into(),
                                );
                                window.set_showing_details(true);
                            }
                        });
                    }
                }
            }
        });
    });

    // ── Attachment download ─────────────────────────────────────────────────
    // Saved straight into the user's Pobrane folder with the name the teacher
    // used; a second download of the same file gets " (1)" instead of silently
    // overwriting the first.
    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    main_window.on_download_attachment(move |attachment_id, message_id, name| {
        let main_window_weak = main_window_weak.clone();
        let app_state_clone = app_state_clone.clone();
        let attachment_id = attachment_id.to_string();
        let message_id = message_id.to_string();
        let name = name.to_string();

        tokio::spawn(async move {
            let state = app_state_clone.lock().await;
            let client = state.client.clone();
            drop(state);

            let Some(client) = client else { return };

            let result = client.download_attachment(&attachment_id, &message_id).await;

            let status = match result {
                Ok(bytes) => {
                    let dir = downloads_dir();
                    let target = unique_path(&dir, &name);
                    match std::fs::write(&target, &bytes) {
                        Ok(()) => {
                            log::info!("Zapisano załącznik: {}", target.display());
                            format!("Zapisano: {}", target.display())
                        }
                        Err(e) => format!("Nie udało się zapisać: {e}"),
                    }
                }
                Err(e) => {
                    log::error!("Attachment download failed: {e:?}");
                    format!("Błąd pobierania: {}", friendly_messages_error(&e))
                }
            };

            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = main_window_weak.upgrade() {
                    window.set_download_status(status.into());
                }
            });
        });
    });

    let main_window_weak = main_window.as_weak();
    main_window.on_open_downloads_folder(move || {
        let dir = downloads_dir();
        if let Err(e) = std::process::Command::new("explorer").arg(&dir).spawn() {
            log::error!("Nie udało się otworzyć folderu Pobrane: {e}");
        }
        if let Some(window) = main_window_weak.upgrade() {
            window.set_download_status(format!("Folder: {}", dir.display()).into());
        }
    });

    // ── Retry the messages handshake ────────────────────────────────────────
    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    main_window.on_retry_messages(move || {
        let main_window_weak = main_window_weak.clone();
        let app_state_clone = app_state_clone.clone();

        tokio::spawn(async move {
            let state = app_state_clone.lock().await;
            let client = state.client.clone();
            drop(state);

            if let Some(client) = client {
                fetch_messages_data(client, main_window_weak).await;
            }
        });
    });


    // ── Message search / unread filter ──────────────────────────────────────
    // Runs on the event loop against the model already in the window, so a
    // keystroke never touches the network or the tokio mutex.
    let mw_filter = main_window.as_weak();
    main_window.on_filter_messages(move |query, unread_only| {
        let Some(w) = mw_filter.upgrade() else {
            return;
        };

        let q = librus_front::search::Query::new(query.as_str());
        let mut kept = Vec::new();
        for m in w.get_messages_list().iter() {
            if unread_only && m.read {
                continue;
            }
            if q.matches(&[m.subject.as_str(), m.sender.as_str(), m.date.as_str()]) {
                kept.push(m.clone());
            }
        }

        log::info!(
            "[messages] filtr {:?} (nieprzeczytane={}) → {} z {}",
            query.as_str(),
            unread_only,
            kept.len(),
            w.get_messages_list().row_count()
        );

        w.set_visible_messages_list(std::rc::Rc::new(slint::VecModel::from(kept)).into());
        // The open message is usually not in the new hit list, and a detail
        // pane whose message is no longer on the left is a lie.
        w.set_showing_details(false);
    });

    // Synergia Credentials Callbacks
    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    main_window.on_submit_synergia_credentials(move |username, password| {
        let main_window_weak = main_window_weak.clone();
        let app_state_clone = app_state_clone.clone();
        let username = username.to_string();
        let password = password.to_string();

        tokio::spawn(async move {
            let mut state = app_state_clone.lock().await;
            if let Some(client) = &state.client {
                let mut auth = client.get_auth_state().await;
                
                // Store Synergia credentials
                auth.synergia_username = Some(username);
                auth.synergia_password = Some(password);
                
                // Update client auth
                let updated_client = LibrusClient::new(auth.clone());
                state.set_client(updated_client.clone());
                
                // Save session
                let session = auth_to_session(auth);
                if let Err(e) = session::save_session(&session) {
                    log::error!("Failed to save session with Synergia credentials: {:?}", e);
                }
                
                drop(state);
                
                // Update UI and reload messages
                let window_weak_for_update = main_window_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = window_weak_for_update.upgrade() {
                        window.set_has_synergia_credentials(true);
                    }
                });
                
                // Fetch messages
                fetch_messages_data(updated_client, main_window_weak.clone()).await;
                
                log::info!("Synergia credentials saved and messages loaded!");
            }
        });
    });


    // removed on_request_homework



    // Refresh Callback
    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    let week_start_refresh = current_week_start.clone();
    
    main_window.on_request_refresh(move || {
        let window = main_window_weak.clone();
        let state_arc = app_state_clone.clone();
        let week_arc = week_start_refresh.clone();
        
        tokio::spawn(async move {
            let state = state_arc.lock().await;
            if let Some(client) = &state.client {
                let client_clone = client.clone();
                let state_copy = state.clone();
                drop(state);
                
                let date = week_arc.lock().await.clone();
                log::info!("Manual refresh initiated...");
                refresh_all_data(client_clone, window, state_copy, date).await;
            }
        });
    });

    // Auto-refresh, paced by what the user can actually see.
    //
    // Visible window: the full refresh every 5 minutes, as before.
    // Hidden to the tray: only the two numbers the tray shows — the unread
    // count (one small request) every 5 minutes and the route every 15. An app
    // sitting in the tray overnight therefore costs ~20 requests an hour
    // instead of 216, and none of them is a full refresh.
    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    let week_start_refresh = current_week_start.clone();

    tokio::spawn(async move {
        let mut ticks: u64 = 0;

        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(60)).await;
            ticks += 1;

            let state = app_state_clone.lock().await;
            let Some(client) = state.client.clone() else {
                drop(state);
                continue;
            };
            let state_copy = state.clone();
            drop(state);

            // Scoped on purpose: the Slint handle is not `Send`, so it must not
            // be alive across the awaits below.
            let visible = match main_window_weak.upgrade() {
                Some(window) => window.window().is_visible() && !window.window().is_minimized(),
                None => break,
            };

            if visible {
                if ticks % 5 == 0 {
                    let date = week_start_refresh.lock().await.clone();
                    log::info!("Auto-refresh (visible)...");
                    refresh_all_data(client, main_window_weak.clone(), state_copy, date).await;
                }
            } else {
                // Two requests every ten minutes while hidden, on top of the
                // tray's own polling. That is the price of being told about a
                // new grade without opening the window, and it is still an
                // order of magnitude below a full refresh.
                if ticks % 10 == 0 {
                    log::info!("Auto-refresh (news check)...");
                    check_for_news(client.clone(), state_copy.clone()).await;
                }
                if ticks % 5 == 0 {
                    match client.fetch_unread_count().await {
                        Ok(unread) => {
                            tray::update(|t| t.unread = unread as i32);
                            tray::refresh_now();
                        }
                        Err(e) => log::debug!("tray: unread refresh failed: {e:?}"),
                    }
                }
                if ticks % 15 == 0 {
                    log::info!("Auto-refresh (tray)...");
                    fetch_jakdojade_commute(client, main_window_weak.clone(), state_copy).await;
                }
            }
        }
    });


    // Remove skip callback - no longer needed with inline form


    // Updater callbacks
    let mw_weak_updater = main_window.as_weak();
    main_window.on_close_update_dialog(move || {
        if let Some(window) = mw_weak_updater.upgrade() {
            window.set_show_update_dialog(false);
        }
    });

    let mw_weak_installer = main_window.as_weak();
    main_window.on_request_install_update(move || {
        let mw_weak_1 = mw_weak_installer.clone();
        let mw_weak_2 = mw_weak_installer.clone();
        tokio::spawn(async move {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = mw_weak_1.upgrade() {
                    window.set_is_updating(true);
                }
            });
            match updater::install_update().await {
                Ok(_) => {
                    let mw_weak_ok = mw_weak_2.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = mw_weak_ok.upgrade() {
                            window.set_update_status("Zaktualizowano pomyślnie. Zrestartuj aplikację.".into());
                            window.set_is_updating(false); // Done visually
                        }
                    });
                }
                Err(e) => {
                    let err_msg = format!("Błąd pobierania: {}", e);
                    let mw_weak_err = mw_weak_2.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = mw_weak_err.upgrade() {
                            window.set_update_status(err_msg.into());
                            window.set_is_updating(false);
                        }
                    });
                }
            }
        });
    });

    let main_window_weak = main_window.as_weak();
    let app_state_clone = app_state.clone();
    main_window.on_save_jakdojade_settings(move |enabled, city, s_name, s_type, s_lat, s_lon, s_code, d_name, d_type, d_lat, d_lon, d_code, buffer, avoid_lines, avoid_changes, prefer_metro, preferred_lines| {

        let main_window_weak = main_window_weak.clone();
        let app_state_clone = app_state_clone.clone();

        let s_lat_f = s_lat.parse::<f64>().unwrap_or(52.2319);
        let s_lon_f = s_lon.parse::<f64>().unwrap_or(21.0067);
        let d_lat_f = d_lat.parse::<f64>().unwrap_or(52.2299);
        let d_lon_f = d_lon.parse::<f64>().unwrap_or(21.0687);
        let buffer_i = buffer.parse::<i32>().unwrap_or(5);

        let city_s = city.to_string();
        let s_name_s = s_name.to_string();
        let s_type_s = s_type.to_string();
        let s_code_s = s_code.to_string();
        let d_name_s = d_name.to_string();
        let d_type_s = d_type.to_string();
        let d_code_s = d_code.to_string();
        let avoid_lines_s = avoid_lines.to_string();
        let preferred_lines_s = preferred_lines.to_string();

        let mw_status = main_window_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = mw_status.upgrade() {
                window.set_jd_save_status("Wyszukiwanie lokalizacji...".into());
            }
        });

        tokio::spawn(async move {
            let mut final_s_lat = s_lat_f;
            let mut final_s_lon = s_lon_f;
            let mut final_d_lat = d_lat_f;
            let mut final_d_lon = d_lon_f;

            if let Some((lat, lon)) = librus_front::api::jakdojade::geocode_address(&city_s, &s_name_s).await {
                final_s_lat = lat;
                final_s_lon = lon;
            }

            if let Some((lat, lon)) = librus_front::api::jakdojade::geocode_address(&city_s, &d_name_s).await {
                final_d_lat = lat;
                final_d_lon = lon;
            }

            let s_lat_str = final_s_lat.to_string();
            let s_lon_str = final_s_lon.to_string();
            let d_lat_str = final_d_lat.to_string();
            let d_lon_str = final_d_lon.to_string();
            let mw_ui = main_window_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = mw_ui.upgrade() {
                    window.set_jd_start_lat(s_lat_str.into());
                    window.set_jd_start_lon(s_lon_str.into());
                    window.set_jd_dest_lat(d_lat_str.into());
                    window.set_jd_dest_lon(d_lon_str.into());
                    window.set_jd_save_status("Zapisano i wyliczono trasę!".into());
                }
            });

            let existing_cfg = librus_front::api::jakdojade::load_config().unwrap_or_default();
            let new_config = librus_front::api::jakdojade::JakdojadeConfig {
                enabled,
                profile_login: existing_cfg.profile_login,
                password_hash: existing_cfg.password_hash,
                device_id: existing_cfg.device_id,
                start_location: librus_front::api::jakdojade::LocationConfig {
                    city_symbol: city_s.clone(),
                    location_name: s_name_s.clone(),
                    location_type: s_type_s.clone(),
                    location_code: s_code_s.clone(),
                    y_lat: final_s_lat,
                    x_lon: final_s_lon,
                },
                dest_location: librus_front::api::jakdojade::LocationConfig {
                    city_symbol: city_s.clone(),
                    location_name: d_name_s.clone(),
                    location_type: d_type_s.clone(),
                    location_code: d_code_s.clone(),
                    y_lat: final_d_lat,
                    x_lon: final_d_lon,
                },
                buffer_minutes: buffer_i,
                avoid_lines: avoid_lines_s,
                avoid_changes,
                prefer_metro,
                preferred_lines: preferred_lines_s,
            };

            if let Err(e) = librus_front::api::jakdojade::save_config(&new_config) {
                log::error!("Failed to save Jakdojade config: {:?}", e);
            }



            let state = app_state_clone.lock().await;
            if let Some(client) = &state.client {
                let client_clone = client.clone();
                let state_copy = state.clone();
                drop(state);
                fetch_jakdojade_commute(client_clone, main_window_weak, state_copy).await;
            }
        });
    });


    // ── Theme and first-run ─────────────────────────────────────────────────
    // The window property is the source of truth for the UI, and `Theme.dark`
    // is pushed here at startup. Every later switch comes from Slint, which
    // writes both the global and this callback in the same breath.
    let start_dark = store::theme_dark().unwrap_or(true);
    main_window.set_dark_theme(start_dark);
    main_window.set_onboarding_seen(store::onboarding_done());
    tray::set_dark(start_dark);
    toast::set_dark(start_dark);

    main_window.on_persist_theme(move |dark| {
        store::set_theme_dark(dark);
        // The toast and the flyout are separate Slint windows, and a global is
        // per window — they do not inherit the main window's palette.
        tray::set_dark(dark);
        toast::set_dark(dark);
    });
    main_window.on_onboarding_done(|| store::set_onboarding_done());

    perf::mark("entering event loop");
    if tray_ready {
        if !autostart::launched_minimized() {
            main_window.show()?;
        }
        // Keep the process alive while hidden in the tray — `main_window.run()`
        // uses `run_event_loop()`, which exits as soon as the last visible
        // window is hidden (including right after `--minimized` startup).
        slint::run_event_loop_until_quit()?;
    } else {
        main_window.run()?;
    }
    Ok(())
}

