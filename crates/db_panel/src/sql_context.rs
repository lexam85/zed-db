//! Where SQL is in a buffer and what it refers to: statements of `.sql` files, SQL inside string
//! literals of code, the tables a statement uses, and placeholders turned into parameters the
//! server accepts when checking a query.

use crate::sql_text::{self, Dialect};
use regex::Regex;
use std::ops::Range;
use std::sync::LazyLock;

/// A piece of SQL in a buffer: its text and where that text starts.
#[derive(Clone, Debug, PartialEq)]
pub struct SqlSpan {
    pub range: Range<usize>,
    pub text: String,
    /// SQL inside a string literal of code (may contain interpolations and placeholders).
    pub in_code: bool,
}

pub fn is_query_file(extension: &str) -> bool {
    matches!(extension, "sql" | "mongodb")
}

static SQL_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)^\s*(select|insert|update|delete|with|create|alter|drop|truncate|merge|replace|explain|call)\b",
    )
    .unwrap()
});

pub fn looks_like_sql(text: &str) -> bool {
    SQL_START.is_match(text)
}

/// Statements of a query file, with their ranges in it.
pub fn file_statements(text: &str) -> Vec<SqlSpan> {
    sql_text::statements(text, false)
        .into_iter()
        .map(|range| SqlSpan {
            text: text[range.clone()].to_string(),
            range,
            in_code: false,
        })
        .collect()
}

/// Kinds of tree-sitter nodes that are whole string literals in the languages Zed ships.
pub fn is_string_node(kind: &str) -> bool {
    (kind.contains("string") || kind.contains("heredoc") || kind == "text_block")
        && !kind.contains("content")
        && !kind.contains("fragment")
        && !kind.contains("start")
        && !kind.contains("end")
        && !kind.contains("body")
        && !kind.contains("substitution")
}

/// The part of a string literal between its quotes: skips prefixes (`f`, `r#`, `@`, `$`…),
/// triple quotes and heredoc markers. Returns a range into `literal`.
pub fn string_content(literal: &str) -> Range<usize> {
    if literal.starts_with("<<<") || literal.starts_with("<<") {
        // Heredoc: content is between the first and the last line.
        let start = literal.find('\n').map_or(literal.len(), |i| i + 1);
        let end = literal.rfind('\n').filter(|&e| e >= start).unwrap_or(literal.len());
        return start..end;
    }
    let bytes = literal.as_bytes();
    let mut start = 0;
    while start < bytes.len() && (bytes[start].is_ascii_alphabetic() || matches!(bytes[start], b'@' | b'$')) {
        start += 1;
    }
    let mut hashes = 0;
    while start < bytes.len() && bytes[start] == b'#' {
        start += 1;
        hashes += 1;
    }
    let Some(&quote) = bytes.get(start) else {
        return 0..literal.len();
    };
    if !matches!(quote, b'"' | b'\'' | b'`') {
        return 0..literal.len();
    }
    let triple = literal[start..].starts_with(&String::from_utf8(vec![quote; 3]).unwrap_or_default());
    let delimiter = if triple { 3 } else { 1 };
    let content_start = start + delimiter;
    let closing = delimiter + hashes;
    let content_end = if literal.len() >= content_start + closing
        && literal[literal.len() - closing..].starts_with(quote as char)
    {
        literal.len() - closing
    } else {
        literal.len()
    };
    content_start..content_end.max(content_start)
}

// ---------------------------------------------------------------------------------------------
// What a statement refers to

/// A table a statement mentions, with its alias.
#[derive(Clone, Debug, PartialEq)]
pub struct TableMention {
    pub schema: Option<String>,
    pub name: String,
    pub alias: Option<String>,
}

