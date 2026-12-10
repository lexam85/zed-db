//! Finding the statement under the cursor, the `-- db:` header, quoting and literals.

use crate::driver::Cell;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    MySql,
    Postgres,
    Sqlite,
}

/// Quotes an identifier.
pub fn ident(dialect: Dialect, name: &str) -> String {
    match dialect {
        Dialect::MySql => format!("`{}`", name.replace('`', "``")),
        Dialect::Postgres | Dialect::Sqlite => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

/// A string literal that is safe to embed into SQL text of the dialect.
pub fn literal(dialect: Dialect, value: &str) -> String {
    match dialect {
        Dialect::MySql => {
            let mut out = String::with_capacity(value.len() + 2);
            out.push('\'');
            for ch in value.chars() {
                match ch {
                    '\\' => out.push_str("\\\\"),
                    '\'' => out.push_str("\\'"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\0' => out.push_str("\\0"),
                    '\u{1a}' => out.push_str("\\Z"),
                    ch => out.push(ch),
                }
            }
            out.push('\'');
            out
        }
        // E'' works the same whatever `standard_conforming_strings` is set to.
        Dialect::Postgres => format!("E'{}'", value.replace('\\', "\\\\").replace('\'', "\\'")),
        Dialect::Sqlite => format!("'{}'", value.replace('\'', "''")),
    }
}

pub fn cell_literal(dialect: Dialect, cell: &Cell) -> String {
    match cell {
        Cell::Text(text) => literal(dialect, text),
        Cell::Null | Cell::Missing => "NULL".to_string(),
    }
}

/// The connection named in a `-- db: name` (or `// db: name/database`) line at the top of the file.
pub fn header_target(text: &str) -> Option<(String, Option<String>)> {
    for line in text.lines().take(5) {
        let line = line.trim();
        let rest = line
            .strip_prefix("--")
            .or_else(|| line.strip_prefix("//"))
            .map(str::trim)?;
        if let Some(target) = rest.strip_prefix("db:") {
            let target = target.trim();
            if target.is_empty() {
                return None;
            }
            return Some(match target.split_once('/') {
                Some((name, database)) => (name.trim().to_string(), Some(database.trim().to_string())),
                None => (target.to_string(), None),
            });
        }
    }
    None
}

/// Splits the text into statements: by `;` outside strings and comments, and also by
/// blank lines when `blank_lines_separate` (used for Mongo shell text, where `;` is optional).
pub fn statements(text: &str, blank_lines_separate: bool) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' | b'"' | b'`' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && b != b'`' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b {
                        if bytes.get(i + 1) == Some(&b) {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') && blank_lines_separate => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            b'$' => {
                // PostgreSQL dollar quoting: $tag$ ... $tag$
                let tag_end = bytes[i + 1..]
                    .iter()
                    .position(|c| !(c.is_ascii_alphanumeric() || *c == b'_'))
                    .map(|p| i + 1 + p);
                match tag_end {
                    Some(end) if bytes[end] == b'$' => {
                        let tag = &text[i..=end];
                        match text[end + 1..].find(tag) {
                            Some(close) => i = end + 1 + close + tag.len(),
                            None => i = bytes.len(),
                        }
                    }
                    _ => i += 1,
                }
            }
            b';' => {
                ranges.push(start..i);
                i += 1;
                start = i;
            }
            b'\n' if blank_lines_separate => {
                let mut j = i + 1;
                while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t' || bytes[j] == b'\r') {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'\n' {
                    ranges.push(start..i);
                    start = j;
                }
                i = j.max(i + 1);
            }
            _ => i += 1,
        }
    }
    ranges.push(start..bytes.len().max(start));
    ranges
}

fn is_blank(text: &str) -> bool {
    text.lines().all(|line| {
        let line = line.trim();
        line.is_empty() || line.starts_with("--") || line.starts_with("//")
    })
}

