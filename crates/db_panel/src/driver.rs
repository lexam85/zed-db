//! Talking to the databases. Everything here runs on the Tokio runtime (`gpui_tokio`).
//!
//! SQL values are read as text (MySQL text protocol, PostgreSQL simple query protocol,
//! SQLite dynamic types), so any column type can be shown and edited as a string; the
//! database converts the text back when writing.

use crate::config::{ConnectionConfig, DbKind, expand_home};
use crate::sql_text::{Dialect, cell_literal, ident, literal};
use crate::tunnel::Tunnel;
use anyhow::{Context as _, Result, anyhow, bail};
use futures::{StreamExt as _, TryStreamExt as _};
use mongodb::bson::{self, Bson, Document, doc};
use sqlx::{Column as _, Either, Row as _, TypeInfo as _, ValueRef as _};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Cell {
    Null,
    Text(String),
    /// A field absent from a Mongo document, or a column left to its default in a new row.
    Missing,
}

impl Cell {
    pub fn text(&self) -> Option<&str> {
        match self {
            Cell::Text(text) => Some(text),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnInfo {
    pub name: String,
    pub type_name: String,
    pub is_key: bool,
}

/// Tables with their columns, cached per connection for completion.
#[derive(Clone, Debug, Default)]
pub struct Schema {
    pub tables: Vec<SchemaTable>,
}

#[derive(Clone, Debug)]
pub struct SchemaTable {
    pub table: TableRef,
    pub is_view: bool,
    /// Name and type.
    pub columns: Vec<(String, String)>,
}

/// A mistake the server found in a query; `position` is a char offset into it, when known.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckError {
    pub message: String,
    pub position: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TableRef {
    /// MySQL database, PostgreSQL schema, `main` for SQLite, Mongo database.
    pub group: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableEntry {
    pub table: TableRef,
    pub is_view: bool,
}

/// How rows of a browsed table are identified for editing.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum RowKey {
    /// Primary key columns (indices into `Grid::columns`).
    Columns(Vec<usize>),
    /// SQLite `rowid` or PostgreSQL `ctid`, kept in `Grid::row_ids`.
    RowId,
    /// Mongo `_id`, kept in `Grid::docs`.
    MongoId,
    #[default]
    None,
}

#[derive(Clone, Debug, Default)]
pub struct Grid {
    pub columns: Vec<ColumnInfo>,
    pub rows: Vec<Vec<Cell>>,
    pub row_ids: Vec<Option<String>>,
    pub docs: Vec<Document>,
    pub affected: u64,
    pub truncated: bool,
    pub message: Option<String>,
}

#[derive(Debug)]
pub struct PasswordRequired(pub String);

impl fmt::Display for PasswordRequired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "password required: {}", self.0)
    }
}

impl std::error::Error for PasswordRequired {}

pub enum Pool {
    MySql(sqlx::MySqlPool),
    Postgres(sqlx::PgPool),
    Sqlite(sqlx::SqlitePool),
    Mongo(mongodb::Client),
}

pub struct Session {
    pub config: ConnectionConfig,
    pub pool: Pool,
    _tunnel: Option<Tunnel>,
}

pub type Progress = Arc<dyn Fn(String) + Send + Sync>;

const QUERY_ROW_LIMIT: usize = 5000;
const SYSTEM_MONGO_DBS: &[&str] = &["admin", "config", "local"];

// ---------------------------------------------------------------------------------------------
// Connecting

pub async fn connect(config: ConnectionConfig, password: Option<String>) -> Result<Session> {
    let password = config.password.clone().or(password);
    match connect_inner(&config, password.as_deref()).await {
        Err(error) if is_auth_error(&error) => Err(PasswordRequired(format!("{error:#}")).into()),
        result => result,
    }
}

/// "Test connection" in the connection form: connects, reads the server version and counts
/// tables, then drops the session (and its tunnel).
pub async fn probe(config: ConnectionConfig, password: Option<String>) -> Result<String> {
    let started = std::time::Instant::now();
    let kind = config.kind;
    let via_ssh = config.ssh.as_deref().is_some_and(|s| !s.trim().is_empty());
    let session = connect(config, password).await?;
    let elapsed = started.elapsed().as_millis();
    let version_query = match kind {
        DbKind::Sqlite => Some("select 'SQLite ' || sqlite_version()"),
        DbKind::Mysql | DbKind::Postgres => Some("select version()"),
        DbKind::Mongo => None,
    };
    let mut version = None;
    if let Some(query) = version_query
        && let Ok(grid) = session.run_query(query, None).await
        && let Some(Cell::Text(text)) = grid.rows.first().and_then(|row| row.first())
    {
        let text = match kind {
            DbKind::Mysql => format!("MySQL {text}"),
            // "PostgreSQL 16.4 on x86_64-pc-linux-musl, compiled by …"
            _ => text.split(" on ").next().unwrap_or(text).to_string(),
        };
        version = Some(text);
    }
    let tables = session.tables().await?.len();
    let mut parts = vec![format!("Connected in {elapsed} ms")];
    if via_ssh {
        parts.push("via SSH".to_string());
    }
    parts.extend(version);
    let noun = if kind == DbKind::Mongo { "collection" } else { "table" };
    parts.push(format!("{tables} {noun}{}", if tables == 1 { "" } else { "s" }));
    Ok(parts.join(" · "))
}

fn is_auth_error(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_lowercase();
    ["password", "access denied", "authentication failed", "auth error"]
        .iter()
        .any(|needle| text.contains(needle))
}

async fn open_tunnel(config: &ConnectionConfig, host: &str, port: u16) -> Result<Option<Tunnel>> {
    match &config.ssh {
        Some(ssh) if !ssh.trim().is_empty() => Ok(Some(Tunnel::open(ssh, host, port).await?)),
        _ => Ok(None),
    }
}

async fn connect_inner(config: &ConnectionConfig, password: Option<&str>) -> Result<Session> {
    use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let timeout = Duration::from_secs(20);
    let (pool, tunnel) = match config.kind {
        DbKind::Sqlite => {
            let path = config
                .path
                .as_deref()
                .context("SQLite needs \"path\"")?;
            let options = SqliteConnectOptions::new()
                .filename(expand_home(path))
                .read_only(config.read_only)
                .create_if_missing(false);
            let pool = SqlitePoolOptions::new()
                .max_connections(2)
                .acquire_timeout(timeout)
                .connect_with(options)
                .await?;
            (Pool::Sqlite(pool), None)
        }
        DbKind::Mysql => {
            let mut options = match &config.url {
                Some(url) => url.parse::<MySqlConnectOptions>()?,
                None => {
                    let mut options = MySqlConnectOptions::new()
                        .host(config.host())
                        .port(config.port());
                    if let Some(user) = &config.user {
                        options = options.username(user);
                    }
                    if let Some(database) = &config.database {
                        options = options.database(database);
                    }
                    options
                }
            };
            if let Some(password) = password {
                options = options.password(password);
            }
            let tunnel =
                open_tunnel(config, options.get_host(), options.get_port()).await?;
            if let Some(tunnel) = &tunnel {
                options = options.host("127.0.0.1").port(tunnel.local_port);
            }
            let pool = MySqlPoolOptions::new()
                .max_connections(3)
                .acquire_timeout(timeout)
                .connect_with(options)
                .await?;
            (Pool::MySql(pool), tunnel)
        }
        DbKind::Postgres => {
            let mut options = match &config.url {
                Some(url) => url.parse::<PgConnectOptions>()?,
                None => {
                    let mut options = PgConnectOptions::new_without_pgpass()
                        .host(config.host())
                        .port(config.port());
                    if let Some(user) = &config.user {
                        options = options.username(user);
                    }
                    if let Some(database) = &config.database {
                        options = options.database(database);
                    }
                    options
                }
            };
            if let Some(password) = password {
                options = options.password(password);
            }
            options = options.application_name("Zed");
            let tunnel =
                open_tunnel(config, options.get_host(), options.get_port()).await?;
            if let Some(tunnel) = &tunnel {
                options = options.host("127.0.0.1").port(tunnel.local_port);
            }
            let pool = PgPoolOptions::new()
                .max_connections(3)
                .acquire_timeout(timeout)
                .connect_with(options)
                .await?;
            (Pool::Postgres(pool), tunnel)
        }
        DbKind::Mongo => {
            use mongodb::options::{ClientOptions, Credential, ServerAddress};
            let url = config
                .url
                .clone()
                .unwrap_or_else(|| format!("mongodb://{}:{}", config.host(), config.port()));
            let mut options = ClientOptions::parse(&url).await?;
            if let Some(user) = &config.user {
                let mut credential = Credential::default();
                credential.username = Some(user.clone());
                credential.password = password.map(str::to_string);
                options.credential = Some(credential);
            } else if let (Some(credential), Some(password)) = (&mut options.credential, password)
            {
                if credential.password.is_none() {
                    credential.password = Some(password.to_string());
                }
            }
            let tunnel = match options.hosts.first() {
                Some(ServerAddress::Tcp { host, port }) if config.ssh.is_some() => {
                    let (host, port) = (host.clone(), port.unwrap_or(27017));
                    open_tunnel(config, &host, port).await?
                }
                Some(_) if config.ssh.is_some() => bail!("SSH tunnel needs a TCP address"),
                _ => None,
            };
            if let Some(tunnel) = &tunnel {
                options.hosts = vec![ServerAddress::parse(format!(
                    "127.0.0.1:{}",
                    tunnel.local_port
                ))?];
                options.direct_connection = Some(true);
            }
            options.server_selection_timeout = Some(Duration::from_secs(15));
            options.connect_timeout = Some(Duration::from_secs(15));
            options.app_name = Some("Zed".to_string());
            let client = mongodb::Client::with_options(options)?;
            let database = config.database.as_deref().unwrap_or("admin");
            client
                .database(database)
                .run_command(doc! { "ping": 1 })
                .await?;
            (Pool::Mongo(client), tunnel)
        }
    };
    Ok(Session {
        config: config.clone(),
        pool,
        _tunnel: tunnel,
    })
}

