//! Finds databases a project already describes: connection URLs and `DB_*` variables in
//! `.env` files, database services in docker-compose files, SQLite files. The panel offers
//! them as ready-to-save connections.

use crate::config::{ConnectionConfig, DbKind};
use crate::config_edit;
use collections::HashMap;
use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub struct Detected {
    /// Where it was found, e.g. `DATABASE_URL in .env`.
    pub source: String,
    pub config: ConnectionConfig,
    pub password: Option<String>,
}

const ENV_FILES: &[&str] = &[".env", ".env.local", ".env.development", ".env.dev", ".env.example"];
const COMPOSE_FILES: &[&str] = &["docker-compose.yml", "docker-compose.yaml", "compose.yml", "compose.yaml"];
const SQLITE_EXTENSIONS: &[&str] = &["db", "sqlite", "sqlite3"];
const SKIP_DIRS: &[&str] = &["node_modules", ".git", "target", "vendor", ".venv", "venv", "dist", "build"];

pub fn detect(root: &Path) -> Vec<Detected> {
    let project = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".into());
    let mut found = Vec::new();
    let mut env = HashMap::default();
    for file in ENV_FILES {
        if let Ok(text) = std::fs::read_to_string(root.join(file)) {
            let vars = parse_env(&text);
            found.extend(from_env(&vars, file, &project));
            for (key, value) in vars {
                env.entry(key).or_insert(value);
            }
        }
    }
    for file in COMPOSE_FILES {
        if let Ok(text) = std::fs::read_to_string(root.join(file)) {
            found.extend(from_compose(&text, file, &env, &project));
        }
    }
    found.extend(sqlite_files(root, &project));
    dedupe(found)
}

/// Whether `detected` points at the same database as an existing connection.
pub fn same_database(detected: &ConnectionConfig, existing: &ConnectionConfig) -> bool {
    if detected.kind != existing.kind {
        return false;
    }
    if detected.kind == DbKind::Sqlite {
        return detected.path == existing.path;
    }
    if let (Some(a), Some(b)) = (&detected.url, &existing.url) {
        return a == b;
    }
    let local = |host: &str| matches!(host, "127.0.0.1" | "localhost" | "::1");
    let (a, b) = (detected.host(), existing.host());
    (a == b || local(a) && local(b))
        && detected.port() == existing.port()
        && detected.database == existing.database
        && existing.ssh.is_none()
}

fn dedupe(found: Vec<Detected>) -> Vec<Detected> {
    let mut unique: Vec<Detected> = Vec::new();
    for mut item in found {
        if unique.iter().any(|other| same_database(&item.config, &other.config)) {
            continue;
        }
        let base = item.config.name.clone();
        let mut counter = 2;
        while unique.iter().any(|other| other.config.name == item.config.name) {
            item.config.name = format!("{base}-{counter}");
            counter += 1;
        }
        unique.push(item);
    }
    unique
}

pub fn parse_env(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.starts_with('#') {
                return None;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (key, value) = line.split_once('=')?;
            let key = key.trim();
            if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return None;
            }
            let value = value.trim();
            let value = if let Some(quoted) = value.strip_prefix('"').and_then(|v| v.split_once('"')) {
                quoted.0.to_string()
            } else if let Some(quoted) = value.strip_prefix('\'').and_then(|v| v.split_once('\'')) {
                quoted.0.to_string()
            } else {
                value.split(" #").next().unwrap_or(value).trim().to_string()
            };
            Some((key.to_string(), value))
        })
        .collect()
}

fn kind_of_scheme(url: &str) -> Option<DbKind> {
    let scheme = url.split_once("://")?.0.to_lowercase();
    [DbKind::Mysql, DbKind::Postgres, DbKind::Mongo, DbKind::Sqlite]
        .into_iter()
        .find(|kind| config_edit::schemes(*kind).contains(&scheme.as_str()))
}

fn short(kind: DbKind) -> &'static str {
    match kind {
        DbKind::Mysql => "mysql",
        DbKind::Postgres => "pg",
        DbKind::Sqlite => "sqlite",
        DbKind::Mongo => "mongo",
    }
}

