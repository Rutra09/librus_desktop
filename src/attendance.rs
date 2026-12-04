//! Attendance arithmetic.
//!
//! The only rule that matters here is the one in the school statute: a teacher
//! may refuse to classify a student whose unexcused absences exceed half of
//! that subject's lessons. Everything else is decoration around that number.

/// Where a subject sits relative to the 50% line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Risk {
    /// Comfortably below the threshold.
    Safe,
    /// 40–50% — worth knowing before it becomes a problem.
    Near,
    /// Over 50% — the statute's line has been crossed.
    Over,
}

/// Fraction of lessons missed without an excuse.
pub fn unexcused_share(unexcused: i32, total: i32) -> f32 {
    if total <= 0 {
        0.0
    } else {
        unexcused.max(0) as f32 / total as f32
    }
}

/// Classify a subject.
///
/// Uses `unexcused * 2 > total` rather than comparing floats: `0.5` is not
/// representable exactly, and a subject sitting on exactly half must not be
/// reported as over the line. Exactly 50% is `Near`, not `Over` — the statute
/// says "exceeds".
pub fn risk(unexcused: i32, total: i32) -> Risk {
    if total <= 0 {
        return Risk::Safe;
    }
    if unexcused * 2 > total {
        Risk::Over
    } else if unexcused * 5 >= total * 2 {
        Risk::Near
    } else {
        Risk::Safe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_half_is_not_over_the_line() {
        // 5 of 10 is 50% — the statute says "exceeds", so this is Near.
        assert_eq!(risk(5, 10), Risk::Near);
        assert_eq!(risk(6, 10), Risk::Over);
    }

    #[test]
    fn odd_totals_do_not_round_in_the_wrong_direction() {
        // 5 of 9 is 55.6% — over.
        assert_eq!(risk(5, 9), Risk::Over);
        // 4 of 9 is 44.4% — near, not over.
        assert_eq!(risk(4, 9), Risk::Near);
    }

    #[test]
    fn forty_percent_starts_the_warning() {
        assert_eq!(risk(4, 10), Risk::Near);
        assert_eq!(risk(3, 10), Risk::Safe);
    }

    #[test]
    fn nothing_missed_is_safe() {
        assert_eq!(risk(0, 30), Risk::Safe);
    }

    #[test]
    fn no_lessons_cannot_be_a_problem() {
        assert_eq!(risk(3, 0), Risk::Safe);
        assert_eq!(unexcused_share(3, 0), 0.0);
    }

    #[test]
    fn share_is_a_fraction_not_a_percentage() {
        assert!((unexcused_share(5, 10) - 0.5).abs() < 1e-6);
        assert!((unexcused_share(1, 4) - 0.25).abs() < 1e-6);
    }
}