// ---------------------------------------------------------------------------------------------
// Reading values

fn bytes_cell(bytes: &[u8]) -> Cell {
    match std::str::from_utf8(bytes) {
        Ok(text) => Cell::Text(text.to_string()),
        Err(_) => {
            let mut hex = String::with_capacity(2 + bytes.len() * 2);
            hex.push_str("0x");
            for byte in bytes {
                hex.push_str(&format!("{byte:02x}"));
            }
            Cell::Text(hex)
        }
    }
}

fn mysql_cell(row: &sqlx::mysql::MySqlRow, index: usize) -> Cell {
    match row.try_get_raw(index) {
        Ok(value) if value.is_null() => Cell::Null,
        Ok(value) => match <&[u8] as sqlx::Decode<sqlx::MySql>>::decode(value) {
            Ok(bytes) => bytes_cell(bytes),
            Err(error) => Cell::Text(format!("<{error}>")),
        },
        Err(error) => Cell::Text(format!("<{error}>")),
    }
}

fn pg_cell(row: &sqlx::postgres::PgRow, index: usize) -> Cell {
    match row.try_get_raw(index) {
        Ok(value) if value.is_null() => Cell::Null,
        Ok(value) => match <&str as sqlx::Decode<sqlx::Postgres>>::decode(value) {
            Ok(text) => Cell::Text(text.to_string()),
            Err(error) => Cell::Text(format!("<{error}>")),
        },
        Err(error) => Cell::Text(format!("<{error}>")),
    }
}

fn sqlite_cell(row: &sqlx::sqlite::SqliteRow, index: usize) -> Cell {
    let value = match row.try_get_raw(index) {
        Ok(value) => value,
        Err(error) => return Cell::Text(format!("<{error}>")),
    };
    if value.is_null() {
        return Cell::Null;
    }
    let type_name = value.type_info().name().to_string();
    let decoded = match type_name.as_str() {
        "INTEGER" => <i64 as sqlx::Decode<sqlx::Sqlite>>::decode(value).map(|v| v.to_string()),
        "REAL" => <f64 as sqlx::Decode<sqlx::Sqlite>>::decode(value).map(|v| v.to_string()),
        "BLOB" => {
            return match <&[u8] as sqlx::Decode<sqlx::Sqlite>>::decode(value) {
                Ok(bytes) => bytes_cell(bytes),
                Err(error) => Cell::Text(format!("<{error}>")),
            };
        }
        _ => <String as sqlx::Decode<sqlx::Sqlite>>::decode(value),
    };
    match decoded {
        Ok(text) => Cell::Text(text),
        Err(error) => Cell::Text(format!("<{error}>")),
    }
}

fn columns_of<R: sqlx::Row>(row: &R) -> Vec<ColumnInfo> {
    row.columns()
        .iter()
        .map(|column| ColumnInfo {
            name: column.name().to_string(),
            type_name: column.type_info().name().to_string(),
            is_key: false,
        })
        .collect()
}

/// Runs raw SQL (possibly several statements) and keeps the last result set.
macro_rules! run_raw {
    ($pool:expr, $sql:expr, $max:expr, $cell:path) => {{
        let mut stream = sqlx::raw_sql($sql).fetch_many($pool);
        let mut grid = Grid::default();
        let mut columns: Vec<ColumnInfo> = Vec::new();
        let mut rows: Vec<Vec<Cell>> = Vec::new();
        let mut truncated = false;
        while let Some(item) = stream.try_next().await? {
            match item {
                Either::Left(result) => {
                    grid.affected += result.rows_affected();
                    if !columns.is_empty() {
                        grid.columns = std::mem::take(&mut columns);
                        grid.rows = std::mem::take(&mut rows);
                        grid.truncated = std::mem::take(&mut truncated);
                    }
                }
                Either::Right(row) => {
                    if columns.is_empty() {
                        columns = columns_of(&row);
                    }
                    if rows.len() < $max {
                        rows.push((0..row.len()).map(|i| $cell(&row, i)).collect());
                    } else {
                        truncated = true;
                        break;
                    }
                }
            }
        }
        if !columns.is_empty() {
            grid.columns = columns;
            grid.rows = rows;
            grid.truncated = truncated;
        }
        grid
    }};
}

/// Streams every row of a query to `sink`.
macro_rules! stream_rows {
    ($pool:expr, $sql:expr, $cell:path, $sink:expr) => {{
        let mut stream = sqlx::raw_sql($sql).fetch($pool);
        let mut columns: Option<Vec<ColumnInfo>> = None;
        while let Some(row) = stream.try_next().await? {
            let columns = columns.get_or_insert_with(|| columns_of(&row));
            let cells: Vec<Cell> = (0..row.len()).map(|i| $cell(&row, i)).collect();
            $sink(columns, cells)?;
        }
    }};
}

impl Session {
    pub fn dialect(&self) -> Option<Dialect> {
        match self.pool {
            Pool::MySql(_) => Some(Dialect::MySql),
            Pool::Postgres(_) => Some(Dialect::Postgres),
            Pool::Sqlite(_) => Some(Dialect::Sqlite),
            Pool::Mongo(_) => None,
        }
    }

    async fn raw(&self, sql: &str, max: usize) -> Result<Grid> {
        Ok(match &self.pool {
            Pool::MySql(pool) => run_raw!(pool, sql, max, mysql_cell),
            Pool::Postgres(pool) => run_raw!(pool, sql, max, pg_cell),
            Pool::Sqlite(pool) => run_raw!(pool, sql, max, sqlite_cell),
            Pool::Mongo(_) => bail!("not an SQL database"),
        })
    }

    /// Streams rows of a SQL query; `sink` gets the columns and each row.
    async fn stream_sql(
        &self,
        sql: &str,
        mut sink: impl FnMut(&[ColumnInfo], Vec<Cell>) -> Result<()>,
    ) -> Result<()> {
        match &self.pool {
            Pool::MySql(pool) => stream_rows!(pool, sql, mysql_cell, sink),
            Pool::Postgres(pool) => stream_rows!(pool, sql, pg_cell, sink),
            Pool::Sqlite(pool) => stream_rows!(pool, sql, sqlite_cell, sink),
            Pool::Mongo(_) => bail!("not an SQL database"),
        }
        Ok(())
    }

    fn sql_dialect(&self) -> Result<Dialect> {
        self.dialect().context("not an SQL database")
    }

    pub fn qualified(&self, table: &TableRef) -> Result<String> {
        let dialect = self.sql_dialect()?;
        Ok(match dialect {
            Dialect::Sqlite => ident(dialect, &table.name),
            _ => format!(
                "{}.{}",
                ident(dialect, &table.group),
                ident(dialect, &table.name)
            ),
        })
    }

    // -----------------------------------------------------------------------------------------
    // Schema

