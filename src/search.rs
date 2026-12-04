//! Matching for the search boxes.
//!
//! Typing "prosze" has to find "Proszę", and "HISTORIA" has to find "historia",
//! otherwise the box is useless to anyone who does not want to reach for the
//! Polish keyboard layout mid-word. Both of those are the same operation:
//! fold the text to a comparable form before comparing.
//!
//! The query is tokenised on whitespace and every token has to appear
//! somewhere in the record, but not necessarily in the same field — searching
//! "matematyka sprawdzian" should find the message from the maths teacher
//! whose subject line says "sprawdzian".

/// Lowercase the text and reduce Polish diacritics to their ASCII base.
///
/// Only the letters that actually appear in Polish are mapped; everything else
/// is passed through after lowercasing, so Latin accents written by a teacher
/// (é, ü) still compare equal to their unaccented form via the fallback table
/// below.
pub fn fold(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        // Lowercase first: `to_lowercase` can yield more than one char (İ), and
        // mapping before lowercasing would miss the uppercase variants.
        for low in ch.to_lowercase() {
            out.push(match low {
                'ą' => 'a',
                'ć' => 'c',
                'ę' => 'e',
                'ł' => 'l',
                'ń' => 'n',
                'ó' => 'o',
                'ś' => 's',
                'ź' => 'z',
                'ż' => 'z',
                // The handful that turn up in names from exchange students.
                'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' => 'a',
                'é' | 'è' | 'ê' | 'ë' => 'e',
                'í' | 'ì' | 'î' | 'ï' => 'i',
                'ñ' => 'n',
                'ö' | 'ô' | 'ò' | 'õ' => 'o',
                'ú' | 'ù' | 'û' | 'ü' => 'u',
                'ç' => 'c',
                'ß' => 's',
                other => other,
            });
        }
    }
    out
}

/// A query, already folded and split. Built once per keystroke, matched against
/// every row.
#[derive(Debug, Clone, Default)]
pub struct Query {
    tokens: Vec<String>,
}

impl Query {
    pub fn new(raw: &str) -> Self {
        let tokens = fold(raw)
            .split_whitespace()
            .filter(|t| !t.is_empty())
            // A query of only punctuation would otherwise never match, and an
            // empty result set for " " reads like the app is broken.
            .map(|t| t.to_string())
            .collect();
        Self { tokens }
    }

    /// No tokens means no filtering: an empty box shows everything.
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// True when every token is present in at least one of the fields.
    pub fn matches(&self, fields: &[&str]) -> bool {
        if self.tokens.is_empty() {
            return true;
        }
        let folded: Vec<String> = fields.iter().map(|f| fold(f)).collect();
        self.tokens
            .iter()
            .all(|token| folded.iter().any(|field| field.contains(token.as_str())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_strips_polish_diacritics() {
        assert_eq!(fold("Zażółć gęślą jaźń"), "zazolc gesla jazn");
        assert_eq!(fold("ŁUKASZ"), "lukasz");
        assert_eq!(fold("Śląsk"), "slask");
    }

    #[test]
    fn fold_leaves_ascii_alone() {
        assert_eq!(fold("Historia 1A"), "historia 1a");
        assert_eq!(fold(""), "");
    }

    #[test]
    fn search_ignores_case() {
        let q = Query::new("HISTORIA");
        assert!(q.matches(&["Historia klasa 1A"]));
    }

    #[test]
    fn search_ignores_diacritics_in_both_directions() {
        // Typed without the Polish keyboard, matched against text that has it.
        assert!(Query::new("prosze").matches(&["Proszę o kontakt"]));
        // And the other way round: the query has it, the text does not.
        assert!(Query::new("proszę").matches(&["Prosze o kontakt"]));
    }

    #[test]
    fn tokens_may_land_in_different_fields() {
        let q = Query::new("matematyka sprawdzian");
        // Subject says "Sprawdzian", the sender line carries the subject name.
        assert!(q.matches(&["Sprawdzian", "Kowalska Anna (matematyka)"]));
        // Both in the same field is equally fine.
        assert!(q.matches(&["Matematyka — sprawdzian poprawkowy", ""]));
        // One token present, the other missing: not a hit.
        assert!(!q.matches(&["Sprawdzian", "Kowalska Anna"]));
    }

    #[test]
    fn empty_query_matches_everything() {
        assert!(Query::new("").is_empty());
        assert!(Query::new("   ").is_empty());
        assert!(Query::new("").matches(&["cokolwiek"]));
    }

    #[test]
    fn query_is_trimmed_and_split_on_runs_of_whitespace() {
        let q = Query::new("  historia \t sprawdzian ");
        assert!(q.matches(&["Historia", "Sprawdzian"]));
    }

    #[test]
    fn substring_in_the_middle_of_a_word_counts() {
        assert!(Query::new("tor").matches(&["Historia"]));
    }
}
