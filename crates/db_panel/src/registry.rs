//! App-wide list of connections, their sessions and cached schemas.

use crate::config::{self, ConnectionConfig};
use crate::driver::{self, ColumnInfo, ExportFormat, PasswordRequired, Schema, Session, TableEntry, TableRef};
use anyhow::{Result, anyhow};
use collections::HashMap;
use futures::FutureExt as _;
use futures::future::Shared;
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Global, SharedString, Task};
use gpui_tokio::Tokio;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use util::ResultExt as _;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnStatus {
    Idle,
    Connecting,
    Connected,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    Info,
    Progress,
    Error,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub text: SharedString,
    pub kind: StatusKind,
}

type SessionTask = Shared<Task<Result<Arc<Session>, Arc<anyhow::Error>>>>;

pub struct ConnState {
    pub config: ConnectionConfig,
    pub session: Option<Arc<Session>>,
    pub error: Option<String>,
    pub tables: Vec<TableEntry>,
    pub columns: HashMap<TableRef, Vec<ColumnInfo>>,
    /// All tables with columns, for completion and query checks.
    pub schema: Option<Arc<Schema>>,
    /// Root of the project whose `.zed/databases.json` defines it; `None` for the global file.
    pub project: Option<PathBuf>,
    pending: Option<SessionTask>,
}

impl ConnState {
    fn new(config: ConnectionConfig) -> Self {
        Self {
            config,
            session: None,
            error: None,
            tables: Vec::new(),
            columns: HashMap::default(),
            schema: None,
            project: None,
            pending: None,
        }
    }

    pub fn status(&self) -> ConnStatus {
        if self.session.is_some() {
            ConnStatus::Connected
        } else if self.pending.is_some() {
            ConnStatus::Connecting
        } else if self.error.is_some() {
            ConnStatus::Error
        } else {
            ConnStatus::Idle
        }
    }
}

pub struct Registry {
    pub connections: Vec<ConnState>,
    pub config_error: Option<String>,
    pub status: Option<Status>,
    /// Connection (and Mongo database / schema) that queries without a `-- db:` header go to.
    pub active: Option<(String, Option<String>)>,
    config_mtimes: Vec<Option<SystemTime>>,
    project_roots: Vec<PathBuf>,
    project_defaults: HashMap<PathBuf, String>,
    /// Bumped whenever a schema is (re)loaded, so editors know to check queries again.
    pub schema_version: usize,
    _poll: Task<()>,
}

pub(crate) struct GlobalRegistry(pub(crate) Entity<Registry>);

impl Global for GlobalRegistry {}