    pub async fn tables(&self) -> Result<Vec<TableEntry>> {
        let rows = match &self.pool {
            Pool::Mongo(client) => {
                let mut names = match &self.config.database {
                    Some(database) => vec![database.clone()],
                    None => client
                        .list_database_names()
                        .await?
                        .into_iter()
                        .filter(|name| !SYSTEM_MONGO_DBS.contains(&name.as_str()))
                        .collect(),
                };
                names.sort();
                let mut entries = Vec::new();
                for database in names {
                    let mut collections = client.database(&database).list_collection_names().await?;
                    collections.sort();
                    if collections.is_empty() {
                        // Keep empty databases visible.
                        entries.push(TableEntry {
                            table: TableRef {
                                group: database.clone(),
                                name: String::new(),
                            },
                            is_view: false,
                        });
                    }
                    for name in collections {
                        entries.push(TableEntry {
                            table: TableRef {
                                group: database.clone(),
                                name,
                            },
                            is_view: false,
                        });
                    }
                }
                return Ok(entries);
            }
            Pool::MySql(_) => {
                let filter = match &self.config.database {
                    Some(database) => format!("TABLE_SCHEMA = {}", literal(Dialect::MySql, database)),
                    None => "TABLE_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys')".to_string(),
                };
                self.raw(
                    &format!(
                        "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES \
                         WHERE {filter} ORDER BY TABLE_SCHEMA, TABLE_NAME"
                    ),
                    usize::MAX,
                )
                .await?
                .rows
            }
            Pool::Postgres(_) => {
                self.raw(
                    "SELECT table_schema, table_name, table_type FROM information_schema.tables \
                     WHERE table_schema NOT IN ('pg_catalog', 'information_schema') \
                       AND table_schema NOT LIKE 'pg_toast%' AND table_schema NOT LIKE 'pg_temp%' \
                     ORDER BY table_schema = 'public' DESC, table_schema, table_name",
                    usize::MAX,
                )
                .await?
                .rows
            }
            Pool::Sqlite(_) => {
                self.raw(
                    "SELECT 'main', name, type FROM sqlite_master \
                     WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY name",
                    usize::MAX,
                )
                .await?
                .rows
            }
        };
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let mut cells = row.into_iter();
                let group = cells.next()?.text()?.to_string();
                let name = cells.next()?.text()?.to_string();
                let kind = cells.next()?.text().unwrap_or_default().to_uppercase();
                Some(TableEntry {
                    table: TableRef { group, name },
                    is_view: kind.contains("VIEW"),
                })
            })
            .collect())
    }

    /// Every table with its columns, for completion: one query for SQL servers.
    pub async fn schema(&self) -> Result<Schema> {
        let tables = self.tables().await?;
        let mut schema = Schema {
            tables: tables
                .iter()
                .filter(|entry| !entry.table.name.is_empty())
                .map(|entry| SchemaTable {
                    table: entry.table.clone(),
                    is_view: entry.is_view,
                    columns: Vec::new(),
                })
                .collect(),
        };
        let rows = match &self.pool {
            Pool::Mongo(_) => {
                for table in schema.tables.iter_mut().take(50) {
                    if let Ok(columns) = self.columns(&table.table).await {
                        table.columns = columns.into_iter().map(|c| (c.name, c.type_name)).collect();
                    }
                }
                return Ok(schema);
            }
            Pool::Sqlite(_) => {
                for table in schema.tables.iter_mut() {
                    if let Ok(columns) = self.columns(&table.table).await {
                        table.columns = columns.into_iter().map(|c| (c.name, c.type_name)).collect();
                    }
                }
                return Ok(schema);
            }
            Pool::MySql(_) => {
                let filter = match &self.config.database {
                    Some(database) => format!("TABLE_SCHEMA = {}", literal(Dialect::MySql, database)),
                    None => "TABLE_SCHEMA NOT IN ('information_schema', 'mysql', 'performance_schema', 'sys')".to_string(),
                };
                self.raw(
                    &format!(
                        "SELECT TABLE_SCHEMA, TABLE_NAME, COLUMN_NAME, COLUMN_TYPE FROM information_schema.COLUMNS \
                         WHERE {filter} ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION"
                    ),
                    usize::MAX,
                )
                .await?
                .rows
            }
            Pool::Postgres(_) => {
                self.raw(
                    "SELECT table_schema, table_name, column_name, data_type FROM information_schema.columns \
                     WHERE table_schema NOT IN ('pg_catalog', 'information_schema') \
                       AND table_schema NOT LIKE 'pg_toast%' AND table_schema NOT LIKE 'pg_temp%' \
                     ORDER BY table_schema, table_name, ordinal_position",
                    usize::MAX,
                )
                .await?
                .rows
            }
        };
        let mut index: HashMap<(String, String), usize> = HashMap::default();
        for (i, table) in schema.tables.iter().enumerate() {
            index.insert((table.table.group.clone(), table.table.name.clone()), i);
        }
        for row in rows {
            let text = |i: usize| row.get(i).and_then(|c| c.text()).unwrap_or_default().to_string();
            if let Some(&i) = index.get(&(text(0), text(1))) {
                schema.tables[i].columns.push((text(2), text(3)));
            }
        }
        Ok(schema)
    }

    /// Asks the server to parse and plan `sql` without running it (a prepared statement that is
    /// never executed). `Ok(None)` when it is fine or cannot be checked this way.
    pub async fn check(&self, sql: &str) -> Result<Option<CheckError>> {
        use sqlx::Executor as _;
        let error = match &self.pool {
            Pool::Postgres(pool) => {
                let mut connection = pool.acquire().await?;
                match connection.prepare(sql).await {
                    Ok(_) => return Ok(None),
                    Err(error) => error,
                }
            }
            Pool::MySql(pool) => {
                let mut connection = pool.acquire().await?;
                match connection.prepare(sql).await {
                    Ok(_) => return Ok(None),
                    Err(error) => error,
                }
            }
            Pool::Sqlite(pool) => {
                let mut connection = pool.acquire().await?;
                match connection.prepare(sql).await {
                    Ok(_) => return Ok(None),
                    Err(error) => error,
                }
            }
            Pool::Mongo(_) => return Ok(None),
        };
        let sqlx::Error::Database(database_error) = &error else {
            // Connection problems are not mistakes in the query.
            return Err(error.into());
        };
        let code = database_error.code().map(|c| c.to_string()).unwrap_or_default();
        // MySQL: "This command is not supported in the prepared statement protocol yet".
        // PostgreSQL: several commands in one string.
        if code == "HY000" && database_error.message().contains("prepared statement protocol")
            || code == "42601" && database_error.message().contains("multiple commands")
        {
            return Ok(None);
        }
        let position = database_error
            .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
            .and_then(|pg| match pg.position() {
                Some(sqlx::postgres::PgErrorPosition::Original(position)) => Some(position.saturating_sub(1)),
                _ => None,
            });
        Ok(Some(CheckError {
            message: database_error.message().to_string(),
            position,
        }))
    }

    pub async fn columns(&self, table: &TableRef) -> Result<Vec<ColumnInfo>> {
        let rows = match &self.pool {
            Pool::Mongo(client) => {
                let collection = client
                    .database(&table.group)
                    .collection::<Document>(&table.name);
                let docs: Vec<Document> = collection.find(doc! {}).limit(100).await?.try_collect().await?;
                let mut columns: Vec<ColumnInfo> = Vec::new();
                for document in &docs {
                    for (key, value) in document {
                        if !columns.iter().any(|column| &column.name == key) {
                            columns.push(ColumnInfo {
                                name: key.clone(),
                                type_name: bson_type_name(value).to_string(),
                                is_key: key == "_id",
                            });
                        }
                    }
                }
                return Ok(columns);
            }
            Pool::MySql(_) => {
                self.raw(
                    &format!(
                        "SELECT COLUMN_NAME, COLUMN_TYPE, COLUMN_KEY = 'PRI' FROM information_schema.COLUMNS \
                         WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION",
                        literal(Dialect::MySql, &table.group),
                        literal(Dialect::MySql, &table.name)
                    ),
                    usize::MAX,
                )
                .await?
                .rows
            }
            Pool::Postgres(_) => {
                let regclass = literal(Dialect::Postgres, &self.qualified(table)?);
                self.raw(
                    &format!(
                        "SELECT a.attname, format_type(a.atttypid, a.atttypmod), \
                           COALESCE((SELECT true FROM pg_index i WHERE i.indrelid = a.attrelid \
                             AND i.indisprimary AND a.attnum = ANY(i.indkey)), false) \
                         FROM pg_attribute a WHERE a.attrelid = {regclass}::regclass \
                           AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
                    ),
                    usize::MAX,
                )
                .await?
                .rows
            }
            Pool::Sqlite(_) => {
                self.raw(
                    &format!(
                        "SELECT name, type, pk > 0 FROM pragma_table_info({})",
                        literal(Dialect::Sqlite, &table.name)
                    ),
                    usize::MAX,
                )
                .await?
                .rows
            }
        };
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let mut cells = row.into_iter();
                let name = cells.next()?.text()?.to_string();
                let type_name = cells.next()?.text().unwrap_or_default().to_string();
                let key = cells.next()?.text().unwrap_or_default().to_string();
                Some(ColumnInfo {
                    name,
                    type_name,
                    is_key: matches!(key.as_str(), "1" | "t" | "true"),
                })
            })
            .collect())
    }

    // -----------------------------------------------------------------------------------------
    // Browsing a table

    pub async fn browse(
        &self,
        table: &TableRef,
        filter: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(Grid, RowKey)> {
        let filter = filter.trim();
        if let Pool::Mongo(client) = &self.pool {
            let filter = if filter.is_empty() {
                Document::new()
            } else {
                parse_mongo_document(filter).context("filter")?
            };
            let docs: Vec<Document> = client
                .database(&table.group)
                .collection::<Document>(&table.name)
                .find(filter)
                .sort(doc! { "_id": 1 })
                .skip(offset as u64)
                .limit(limit as i64)
                .await?
                .try_collect()
                .await?;
            return Ok((docs_to_grid(docs), RowKey::MongoId));
        }

        let dialect = self.sql_dialect()?;
        let columns = self.columns(table).await?;
        let key_columns: Vec<usize> = columns
            .iter()
            .enumerate()
            .filter(|(_, column)| column.is_key)
            .map(|(index, _)| index)
            .collect();
        let qualified = self.qualified(table)?;
        let where_clause = if filter.is_empty() {
            String::new()
        } else {
            format!(" WHERE {filter}")
        };
        let order_by = if key_columns.is_empty() {
            match dialect {
                Dialect::Postgres => " ORDER BY ctid".to_string(),
                Dialect::Sqlite => " ORDER BY rowid".to_string(),
                Dialect::MySql => String::new(),
            }
        } else {
            let names: Vec<String> = key_columns
                .iter()
                .map(|&index| ident(dialect, &columns[index].name))
                .collect();
            format!(" ORDER BY {}", names.join(", "))
        };
        let row_id = match (key_columns.is_empty(), dialect) {
            (true, Dialect::Postgres) => Some("ctid::text"),
            (true, Dialect::Sqlite) => Some("rowid"),
            _ => None,
        };
        let select = match row_id {
            Some(expression) => format!("{expression} AS \"__zed_row_id\", *"),
            None => "*".to_string(),
        };
        let sql = format!(
            "SELECT {select} FROM {qualified}{where_clause}{order_by} LIMIT {limit} OFFSET {offset}"
        );
        let mut grid = match self.raw(&sql, limit).await {
            Ok(grid) => grid,
            // WITHOUT ROWID tables and views have no rowid.
            Err(_) if row_id.is_some() && dialect == Dialect::Sqlite => {
                let sql = format!(
                    "SELECT * FROM {qualified}{where_clause} LIMIT {limit} OFFSET {offset}"
                );
                let grid = self.raw(&sql, limit).await?;
                return Ok((with_schema_columns(grid, columns), RowKey::None));
            }
            Err(error) => return Err(error),
        };
        let key = if row_id.is_some() {
            grid.row_ids = grid
                .rows
                .iter_mut()
                .map(|row| match row.remove(0) {
                    Cell::Text(id) => Some(id),
                    _ => None,
                })
                .collect();
            if !grid.columns.is_empty() {
                grid.columns.remove(0);
            }
            RowKey::RowId
        } else if key_columns.is_empty() {
            RowKey::None
        } else {
            RowKey::Columns(key_columns)
        };
        Ok((with_schema_columns(grid, columns), key))
    }

    // -----------------------------------------------------------------------------------------
    // Queries typed in the editor

    pub async fn run_query(&self, text: &str, database: Option<&str>) -> Result<Grid> {
        match &self.pool {
            Pool::Mongo(client) => {
                let database = database
                    .or(self.config.database.as_deref())
                    .context("no database: add a “// db: connection/database” header or select one in the panel")?;
                run_mongo_shell(client, database, text).await
            }
            pool => {
                // The database / schema chosen in the panel or in the `-- db: name/database` header.
                let text = match (pool, database) {
                    (Pool::MySql(_), Some(database)) => {
                        format!("USE {};\n{text}", ident(Dialect::MySql, database))
                    }
                    (Pool::Postgres(_), Some(schema)) => format!(
                        "SET search_path TO {}, public;\n{text}",
                        ident(Dialect::Postgres, schema)
                    ),
                    _ => text.to_string(),
                };
                let mut grid = self.raw(&text, QUERY_ROW_LIMIT).await?;
                if grid.columns.is_empty() {
                    grid.message = Some(format!("Done, {} rows affected", grid.affected));
                }
                Ok(grid)
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Applying edits

    /// Applies the operations in one transaction (SQL) or one by one (Mongo) and
    /// returns the operations that undo them, when undoing is possible.
    pub async fn apply(&self, table: &TableRef, ops: Vec<Op>) -> Result<Option<Vec<Op>>> {
        if let Pool::Mongo(client) = &self.pool {
            let collection = client
                .database(&table.group)
                .collection::<Document>(&table.name);
            let mut undo = Vec::new();
            for (index, op) in ops.into_iter().enumerate() {
                let done = format!("({index} operations applied before the error)");
                match op {
                    Op::MongoUpdate { id, set, unset, old_set, old_unset } => {
                        let mut update = Document::new();
                        if !set.is_empty() {
                            update.insert("$set", set.clone());
                        }
                        if !unset.is_empty() {
                            let fields: Document = unset.iter().map(|f| (f.clone(), Bson::from(""))).collect();
                            update.insert("$unset", fields);
                        }
                        let result = collection
                            .update_one(doc! { "_id": id.clone() }, update)
                            .await
                            .with_context(|| done.clone())?;
                        if result.matched_count == 0 {
                            bail!("document {id} not found {done}");
                        }
                        undo.push(Op::MongoUpdate {
                            id,
                            set: old_set,
                            unset: old_unset,
                            old_set: set,
                            old_unset: unset,
                        });
                    }
                    Op::MongoInsert { doc } => {
                        let result = collection.insert_one(doc.clone()).await.with_context(|| done.clone())?;
                        let mut inserted = doc;
                        inserted.insert("_id", result.inserted_id.clone());
                        undo.push(Op::MongoDelete {
                            id: result.inserted_id,
                            old: Some(inserted),
                        });
                    }
                    Op::MongoDelete { id, old } => {
                        let result = collection
                            .delete_one(doc! { "_id": id.clone() })
                            .await
                            .with_context(|| done.clone())?;
                        if result.deleted_count == 0 {
                            bail!("document {id} not found {done}");
                        }
                        if let Some(old) = old {
                            undo.push(Op::MongoInsert { doc: old });
                        }
                    }
                    _ => bail!("not a MongoDB operation"),
                }
            }
            undo.reverse();
            return Ok(Some(undo));
        }

        let dialect = self.sql_dialect()?;
        let qualified = self.qualified(table)?;
        let mut undo: Option<Vec<Op>> = Some(Vec::new());
        let statements: Vec<(Stmt, Op)> = ops
            .into_iter()
            .map(|op| Ok((build_statement(dialect, &qualified, &op)?, op)))
            .collect::<Result<_>>()?;

        macro_rules! apply_in_transaction {
            ($pool:expr, $execute:path) => {{
                let mut transaction = $pool.begin().await?;
                for (statement, op) in &statements {
                    let (affected, inserted_id, returned) =
                        $execute(&mut *transaction, statement).await?;
                    if affected == 0 && !matches!(op, Op::Insert { .. }) {
                        bail!(
                            "row not found (changed or deleted meanwhile); nothing applied"
                        );
                    }
                    let inverse = inverse_of(dialect, op, inserted_id, returned);
                    match (&mut undo, inverse) {
                        (Some(list), Some(inverse)) => list.push(inverse),
                        (undo, _) => *undo = None,
                    }
                }
                transaction.commit().await?;
            }};
        }

        match &self.pool {
            Pool::MySql(pool) => apply_in_transaction!(pool, execute_mysql),
            Pool::Sqlite(pool) => apply_in_transaction!(pool, execute_sqlite),
            Pool::Postgres(pool) => apply_in_transaction!(pool, execute_postgres),
            Pool::Mongo(_) => unreachable!(),
        }
        Ok(undo.map(|mut list| {
            list.reverse();
            list
        }))
    }

    // -----------------------------------------------------------------------------------------
    // Export and dump

    /// Writes all rows of a table (optionally filtered) as CSV or JSON. Returns the row count.
    pub async fn export_table(
        &self,
        table: &TableRef,
        filter: &str,
        format: ExportFormat,
        path: &Path,
        progress: Progress,
    ) -> Result<usize> {
        let mut writer = ExportWriter::create(path, format)?;
        if let Pool::Mongo(client) = &self.pool {
            let filter = if filter.trim().is_empty() {
                Document::new()
            } else {
                parse_mongo_document(filter)?
            };
            let docs: Vec<Document> = client
                .database(&table.group)
                .collection::<Document>(&table.name)
                .find(filter)
                .await?
                .try_collect()
                .await?;
            let grid = docs_to_grid(docs);
            for (index, row) in grid.rows.iter().enumerate() {
                writer.mongo_row(&grid.columns, row, grid.docs.get(index))?;
            }
            writer.finish()?;
            return Ok(grid.rows.len());
        }
        let qualified = self.qualified(table)?;
        let where_clause = if filter.trim().is_empty() {
            String::new()
        } else {
            format!(" WHERE {filter}")
        };
        let types: Vec<ColumnInfo> = self.columns(table).await.unwrap_or_default();
        let mut count = 0usize;
        self.stream_sql(&format!("SELECT * FROM {qualified}{where_clause}"), |columns, cells| {
            let columns = if types.len() == columns.len() { &types[..] } else { columns };
            writer.sql_row(columns, &cells)?;
            count += 1;
            if count.is_multiple_of(5000) {
                progress(format!("{}: {count} rows", table.name));
            }
            Ok(())
        })
        .await?;
        writer.finish()?;
        Ok(count)
    }

    /// Dumps tables: SQL script (schema + INSERTs) for SQL databases, JSON for Mongo.
    pub async fn dump(&self, tables: Vec<TableEntry>, path: &Path, progress: Progress) -> Result<usize> {
        let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut out = std::io::BufWriter::new(file);
        let total_tables = tables.len();
        let mut total_rows = 0usize;

        if let Pool::Mongo(client) = &self.pool {
            writeln!(out, "{{")?;
            let mut first_collection = true;
            for (index, entry) in tables.iter().enumerate() {
                if entry.table.name.is_empty() {
                    continue;
                }
                progress(format!("Dump: {} ({}/{total_tables})", entry.table.name, index + 1));
                let mut cursor = client
                    .database(&entry.table.group)
                    .collection::<Document>(&entry.table.name)
                    .find(doc! {})
                    .await?;
                if !first_collection {
                    writeln!(out, ",")?;
                }
                first_collection = false;
                write!(out, "  {}: [", serde_json::to_string(&entry.table.name)?)?;
                let mut first = true;
                while let Some(document) = cursor.try_next().await? {
                    if !first {
                        write!(out, ",")?;
                    }
                    first = false;
                    let json = Bson::Document(document).into_relaxed_extjson();
                    write!(out, "\n    {}", serde_json::to_string(&json)?)?;
                    total_rows += 1;
                    if total_rows.is_multiple_of(5000) {
                        progress(format!("Dump: {} — {total_rows} documents", entry.table.name));
                    }
                }
                write!(out, "\n  ]")?;
            }
            writeln!(out, "\n}}")?;
            out.flush()?;
            return Ok(total_rows);
        }

        let dialect = self.sql_dialect()?;
        writeln!(
            out,
            "-- {} dump of “{}”, made in Zed {}\n",
            self.config.kind.label(),
            self.config.name,
            chrono_like_now()
        )?;
        match dialect {
            Dialect::MySql => writeln!(out, "SET NAMES utf8mb4;\nSET FOREIGN_KEY_CHECKS = 0;\n")?,
            Dialect::Sqlite => writeln!(out, "PRAGMA foreign_keys = OFF;\nBEGIN;\n")?,
            Dialect::Postgres => writeln!(out, "SET client_encoding = 'UTF8';\nBEGIN;\n")?,
        }
        let mut deferred_constraints = Vec::new();
        let mut current_database: Option<String> = None;
        // Views go after tables: they may select from them.
        let (views, plain): (Vec<_>, Vec<_>) = tables.into_iter().partition(|entry| entry.is_view);
        for (index, entry) in plain.iter().chain(views.iter()).enumerate() {
            let table = &entry.table;
            progress(format!("Dump: {} ({}/{total_tables})", table.name, index + 1));
            let qualified = self.qualified(table)?;
            // MySQL: plain names under `USE db`, so the dump can be loaded into another database.
            let target = if dialect == Dialect::MySql {
                if current_database.as_deref() != Some(table.group.as_str()) {
                    writeln!(
                        out,
                        "CREATE DATABASE IF NOT EXISTS {0};\nUSE {0};\n",
                        ident(dialect, &table.group)
                    )?;
                    current_database = Some(table.group.clone());
                }
                ident(dialect, &table.name)
            } else {
                qualified.clone()
            };
            writeln!(out, "-- {}\n", table.name)?;
            let (ddl, constraints) = self.ddl(table, entry.is_view).await?;
            writeln!(out, "{ddl}\n")?;
            deferred_constraints.extend(constraints);
            if entry.is_view {
                continue;
            }
            let mut batch: Vec<String> = Vec::new();
            let mut header = String::new();
            let mut table_rows = 0usize;
            let write_batch = |out: &mut std::io::BufWriter<std::fs::File>, header: &str, batch: &mut Vec<String>| -> Result<()> {
                if !batch.is_empty() {
                    writeln!(out, "{header}\n  {};", batch.join(",\n  "))?;
                    batch.clear();
                }
                Ok(())
            };
            self.stream_sql(&format!("SELECT * FROM {qualified}"), |columns, cells| {
                if header.is_empty() {
                    let names: Vec<String> = columns.iter().map(|c| ident(dialect, &c.name)).collect();
                    header = format!("INSERT INTO {target} ({}) VALUES", names.join(", "));
                }
                let values: Vec<String> = cells
                    .iter()
                    .zip(columns)
                    .map(|(cell, column)| dump_literal(dialect, column, cell))
                    .collect();
                batch.push(format!("({})", values.join(", ")));
                table_rows += 1;
                total_rows += 1;
                if batch.len() >= 200 {
                    write_batch(&mut out, &header, &mut batch)?;
                }
                if total_rows.is_multiple_of(5000) {
                    progress(format!("Dump: {} — {table_rows} rows", table.name));
                }
                Ok(())
            })
            .await?;
            write_batch(&mut out, &header, &mut batch)?;
            writeln!(out)?;
        }
        if !deferred_constraints.is_empty() {
            writeln!(out, "-- Sequences and foreign keys (after data)\n")?;
            for constraint in deferred_constraints {
                writeln!(out, "{constraint}")?;
            }
            writeln!(out)?;
        }
        match dialect {
            Dialect::MySql => writeln!(out, "SET FOREIGN_KEY_CHECKS = 1;")?,
            Dialect::Sqlite | Dialect::Postgres => writeln!(out, "COMMIT;")?,
        }
        out.flush()?;
        Ok(total_rows)
    }

    /// CREATE statement of a table or view, and constraints to add after the data.
    async fn ddl(&self, table: &TableRef, is_view: bool) -> Result<(String, Vec<String>)> {
        let dialect = self.sql_dialect()?;
        let qualified = self.qualified(table)?;
        let first_text = |grid: Grid, column: usize| -> Option<String> {
            grid.rows.into_iter().next()?.into_iter().nth(column)?.text().map(str::to_string)
        };
        match dialect {
            Dialect::MySql => {
                let what = if is_view { "VIEW" } else { "TABLE" };
                let grid = self.raw(&format!("SHOW CREATE {what} {qualified}"), 1).await?;
                let create = first_text(grid, 1).unwrap_or_default();
                let plain = ident(dialect, &table.name);
                Ok((format!("DROP {what} IF EXISTS {plain};\n{create};"), Vec::new()))
            }
            Dialect::Sqlite => {
                let grid = self
                    .raw(
                        &format!(
                            "SELECT sql FROM sqlite_master WHERE tbl_name = {} AND sql IS NOT NULL \
                             ORDER BY type = 'index'",
                            literal(dialect, &table.name)
                        ),
                        usize::MAX,
                    )
                    .await?;
                let what = if is_view { "VIEW" } else { "TABLE" };
                let mut text = format!("DROP {what} IF EXISTS {qualified};");
                for row in grid.rows {
                    if let Some(sql) = row.first().and_then(Cell::text) {
                        text.push_str(&format!("\n{sql};"));
                    }
                }
                Ok((text, Vec::new()))
            }
            Dialect::Postgres => {
                let regclass = literal(dialect, &qualified);
                if is_view {
                    let grid = self
                        .raw(&format!("SELECT pg_get_viewdef({regclass}::regclass, true)"), 1)
                        .await?;
                    let body = first_text(grid, 0).unwrap_or_default();
                    return Ok((
                        format!("CREATE OR REPLACE VIEW {qualified} AS\n{}", body.trim_end()),
                        Vec::new(),
                    ));
                }
                let columns = self
                    .raw(
                        &format!(
                            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, \
                               pg_get_expr(d.adbin, d.adrelid) \
                             FROM pg_attribute a LEFT JOIN pg_attrdef d \
                               ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                             WHERE a.attrelid = {regclass}::regclass AND a.attnum > 0 AND NOT a.attisdropped \
                             ORDER BY a.attnum"
                        ),
                        usize::MAX,
                    )
                    .await?;
                let constraints = self
                    .raw(
                        &format!(
                            "SELECT conname, contype, pg_get_constraintdef(oid) FROM pg_constraint \
                             WHERE conrelid = {regclass}::regclass ORDER BY contype = 'p' DESC, conname"
                        ),
                        usize::MAX,
                    )
                    .await?;
                let indexes = self
                    .raw(
                        &format!(
                            "SELECT indexdef FROM pg_indexes i WHERE schemaname = {} AND tablename = {} \
                             AND NOT EXISTS (SELECT 1 FROM pg_constraint c WHERE c.conname = i.indexname \
                               AND c.conrelid = {regclass}::regclass)",
                            literal(dialect, &table.group),
                            literal(dialect, &table.name)
                        ),
                        usize::MAX,
                    )
                    .await?;
                let mut sequences = Vec::new();
                let mut lines = Vec::new();
                let mut after_data = Vec::new();
                static NEXTVAL: LazyLock<regex::Regex> =
                    LazyLock::new(|| regex::Regex::new(r"nextval\('([^']+)'").unwrap());
                for row in &columns.rows {
                    let name = row.first().and_then(Cell::text).unwrap_or_default();
                    let type_name = row.get(1).and_then(Cell::text).unwrap_or_default();
                    let not_null = row.get(2).and_then(Cell::text) == Some("t");
                    let default = row.get(3).and_then(Cell::text);
                    let mut line = format!("  {} {type_name}", ident(dialect, name));
                    if let Some(default) = default {
                        if let Some(captures) = NEXTVAL.captures(default) {
                            sequences.push(format!("CREATE SEQUENCE IF NOT EXISTS {};", &captures[1]));
                            after_data.push(format!(
                                "SELECT setval({}, COALESCE((SELECT MAX({}) FROM {qualified}), 0) + 1, false);",
                                literal(Dialect::Postgres, &captures[1]),
                                ident(dialect, name)
                            ));
                        }
                        line.push_str(&format!(" DEFAULT {default}"));
                    }
                    if not_null {
                        line.push_str(" NOT NULL");
                    }
                    lines.push(line);
                }
                let mut deferred = after_data;
                for row in &constraints.rows {
                    let name = row.first().and_then(Cell::text).unwrap_or_default();
                    let kind = row.get(1).and_then(Cell::text).unwrap_or_default();
                    let definition = row.get(2).and_then(Cell::text).unwrap_or_default();
                    if kind == "f" {
                        deferred.push(format!(
                            "ALTER TABLE {qualified} ADD CONSTRAINT {} {definition};",
                            ident(dialect, name)
                        ));
                    } else {
                        lines.push(format!("  CONSTRAINT {} {definition}", ident(dialect, name)));
                    }
                }
                let mut text = String::new();
                if table.group != "public" {
                    text.push_str(&format!("CREATE SCHEMA IF NOT EXISTS {};\n", ident(dialect, &table.group)));
                }
                for sequence in sequences {
                    text.push_str(&sequence);
                    text.push('\n');
                }
                text.push_str(&format!(
                    "DROP TABLE IF EXISTS {qualified} CASCADE;\nCREATE TABLE {qualified} (\n{}\n);",
                    lines.join(",\n")
                ));
                for row in indexes.rows {
                    if let Some(index) = row.first().and_then(Cell::text) {
                        text.push_str(&format!("\n{index};"));
                    }
                }
                Ok((text, deferred))
            }
        }
    }
}

/// Like `cell_literal`, but binary values (shown as `0x…`) are written as binary literals.
fn dump_literal(dialect: Dialect, column: &ColumnInfo, cell: &Cell) -> String {
    let type_name = column.type_name.to_uppercase();
    let binary = ["BLOB", "BINARY", "BYTEA"].iter().any(|t| type_name.contains(t));
    if binary
        && let Cell::Text(text) = cell
        && let Some(hex) = text.strip_prefix("0x")
        && !hex.is_empty()
        && hex.chars().all(|c| c.is_ascii_hexdigit())
    {
        return match dialect {
            Dialect::MySql => format!("0x{hex}"),
            Dialect::Sqlite => format!("X'{hex}'"),
            Dialect::Postgres => format!("'\\x{hex}'::bytea"),
        };
    }
    cell_literal(dialect, cell)
}

fn with_schema_columns(mut grid: Grid, schema: Vec<ColumnInfo>) -> Grid {
    if schema.len() == grid.columns.len() || (grid.columns.is_empty() && grid.rows.is_empty()) {
        grid.columns = schema;
    }
    grid
}

fn chrono_like_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    bson::DateTime::from_millis(now.as_millis() as i64)
        .try_to_rfc3339_string()
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Edit operations

#[derive(Clone, Debug)]
pub enum Op {
    Update {
        key: Vec<(String, Cell)>,
        row_id: Option<String>,
        set: Vec<(String, Cell)>,
        old: Vec<(String, Cell)>,
    },
    Insert {
        values: Vec<(String, Cell)>,
        key_columns: Vec<String>,
    },
    Delete {
        key: Vec<(String, Cell)>,
        row_id: Option<String>,
        old_row: Vec<(String, Cell)>,
        key_columns: Vec<String>,
    },
    MongoUpdate {
        id: Bson,
        set: Document,
        unset: Vec<String>,
        old_set: Document,
        old_unset: Vec<String>,
    },
    MongoInsert {
        doc: Document,
    },
    MongoDelete {
        id: Bson,
        old: Option<Document>,
    },
}

#[derive(Clone, Debug, Default)]
struct Stmt {
    sql: String,
    params: Vec<Option<String>>,
}

impl Stmt {
    fn value(&mut self, dialect: Dialect, cell: &Cell) {
        match (dialect, cell) {
            (Dialect::Postgres, cell) => self.sql.push_str(&cell_literal(dialect, cell)),
            (_, Cell::Text(text)) => {
                self.sql.push('?');
                self.params.push(Some(text.clone()));
            }
            (_, Cell::Null | Cell::Missing) => self.sql.push_str("NULL"),
        }
    }

    fn where_clause(&mut self, dialect: Dialect, key: &[(String, Cell)], row_id: &Option<String>) -> Result<()> {
        self.sql.push_str(" WHERE ");
        if let Some(row_id) = row_id {
            match dialect {
                Dialect::Sqlite => self.sql.push_str("rowid = "),
                Dialect::Postgres => self.sql.push_str("ctid = "),
                Dialect::MySql => bail!("MySQL has no rowid"),
            }
            self.value(dialect, &Cell::Text(row_id.clone()));
            if dialect == Dialect::Postgres {
                self.sql.push_str("::tid");
            }
            return Ok(());
        }
        if key.is_empty() {
            bail!("table has no primary key: can't identify the row");
        }
        for (index, (column, value)) in key.iter().enumerate() {
            if index > 0 {
                self.sql.push_str(" AND ");
            }
            self.sql.push_str(&ident(dialect, column));
            if matches!(value, Cell::Null | Cell::Missing) {
                self.sql.push_str(" IS NULL");
            } else {
                self.sql.push_str(" = ");
                self.value(dialect, value);
            }
        }
        Ok(())
    }
}

type Executed = (u64, Option<String>, Vec<Cell>);

// Boxed so the futures are `Send` for every connection lifetime (sqlx needs this inside loops).
fn execute_mysql<'a>(
    connection: &'a mut sqlx::MySqlConnection,
    statement: &'a Stmt,
) -> futures::future::BoxFuture<'a, Result<Executed>> {
    Box::pin(async move {
        let mut query = sqlx::query(&statement.sql);
        for param in &statement.params {
            query = query.bind(param.clone());
        }
        let result = query.execute(connection).await?;
        let id = result.last_insert_id();
        Ok((result.rows_affected(), (id > 0).then(|| id.to_string()), Vec::new()))
    })
}

fn execute_sqlite<'a>(
    connection: &'a mut sqlx::SqliteConnection,
    statement: &'a Stmt,
) -> futures::future::BoxFuture<'a, Result<Executed>> {
    Box::pin(async move {
        let mut query = sqlx::query(&statement.sql);
        for param in &statement.params {
            query = query.bind(param.clone());
        }
        let result = query.execute(connection).await?;
        Ok((
            result.rows_affected(),
            Some(result.last_insert_rowid().to_string()),
            Vec::new(),
        ))
    })
}