fn empty_config(name: String, kind: DbKind) -> ConnectionConfig {
    ConnectionConfig {
        name,
        kind,
        host: None,
        port: None,
        user: None,
        password: None,
        database: None,
        path: None,
        ssh: None,
        url: None,
        read_only: false,
    }
}

/// A connection from a URL: split into fields when possible, the password kept apart.
fn from_url(name: String, kind: DbKind, url: &str) -> Option<(ConnectionConfig, Option<String>)> {
    let mut config = empty_config(name, kind);
    if kind == DbKind::Sqlite {
        let path = url.split_once("://")?.1.split('?').next()?.to_string();
        config.path = Some(path);
        return Some((config, None));
    }
    match config_edit::parse_url(kind, url) {
        Ok(parts) => {
            config.host = parts.host.filter(|h| !matches!(h.as_str(), "127.0.0.1"));
            config.port = parts.port.filter(|p| *p != kind.default_port());
            config.user = parts.user;
            config.database = parts.database;
            Some((config, parts.password))
        }
        Err(_) => {
            let (url, password) = config_edit::split_url_password(kind, url).ok()?;
            config.url = Some(url);
            Some((config, password))
        }
    }
}

fn from_env(vars: &[(String, String)], file: &str, project: &str) -> Vec<Detected> {
    let mut found = Vec::new();
    for (key, value) in vars {
        let Some(kind) = kind_of_scheme(value) else {
            continue;
        };
        let name = format!("{project}-{}", short(kind));
        if let Some((config, password)) = from_url(name, kind, value) {
            found.push(Detected {
                source: format!("{key} in {file}"),
                config,
                password,
            });
        }
    }
    let get = |key: &str| {
        vars.iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    };
    // Laravel and friends: DB_CONNECTION, DB_HOST, DB_PORT, DB_DATABASE, DB_USERNAME, DB_PASSWORD.
    let prefixes: [(&str, Option<DbKind>); 4] = [
        ("DB", None),
        ("POSTGRES", Some(DbKind::Postgres)),
        ("MYSQL", Some(DbKind::Mysql)),
        ("MONGO", Some(DbKind::Mongo)),
    ];
    for (prefix, fixed_kind) in prefixes {
        let var = |names: &[&str]| names.iter().find_map(|name| get(&format!("{prefix}_{name}")));
        let kind = match fixed_kind {
            Some(kind) => kind,
            None => match var(&["CONNECTION", "DRIVER", "ENGINE"]).map(|v| v.to_lowercase()) {
                Some(v) if v.contains("pg") || v.contains("postgres") => DbKind::Postgres,
                Some(v) if v.contains("mysql") || v.contains("maria") => DbKind::Mysql,
                Some(v) if v.contains("mongo") => DbKind::Mongo,
                Some(v) if v.contains("sqlite") => DbKind::Sqlite,
                _ => continue,
            },
        };
        let host = var(&["HOST", "HOSTNAME"]);
        let database = var(&["DATABASE", "DB", "NAME"]);
        if host.is_none() && database.is_none() {
            continue;
        }
        let mut config = empty_config(format!("{project}-{}", short(kind)), kind);
        if kind == DbKind::Sqlite {
            config.path = database;
        } else {
            config.host = host.filter(|h| h != "127.0.0.1");
            config.port = var(&["PORT"]).and_then(|p| p.parse().ok()).filter(|p| *p != kind.default_port());
            config.user = var(&["USERNAME", "USER"]);
            config.database = database;
        }
        found.push(Detected {
            source: format!("{prefix}_* in {file}"),
            config,
            password: var(&["PASSWORD", "PASS"]),
        });
    }
    found
}

/// `${VAR}`, `${VAR:-default}` and `$VAR` from the project's `.env`.
fn expand(value: &str, env: &HashMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(start) = rest.find('$') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(inner) = after.strip_prefix('{')
            && let Some(end) = inner.find('}')
        {
            let expr = &inner[..end];
            let (name, default) = match expr.split_once(":-").or_else(|| expr.split_once('-')) {
                Some((name, default)) => (name, Some(default)),
                None => (expr, None),
            };
            out.push_str(env.get(name).map(String::as_str).or(default).unwrap_or(""));
            rest = &inner[end + 1..];
        } else {
            let len = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            out.push_str(env.get(&after[..len]).map(String::as_str).unwrap_or(""));
            rest = &after[len..];
        }
    }
    out.push_str(rest);
    out
}

