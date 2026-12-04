//! Golden-file tests for the parsers.
//!
//! Every parser here reads something Librus controls: a JSON shape with no
//! published schema, or a table whose columns are addressed by position. When
//! either changes, the app does not crash — it quietly shows nothing, or shows
//! the wrong column, and nobody notices for a week. The fixtures are what the
//! server actually sent, so a change shows up here as a failing assertion
//! instead of as an empty page.
//!
//! Regenerating a fixture: save the raw response, drop it into
//! `tests/fixtures/`, and run the test. If the assertion fails, the parser
//! needs to learn the new shape — the fixture is right, the code is wrong.

use librus_front::api::client::LibrusClient;

const TIMETABLE: &str = include_str!("fixtures/timetable_week.json");
const HOMEWORK_HTML: &str = include_str!("fixtures/homework_synergia.html");

// ---------------------------------------------------------------------------
// Timetable
// ---------------------------------------------------------------------------

fn timetable_days() -> Vec<(String, Vec<librus_front::api::models::Lesson>)> {
    let raw: serde_json::Value = serde_json::from_str(TIMETABLE).expect("fixture is valid JSON");
    let inner = raw.get("Timetable").expect("envelope has a Timetable key");
    LibrusClient::parse_timetable(inner)
}

#[test]
fn timetable_days_come_back_sorted() {
    let days = timetable_days();
    let dates: Vec<&str> = days.iter().map(|(d, _)| d.as_str()).collect();
    assert_eq!(dates, vec!["2026-12-01", "2026-12-02", "2026-12-06"]);
}

#[test]
fn empty_slots_are_dropped_but_the_day_survives() {
    let days = timetable_days();

    // Day one has four slots: three with a lesson, one empty array.
    assert_eq!(days[0].1.len(), 3, "empty slot must not become a lesson");

    // Day three is an empty array: no lessons, but the date is still a day.
    assert_eq!(days[2].1.len(), 0);
    assert_eq!(days[2].0, "2026-12-06");
}

#[test]
fn lesson_numbers_parse_from_both_number_and_string() {
    let days = timetable_days();
    let day_one = &days[0].1;

    assert_eq!(day_one[0].lesson_no, Some(1));
    // "2" as a JSON string, because Librus is inconsistent about this.
    assert_eq!(day_one[1].lesson_no, Some(2));
    assert_eq!(day_one[2].lesson_no, Some(4));
}

#[test]
fn substitution_and_cancellation_flags_survive() {
    let days = timetable_days();

    let substitution = &days[0].1[1];
    assert_eq!(substitution.is_substitution_class, Some(true));
    assert_eq!(
        substitution.org_subject.as_ref().and_then(|s| s.id),
        Some(12),
        "the original subject is what makes a substitution readable"
    );

    let canceled = &days[0].1[2];
    assert_eq!(canceled.is_canceled, Some(true));
}

#[test]
fn overlapping_lessons_in_one_slot_are_all_kept() {
    let days = timetable_days();
    // Two classes at 08:00 on the same day — a split group. Both have to
    // survive, otherwise half the class disappears from the grid.
    assert_eq!(days[1].1.len(), 2);
    assert_eq!(days[1].1[0].id, Some(9004));
    assert_eq!(days[1].1[1].id, Some(9005));
}

#[test]
fn junk_timetable_payload_does_not_panic() {
    let cases = [
        serde_json::json!(null),
        serde_json::json!([]),
        serde_json::json!("nie ma"),
        serde_json::json!({ "2026-12-01": "nie tablica" }),
        serde_json::json!({ "2026-12-01": [[{ "Id": "nie liczba" }]] }),
    ];
    for case in cases {
        // No assertion on the contents: the contract is "returns, does not
        // panic", because a bad week must not take the whole refresh down.
        let _ = LibrusClient::parse_timetable(&case);
    }
}

// ---------------------------------------------------------------------------
// Homework (Synergia HTML)
// ---------------------------------------------------------------------------

#[test]
fn homework_rows_map_to_events() {
    let events = LibrusClient::parse_homework_html(HOMEWORK_HTML, 100000);

    assert_eq!(events.len(), 2, "the nine-cell row is layout, not homework");

    let first = &events[0];
    // The cell has padding around the name; the parser trims it.
    assert_eq!(first.scraped_subject.as_deref(), Some("Matematyka"));
    assert_eq!(first.scraped_teacher.as_deref(), Some("Barbara Tumanowicz"));
    assert_eq!(
        first.content.as_deref(),
        Some("Zadania 1-5 str. 42, funkcja liniowa")
    );
    // Column 6 is the due date, not the date it was added (column 4).
    assert_eq!(first.date.as_deref(), Some("2026-12-02"));
    assert_eq!(first.scraped_category.as_deref(), Some("Zadanie domowe"));
}

#[test]
fn homework_id_comes_from_the_onclick() {
    let events = LibrusClient::parse_homework_html(HOMEWORK_HTML, 100000);
    assert_eq!(events[0].id, Some(1234567));
}

#[test]
fn rows_without_an_onclick_get_distinct_fallback_ids() {
    let events = LibrusClient::parse_homework_html(HOMEWORK_HTML, 100000);
    // The second row's input carries no /podglad/ link, so it falls back to
    // the counter — and the counter must not reuse the first row's id.
    assert_eq!(events[1].id, Some(100001));
    assert_ne!(events[0].id, events[1].id);
}

#[test]
fn fallback_ids_start_where_the_caller_says() {
    // The chunked fetch passes a running counter so ids stay unique across
    // the 28-day windows.
    let events = LibrusClient::parse_homework_html(HOMEWORK_HTML, 500);
    assert_eq!(events[1].id, Some(501));
}

#[test]
fn an_empty_table_is_not_an_error() {
    let html = r#"<table class="myHomeworkTable"><tbody></tbody></table>"#;
    assert!(LibrusClient::parse_homework_html(html, 0).is_empty());

    // And a page that is not the homework page at all.
    assert!(LibrusClient::parse_homework_html("<html><body>Zaloguj</body></html>", 0).is_empty());
}