/// The statement containing `offset`; when the cursor sits on an empty line after a
/// statement, the previous statement.
pub fn statement_at(text: &str, offset: usize, blank_lines_separate: bool) -> Option<String> {
    let ranges = statements(text, blank_lines_separate);
    let mut index = ranges
        .iter()
        .position(|range| offset <= range.end)
        .unwrap_or(ranges.len().saturating_sub(1));
    // Cursor right after `;` or on an empty line below a statement: run the statement above.
    let range = &ranges[index];
    let before = &text[range.start..offset.clamp(range.start, range.end)];
    let line_start = text[..offset.min(text.len())].rfind('\n').map_or(0, |i| i + 1);
    let line_end = text[offset.min(text.len())..].find('\n').map_or(text.len(), |i| offset + i);
    let line_blank = text[line_start..line_end].trim().is_empty();
    if index > 0 && before.trim().is_empty() && (!before.contains('\n') || line_blank) {
        index -= 1;
    }
    let candidates = ranges[..=index.min(ranges.len() - 1)].iter().rev();
    for range in candidates {
        let piece = &text[range.clone()];
        if !is_blank(piece) {
            return Some(strip_header(piece.trim()).to_string());
        }
    }
    None
}

fn strip_header(text: &str) -> &str {
    let mut rest = text;
    while let Some(line) = rest.lines().next() {
        let trimmed = line.trim();
        if trimmed.starts_with("-- db:") || trimmed.starts_with("// db:") {
            rest = rest[line.len()..].trim_start();
        } else {
            break;
        }
    }
    rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_under_cursor() {
        let text = "-- db: local\nselect 1;\n\nselect ';' as x\n  from t;\n";
        assert_eq!(statement_at(text, 15, false).as_deref(), Some("select 1"));
        let second = text.find("from").unwrap();
        assert_eq!(
            statement_at(text, second, false).as_deref(),
            Some("select ';' as x\n  from t")
        );
        // Right after `;` and on the empty line below the first statement.
        assert_eq!(statement_at(text, 22, false).as_deref(), Some("select 1"));
        assert_eq!(statement_at(text, 23, false).as_deref(), Some("select 1"));
        // At the start of the second statement's line.
        assert_eq!(statement_at(text, 24, false).as_deref(), Some("select ';' as x\n  from t"));
        assert_eq!(statement_at(text, text.len(), false).as_deref(), Some("select ';' as x\n  from t"));
    }

    #[test]
    fn dollar_quotes_and_comments() {
        let text = "create function f() returns int as $$ select 1; $$ language sql; /* ; */ select 2";
        let ranges = statements(text, false);
        assert_eq!(ranges.len(), 2);
        assert!(text[ranges[1].clone()].contains("select 2"));
    }

    #[test]
    fn mongo_blank_lines() {
        let text = "db.users.find({})\n\ndb.users.countDocuments({a: 1})\n";
        assert_eq!(
            statement_at(text, text.len() - 2, true).as_deref(),
            Some("db.users.countDocuments({a: 1})")
        );
        assert_eq!(statement_at(text, 3, true).as_deref(), Some("db.users.find({})"));
    }

    #[test]
    fn header() {
        assert_eq!(header_target("-- db: prod/app\nselect 1"), Some(("prod".into(), Some("app".into()))));
        assert_eq!(header_target("// db: mongo\n"), Some(("mongo".into(), None)));
        assert_eq!(header_target("select 1"), None);
    }

    #[test]
    fn literals() {
        assert_eq!(literal(Dialect::MySql, "a'b\\c"), "'a\\'b\\\\c'");
        assert_eq!(literal(Dialect::Postgres, "a'b\\c"), "E'a\\'b\\\\c'");
        assert_eq!(literal(Dialect::Sqlite, "a'b"), "'a''b'");
        assert_eq!(ident(Dialect::MySql, "we`ird"), "`we``ird`");
        assert_eq!(ident(Dialect::Postgres, "a\"b"), "\"a\"\"b\"");
    }
}