fn execute_postgres<'a>(
    connection: &'a mut sqlx::PgConnection,
    statement: &'a Stmt,
) -> futures::future::BoxFuture<'a, Result<Executed>> {
    Box::pin(async move {
        if statement.sql.contains(" RETURNING ") {
            // RETURNING casts key columns to text, which decodes the same in binary format.
            let row = sqlx::query(&statement.sql).fetch_one(connection).await?;
            let returned: Vec<Cell> = (0..row.len()).map(|i| pg_cell(&row, i)).collect();
            Ok((1, None, returned))
        } else {
            let result = sqlx::query(&statement.sql).execute(connection).await?;
            Ok((result.rows_affected(), None, Vec::new()))
        }
    })
}

fn build_statement(dialect: Dialect, qualified: &str, op: &Op) -> Result<Stmt> {
    let mut statement = Stmt::default();
    match op {
        Op::Update { key, row_id, set, .. } => {
            statement.sql = format!("UPDATE {qualified} SET ");
            for (index, (column, value)) in set.iter().enumerate() {
                if index > 0 {
                    statement.sql.push_str(", ");
                }
                statement.sql.push_str(&ident(dialect, column));
                statement.sql.push_str(" = ");
                statement.value(dialect, value);
            }
            statement.where_clause(dialect, key, row_id)?;
        }
        Op::Insert { values, key_columns } => {
            let values: Vec<&(String, Cell)> = values.iter().filter(|(_, v)| *v != Cell::Missing).collect();
            if values.is_empty() {
                statement.sql = match dialect {
                    Dialect::MySql => format!("INSERT INTO {qualified} () VALUES ()"),
                    _ => format!("INSERT INTO {qualified} DEFAULT VALUES"),
                };
            } else {
                let names: Vec<String> = values.iter().map(|(c, _)| ident(dialect, c)).collect();
                statement.sql = format!("INSERT INTO {qualified} ({}) VALUES (", names.join(", "));
                for (index, (_, value)) in values.iter().enumerate() {
                    if index > 0 {
                        statement.sql.push_str(", ");
                    }
                    statement.value(dialect, value);
                }
                statement.sql.push(')');
            }
            if dialect == Dialect::Postgres && !key_columns.is_empty() {
                let names: Vec<String> = key_columns.iter().map(|c| format!("{}::text", ident(dialect, c))).collect();
                statement.sql.push_str(&format!(" RETURNING {}", names.join(", ")));
            }
        }
        Op::Delete { key, row_id, .. } => {
            statement.sql = format!("DELETE FROM {qualified}");
            statement.where_clause(dialect, key, row_id)?;
        }
        _ => bail!("not an SQL operation"),
    }
    Ok(statement)
}