static TABLE_MENTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\b(?:from|join|update|into|table)\s+((?:[`"\[]?[\w$]+[`"\]]?\.)?[`"\[]?[\w$]+[`"\]]?)(?:\s+(?:as\s+)?([A-Za-z_]\w*))?"#,
    )
    .unwrap()
});

const NOT_ALIASES: &[&str] = &[
    "where", "on", "set", "values", "left", "right", "inner", "outer", "full", "cross", "join", "group",
    "order", "limit", "using", "natural", "having", "union", "select", "as", "returning", "offset",
    "window", "for", "lateral", "default", "on",
];

fn unquote(name: &str) -> String {
    name.trim_matches(|c| matches!(c, '`' | '"' | '[' | ']')).to_string()
}

pub fn table_mentions(sql: &str) -> Vec<TableMention> {
    TABLE_MENTION
        .captures_iter(sql)
        .map(|captures| {
            let full = captures.get(1).map_or("", |m| m.as_str());
            let (schema, name) = match full.split_once('.') {
                Some((schema, name)) => (Some(unquote(schema)), unquote(name)),
                None => (None, unquote(full)),
            };
            let alias = captures
                .get(2)
                .map(|m| m.as_str().to_string())
                .filter(|alias| !NOT_ALIASES.contains(&alias.to_lowercase().as_str()));
            TableMention { schema, name, alias }
        })
        .collect()
}

/// What the cursor is completing: a word, possibly after `qualifier.`.
#[derive(Clone, Debug, PartialEq)]
pub struct CompletionSite {
    /// Byte length of the partial word before the cursor.
    pub word_len: usize,
    pub qualifier: Option<String>,
}

pub fn completion_site(before_cursor: &str) -> CompletionSite {
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    let word_len: usize = before_cursor
        .chars()
        .rev()
        .take_while(|c| is_word(*c))
        .map(char::len_utf8)
        .sum();
    let rest = &before_cursor[..before_cursor.len() - word_len];
    let qualifier = rest.strip_suffix('.').and_then(|rest| {
        let rest = rest.trim_end_matches(|c| matches!(c, '`' | '"' | ']'));
        let len: usize = rest.chars().rev().take_while(|c| is_word(*c)).map(char::len_utf8).sum();
        (len > 0).then(|| rest[rest.len() - len..].to_string())
    });
    CompletionSite { word_len, qualifier }
}

pub const KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "AND", "OR", "NOT", "NULL", "IS", "IN", "LIKE", "ILIKE", "BETWEEN", "EXISTS",
    "JOIN", "LEFT JOIN", "INNER JOIN", "ON", "GROUP BY", "ORDER BY", "HAVING", "LIMIT", "OFFSET", "DISTINCT",
    "AS", "INSERT INTO", "VALUES", "UPDATE", "SET", "DELETE FROM", "RETURNING", "WITH", "UNION", "CASE",
    "WHEN", "THEN", "ELSE", "END", "COUNT", "SUM", "AVG", "MIN", "MAX", "COALESCE", "DESC", "ASC",
    "CREATE TABLE", "ALTER TABLE", "DROP TABLE", "PRIMARY KEY", "REFERENCES", "DEFAULT",
];

// ---------------------------------------------------------------------------------------------
// Placeholders

/// SQL from code made checkable: interpolations and driver placeholders (`?`, `$1`, `%s`,
/// `%(name)s`, `:name`, `${expr}`, `{expr}`, `#{expr}`, `$var`) become parameters of
/// `dialect`. `None` when an interpolation stands where a name is expected (`FROM ${table}`):
/// such a query can't be checked.
pub fn normalize_placeholders(sql: &str, dialect: Dialect) -> Option<String> {
    let mut out = String::with_capacity(sql.len());
    let mut count = 0;
    let mut param = |out: &mut String| -> bool {
        count += 1;
        let before = out.trim_end().to_lowercase();
        let names_expected = ["from", "join", "into", "update", "table", "."]
            .iter()
            .any(|keyword| before.ends_with(keyword));
        match dialect {
            Dialect::Postgres => out.push_str(&format!("${count}")),
            _ => out.push('?'),
        }
        !names_expected
    };
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0;
    let mut in_quote = false;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\'' {
            in_quote = !in_quote;
            out.push(c);
            i += 1;
            continue;
        }
        if in_quote {
            out.push(c);
            i += 1;
            continue;
        }
        let closing = |open: usize| chars[open..].iter().position(|&ch| ch == '}').map(|p| open + p);
        let ident_end = |from: usize| {
            let mut end = from;
            while end < chars.len() && (chars[end].is_alphanumeric() || chars[end] == '_') {
                end += 1;
            }
            end
        };
        let consumed = match (c, next) {
            ('$', Some('{')) | ('#', Some('{')) => closing(i + 2).map(|end| end + 1),
            ('{', _) => closing(i + 1).map(|end| end + 1),
            ('%', Some('s' | 'd' | 'b')) => Some(i + 2),
            ('%', Some('(')) => chars[i..].iter().position(|&ch| ch == ')').map(|p| i + p + 2),
            ('?', _) => Some(i + 1),
            ('$', Some(d)) if d.is_ascii_digit() => {
                let mut end = i + 1;
                while end < chars.len() && chars[end].is_ascii_digit() {
                    end += 1;
                }
                Some(end)
            }
            ('$', Some(d)) if d.is_alphabetic() || d == '_' => Some(ident_end(i + 1)),
            (':', Some(d)) if (d.is_alphabetic() || d == '_') && i > 0 && chars[i - 1] != ':' => {
                Some(ident_end(i + 1))
            }
            _ => None,
        };
        match consumed {
            Some(end) => {
                if !param(&mut out) {
                    return None;
                }
                i = end.min(chars.len());
            }
            None => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_literals() {
        let check = |literal: &str, content: &str| {
            assert_eq!(&literal[string_content(literal)], content, "{literal}");
        };
        check(r#""select 1""#, "select 1");
        check("'select 1'", "select 1");
        check(r#"f"select {x}""#, "select {x}");
        check(r##"r#"select "a""#"##, r#"select "a""#);
        check("\"\"\"\nselect *\nfrom t\n\"\"\"", "\nselect *\nfrom t\n");
        check("`select ${a}`", "select ${a}");
        check("<<<SQL\nselect 1\nSQL", "select 1");
        check(r#""unterminated"#, "unterminated");
        assert!(is_string_node("string_literal"));
        assert!(is_string_node("template_string"));
        assert!(!is_string_node("string_content"));
    }

    #[test]
    fn mentions_and_sites() {
        let mentions = table_mentions("select u.id from public.users u join orders as o on o.user_id = u.id where");
        assert_eq!(
            mentions,
            vec![
                TableMention { schema: Some("public".into()), name: "users".into(), alias: Some("u".into()) },
                TableMention { schema: None, name: "orders".into(), alias: Some("o".into()) },
            ]
        );
        assert_eq!(table_mentions("select * from `shop`.`items` where")[0].name, "items");
        assert_eq!(table_mentions("update t set a = 1")[0].alias, None);
        assert_eq!(
            completion_site("select u.na"),
            CompletionSite { word_len: 2, qualifier: Some("u".into()) }
        );
        assert_eq!(completion_site("select "), CompletionSite { word_len: 0, qualifier: None });
        assert_eq!(completion_site("from public."), CompletionSite { word_len: 0, qualifier: Some("public".into()) });
    }

    #[test]
    fn placeholders() {
        let pg = |sql: &str| normalize_placeholders(sql, Dialect::Postgres);
        assert_eq!(pg("select * from t where a = %s and b = :name and c = ?").unwrap(), "select * from t where a = $1 and b = $2 and c = $3");
        assert_eq!(pg("select x::int from t where id = ${id}").unwrap(), "select x::int from t where id = $1");
        assert_eq!(pg("select '{not}' from t where id = {id}").unwrap(), "select '{not}' from t where id = $1");
        assert_eq!(pg("select * from ${table}"), None);
        assert_eq!(
            normalize_placeholders("select * from t where id = %(id)s limit $1", Dialect::MySql).unwrap(),
            "select * from t where id = ? limit ?"
        );
        assert!(looks_like_sql("\n  SELECT 1"));
        assert!(!looks_like_sql("selection"));
    }
}
