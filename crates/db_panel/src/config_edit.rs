//! What the connection form needs besides UI: connection URLs ↔ fields, the `ssh` string ↔
//! fields, and adding / replacing / removing one entry of `databases.json` while keeping the
//! rest of the file (comments included) as it was.

use crate::config::{self, ConnectionConfig, DbKind};
use anyhow::{Context as _, Result, bail};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use std::ops::Range;

const COMPONENT: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'@')
    .add(b':')
    .add(b'/')
    .add(b'?')
    .add(b'#')
    .add(b'%')
    .add(b'[')
    .add(b']');

// ---------------------------------------------------------------------------------------------
// URL

pub fn schemes(kind: DbKind) -> &'static [&'static str] {
    match kind {
        DbKind::Mysql => &["mysql", "mariadb"],
        DbKind::Postgres => &["postgres", "postgresql"],
        DbKind::Sqlite => &["sqlite"],
        DbKind::Mongo => &["mongodb", "mongodb+srv"],
    }
}

pub fn url_example(kind: DbKind) -> &'static str {
    match kind {
        DbKind::Mysql => "mysql://user@127.0.0.1:3306/app",
        DbKind::Postgres => "postgres://user@127.0.0.1:5432/app?sslmode=prefer",
        DbKind::Sqlite => "",
        DbKind::Mongo => "mongodb://user@127.0.0.1:27017/app",
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UrlParts {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub database: Option<String>,
}

pub fn build_url(kind: DbKind, parts: &UrlParts) -> String {
    let mut url = format!("{}://", schemes(kind)[0]);
    if let Some(user) = parts.user.as_deref().filter(|u| !u.is_empty()) {
        url.push_str(&utf8_percent_encode(user, COMPONENT).to_string());
        if let Some(password) = parts.password.as_deref().filter(|p| !p.is_empty()) {
            url.push(':');
            url.push_str(&utf8_percent_encode(password, COMPONENT).to_string());
        }
        url.push('@');
    }
    let host = parts.host.as_deref().filter(|h| !h.is_empty()).unwrap_or("127.0.0.1");
    if host.contains(':') {
        url.push_str(&format!("[{host}]"));
    } else {
        url.push_str(host);
    }
    if let Some(port) = parts.port {
        url.push_str(&format!(":{port}"));
    }
    if let Some(database) = parts.database.as_deref().filter(|d| !d.is_empty()) {
        url.push('/');
        url.push_str(&utf8_percent_encode(database, COMPONENT).to_string());
    }
    url
}

/// Checks that the URL fits the database kind; returns it without the password, and the
/// password separately (it goes to the keychain rather than into the file).
pub fn split_url_password(kind: DbKind, text: &str) -> Result<(String, Option<String>)> {
    let text = text.trim();
    let Some((scheme, _)) = text.split_once("://") else {
        bail!("URL must start with {}://", schemes(kind)[0]);
    };
    if !schemes(kind).contains(&scheme.to_lowercase().as_str()) {
        bail!("{} URL must start with {}://", kind.label(), schemes(kind).join(":// or "));
    }
    // Several Mongo hosts ("a:1,b:2") are not a URL the `url` crate accepts: keep as is.
    let Ok(mut url) = url::Url::parse(text) else {
        return Ok((text.to_string(), None));
    };
    let password = url.password().map(|p| percent_decode_str(p).decode_utf8_lossy().into_owned());
    if password.is_some() {
        url.set_password(None).ok();
    }
    Ok((url.to_string(), password))
}

/// Splits a URL into form fields. Fails for what fields cannot express (several hosts, SRV,
/// extra parameters), so the form can stay in URL mode.
pub fn parse_url(kind: DbKind, text: &str) -> Result<UrlParts> {
    let text = text.trim();
    let url = url::Url::parse(text).context("not a valid URL")?;
    if !schemes(kind).contains(&url.scheme()) {
        bail!("{} URL must start with {}://", kind.label(), schemes(kind)[0]);
    }
    if url.scheme().ends_with("+srv") {
        bail!("mongodb+srv is supported as URL only");
    }
    if url.query().is_some_and(|q| !q.is_empty()) {
        bail!("URL parameters (?…) are supported as URL only");
    }
    let decode = |s: &str| percent_decode_str(s).decode_utf8_lossy().into_owned();
    let database = decode(url.path().trim_start_matches('/'));
    Ok(UrlParts {
        host: url
            .host_str()
            .map(|h| h.trim_start_matches('[').trim_end_matches(']').to_string()),
        port: url.port(),
        user: Some(decode(url.username())).filter(|u| !u.is_empty()),
        password: url.password().map(decode),
        database: Some(database).filter(|d| !d.is_empty()),
    })
}

// ---------------------------------------------------------------------------------------------
// SSH

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SshParts {
    pub host: String,
    pub user: String,
    pub port: String,
    pub key: String,
    /// Other ssh arguments, kept verbatim (e.g. `-J jump-host`).
    pub extra: String,
}

/// ssh options that take a value (from `man ssh`).
const SSH_OPTIONS_WITH_VALUE: &str = "BbcDEeFIiJLlmOoPpQRSWw";

pub fn parse_ssh(text: &str) -> SshParts {
    let mut parts = SshParts::default();
    let mut extra = Vec::new();
    let mut tokens = text.split_whitespace().peekable();
    while let Some(token) = tokens.next() {
        let option = token
            .strip_prefix('-')
            .filter(|rest| rest.len() == 1 && SSH_OPTIONS_WITH_VALUE.contains(*rest));
        match option {
            Some(letter) => {
                let value = tokens.next().unwrap_or_default().to_string();
                match letter {
                    "p" => parts.port = value,
                    "i" => parts.key = value,
                    "l" => parts.user = value,
                    _ => {
                        extra.push(token.to_string());
                        extra.push(value);
                    }
                }
            }
            None if token.starts_with('-') => extra.push(token.to_string()),
            None => {
                if !parts.host.is_empty() {
                    extra.push(std::mem::take(&mut parts.host));
                }
                match token.split_once('@') {
                    Some((user, host)) => {
                        parts.user = user.to_string();
                        parts.host = host.to_string();
                    }
                    None => parts.host = token.to_string(),
                }
            }
        }
    }
    parts.extra = extra.join(" ");
    parts
}

pub fn build_ssh(parts: &SshParts) -> Option<String> {
    let host = parts.host.trim();
    if host.is_empty() {
        return None;
    }
    let mut args = Vec::new();
    let port = parts.port.trim();
    if !port.is_empty() && port != "22" {
        args.push(format!("-p {port}"));
    }
    if !parts.key.trim().is_empty() {
        args.push(format!("-i {}", parts.key.trim()));
    }
    if !parts.extra.trim().is_empty() {
        args.push(parts.extra.trim().to_string());
    }
    match parts.user.trim() {
        "" => args.push(host.to_string()),
        user => args.push(format!("{user}@{host}")),
    }
    Some(args.join(" "))
}

/// Concrete `Host` aliases from `~/.ssh/config`, to offer in the form.
pub fn ssh_config_hosts() -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(paths::home_dir().join(".ssh/config")) else {
        return Vec::new();
    };
    let mut hosts = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some((keyword, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        if !keyword.eq_ignore_ascii_case("host") {
            continue;
        }
        for host in rest.split_whitespace() {
            if !host.contains(['*', '?', '!']) && !hosts.iter().any(|h| h == host) {
                hosts.push(host.to_string());
            }
        }
    }
    hosts
}

// ---------------------------------------------------------------------------------------------
// databases.json

/// One entry as it is written into the file: a single line, keys in a readable order.
pub fn entry_json(config: &ConnectionConfig) -> String {
    use serde_json::Value;
    let mut fields: Vec<String> = Vec::new();
    let mut add = |key: &str, value: Value| fields.push(format!("{}: {value}", Value::from(key)));
    add("name", Value::from(config.name.as_str()));
    add("kind", serde_json::to_value(config.kind).unwrap_or_default());
    let optional = [
        ("url", &config.url),
        ("host", &config.host),
        ("user", &config.user),
        ("password", &config.password),
        ("database", &config.database),
        ("path", &config.path),
        ("ssh", &config.ssh),
    ];
    for (key, value) in optional {
        if key == "user" && let Some(port) = config.port {
            add("port", Value::from(port));
        }
        if let Some(value) = value {
            add(key, Value::from(value.as_str()));
        }
    }
    if config.read_only {
        add("read_only", Value::from(true));
    }
    format!("{{ {} }}", fields.join(", "))
}

struct ConnectionsArray {
    open: usize,
    close: usize,
    elements: Vec<Range<usize>>,
}

/// Finds the top-level `"connections": [ … ]` and its object elements, skipping strings and
/// comments, so the file can be edited in place.
fn find_connections(text: &str) -> Result<ConnectionsArray> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = 0;
    let mut last_key: Option<(usize, usize)> = None;
    let mut awaiting_array = false;
    let mut open = None;
    let mut element_start = None;
    let mut elements = Vec::new();
    while index < bytes.len() {
        let byte = bytes[index];
        match byte {
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                continue;
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                    index += 1;
                }
                index += 2;
                continue;
            }
            b'"' => {
                let start = index + 1;
                index += 1;
                while index < bytes.len() && bytes[index] != b'"' {
                    if bytes[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
                if depth == 1 {
                    last_key = Some((start, index));
                }
            }
            b':' if depth == 1 => {
                awaiting_array = last_key.is_some_and(|(s, e)| &text[s..e] == "connections");
            }
            b'[' | b'{' => {
                if byte == b'[' && depth == 1 && awaiting_array {
                    open = Some(index);
                    awaiting_array = false;
                } else if byte == b'{' && depth == 2 && open.is_some() {
                    element_start = Some(index);
                }
                depth += 1;
            }
            b']' | b'}' => {
                depth = depth.saturating_sub(1);
                if byte == b'}' && depth == 2 && open.is_some() {
                    if let Some(start) = element_start.take() {
                        elements.push(start..index + 1);
                    }
                } else if byte == b']' && depth == 1 && let Some(open) = open {
                    return Ok(ConnectionsArray {
                        open,
                        close: index,
                        elements,
                    });
                }
            }
            _ => {}
        }
        index += 1;
    }
    bail!("databases.json: no \"connections\": [ … ] list")
}