/// The operation that reverts `op` after it was applied.
fn inverse_of(dialect: Dialect, op: &Op, inserted_id: Option<String>, returned: Vec<Cell>) -> Option<Op> {
    match op {
        Op::Update { key, row_id, set, old } => {
            // PostgreSQL ctid changes on every update, so such rows cannot be found again.
            if row_id.is_some() && dialect == Dialect::Postgres {
                return None;
            }
            let new_key = key
                .iter()
                .map(|(column, value)| {
                    let value = set
                        .iter()
                        .find(|(c, _)| c == column)
                        .map_or(value, |(_, new)| new);
                    (column.clone(), value.clone())
                })
                .collect();
            Some(Op::Update {
                key: new_key,
                row_id: row_id.clone(),
                set: old.clone(),
                old: set.clone(),
            })
        }
        Op::Insert { values, key_columns } => {
            let given: Option<Vec<(String, Cell)>> = (!key_columns.is_empty())
                .then(|| {
                    key_columns
                        .iter()
                        .map(|column| {
                            values
                                .iter()
                                .find(|(c, v)| c == column && *v != Cell::Missing)
                                .cloned()
                        })
                        .collect()
                })
                .flatten();
            let old_row = values.clone();
            let delete = |key: Vec<(String, Cell)>, row_id: Option<String>| Op::Delete {
                key,
                row_id,
                old_row: old_row.clone(),
                key_columns: key_columns.clone(),
            };
            if let Some(key) = given {
                return Some(delete(key, None));
            }
            match dialect {
                Dialect::Postgres if returned.len() == key_columns.len() && !key_columns.is_empty() => {
                    Some(delete(key_columns.iter().cloned().zip(returned).collect(), None))
                }
                Dialect::MySql if key_columns.len() == 1 => {
                    Some(delete(vec![(key_columns[0].clone(), Cell::Text(inserted_id?))], None))
                }
                Dialect::Sqlite => Some(delete(Vec::new(), Some(inserted_id?))),
                _ => None,
            }
        }
        Op::Delete { old_row, key_columns, .. } => Some(Op::Insert {
            values: old_row.clone(),
            key_columns: key_columns.clone(),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Mongo helpers

pub fn bson_type_name(value: &Bson) -> &'static str {
    match value {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Array(_) => "array",
        Bson::Document(_) => "object",
        Bson::Boolean(_) => "bool",
        Bson::Null => "null",
        Bson::Int32(_) => "int",
        Bson::Int64(_) => "long",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Decimal128(_) => "decimal",
        Bson::Binary(_) => "binData",
        Bson::Timestamp(_) => "timestamp",
        _ => "other",
    }
}

pub fn bson_cell(value: Option<&Bson>) -> Cell {
    match value {
        None => Cell::Missing,
        Some(Bson::Null) => Cell::Null,
        Some(Bson::String(text)) => Cell::Text(text.clone()),
        Some(Bson::ObjectId(id)) => Cell::Text(format!("ObjectId(\"{id}\")")),
        Some(Bson::DateTime(date)) => Cell::Text(format!(
            "ISODate(\"{}\")",
            date.try_to_rfc3339_string().unwrap_or_default()
        )),
        Some(Bson::Int32(value)) => Cell::Text(value.to_string()),
        Some(Bson::Int64(value)) => Cell::Text(value.to_string()),
        Some(Bson::Double(value)) => Cell::Text(value.to_string()),
        Some(Bson::Boolean(value)) => Cell::Text(value.to_string()),
        Some(other) => Cell::Text(other.clone().into_relaxed_extjson().to_string()),
    }
}

pub fn docs_to_grid(docs: Vec<Document>) -> Grid {
    let mut columns: Vec<ColumnInfo> = Vec::new();
    let mut seen = HashSet::new();
    for document in &docs {
        for (key, value) in document {
            if seen.insert(key.clone()) {
                columns.push(ColumnInfo {
                    name: key.clone(),
                    type_name: bson_type_name(value).to_string(),
                    is_key: key == "_id",
                });
            }
        }
    }
    if let Some(position) = columns.iter().position(|c| c.name == "_id") {
        let id = columns.remove(position);
        columns.insert(0, id);
    }
    let rows = docs
        .iter()
        .map(|document| {
            columns
                .iter()
                .map(|column| bson_cell(document.get(&column.name)))
                .collect()
        })
        .collect();
    Grid {
        columns,
        rows,
        docs,
        ..Default::default()
    }
}

static SHELL_HELPERS: LazyLock<Vec<(regex::Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r#"ObjectId\(\s*["']([0-9a-fA-F]{24})["']\s*\)"#, r#"{"$$oid":"$1"}"#),
        (r#"(?:ISODate|new\s+Date)\(\s*["']([^"']+)["']\s*\)"#, r#"{"$$date":"$1"}"#),
        (r#"NumberLong\(\s*["']?(-?\d+)["']?\s*\)"#, r#"{"$$numberLong":"$1"}"#),
        (r#"NumberInt\(\s*["']?(-?\d+)["']?\s*\)"#, "$1"),
        (r#"NumberDecimal\(\s*["']([^"']+)["']\s*\)"#, r#"{"$$numberDecimal":"$1"}"#),
    ]
    .into_iter()
    .map(|(pattern, replacement)| (regex::Regex::new(pattern).unwrap(), replacement))
    .collect()
});

/// Parses mongo shell-ish text (JSON5 with `ObjectId("…")`, `ISODate("…")`, …) into BSON.
pub fn parse_mongo_value(text: &str) -> Result<Bson> {
    let mut normalized = text.to_string();
    for (pattern, replacement) in SHELL_HELPERS.iter() {
        normalized = pattern.replace_all(&normalized, *replacement).into_owned();
    }
    let json: serde_json::Value =
        json5::from_str(&normalized).map_err(|error| anyhow!("invalid JSON: {error}"))?;
    Bson::try_from(json).map_err(|error| anyhow!("{error}"))
}

pub fn parse_mongo_document(text: &str) -> Result<Document> {
    match parse_mongo_value(text)? {
        Bson::Document(document) => Ok(document),
        other => bail!("expected an object {{ … }}, got {other}"),
    }
}

/// The new value of an edited Mongo cell: strings stay strings, other types are parsed.
pub fn mongo_value_from_text(text: &str, original: Option<&Bson>) -> Bson {
    match original {
        Some(Bson::String(_)) => Bson::String(text.to_string()),
        _ => parse_mongo_value(text).unwrap_or_else(|_| Bson::String(text.to_string())),
    }
}

struct ShellCall {
    collection: Option<String>,
    method: String,
    args: Vec<Bson>,
    chain: Vec<(String, Vec<Bson>)>,
}

fn split_call(text: &str) -> Result<(String, String, &str)> {
    // returns (name, args text, rest)
    let open = text.find('(').context("expected db.collection.find({...})")?;
    let name = text[..open].trim().to_string();
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut i = open;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == b'\\' {
                    i += 1;
                } else if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok((name, text[open + 1..i].to_string(), &text[i + 1..]));
                    }
                }
                _ => {}
            },
        }
        i += 1;
    }
    bail!("unclosed parenthesis")
}

