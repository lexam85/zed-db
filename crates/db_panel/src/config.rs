//! Database connections, stored in `~/.config/zed/databases.json`.
//!
//! Passwords may be written into the file, but by default they are asked for on the
//! first connection and kept in the system keychain.

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DbKind {
    Mysql,
    Postgres,
    Sqlite,
    Mongo,
}

impl DbKind {
    pub fn label(self) -> &'static str {
        match self {
            DbKind::Mysql => "MySQL",
            DbKind::Postgres => "PostgreSQL",
            DbKind::Sqlite => "SQLite",
            DbKind::Mongo => "MongoDB",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            DbKind::Mysql => 3306,
            DbKind::Postgres => 5432,
            DbKind::Sqlite => 0,
            DbKind::Mongo => 27017,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub name: String,
    pub kind: DbKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// SQLite database file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// SSH host to tunnel through: an alias from `~/.ssh/config` or `user@host`,
    /// optionally with extra ssh arguments, e.g. `-p 2222 user@host`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<String>,
    /// Full connection URL; overrides host, port, user and database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

impl ConnectionConfig {
    pub fn host(&self) -> &str {
        self.host.as_deref().unwrap_or("127.0.0.1")
    }

    pub fn port(&self) -> u16 {
        self.port.unwrap_or(self.kind.default_port())
    }

    /// Key under which the password lives in the keychain.
    pub fn credentials_url(&self) -> String {
        format!("zed-db://{}", self.name)
    }

    pub fn summary(&self) -> String {
        let target = match self.kind {
            DbKind::Sqlite => self.path.clone().unwrap_or_default(),
            _ if self.url.is_some() => "url".to_string(),
            _ => {
                let mut target = format!("{}:{}", self.host(), self.port());
                if let Some(user) = &self.user {
                    target = format!("{user}@{target}");
                }
                if let Some(database) = &self.database {
                    target = format!("{target}/{database}");
                }
                target
            }
        };
        match &self.ssh {
            Some(ssh) => format!("{target} via ssh {ssh}"),
            None => target,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DatabasesFile {
    #[serde(default)]
    pub connections: Vec<ConnectionConfig>,
    /// Project files only: the connection that code and queries of this project use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

pub fn config_path() -> PathBuf {
    paths::config_dir().join("databases.json")
}

/// Connections that belong to a project, meant to be committed (without passwords).
pub fn project_config_path(root: &Path) -> PathBuf {
    root.join(".zed").join("databases.json")
}

/// `databases.json` of a project, or the global one.
pub fn config_path_for(project: Option<&Path>) -> PathBuf {
    project.map_or_else(config_path, project_config_path)
}

pub fn queries_dir() -> PathBuf {
    paths::config_dir().join("db-queries")
}

pub const TEMPLATE: &str = r#"// Database connections for the Database panel.
// Passwords are optional here: the panel asks on first connect and keeps them in the system keychain.
// "ssh": host alias from ~/.ssh/config or user@host; the panel opens an ssh -L tunnel (key auth only).
// With "ssh", "host"/"port" are the database address as seen from the SSH server (usually 127.0.0.1).
{
  "connections": [
    // { "name": "local-mysql", "kind": "mysql", "host": "127.0.0.1", "port": 3306, "user": "root", "database": "app" },
    // { "name": "prod-pg", "kind": "postgres", "ssh": "prod", "user": "app", "database": "app" },
    // { "name": "notes", "kind": "sqlite", "path": "~/projects/app/db.sqlite" },
    // { "name": "mongo", "kind": "mongo", "host": "127.0.0.1", "port": 27017 },
    // { "name": "atlas", "kind": "mongo", "url": "mongodb+srv://user@cluster0.example.net" }
  ]
}
"#;

#[cfg(test)]
pub fn load_str(text: &str) -> Result<Vec<ConnectionConfig>> {
    Ok(parse_file(text)?.connections)
}

pub fn parse_file(text: &str) -> Result<DatabasesFile> {
    serde_json_lenient::from_str(text).context("databases.json: invalid format")
}

/// The whole file; a missing file is an empty one.
pub fn load_file(path: &Path) -> Result<DatabasesFile> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_file(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(DatabasesFile::default()),
        Err(error) => Err(error).context("reading databases.json"),
    }
}

pub fn ensure_exists(path: &Path) -> Result<()> {
    if !path.exists() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, TEMPLATE)?;
    }
    Ok(())
}

pub fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => paths::home_dir().join(rest),
        None => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_template_and_entries() {
        let parsed: DatabasesFile = serde_json_lenient::from_str(TEMPLATE).unwrap();
        assert!(parsed.connections.is_empty());

        let parsed: DatabasesFile = serde_json_lenient::from_str(
            r#"{ "connections": [
                // comment
                { "name": "a", "kind": "postgres", "ssh": "prod", "database": "app" },
                { "name": "b", "kind": "sqlite", "path": "~/x.db" },
            ] }"#,
        )
        .unwrap();
        assert_eq!(parsed.connections.len(), 2);
        assert_eq!(parsed.connections[0].port(), 5432);
        assert_eq!(parsed.connections[0].host(), "127.0.0.1");
        assert_eq!(parsed.connections[1].kind, DbKind::Sqlite);
    }
}