fn line_start(text: &str, offset: usize) -> usize {
    text[..offset].rfind('\n').map_or(0, |i| i + 1)
}

/// Replaces the entry named `original` with `new`, adds `new` when there is no such entry,
/// or removes `original` when `new` is `None`.
pub fn edit_connections_text(
    text: &str,
    original: Option<&str>,
    new: Option<&ConnectionConfig>,
) -> Result<String> {
    let configs: Vec<ConnectionConfig> = serde_json_lenient::from_str::<config::DatabasesFile>(text)
        .context("databases.json: invalid format")?
        .connections;
    let array = find_connections(text)?;
    if array.elements.len() != configs.len() {
        bail!("databases.json: can't parse the connections list, edit the file manually");
    }
    let index = original.and_then(|name| configs.iter().position(|c| c.name == name));
    if let Some(new) = new {
        if new.name.trim().is_empty() {
            bail!("Name is required");
        }
        if configs
            .iter()
            .enumerate()
            .any(|(i, c)| c.name == new.name && Some(i) != index)
        {
            bail!("Connection “{}” already exists", new.name);
        }
    }
    let mut text = text.to_string();
    match (index, new) {
        (Some(i), Some(new)) => {
            text.replace_range(array.elements[i].clone(), &entry_json(new));
        }
        (Some(i), None) => {
            let element = array.elements[i].clone();
            let range = if let Some(next) = array.elements.get(i + 1) {
                element.start..next.start
            } else if i > 0 {
                array.elements[i - 1].end..element.end
            } else {
                let mut end = element.end;
                let rest = &text[end..];
                let trimmed = rest.trim_start_matches([' ', '\t']);
                if trimmed.starts_with(',') {
                    end += rest.len() - trimmed.len() + 1;
                }
                if text[end..].starts_with('\n') {
                    end += 1;
                }
                line_start(&text, element.start)..end
            };
            text.replace_range(range, "");
        }
        (None, Some(new)) => {
            let entry = entry_json(new);
            if let Some(last) = array.elements.last() {
                let indent: String = text[line_start(&text, last.start)..last.start]
                    .chars()
                    .take_while(|c| c.is_whitespace())
                    .collect();
                text.insert_str(last.end, &format!(",\n{indent}{entry}"));
            } else {
                let close_line = line_start(&text, array.close);
                if close_line > array.open && text[close_line..array.close].trim().is_empty() {
                    let indent = &text[close_line..array.close];
                    let insert = format!("{indent}  {entry}\n");
                    text.insert_str(close_line, &insert);
                } else {
                    text.insert_str(array.open + 1, &format!("\n    {entry}\n  "));
                }
            }
        }
        (None, None) => {}
    }
    Ok(text)
}