fn parse_shell(text: &str) -> Result<ShellCall> {
    let text = text.trim().trim_end_matches(';').trim();
    let rest = text
        .strip_prefix("db.")
        .context("expected db.collection.find({...})")?;
    let (collection, rest) = if let Some(after) = rest.strip_prefix("getCollection(") {
        let close = after.find(')').context("getCollection(\"name\")")?;
        let name = after[..close].trim().trim_matches(|c| c == '"' || c == '\'').to_string();
        (Some(name), after[close + 1..].trim_start_matches('.'))
    } else {
        let first_paren = rest.find('(').unwrap_or(rest.len());
        match rest[..first_paren].rfind('.') {
            Some(dot) => (Some(rest[..dot].to_string()), &rest[dot + 1..]),
            None => (None, rest),
        }
    };
    let (method, args_text, mut tail) = split_call(rest)?;
    let args = parse_args(&args_text)?;
    let mut chain = Vec::new();
    loop {
        let trimmed = tail.trim();
        if trimmed.is_empty() {
            break;
        }
        let after_dot = trimmed.strip_prefix('.').context("unexpected text after the command")?;
        let (name, chained_args, next) = split_call(after_dot)?;
        chain.push((name, parse_args(&chained_args)?));
        tail = next;
    }
    Ok(ShellCall {
        collection,
        method,
        args,
        chain,
    })
}

