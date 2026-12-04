//! A small RFC 4180 writer, tuned for what actually opens a .csv on a Polish
//! Windows box: Excel with the regional list separator set to `;`.
//!
//! Three details decide whether the file opens correctly or as one long
//! column of mojibake:
//!
//!   * `;` instead of `,` — a Polish Excel splits on the regional separator,
//!     and `,` is the decimal separator here, not the field one.
//!   * a UTF-8 BOM — without it Excel guesses the system code page and "Ł" in
//!     a teacher's name comes out as "Ĺ".
//!   * CRLF line endings — RFC 4180, and what Excel writes itself.

/// Written at the very start of the file. Excel only trusts a BOM.
pub const BOM: &str = "\u{feff}";

/// The regional list separator on a Polish Windows install.
pub const DELIMITER: char = ';';

/// Quote a field when it would otherwise be misread.
///
/// A field needs quotes when it contains the delimiter, a quote, a line break,
/// or leading/trailing whitespace that a reader would strip.
pub fn escape(field: &str) -> String {
    let needs_quotes = field.contains(DELIMITER)
        || field.contains('"')
        || field.contains('\n')
        || field.contains('\r')
        || field.trim() != field;

    if !needs_quotes {
        return field.to_string();
    }
    let mut out = String::with_capacity(field.len() + 2);
    out.push('"');
    for ch in field.chars() {
        if ch == '"' {
            out.push('"'); // doubled, per RFC 4180 §2.7
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// One record, terminated with CRLF.
pub fn line(fields: &[String]) -> String {
    let mut out = String::new();
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            out.push(DELIMITER);
        }
        out.push_str(&escape(field));
    }
    out.push_str("\r\n");
    out
}

/// A whole document: BOM, header, rows, CRLF after every record.
pub fn build(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut out = String::from(BOM);
    out.push_str(&line(
        &headers.iter().map(|h| h.to_string()).collect::<Vec<_>>(),
    ));
    for row in rows {
        out.push_str(&line(row));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn plain_fields_are_not_quoted() {
        assert_eq!(escape("historia"), "historia");
        assert_eq!(escape(""), "");
        assert_eq!(escape("5"), "5");
    }

    #[test]
    fn delimiter_forces_quotes() {
        assert_eq!(escape("Kowalska; Anna"), "\"Kowalska; Anna\"");
    }

    #[test]
    fn quotes_are_doubled() {
        assert_eq!(escape("ocena \"5\""), "\"ocena \"\"5\"\"\"");
    }

    #[test]
    fn newlines_force_quotes() {
        assert_eq!(escape("linia 1\nlinia 2"), "\"linia 1\nlinia 2\"");
        assert_eq!(escape("a\r\nb"), "\"a\r\nb\"");
    }

    #[test]
    fn surrounding_whitespace_is_preserved_by_quoting() {
        assert_eq!(escape(" 5 "), "\" 5 \"");
        assert_eq!(escape("5"), "5");
    }

    #[test]
    fn records_are_crlf_terminated_and_never_bare_lf() {
        let doc = build(&["a", "b"], &[fields(&["1", "2"])]);
        assert!(doc.ends_with("\r\n"));
        assert!(!doc.contains("\n\r"));
        let bare = doc.matches('\n').count();
        assert_eq!(bare, doc.matches("\r\n").count());
    }

    #[test]
    fn document_starts_with_a_bom() {
        let doc = build(&["Przedmiot"], &[]);
        // The BOM is three bytes in UTF-8, so it cannot be sliced as `[..1]`.
        assert!(doc.as_bytes().starts_with(BOM.as_bytes()));
        assert_eq!(doc.as_bytes()[0..3], [0xEF, 0xBB, 0xBF]);
    }

    #[test]
    fn header_uses_semicolons() {
        let doc = build(&["Przedmiot", "Ocena"], &[fields(&["historia", "5"])]);
        assert_eq!(doc, "\u{feff}Przedmiot;Ocena\r\nhistoria;5\r\n");
    }

    #[test]
    fn polish_text_survives_intact() {
        let doc = build(&["Przedmiot"], &[fields(&["Zażółć gęślą jaźń"])]);
        assert!(doc.contains("Zażółć gęślą jaźń"));
    }

    #[test]
    fn empty_field_stays_empty_not_missing() {
        let doc = build(&["a", "b", "c"], &[fields(&["1", "", "3"])]);
        assert!(doc.contains("1;;3"));
    }
}
