//! Grade arithmetic.
//!
//! Kept out of `main.rs` on purpose: this is the only part of the grades page
//! that can be wrong in a way nobody notices — an average that is off by 0.02
//! still looks like an average. Being in the library means it can be tested
//! without a window, a network or an account.

/// Turn a Librus grade string into a number.
///
/// `"5"` → 5.0, `"4+"` → 4.5, `"3-"` → 2.75, everything else (`"np"`, `"nb"`,
/// `"zw"`, `""`) → `None`, because a non-grade must not pull the average.
///
/// The minus is `-0.25` rather than `-0.5`: Polish schools read `4-` as "just
/// below a four", and Librus's own average treats it the same way.
pub fn parse_grade_value(val: &str) -> Option<f32> {
    let lower = val.trim().to_lowercase();
    if lower.is_empty()
        || matches!(lower.as_str(), "np" | "nb" | "zw" | "?" | "-" | "—" | "n")
    {
        return None;
    }

    let mut modifier = 0.0;
    let mut base_str = lower.clone();

    if lower.contains('+') {
        modifier = 0.5;
        base_str = base_str.replace('+', "");
    } else if lower.contains('-') || lower.contains('−') {
        modifier = -0.25;
        base_str = base_str.replace(['-', '−'], "");
    }

    base_str.trim().parse::<f32>().ok().map(|b| b + modifier)
}

/// Weighted mean of `(value, weight)` pairs.
///
/// Grades with a weight of zero are ignored rather than counted as zero: a
/// category the school never weighted should not drag the subject down.
pub fn weighted_average(pairs: impl IntoIterator<Item = (f32, f32)>) -> Option<f32> {
    let mut sum = 0.0;
    let mut weight = 0.0;
    for (v, w) in pairs {
        if w > 0.0 {
            sum += v * w;
            weight += w;
        }
    }
    if weight > 0.0 {
        Some(sum / weight)
    } else {
        None
    }
}

/// The grade you need on one more entry of weight `new_weight` to land on
/// `target`, given what you already have.
///
/// `current_sum` is Σ(value × weight) over the existing grades, `current_weight`
/// is Σweight. Returns `None` when the question is meaningless (no weights).
///
/// The answer is not clamped: `7.4` is a real answer, and so is `-1.2`. Callers
/// decide how to phrase "impossible" — hiding it would make the number lie.
pub fn required_grade(
    current_sum: f32,
    current_weight: f32,
    target: f32,
    new_weight: f32,
) -> Option<f32> {
    if new_weight <= 0.0 || current_weight < 0.0 {
        return None;
    }
    Some((target * (current_weight + new_weight) - current_sum) / new_weight)
}

/// How far a grade sits from the top of the scale, as a 0..1 fraction, for
/// tinting a progress bar. Values above 6 are clamped so a simulation cannot
/// paint outside the track.
pub fn grade_fraction(value: f32) -> f32 {
    ((value - 1.0) / 5.0).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_grades_parse() {
        assert_eq!(parse_grade_value("5"), Some(5.0));
        assert_eq!(parse_grade_value("1"), Some(1.0));
        assert_eq!(parse_grade_value(" 4 "), Some(4.0));
    }

    #[test]
    fn modifiers_follow_the_polish_scale() {
        assert_eq!(parse_grade_value("4+"), Some(4.5));
        assert_eq!(parse_grade_value("4-"), Some(3.75));
        // A unicode minus arrives from the scraped HTML often enough to matter.
        assert_eq!(parse_grade_value("4\u{2212}"), Some(3.75));
    }

    #[test]
    fn non_grades_are_skipped() {
        for raw in ["np", "nb", "zw", "?", "-", "", "   ", "N"] {
            assert_eq!(parse_grade_value(raw), None, "{raw:?} must not count");
        }
    }

    #[test]
    fn average_is_weighted_not_plain() {
        // 5 at weight 3 and 3 at weight 1 is 4.5, not 4.0.
        let avg = weighted_average([(5.0, 3.0), (3.0, 1.0)]).unwrap();
        assert!((avg - 4.5).abs() < 1e-6, "got {avg}");
    }

    #[test]
    fn zero_weight_entries_do_not_drag_the_average() {
        let avg = weighted_average([(5.0, 1.0), (1.0, 0.0)]).unwrap();
        assert!((avg - 5.0).abs() < 1e-6, "got {avg}");
    }

    #[test]
    fn empty_input_has_no_average() {
        assert_eq!(weighted_average([]), None);
        assert_eq!(weighted_average([(5.0, 0.0)]), None);
    }

    #[test]
    fn required_grade_hits_the_target() {
        // 4.0 average over weight 4; one more grade at weight 1 for 4.5 overall
        // needs (4.5*5 - 16)/1 = 6.5.
        let need = required_grade(16.0, 4.0, 4.5, 1.0).unwrap();
        assert!((need - 6.5).abs() < 1e-6, "got {need}");

        // Feeding the answer back in must land exactly on the target.
        let new_avg = (16.0 + need) / 5.0;
        assert!((new_avg - 4.5).abs() < 1e-6, "got {new_avg}");
    }

    #[test]
    fn required_grade_can_be_negative_when_you_are_ahead() {
        // Sitting on 5.9, target 4.0: even a 1 pulls you nowhere near down.
        let need = required_grade(5.9 * 10.0, 10.0, 4.0, 1.0).unwrap();
        assert!(need < 1.0, "got {need}");
    }

    #[test]
    fn required_grade_needs_a_weight() {
        assert_eq!(required_grade(10.0, 2.0, 4.0, 0.0), None);
        assert_eq!(required_grade(10.0, 2.0, 4.0, -1.0), None);
    }

    #[test]
    fn fraction_is_clamped_to_the_track() {
        assert_eq!(grade_fraction(1.0), 0.0);
        assert_eq!(grade_fraction(6.0), 1.0);
        assert_eq!(grade_fraction(0.0), 0.0);
        assert_eq!(grade_fraction(9.0), 1.0);
        assert!((grade_fraction(3.5) - 0.5).abs() < 1e-6);
    }
}