fn from_compose(text: &str, file: &str, env: &HashMap<String, String>, project: &str) -> Vec<Detected> {
    use serde_yaml::Value;
    let Ok(document) = serde_yaml::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(services) = document.get("services").and_then(Value::as_mapping) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for (service_name, service) in services {
        let service_name = service_name.as_str().unwrap_or_default();
        let image = service
            .get("image")
            .and_then(Value::as_str)
            .map(|image| expand(image, env).to_lowercase())
            .unwrap_or_default();
        let kind = if ["postgres", "postgis", "timescale"].iter().any(|n| image.contains(n)) {
            DbKind::Postgres
        } else if ["mysql", "mariadb", "percona"].iter().any(|n| image.contains(n)) {
            DbKind::Mysql
        } else if image.contains("mongo") {
            DbKind::Mongo
        } else {
            continue;
        };
        let mut vars: HashMap<String, String> = HashMap::default();
        match service.get("environment") {
            Some(Value::Mapping(map)) => {
                for (key, value) in map {
                    let value = match value {
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        _ => continue,
                    };
                    if let Some(key) = key.as_str() {
                        vars.insert(key.to_string(), expand(&value, env));
                    }
                }
            }
            Some(Value::Sequence(items)) => {
                for item in items.iter().filter_map(Value::as_str) {
                    if let Some((key, value)) = item.split_once('=') {
                        vars.insert(key.to_string(), expand(value, env));
                    }
                }
            }
            _ => {}
        }
        let default_port = kind.default_port();
        // "15432:5432", "127.0.0.1:15432:5432", 5432, { published: 15432, target: 5432 }.
        let host_port = service.get("ports").and_then(Value::as_sequence).and_then(|ports| {
            ports.iter().find_map(|port| match port {
                Value::String(spec) => {
                    let spec = expand(spec, env);
                    let spec = spec.split('/').next().unwrap_or_default();
                    let parts: Vec<&str> = spec.rsplitn(3, ':').collect();
                    let target: u16 = parts.first()?.parse().ok()?;
                    (target == default_port).then(|| parts.get(1).and_then(|p| p.parse().ok()).unwrap_or(target))
                }
                Value::Number(n) => (n.as_u64()? == default_port as u64).then_some(default_port),
                Value::Mapping(_) => {
                    let target = port.get("target")?.as_u64()?;
                    let published = port.get("published").and_then(|p| match p {
                        Value::Number(n) => n.as_u64(),
                        Value::String(s) => expand(s, env).parse().ok(),
                        _ => None,
                    });
                    (target == default_port as u64).then(|| published.unwrap_or(target) as u16)
                }
                _ => None,
            })
        });
        // Not published to the host: nothing to connect to from here.
        let Some(port) = host_port else {
            continue;
        };
        let var = |names: &[&str]| names.iter().find_map(|n| vars.get(*n).cloned()).filter(|v| !v.is_empty());
        let (user, password, database) = match kind {
            DbKind::Postgres => {
                let user = var(&["POSTGRES_USER"]).unwrap_or_else(|| "postgres".into());
                let database = var(&["POSTGRES_DB"]).unwrap_or_else(|| user.clone());
                (Some(user), var(&["POSTGRES_PASSWORD"]), Some(database))
            }
            DbKind::Mysql => {
                let user = var(&["MYSQL_USER", "MARIADB_USER"]);
                let password = match &user {
                    Some(_) => var(&["MYSQL_PASSWORD", "MARIADB_PASSWORD"]),
                    None => var(&["MYSQL_ROOT_PASSWORD", "MARIADB_ROOT_PASSWORD"]),
                };
                (
                    Some(user.unwrap_or_else(|| "root".into())),
                    password,
                    var(&["MYSQL_DATABASE", "MARIADB_DATABASE"]),
                )
            }
            _ => (
                var(&["MONGO_INITDB_ROOT_USERNAME"]),
                var(&["MONGO_INITDB_ROOT_PASSWORD"]),
                var(&["MONGO_INITDB_DATABASE"]),
            ),
        };
        let mut config = empty_config(format!("{project}-{service_name}"), kind);
        config.port = (port != default_port).then_some(port);
        config.user = user;
        config.database = database;
        found.push(Detected {
            source: format!("service {service_name} in {file}"),
            config,
            password,
        });
    }
    found
}