fn parse_args(text: &str) -> Result<Vec<Bson>> {
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    match parse_mongo_value(&format!("[{text}]"))? {
        Bson::Array(values) => Ok(values),
        _ => unreachable!(),
    }
}

fn arg_document(args: &[Bson], index: usize) -> Result<Document> {
    match args.get(index) {
        None => Ok(Document::new()),
        Some(Bson::Document(document)) => Ok(document.clone()),
        Some(other) => bail!("argument {} must be an object, got {other}", index + 1),
    }
}

fn arg_number(args: &[Bson]) -> Result<i64> {
    match args.first() {
        Some(Bson::Int32(value)) => Ok(*value as i64),
        Some(Bson::Int64(value)) => Ok(*value),
        Some(Bson::Double(value)) => Ok(*value as i64),
        _ => bail!("expected a number"),
    }
}

fn message_grid(message: String) -> Grid {
    Grid {
        message: Some(message),
        ..Default::default()
    }
}

fn single_value_grid(name: &str, value: String) -> Grid {
    Grid {
        columns: vec![ColumnInfo {
            name: name.to_string(),
            type_name: String::new(),
            is_key: false,
        }],
        rows: vec![vec![Cell::Text(value)]],
        ..Default::default()
    }
}

async fn run_mongo_shell(client: &mongodb::Client, database: &str, text: &str) -> Result<Grid> {
    let trimmed = text.trim().trim_end_matches(';').trim();
    match trimmed {
        "show dbs" | "show databases" => {
            let names = client.list_database_names().await?;
            return Ok(Grid {
                columns: vec![ColumnInfo { name: "database".into(), type_name: String::new(), is_key: false }],
                rows: names.into_iter().map(|n| vec![Cell::Text(n)]).collect(),
                ..Default::default()
            });
        }
        "show collections" => {
            let mut names = client.database(database).list_collection_names().await?;
            names.sort();
            return Ok(Grid {
                columns: vec![ColumnInfo { name: "collection".into(), type_name: String::new(), is_key: false }],
                rows: names.into_iter().map(|n| vec![Cell::Text(n)]).collect(),
                ..Default::default()
            });
        }
        _ => {}
    }

    let call = parse_shell(trimmed)?;
    let db = client.database(database);
    let Some(collection_name) = call.collection else {
        if call.method == "runCommand" {
            let command = arg_document(&call.args, 0)?;
            let result = db.run_command(command).await?;
            return Ok(docs_to_grid(vec![result]));
        }
        bail!("unknown command db.{}", call.method);
    };
    let collection = db.collection::<Document>(&collection_name);
    let args = &call.args;
    Ok(match call.method.as_str() {
        "find" | "findOne" => {
            let filter = arg_document(args, 0)?;
            let mut find = collection.find(filter);
            if let Some(Bson::Document(projection)) = args.get(1) {
                find = find.projection(projection.clone());
            }
            let mut limit = if call.method == "findOne" { 1 } else { QUERY_ROW_LIMIT as i64 };
            for (name, chained) in &call.chain {
                match name.as_str() {
                    "sort" => find = find.sort(arg_document(chained, 0)?),
                    "limit" => limit = arg_number(chained)?.min(limit),
                    "skip" => find = find.skip(arg_number(chained)? as u64),
                    "projection" => find = find.projection(arg_document(chained, 0)?),
                    "toArray" | "pretty" => {}
                    other => bail!("unsupported .{other}()"),
                }
            }
            let docs: Vec<Document> = find.limit(limit).await?.try_collect().await?;
            let mut grid = docs_to_grid(docs);
            grid.truncated = grid.rows.len() as i64 == limit && call.method == "find";
            grid
        }
        "aggregate" => {
            let pipeline: Vec<Document> = match args.first() {
                Some(Bson::Array(stages)) => stages
                    .iter()
                    .map(|stage| match stage {
                        Bson::Document(document) => Ok(document.clone()),
                        _ => Err(anyhow!("pipeline stage must be an object")),
                    })
                    .collect::<Result<_>>()?,
                _ => bail!("aggregate([...]) expects an array of stages"),
            };
            let cursor = collection.aggregate(pipeline).await?;
            let docs: Vec<Document> = cursor.take(QUERY_ROW_LIMIT).try_collect().await?;
            docs_to_grid(docs)
        }
        "countDocuments" | "count" => {
            let count = collection.count_documents(arg_document(args, 0)?).await?;
            single_value_grid("count", count.to_string())
        }
        "estimatedDocumentCount" => {
            let count = collection.estimated_document_count().await?;
            single_value_grid("count", count.to_string())
        }
        "distinct" => {
            let field = match args.first() {
                Some(Bson::String(field)) => field.clone(),
                _ => bail!("distinct(\"field\", {{filter}})"),
            };
            let values = collection.distinct(&field, arg_document(args, 1)?).await?;
            Grid {
                columns: vec![ColumnInfo { name: field, type_name: String::new(), is_key: false }],
                rows: values.iter().map(|value| vec![bson_cell(Some(value))]).collect(),
                ..Default::default()
            }
        }
        "insertOne" => {
            let result = collection.insert_one(arg_document(args, 0)?).await?;
            message_grid(format!("Inserted {}", result.inserted_id))
        }
        "insertMany" => {
            let docs: Vec<Document> = match args.first() {
                Some(Bson::Array(items)) => items
                    .iter()
                    .filter_map(|item| item.as_document().cloned())
                    .collect(),
                _ => bail!("insertMany([...]) expects an array"),
            };
            let result = collection.insert_many(docs).await?;
            message_grid(format!("Inserted {} documents", result.inserted_ids.len()))
        }
        "updateOne" | "updateMany" => {
            let filter = arg_document(args, 0)?;
            let update = arg_document(args, 1)?;
            let result = if call.method == "updateOne" {
                collection.update_one(filter, update).await?
            } else {
                collection.update_many(filter, update).await?
            };
            message_grid(format!(
                "Matched {}, modified {}",
                result.matched_count, result.modified_count
            ))
        }
        "replaceOne" => {
            let result = collection
                .replace_one(arg_document(args, 0)?, arg_document(args, 1)?)
                .await?;
            message_grid(format!(
                "Matched {}, replaced {}",
                result.matched_count, result.modified_count
            ))
        }
        "deleteOne" | "deleteMany" => {
            let filter = arg_document(args, 0)?;
            let result = if call.method == "deleteOne" {
                collection.delete_one(filter).await?
            } else {
                collection.delete_many(filter).await?
            };
            message_grid(format!("Deleted {} documents", result.deleted_count))
        }
        other => bail!("db.{collection_name}.{other}() is not supported"),
    })
}