impl Registry {
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<GlobalRegistry>() {
            return global.0.clone();
        }
        let registry = cx.new(Self::new);
        cx.set_global(GlobalRegistry(registry.clone()));
        registry
    }

    fn new(cx: &mut Context<Self>) -> Self {
        // databases.json is small: checking its mtime every two seconds is cheaper than a watcher.
        let poll = cx.spawn(async move |this, cx| {
            loop {
                if this.update(cx, |this, cx| this.reload_if_changed(cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(2)).await;
            }
        });
        Self {
            connections: Vec::new(),
            config_error: None,
            status: None,
            active: None,
            config_mtimes: Vec::new(),
            project_roots: Vec::new(),
            project_defaults: HashMap::default(),
            schema_version: 0,
            _poll: poll,
        }
    }

    /// The global file first, then one per project root.
    fn config_files(&self) -> Vec<(Option<PathBuf>, PathBuf)> {
        let mut files = vec![(None, config::config_path())];
        files.extend(
            self.project_roots
                .iter()
                .map(|root| (Some(root.clone()), config::project_config_path(root))),
        );
        files
    }

    fn reload_if_changed(&mut self, cx: &mut Context<Self>) {
        let mtimes: Vec<Option<SystemTime>> = self
            .config_files()
            .iter()
            .map(|(_, path)| std::fs::metadata(path).and_then(|m| m.modified()).ok())
            .collect();
        if mtimes != self.config_mtimes {
            self.config_mtimes = mtimes;
            self.reload(cx);
        }
    }

    /// Roots of projects open in some window; their `.zed/databases.json` joins the list.
    pub fn add_project_roots(&mut self, roots: impl IntoIterator<Item = PathBuf>, cx: &mut Context<Self>) {
        let mut added = false;
        for root in roots {
            if !self.project_roots.contains(&root) {
                self.project_roots.push(root);
                added = true;
            }
        }
        if added {
            self.reload_if_changed(cx);
        }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let mut loaded: Vec<(Option<PathBuf>, ConnectionConfig)> = Vec::new();
        let mut errors = Vec::new();
        self.project_defaults.clear();
        for (project, path) in self.config_files() {
            let file = match config::load_file(&path) {
                Ok(file) => file,
                Err(error) => {
                    errors.push(format!("{}: {error:#}", path.display()));
                    continue;
                }
            };
            if let (Some(root), Some(default)) = (&project, file.default) {
                self.project_defaults.insert(root.clone(), default);
            }
            for config in file.connections {
                if loaded.iter().any(|(_, other)| other.name == config.name) {
                    errors.push(format!("{}: duplicate name “{}”", path.display(), config.name));
                    continue;
                }
                loaded.push((project.clone(), config));
            }
        }
        let mut old: Vec<ConnState> = std::mem::take(&mut self.connections);
        self.connections = loaded
            .into_iter()
            .map(|(project, config)| {
                match old
                    .iter()
                    .position(|state| state.config == config && state.project == project)
                {
                    Some(index) => old.swap_remove(index),
                    None => {
                        let mut state = ConnState::new(config);
                        state.project = project;
                        state
                    }
                }
            })
            .collect();
        self.config_error = (!errors.is_empty()).then(|| errors.join("\n"));
        cx.notify();
    }

    /// The connection queries and code in `path` go to: the project's `"default"`, its only
    /// connection, or the one last picked in the panel.
    pub fn connection_for_path(&self, path: &std::path::Path) -> Option<String> {
        let root = self
            .project_roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.as_os_str().len());
        if let Some(root) = root {
            if let Some(default) = self.project_defaults.get(root)
                && self.conn(default).is_some()
            {
                return Some(default.clone());
            }
            let mut own = self.connections.iter().filter(|c| c.project.as_ref() == Some(root));
            if let (Some(only), None) = (own.next(), own.next()) {
                return Some(only.config.name.clone());
            }
        }
        self.active.as_ref().map(|(name, _)| name.clone())
    }

    pub fn conn(&self, name: &str) -> Option<&ConnState> {
        self.connections.iter().find(|c| c.config.name == name)
    }

    fn conn_mut(&mut self, name: &str) -> Option<&mut ConnState> {
        self.connections.iter_mut().find(|c| c.config.name == name)
    }

    pub fn set_active(&mut self, name: &str, group: Option<String>, cx: &mut Context<Self>) {
        self.active = Some((name.to_string(), group));
        cx.notify();
    }

    pub fn set_status(&mut self, text: impl Into<SharedString>, kind: StatusKind, cx: &mut Context<Self>) {
        self.status = Some(Status { text: text.into(), kind });
        cx.notify();
    }

    pub fn clear_status(&mut self, cx: &mut Context<Self>) {
        self.status = None;
        cx.notify();
    }

    /// The connected session, connecting first if needed. `password` is one the user just typed.
    pub fn session(&mut self, name: &str, password: Option<String>, cx: &mut Context<Self>) -> Task<Result<Arc<Session>>> {
        let Some(state) = self.conn_mut(name) else {
            return Task::ready(Err(anyhow!("no connection “{name}” in databases.json")));
        };
        if let Some(session) = &state.session {
            return Task::ready(Ok(session.clone()));
        }
        if password.is_none()
            && let Some(pending) = state.pending.clone()
        {
            return cx.background_spawn(async move { pending.await.map_err(|e| anyhow!("{e:#}")) });
        }
        state.error = None;
        let config = state.config.clone();
        let name = name.to_string();
        let pending_name = name.clone();
        let task = cx
            .spawn(async move |this, cx| {
                let typed = password.clone();
                let password = match password {
                    Some(password) => Some(password),
                    None => read_password(&config, cx).await,
                };
                let connect_config = config.clone();
                let result = Tokio::spawn_result(cx, async move { driver::connect(connect_config, password).await })
                    .await;
                let result = result.map(Arc::new);
                this.update(cx, |this, cx| {
                    let Some(state) = this.conn_mut(&name) else {
                        return;
                    };
                    state.pending = None;
                    match &result {
                        Ok(session) => {
                            state.session = Some(session.clone());
                            state.error = None;
                            if let Some(typed) = typed {
                                save_password(&config, typed, cx);
                            }
                            this.refresh_tables(&name, cx);
                        }
                        Err(error) if error.downcast_ref::<PasswordRequired>().is_some() => {
                            state.error = Some("password required".to_string());
                        }
                        Err(error) => state.error = Some(format!("{error:#}")),
                    }
                    cx.notify();
                })
                .ok();
                result.map_err(Arc::new)
            })
            .shared();
        if let Some(state) = self.conn_mut(&pending_name) {
            state.pending = Some(task.clone());
        }
        cx.notify();
        cx.background_spawn(async move {
            task.await.map_err(|error| match Arc::try_unwrap(error) {
                Ok(error) => error,
                Err(shared) => {
                    if let Some(required) = shared.downcast_ref::<PasswordRequired>() {
                        anyhow::Error::new(PasswordRequired(required.0.clone()))
                    } else {
                        anyhow!("{shared:#}")
                    }
                }
            })
        })
    }

    pub fn disconnect(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Some(state) = self.conn_mut(name) {
            state.session = None;
            state.pending = None;
            state.error = None;
            state.tables.clear();
            state.schema = None;
            state.columns.clear();
        }
        cx.notify();
    }

    pub fn forget_password(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(state) = self.conn(name) else {
            return;
        };
        let url = state.config.credentials_url();
        let delete = cx.delete_credentials(&url);
        cx.spawn(async move |this, cx| {
            delete.await.log_err();
            this.update(cx, |this, cx| this.set_status("Password removed from keychain", StatusKind::Info, cx))
                .ok();
        })
        .detach();
    }

    pub fn refresh_all(&mut self, cx: &mut Context<Self>) {
        self.reload(cx);
        let names: Vec<String> = self
            .connections
            .iter()
            .filter(|c| c.session.is_some())
            .map(|c| c.config.name.clone())
            .collect();
        for name in names {
            self.refresh_tables(&name, cx);
        }
    }

    pub fn refresh_tables(&mut self, name: &str, cx: &mut Context<Self>) {
        let Some(session) = self.conn(name).and_then(|c| c.session.clone()) else {
            return;
        };
        let name = name.to_string();
        let schema_session = session.clone();
        cx.spawn(async move |this, cx| {
            let result = Tokio::spawn_result(cx, async move { session.tables().await }).await;
            let loaded = result.is_ok();
            this.update(cx, |this, cx| {
                if let Some(state) = this.conn_mut(&name) {
                    match result {
                        Ok(tables) => {
                            state.tables = tables;
                            state.columns.clear();
                            state.error = None;
                        }
                        Err(error) => state.error = Some(format!("{error:#}")),
                    }
                }
                cx.notify();
            })
            .ok();
            if !loaded {
                return;
            }
            // Columns of every table, for completion and query checks.
            let schema = Tokio::spawn_result(cx, async move { schema_session.schema().await }).await;
            this.update(cx, |this, cx| {
                match schema {
                    Ok(schema) => {
                        if let Some(state) = this.conn_mut(&name) {
                            state.schema = Some(Arc::new(schema));
                        }
                        this.schema_version += 1;
                    }
                    Err(error) => log::warn!("db_panel: schema of {name}: {error:#}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn load_columns(&mut self, name: &str, table: &TableRef, force: bool, cx: &mut Context<Self>) {
        let Some(state) = self.conn(name) else {
            return;
        };
        if !force && state.columns.contains_key(table) {
            return;
        }
        let Some(session) = state.session.clone() else {
            return;
        };
        let (name, table) = (name.to_string(), table.clone());
        cx.spawn(async move |this, cx| {
            let lookup = table.clone();
            let result = Tokio::spawn_result(cx, async move { session.columns(&lookup).await }).await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(columns) => {
                        if let Some(state) = this.conn_mut(&name) {
                            state.columns.insert(table, columns);
                        }
                    }
                    Err(error) => this.set_status(format!("{error:#}"), StatusKind::Error, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn progress(&self, cx: &mut Context<Self>) -> (driver::Progress, Task<()>) {
        let (sender, mut receiver) = futures::channel::mpsc::unbounded::<String>();
        let task = cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while let Some(text) = receiver.next().await {
                this.update(cx, |this, cx| this.set_status(text, StatusKind::Progress, cx))
                    .ok();
            }
        });
        let progress: driver::Progress = Arc::new(move |text| {
            sender.unbounded_send(text).ok();
        });
        (progress, task)
    }

    pub fn dump(&mut self, name: &str, tables: Vec<TableEntry>, path: PathBuf, cx: &mut Context<Self>) -> Task<Result<String>> {
        let session = self.session(name, None, cx);
        let (progress, progress_task) = self.progress(cx);
        self.set_status(format!("Dumping {name}…"), StatusKind::Progress, cx);
        cx.spawn(async move |_, cx| {
            let session = session.await?;
            let rows = Tokio::spawn_result(cx, async move { session.dump(tables, &path, progress).await }).await;
            drop(progress_task);
            Ok(format!("Dump finished: {} rows", rows?))
        })
    }

    pub fn export_table(
        &mut self,
        name: &str,
        table: TableRef,
        filter: String,
        format: ExportFormat,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        let session = self.session(name, None, cx);
        let (progress, progress_task) = self.progress(cx);
        self.set_status(format!("Exporting {}…", table.name), StatusKind::Progress, cx);
        cx.spawn(async move |_, cx| {
            let session = session.await?;
            let rows = Tokio::spawn_result(cx, async move {
                session.export_table(&table, &filter, format, &path, progress).await
            })
            .await;
            drop(progress_task);
            Ok(format!("Exported {} rows", rows?))
        })
    }
}

impl Registry {
    /// Keychain password of a saved connection, for the connection form.
    pub fn stored_password(&self, config: &ConnectionConfig, cx: &mut Context<Self>) -> Task<Option<String>> {
        let config = config.clone();
        cx.spawn(async move |_, cx| read_password(&config, cx).await)
    }

    /// After the form saved `new` (renamed from `original`): moves or replaces the keychain
    /// password, then reloads the list. `password` is `None` to keep the stored one.
    pub fn connection_saved(
        &mut self,
        original: Option<&ConnectionConfig>,
        new: Option<&ConnectionConfig>,
        password: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let original = original.cloned();
        let new = new.cloned();
        cx.spawn(async move |this, cx| {
            let old_password = match &original {
                Some(original) => read_password(original, cx).await,
                None => None,
            };
            let renamed = match (&original, &new) {
                (Some(original), Some(new)) => original.credentials_url() != new.credentials_url(),
                (Some(_), None) => true,
                _ => false,
            };
            if let Some(original) = &original
                && (renamed || new.as_ref().is_some_and(|n| n.password.is_some()))
                && old_password.is_some()
            {
                let delete = cx.update(|cx| cx.delete_credentials(&original.credentials_url()));
                delete.await.log_err();
            }
            if let Some(new) = &new
                && new.password.is_none()
            {
                let password = password.or(if renamed { old_password } else { None });
                if let Some(password) = password {
                    let user = new.user.clone().unwrap_or_default();
                    let url = new.credentials_url();
                    let write = cx.update(|cx| cx.write_credentials(&url, &user, password.as_bytes()));
                    write.await.log_err();
                }
            }
            this.update(cx, |this, cx| {
                if let Some(original) = &original {
                    this.disconnect(&original.name, cx);
                    if this.active.as_ref().is_some_and(|(name, _)| *name == original.name) {
                        this.active = None;
                    }
                }
                this.reload(cx);
                let text = match &new {
                    Some(new) => format!("Saved {}", new.name),
                    None => "Connection deleted".to_string(),
                };
                this.set_status(text, StatusKind::Info, cx);
            })
            .ok();
        })
        .detach();
    }
}

// Passwords go straight to the system keychain (Secret Service on Linux), also in this
// "dev"-channel build, where Zed's own provider would keep them in a plain file.
async fn read_password(config: &ConnectionConfig, cx: &mut AsyncApp) -> Option<String> {
    let url = config.credentials_url();
    let read = cx.update(|cx| cx.read_credentials(&url));
    let (_, password) = read.await.log_err().flatten()?;
    String::from_utf8(password).ok()
}

fn save_password(config: &ConnectionConfig, password: String, cx: &mut Context<Registry>) {
    let url = config.credentials_url();
    let user = config.user.clone().unwrap_or_default();
    let write = cx.write_credentials(&url, &user, password.as_bytes());
    cx.background_spawn(async move {
        write.await.log_err();
    })
    .detach();
}