fn sqlite_files(root: &Path, project: &str) -> Vec<Detected> {
    let mut found = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.is_dir() {
                if depth < 2 && !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_str()) {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            let is_sqlite = path
                .extension()
                .is_some_and(|ext| SQLITE_EXTENSIONS.contains(&ext.to_string_lossy().as_ref()));
            // The header tells SQLite files from other `.db` files.
            if !is_sqlite || !has_sqlite_header(&path) {
                continue;
            }
            let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let relative = path.strip_prefix(root).unwrap_or(&path).display().to_string();
            let mut config = empty_config(format!("{project}-{stem}"), DbKind::Sqlite);
            config.path = Some(path.display().to_string());
            found.push(Detected {
                source: relative,
                config,
                password: None,
            });
            if found.len() >= 5 {
                return found;
            }
        }
    }
    found
}

fn has_sqlite_header(path: &Path) -> bool {
    use std::io::Read as _;
    let mut header = [0u8; 16];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok_and(|()| &header == b"SQLite format 3\0")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_files() {
        let vars = parse_env(
            "# comment\nexport DATABASE_URL=\"postgres://app:s3cret@db.local:5433/shop\"\n\
             DB_CONNECTION=mysql\nDB_HOST=127.0.0.1\nDB_PORT=3307\nDB_DATABASE=laravel\nDB_USERNAME=root\nDB_PASSWORD=pw # local\n\
             REDIS_URL=redis://localhost\n",
        );
        let found = from_env(&vars, ".env", "app");
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].source, "DATABASE_URL in .env");
        assert_eq!(found[0].config.host.as_deref(), Some("db.local"));
        assert_eq!(found[0].config.port, Some(5433));
        assert_eq!(found[0].password.as_deref(), Some("s3cret"));
        assert_eq!(found[1].config.kind, DbKind::Mysql);
        assert_eq!(found[1].config.port, Some(3307));
        assert_eq!(found[1].config.database.as_deref(), Some("laravel"));
        assert_eq!(found[1].password.as_deref(), Some("pw"));
    }

    #[test]
    fn compose_services() {
        let mut env = HashMap::default();
        env.insert("PG_PASS".to_string(), "fromenv".to_string());
        let found = from_compose(
            r#"
services:
  db:
    image: postgres:16-alpine
    environment:
      POSTGRES_PASSWORD: ${PG_PASS}
      POSTGRES_DB: shop
    ports: ["127.0.0.1:15432:5432"]
  cache:
    image: redis
    ports: ["6379:6379"]
  mysql:
    image: mysql:8
    environment:
      - MYSQL_ROOT_PASSWORD=root
    ports:
      - target: 3306
        published: 13306
  internal:
    image: mongo:7
"#,
            "docker-compose.yml",
            &env,
            "app",
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].config.name, "app-db");
        assert_eq!(found[0].config.port, Some(15432));
        assert_eq!(found[0].config.user.as_deref(), Some("postgres"));
        assert_eq!(found[0].config.database.as_deref(), Some("shop"));
        assert_eq!(found[0].password.as_deref(), Some("fromenv"));
        assert_eq!(found[1].config.kind, DbKind::Mysql);
        assert_eq!(found[1].config.port, Some(13306));
        assert_eq!(found[1].password.as_deref(), Some("root"));
    }

    #[test]
    fn duplicates_are_dropped() {
        let vars = parse_env("DATABASE_URL=postgres://u@localhost:15432/shop\n");
        let mut found = from_env(&vars, ".env", "app");
        let mut env_copy = found[0].clone();
        env_copy.source = "other".into();
        found.push(env_copy);
        assert_eq!(dedupe(found).len(), 1);
    }
}