// ---------------------------------------------------------------------------------------------
// CSV / JSON writing

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportFormat {
    Csv,
    Json,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Json => "json",
        }
    }
}

pub struct ExportWriter {
    out: std::io::BufWriter<std::fs::File>,
    format: ExportFormat,
    rows: usize,
}

fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

fn is_numeric_type(type_name: &str) -> bool {
    let upper = type_name.to_uppercase();
    ["INT", "DEC", "NUMERIC", "REAL", "FLOAT", "DOUBLE", "SERIAL"]
        .iter()
        .any(|needle| upper.contains(needle))
        && !upper.contains("INTERVAL")
        && !upper.contains("POINT")
}

fn json_value(column: &ColumnInfo, cell: &Cell) -> serde_json::Value {
    match cell {
        Cell::Null | Cell::Missing => serde_json::Value::Null,
        Cell::Text(text) => {
            let upper = column.type_name.to_uppercase();
            if is_numeric_type(&upper) {
                if let Ok(number) = text.parse::<i64>() {
                    return number.into();
                }
                if let Ok(number) = text.parse::<f64>()
                    && let Some(number) = serde_json::Number::from_f64(number)
                {
                    return serde_json::Value::Number(number);
                }
            }
            if upper.starts_with("BOOL") {
                match text.as_str() {
                    "t" | "true" | "1" => return true.into(),
                    "f" | "false" | "0" => return false.into(),
                    _ => {}
                }
            }
            if upper.starts_with("JSON")
                && let Ok(value) = serde_json::from_str(text)
            {
                return value;
            }
            serde_json::Value::String(text.clone())
        }
    }
}

impl ExportWriter {
    pub fn create(path: &Path, format: ExportFormat) -> Result<Self> {
        let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
        let mut out = std::io::BufWriter::new(file);
        if format == ExportFormat::Json {
            write!(out, "[")?;
        }
        Ok(Self { out, format, rows: 0 })
    }

    fn header(&mut self, columns: &[ColumnInfo]) -> Result<()> {
        if self.rows == 0 && self.format == ExportFormat::Csv {
            let names: Vec<String> = columns.iter().map(|c| csv_field(&c.name)).collect();
            writeln!(self.out, "{}", names.join(","))?;
        }
        Ok(())
    }

    pub fn sql_row(&mut self, columns: &[ColumnInfo], cells: &[Cell]) -> Result<()> {
        self.header(columns)?;
        match self.format {
            ExportFormat::Csv => {
                let fields: Vec<String> = cells
                    .iter()
                    .map(|cell| match cell {
                        Cell::Text(text) => csv_field(text),
                        Cell::Null | Cell::Missing => String::new(),
                    })
                    .collect();
                writeln!(self.out, "{}", fields.join(","))?;
            }
            ExportFormat::Json => {
                let object: serde_json::Map<String, serde_json::Value> = columns
                    .iter()
                    .zip(cells)
                    .filter(|(_, cell)| **cell != Cell::Missing)
                    .map(|(column, cell)| (column.name.clone(), json_value(column, cell)))
                    .collect();
                if self.rows > 0 {
                    write!(self.out, ",")?;
                }
                write!(self.out, "\n  {}", serde_json::to_string(&object)?)?;
            }
        }
        self.rows += 1;
        Ok(())
    }

    pub fn mongo_row(&mut self, columns: &[ColumnInfo], cells: &[Cell], document: Option<&Document>) -> Result<()> {
        match (self.format, document) {
            (ExportFormat::Json, Some(document)) => {
                if self.rows > 0 {
                    write!(self.out, ",")?;
                }
                let json = Bson::Document(document.clone()).into_relaxed_extjson();
                write!(self.out, "\n  {}", serde_json::to_string(&json)?)?;
                self.rows += 1;
                Ok(())
            }
            _ => self.sql_row(columns, cells),
        }
    }

    pub fn finish(mut self) -> Result<()> {
        if self.format == ExportFormat::Json {
            writeln!(self.out, "\n]")?;
        }
        self.out.flush()?;
        Ok(())
    }
}

/// Writes rows already loaded into a grid.
pub fn export_grid(grid: &Grid, format: ExportFormat, path: &Path) -> Result<usize> {
    let mut writer = ExportWriter::create(path, format)?;
    for (index, row) in grid.rows.iter().enumerate() {
        writer.mongo_row(&grid.columns, row, grid.docs.get(index))?;
    }
    if grid.rows.is_empty() && format == ExportFormat::Csv {
        writer.header(&grid.columns)?;
    }
    writer.finish()?;
    Ok(grid.rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mongo_shell_parsing() {
        let call = parse_shell(r#"db.users.find({age: {$gt: 30}, _id: ObjectId("64b7f0c2a1b2c3d4e5f60718")}).sort({age: -1}).limit(5);"#).unwrap();
        assert_eq!(call.collection.as_deref(), Some("users"));
        assert_eq!(call.method, "find");
        let filter = call.args[0].as_document().unwrap();
        assert!(matches!(filter.get("_id"), Some(Bson::ObjectId(_))));
        assert_eq!(call.chain.len(), 2);
        assert_eq!(call.chain[1].0, "limit");

        let call = parse_shell(r#"db.getCollection("my-coll").aggregate([{$match: {a: "x)"}}])"#).unwrap();
        assert_eq!(call.collection.as_deref(), Some("my-coll"));
        assert_eq!(call.method, "aggregate");

        let call = parse_shell("db.runCommand({ping: 1})").unwrap();
        assert_eq!(call.collection, None);
    }

    #[test]
    fn mongo_values() {
        assert_eq!(mongo_value_from_text("42", Some(&Bson::Int32(1))), Bson::Int32(42));
        assert_eq!(mongo_value_from_text("42", Some(&Bson::String("a".into()))), Bson::String("42".into()));
        assert_eq!(mongo_value_from_text("hello", None), Bson::String("hello".into()));
        assert!(matches!(
            mongo_value_from_text(r#"ISODate("2024-01-02T03:04:05Z")"#, None),
            Bson::DateTime(_)
        ));
        let id = mongo_value_from_text(r#"ObjectId("64b7f0c2a1b2c3d4e5f60718")"#, None);
        assert_eq!(bson_cell(Some(&id)), Cell::Text(r#"ObjectId("64b7f0c2a1b2c3d4e5f60718")"#.into()));
    }

    #[test]
    fn statements_and_inverses() {
        let update = Op::Update {
            key: vec![("id".into(), Cell::Text("5".into()))],
            row_id: None,
            set: vec![("id".into(), Cell::Text("6".into())), ("name".into(), Cell::Null)],
            old: vec![("id".into(), Cell::Text("5".into())), ("name".into(), Cell::Text("a".into()))],
        };
        let statement = build_statement(Dialect::MySql, "`db`.`t`", &update).unwrap();
        assert_eq!(statement.sql, "UPDATE `db`.`t` SET `id` = ?, `name` = NULL WHERE `id` = ?");
        assert_eq!(statement.params, vec![Some("6".into()), Some("5".into())]);
        let statement = build_statement(Dialect::Postgres, "\"s\".\"t\"", &update).unwrap();
        assert_eq!(statement.sql, "UPDATE \"s\".\"t\" SET \"id\" = E'6', \"name\" = NULL WHERE \"id\" = E'5'");

        let Some(Op::Update { key, set, .. }) = inverse_of(Dialect::MySql, &update, None, Vec::new()) else {
            panic!("no inverse");
        };
        assert_eq!(key, vec![("id".into(), Cell::Text("6".into()))]);
        assert_eq!(set[1], ("name".into(), Cell::Text("a".into())));

        let insert = Op::Insert {
            values: vec![("id".into(), Cell::Missing), ("name".into(), Cell::Text("x".into()))],
            key_columns: vec!["id".into()],
        };
        let statement = build_statement(Dialect::Postgres, "\"t\"", &insert).unwrap();
        assert_eq!(statement.sql, "INSERT INTO \"t\" (\"name\") VALUES (E'x') RETURNING \"id\"::text");
        let Some(Op::Delete { key, .. }) =
            inverse_of(Dialect::MySql, &insert, Some("17".into()), Vec::new())
        else {
            panic!("no inverse");
        };
        assert_eq!(key, vec![("id".into(), Cell::Text("17".into()))]);
        assert!(inverse_of(Dialect::Sqlite, &insert, Some("3".into()), Vec::new()).is_some());
    }

    #[test]
    fn csv_and_json_values() {
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        let int = ColumnInfo { name: "n".into(), type_name: "INT4".into(), is_key: false };
        assert_eq!(json_value(&int, &Cell::Text("5".into())), serde_json::json!(5));
        let text = ColumnInfo { name: "s".into(), type_name: "TEXT".into(), is_key: false };
        assert_eq!(json_value(&text, &Cell::Text("5".into())), serde_json::json!("5"));
    }
}