/// Applies [`edit_connections_text`] to `databases.json`, creating it from the template first.
pub fn save_connection(
    path: &std::path::Path,
    original: Option<&str>,
    new: Option<&ConnectionConfig>,
) -> Result<()> {
    config::ensure_exists(path)?;
    let text = std::fs::read_to_string(path).context("reading databases.json")?;
    let updated = edit_connections_text(&text, original, new)?;
    std::fs::write(path, updated).context("writing databases.json")?;
    Ok(())
}

/// Byte ranges of the top-level object's `{` and of the string value of `key` in it, skipping
/// strings and comments.
fn find_top_level_string(text: &str, key: &str) -> (Option<usize>, Option<Range<usize>>) {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut index = 0;
    let mut open = None;
    let mut last_key: Option<Range<usize>> = None;
    let mut after_colon = false;
    while index < bytes.len() {
        match bytes[index] {
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                continue;
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                    index += 1;
                }
                index += 2;
                continue;
            }
            b'"' => {
                let start = index;
                index += 1;
                while index < bytes.len() && bytes[index] != b'"' {
                    if bytes[index] == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
                if depth == 1 {
                    if after_colon {
                        if last_key.as_ref().is_some_and(|k| &text[k.start + 1..k.end - 1] == key) {
                            return (open, Some(start..index + 1));
                        }
                        after_colon = false;
                    } else {
                        last_key = Some(start..index + 1);
                    }
                }
            }
            b':' if depth == 1 => after_colon = true,
            b',' if depth == 1 => after_colon = false,
            b'{' | b'[' => {
                if depth == 0 && bytes[index] == b'{' {
                    open = Some(index);
                }
                depth += 1;
                if depth == 2 {
                    after_colon = false;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        index += 1;
    }
    (open, None)
}

/// Sets the top-level `"default"` connection of a `databases.json` text, keeping the rest.
pub fn set_default_text(text: &str, name: &str) -> Result<String> {
    let value = serde_json::to_string(name)?;
    let mut text = text.to_string();
    match find_top_level_string(&text, "default") {
        (_, Some(range)) => text.replace_range(range, &value),
        (Some(open), None) => text.insert_str(open + 1, &format!("\n  \"default\": {value},")),
        (None, None) => bail!("databases.json: no top-level object"),
    }
    config::parse_file(&text)?;
    Ok(text)
}

/// Makes `name` the default connection of the project at `root`.
pub fn set_project_default(root: &std::path::Path, name: &str) -> Result<()> {
    let path = config::project_config_path(root);
    config::ensure_exists(&path)?;
    let text = std::fs::read_to_string(&path).context("reading databases.json")?;
    std::fs::write(&path, set_default_text(&text, name)?).context("writing databases.json")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg(name: &str) -> ConnectionConfig {
        ConnectionConfig {
            name: name.into(),
            kind: DbKind::Postgres,
            host: Some("db".into()),
            port: Some(5433),
            user: Some("app".into()),
            password: None,
            database: Some("app".into()),
            path: None,
            ssh: Some("-p 2222 me@bastion".into()),
            url: None,
            read_only: false,
        }
    }

    #[test]
    fn urls() {
        let parts = UrlParts {
            host: Some("db.local".into()),
            port: Some(5433),
            user: Some("a@b".into()),
            password: Some("p:ss/w".into()),
            database: Some("app".into()),
        };
        let url = build_url(DbKind::Postgres, &parts);
        assert_eq!(url, "postgres://a%40b:p%3Ass%2Fw@db.local:5433/app");
        assert_eq!(parse_url(DbKind::Postgres, &url).unwrap(), parts);
        assert!(parse_url(DbKind::Mysql, &url).is_err());
        assert!(parse_url(DbKind::Postgres, "postgres://h/app?sslmode=require").is_err());
        assert!(parse_url(DbKind::Mongo, "mongodb+srv://u@cluster.net").is_err());

        let (url, password) = split_url_password(DbKind::Mysql, "mysql://root:secret@h:3306/shop").unwrap();
        assert_eq!(url, "mysql://root@h:3306/shop");
        assert_eq!(password.as_deref(), Some("secret"));
        let (url, password) = split_url_password(DbKind::Mongo, "mongodb://u@a:1,b:2/db").unwrap();
        assert_eq!((url.as_str(), password), ("mongodb://u@a:1,b:2/db", None));
        assert!(split_url_password(DbKind::Mongo, "postgres://x").is_err());
    }

    #[test]
    fn ssh_strings() {
        let parts = parse_ssh("-p 2222 -i ~/.ssh/work -J jump me@bastion");
        assert_eq!(parts.host, "bastion");
        assert_eq!(parts.user, "me");
        assert_eq!(parts.port, "2222");
        assert_eq!(parts.key, "~/.ssh/work");
        assert_eq!(parts.extra, "-J jump");
        assert_eq!(build_ssh(&parts).unwrap(), "-p 2222 -i ~/.ssh/work -J jump me@bastion");
        assert_eq!(parse_ssh("prod").host, "prod");
        assert_eq!(build_ssh(&SshParts { host: "prod".into(), port: "22".into(), ..Default::default() }).unwrap(), "prod");
        assert_eq!(build_ssh(&SshParts::default()), None);
    }

    #[test]
    fn editing_the_file_keeps_comments() {
        let text = config::TEMPLATE;
        let added = edit_connections_text(text, None, Some(&pg("one"))).unwrap();
        assert!(added.contains("// { \"name\": \"local-mysql\""));
        assert!(added.contains(r#"{ "name": "one", "kind": "postgres", "host": "db", "port": 5433, "user": "app", "database": "app", "ssh": "-p 2222 me@bastion" }"#));
        let two = edit_connections_text(&added, None, Some(&pg("two"))).unwrap();
        assert_eq!(config::load_str(&two).unwrap().len(), 2);
        assert!(edit_connections_text(&two, None, Some(&pg("one"))).is_err());

        let mut renamed = pg("three");
        renamed.read_only = true;
        let replaced = edit_connections_text(&two, Some("one"), Some(&renamed)).unwrap();
        let names: Vec<String> = config::load_str(&replaced).unwrap().into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["three", "two"]);

        let removed = edit_connections_text(&replaced, Some("two"), None).unwrap();
        assert_eq!(config::load_str(&removed).unwrap().len(), 1);
        let empty = edit_connections_text(&removed, Some("three"), None).unwrap();
        assert!(config::load_str(&empty).unwrap().is_empty());
        assert!(empty.contains("// { \"name\": \"atlas\""));

        let inline = edit_connections_text(r#"{ "connections": [] }"#, None, Some(&pg("x"))).unwrap();
        assert_eq!(config::load_str(&inline).unwrap()[0].name, "x");
        let first_of_two = edit_connections_text(&two, Some("one"), None).unwrap();
        assert_eq!(config::load_str(&first_of_two).unwrap()[0].name, "two");
    }

    #[test]
    fn default_connection() {
        let text = "// c\n{\n  // \"default\": \"x\"\n  \"connections\": [ { \"name\": \"a\", \"kind\": \"sqlite\", \"path\": \"a.db\" } ]\n}\n";
        let set = set_default_text(text, "pg").unwrap();
        assert_eq!(config::parse_file(&set).unwrap().default.as_deref(), Some("pg"));
        assert!(set.contains("// \"default\": \"x\""));
        let again = set_default_text(&set, "my \"db\"").unwrap();
        assert_eq!(config::parse_file(&again).unwrap().default.as_deref(), Some("my \"db\""));
        assert_eq!(again.matches("\"default\":").count(), 2);
    }
}
