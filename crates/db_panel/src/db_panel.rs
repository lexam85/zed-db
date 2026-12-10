//! Database panel: connections to MySQL, PostgreSQL, SQLite and MongoDB (optionally through
//! SSH tunnels), a schema tree, table browsing with cell editing, queries from the editor,
//! export to CSV/JSON and dumps.

mod config;
mod config_edit;
mod checker;
mod completion;
mod connection_form;
mod detect;
mod driver;
mod password_modal;
mod project_picker;
mod registry;
mod results;
mod sql_context;
mod sql_text;
mod tunnel;
#[cfg(test)]
mod live_tests;

use anyhow::Result;
use collections::HashSet;
use config::DbKind;
use db::kvp::KeyValueStore;
use driver::{ExportFormat, TableEntry, TableRef};
use editor::Editor;
use gpui::{
    Action, App, AsyncWindowContext, ClickEvent, Context, Entity, EventEmitter, FocusHandle,
    Focusable, Render, Subscription, UniformListScrollHandle, WeakEntity, Window, actions,
    uniform_list,
};
use registry::{ConnStatus, Registry, StatusKind};
use std::path::PathBuf;
use std::sync::Arc;
use ui::{
    ContextMenu, IconButton, Tab, IconName, IconSize, Label, LabelSize, ListItem, ListItemSpacing,
    Tooltip, prelude::*, right_click_menu,
};
use util::ResultExt as _;
use workspace::{
    OpenOptions, OpenVisible, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

actions!(
    db_panel,
    [
        /// Toggles focus on the database panel.
        ToggleFocus,
        /// Runs the SQL statement (or Mongo command) under the cursor or the selection.
        RunQuery,
        /// Opens databases.json with the connection list.
        EditConnections,
        /// Opens the form for a new database connection.
        AddConnection,
        /// Opens a query file for the active connection.
        NewQuery,
        /// Turns checking SQL against the database (in query files and code) on or off.
        ToggleQueryChecks,
        /// Opens the data of the table whose name is under the cursor.
        OpenTableUnderCursor,
        /// Chooses the database connection of the open project.
        SelectProjectDatabase,
    ]
);

const PANEL_KEY: &str = "DatabasePanel";
const POSITION_KEY: &str = "database_panel_position";

pub fn init(cx: &mut App) {
    // Tables and columns in completions of query files and SQL strings in code.
    cx.observe_new(|editor: &mut Editor, _window, cx| {
        if editor.mode().is_full() {
            completion::DbCompletionProvider::install(editor);
            checker::install(editor, cx);
        }
    })
    .detach();
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        // Projects can carry their own connections in `.zed/databases.json`.
        let project = workspace.project().clone();
        register_project_roots(&project, cx);
        cx.subscribe(&project, |_, project, event, cx| {
            if matches!(event, project::Event::WorktreeAdded(_)) {
                register_project_roots(&project, cx);
            }
        })
        .detach();
        workspace
            .register_action(|workspace, _: &ToggleFocus, window, cx| {
                workspace.toggle_panel_focus::<DbPanel>(window, cx);
            })
            .register_action(|workspace, _: &RunQuery, window, cx| {
                run_query_from_editor(workspace, window, cx);
            })
            .register_action(|_, _: &ToggleQueryChecks, _, cx| checker::toggle(cx))
            .register_action(|workspace, _: &SelectProjectDatabase, window, cx| {
                project_picker::open(workspace, false, window, cx);
            })
            .register_action(|workspace, _: &OpenTableUnderCursor, window, cx| {
                open_table_under_cursor(workspace, window, cx);
            })
            .register_action(|workspace, _: &AddConnection, window, cx| {
                connection_form::open(workspace, None, window, cx);
            })
            .register_action(|workspace, _: &EditConnections, window, cx| {
                open_config(workspace, window, cx);
            })
            .register_action(|workspace, _: &NewQuery, window, cx| {
                let active = Registry::global(cx).read(cx).active.clone();
                match active {
                    Some((name, database)) => {
                        open_query_file(workspace, &name, database.as_deref(), window, cx)
                    }
                    None => Registry::global(cx).update(cx, |registry, cx| {
                        registry.set_status(
                            "Select a connection in the Database panel first",
                            StatusKind::Error,
                            cx,
                        )
                    }),
                }
            });

        let workspace_handle = cx.entity().downgrade();
        cx.spawn_in(window, async move |_, cx| {
            let panel = DbPanel::load(workspace_handle.clone(), cx.clone()).await?;
            workspace_handle.update_in(cx, |workspace, window, cx| {
                workspace.add_panel(panel, window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    })
    .detach();
}

fn register_project_roots(project: &Entity<project::Project>, cx: &mut App) {
    let roots: Vec<PathBuf> = project
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
        .collect();
    Registry::global(cx).update(cx, |registry, cx| registry.add_project_roots(roots, cx));
}

/// Roots of the project open in `workspace`.
pub(crate) fn workspace_roots(workspace: &Workspace, cx: &App) -> Vec<PathBuf> {
    workspace
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
        .collect()
}

fn open_config(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let path = config::config_path();
    if let Err(error) = config::ensure_exists(&path) {
        log::error!("databases.json: {error:#}");
        return;
    }
    open_path(workspace, path, window, cx);
}

fn open_path(workspace: &mut Workspace, path: PathBuf, window: &mut Window, cx: &mut Context<Workspace>) {
    workspace
        .open_abs_path(
            path,
            OpenOptions {
                visible: Some(OpenVisible::None),
                ..Default::default()
            },
            window,
            cx,
        )
        .detach_and_log_err(cx);
}

fn open_query_file(
    workspace: &mut Workspace,
    name: &str,
    database: Option<&str>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let registry = Registry::global(cx);
    let kind = registry.read(cx).conn(name).map(|c| c.config.kind);
    let extension = if kind == Some(DbKind::Mongo) { "mongodb" } else { "sql" };
    let safe: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let path = config::queries_dir().join(format!("{safe}.{extension}"));
    if !path.exists() {
        let comment = if extension == "sql" { "--" } else { "//" };
        let target = match database {
            Some(database) => format!("{name}/{database}"),
            None => name.to_string(),
        };
        let example = if extension == "sql" {
            "select 1;"
        } else {
            "db.getCollectionNames  // e.g. db.collection.find({})"
        };
        let body = format!(
            "{comment} db: {target}\n{comment} Ctrl+Enter runs the statement under the cursor or the selection.\n\n{example}\n"
        );
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).log_err();
        }
        std::fs::write(&path, body).log_err();
    }
    open_path(workspace, path, window, cx);
}

/// Runs the statement under the cursor of the active editor and shows the result below it.
/// What the cursor of the active editor stands on.
struct EditorCursor {
    text: String,
    selected: String,
    offset: usize,
    abs_path: Option<PathBuf>,
    is_query_file: bool,
    is_mongo_file: bool,
    /// The SQL string literal of code under the cursor.
    code_sql: Option<String>,
    /// The identifier under the cursor, with its qualifier (`schema.table`).
    word: Option<String>,
}

fn editor_cursor(workspace: &Workspace, window: &mut Window, cx: &mut Context<Workspace>) -> Option<EditorCursor> {
    let editor = workspace.active_item_as::<Editor>(cx)?;
    Some(editor.update(cx, |editor, cx| {
        let snapshot = editor.snapshot(window, cx);
        let selection = editor.selections.newest_adjusted(&snapshot.display_snapshot);
        let multi = snapshot.buffer_snapshot();
        let selected: String = if selection.is_empty() {
            String::new()
        } else {
            multi.text_for_range(selection.start..selection.end).collect()
        };
        let offset = multi.point_to_offset(selection.head()).0;
        let text = multi.text();
        let buffer = editor.buffer().read(cx).as_singleton();
        let file = buffer.as_ref().and_then(|buffer| completion::buffer_file(buffer.read(cx), cx));
        let extension = file.as_ref().map(|(_, extension)| extension.as_str()).unwrap_or("");
        let is_query_file = file.is_none() || sql_context::is_query_file(extension);
        let code_sql = (!is_query_file)
            .then(|| buffer.as_ref())
            .flatten()
            .and_then(|buffer| completion::sql_at(&buffer.read(cx).snapshot(), offset, false))
            .map(|span| span.text);
        let word_char = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
        let word_start = text[..offset].rfind(|c: char| !word_char(c)).map_or(0, |i| i + 1);
        let word_end = text[offset..].find(|c: char| !word_char(c)).map_or(text.len(), |i| offset + i);
        let word = Some(text[word_start..word_end].trim_matches('.').to_string()).filter(|w| !w.is_empty());
        EditorCursor {
            selected,
            offset,
            abs_path: file.as_ref().map(|(path, _)| path.clone()),
            is_query_file,
            is_mongo_file: matches!(extension, "mongodb" | "js"),
            code_sql,
            word,
            text,
        }
    }))
}

/// The connection (and database) the active editor's SQL goes to.
fn editor_target(cursor: &EditorCursor, cx: &mut App) -> Option<(String, Option<String>)> {
    let registry = Registry::global(cx);
    let target = cursor
        .is_query_file
        .then(|| sql_text::header_target(&cursor.text))
        .flatten()
        .or_else(|| {
            let registry = registry.read(cx);
            match &cursor.abs_path {
                Some(path) => registry.connection_for_path(path).map(|name| (name, None)),
                None => registry.active.clone(),
            }
        });
    target
}

/// Runs the statement under the cursor of the active editor (in code: the SQL string under
/// the cursor) and shows the result below it.
fn run_query_from_editor(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(cursor) = editor_cursor(workspace, window, cx) else {
        return;
    };
    log::debug!(
        "db_panel: run query: query file {}, code SQL {:?}, path {:?}",
        cursor.is_query_file,
        cursor.code_sql,
        cursor.abs_path
    );
    if !cursor.is_query_file && cursor.selected.trim().is_empty() && cursor.code_sql.is_none() {
        return;
    }
    let Some((name, database)) = editor_target(&cursor, cx) else {
        project_picker::open(workspace, true, window, cx);
        return;
    };
    let registry = Registry::global(cx);
    let kind = registry.read(cx).conn(&name).map(|c| c.config.kind);
    let is_mongo = kind == Some(DbKind::Mongo) || cursor.is_mongo_file;
    let query = if !cursor.selected.trim().is_empty() {
        Some(cursor.selected.clone())
    } else if let Some(sql) = &cursor.code_sql {
        let dialect = match kind {
            Some(DbKind::Postgres) => Some(sql_text::Dialect::Postgres),
            Some(DbKind::Mysql) => Some(sql_text::Dialect::MySql),
            Some(DbKind::Sqlite) => Some(sql_text::Dialect::Sqlite),
            _ => None,
        };
        let has_params = dialect
            .is_some_and(|dialect| sql_context::normalize_placeholders(sql, dialect).as_deref() != Some(sql.as_str()));
        if has_params {
            open_code_query(workspace, &name, database.as_deref(), sql, window, cx);
            return;
        }
        Some(sql.clone())
    } else {
        sql_text::statement_at(&cursor.text, cursor.offset, is_mongo)
    };
    let Some(query) = query.filter(|q| !q.trim().is_empty()) else {
        return;
    };
    results::show_query(workspace, name, database, query, window, cx);
}

/// A query with parameters copied from code into a query file, to fill them in there.
fn open_code_query(
    workspace: &mut Workspace,
    name: &str,
    database: Option<&str>,
    sql: &str,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let safe: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let path = config::queries_dir().join(format!("{safe}-from-code.sql"));
    let target = match database {
        Some(database) => format!("{name}/{database}"),
        None => name.to_string(),
    };
    let mut body = std::fs::read_to_string(&path).unwrap_or_default();
    if body.trim().is_empty() {
        body = format!("-- db: {target}\n-- Queries from code: replace the parameters, then Ctrl+Enter.\n");
    }
    let sql = sql.trim().trim_end_matches(';');
    body.push_str(&format!("\n{sql};\n"));
    std::fs::create_dir_all(config::queries_dir()).log_err();
    std::fs::write(&path, body).log_err();
    open_path(workspace, path, window, cx);
    Registry::global(cx).update(cx, |registry, cx| {
        registry.set_status("The query has parameters: fill them in and run with Ctrl+Enter", StatusKind::Info, cx)
    });
}

/// Opens the data of the table named under the cursor.
fn open_table_under_cursor(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(cursor) = editor_cursor(workspace, window, cx) else {
        return;
    };
    let word = if cursor.selected.trim().is_empty() { cursor.word.clone() } else { Some(cursor.selected.trim().to_string()) };
    let Some(word) = word else {
        return;
    };
    let Some((name, _)) = editor_target(&cursor, cx) else {
        project_picker::open(workspace, false, window, cx);
        return;
    };
    let Some((schema, _)) = completion::schema_of(&name, cx) else {
        Registry::global(cx).update(cx, |registry, cx| {
            registry.set_status(format!("Loading the schema of {name}, try again in a moment"), StatusKind::Info, cx)
        });
        return;
    };
    let unquote = |part: &str| part.trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']').to_string();
    let (group, table) = match word.rsplit_once('.') {
        Some((group, table)) => (Some(unquote(group.rsplit('.').next().unwrap_or(group))), unquote(table)),
        None => (None, unquote(&word)),
    };
    let found = schema.tables.iter().find(|t| {
        t.table.name.eq_ignore_ascii_case(&table)
            && group.as_deref().is_none_or(|g| t.table.group.eq_ignore_ascii_case(g))
    });
    match found {
        Some(found) => results::open_table(workspace, name, found.table.clone(), window, cx),
        None => Registry::global(cx).update(cx, |registry, cx| {
            registry.set_status(format!("No table “{word}” in {name}"), StatusKind::Error, cx)
        }),
    }
}

// ---------------------------------------------------------------------------------------------
// Tree

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum NodeId {
    Connection(String),
    Group(String, String),
    Table(String, TableRef),
}

struct Entry {
    id: NodeId,
    depth: usize,
    kind: EntryKind,
}

enum EntryKind {
    Connection {
        name: String,
        kind: DbKind,
        summary: String,
        status: ConnStatus,
        in_project: bool,
    },
    Group {
        connection: String,
        name: String,
        count: usize,
    },
    Table {
        connection: String,
        entry: TableEntry,
    },
    Column {
        name: String,
        type_name: String,
        is_key: bool,
    },
    Info(String),
}

pub struct DbPanel {
    workspace: WeakEntity<Workspace>,
    registry: Entity<Registry>,
    focus_handle: FocusHandle,
    position: DockPosition,
    expanded: HashSet<NodeId>,
    selected: Option<NodeId>,
    scroll_handle: UniformListScrollHandle,
    /// Databases described by the project (`.env`, docker-compose, SQLite files).
    detected: Vec<detect::Detected>,
    detect_task: Option<gpui::Task<()>>,
    project: WeakEntity<project::Project>,
    _subscriptions: Vec<Subscription>,
}

impl DbPanel {
    async fn load(workspace: WeakEntity<Workspace>, mut cx: AsyncWindowContext) -> Result<Entity<Self>> {
        let kvp = cx.update(|_, cx| KeyValueStore::global(cx))?;
        let position = cx
            .background_spawn(async move { kvp.read_kvp(POSITION_KEY) })
            .await
            .ok()
            .flatten()
            .and_then(|value| match value.as_str() {
                "left" => Some(DockPosition::Left),
                "bottom" => Some(DockPosition::Bottom),
                "right" => Some(DockPosition::Right),
                _ => None,
            })
            .unwrap_or(DockPosition::Right);
        workspace.update_in(&mut cx, |workspace, _window, cx| {
            let project = workspace.project().clone();
            cx.new(|cx| {
                let registry = Registry::global(cx);
                let subscriptions = vec![
                    cx.observe(&registry, |_, _, cx| cx.notify()),
                    cx.subscribe(&project, |this: &mut Self, _, event, cx| {
                        if matches!(event, project::Event::WorktreeAdded(_)) {
                            this.detect(cx);
                        }
                    }),
                ];
                let mut this = Self {
                    workspace: workspace.weak_handle(),
                    registry,
                    focus_handle: cx.focus_handle(),
                    position,
                    expanded: HashSet::default(),
                    selected: None,
                    scroll_handle: UniformListScrollHandle::new(),
                    detected: Vec::new(),
                    detect_task: None,
                    project: project.downgrade(),
                    _subscriptions: subscriptions,
                };
                this.detect(cx);
                this
            })
        })
    }

    /// Roots of the project (read from the project, not the workspace, which may be mid-update).
    fn roots(&self, cx: &App) -> Vec<PathBuf> {
        self.project.upgrade().map_or_else(Vec::new, |project| {
            project
                .read(cx)
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                .collect()
        })
    }

    /// Looks for databases in the project's files, in the background.
    fn detect(&mut self, cx: &mut Context<Self>) {
        let roots = self.roots(cx);
        let found = cx.background_spawn(async move { roots.iter().flat_map(|root| detect::detect(root)).collect() });
        self.detect_task = Some(cx.spawn(async move |this, cx| {
            let found: Vec<detect::Detected> = found.await;
            this.update(cx, |this, cx| {
                this.detected = found;
                cx.notify();
            })
            .ok();
        }));
    }

    /// Detected databases that are not saved as connections yet.
    fn new_detected(&self, cx: &App) -> Vec<detect::Detected> {
        let registry = self.registry.read(cx);
        self.detected
            .iter()
            .filter(|found| {
                !registry
                    .connections
                    .iter()
                    .any(|state| detect::same_database(&found.config, &state.config))
            })
            .cloned()
            .collect()
    }

    fn render_detected(&self, detected: Vec<detect::Detected>, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .py_1()
            .child(
                h_flex()
                    .px_2()
                    .gap_1()
                    .child(Label::new("Found in Project").size(LabelSize::Small).color(Color::Muted))
                    .child(
                        div()
                            .id("db-detected-help")
                            .child(Icon::new(IconName::CircleHelp).size(IconSize::XSmall).color(Color::Muted))
                            .tooltip(Tooltip::text("From .env files, docker-compose services and SQLite files")),
                    ),
            )
            .children(detected.into_iter().enumerate().map(|(index, found)| {
                let workspace = self.workspace.clone();
                let kind = found.config.kind;
                let name = found.config.name.clone();
                let source = found.source.clone();
                ListItem::new(("db-detected", index))
                    .spacing(ListItemSpacing::Sparse)
                    .start_slot(Icon::new(IconName::Server).size(IconSize::Small).color(Color::Muted))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(Label::new(name).color(Color::Muted))
                            .child(Label::new(kind.label()).size(LabelSize::XSmall).color(Color::Muted)),
                    )
                    .tooltip(Tooltip::text(source))
                    .end_slot(
                        IconButton::new(("db-detected-add", index), IconName::Plus)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Add Connection…")),
                    )
                    .on_click(move |_, window, cx| {
                        let found = found.clone();
                        workspace
                            .update(cx, |workspace, cx| {
                                connection_form::open_prefilled(workspace, found.config, found.password, window, cx)
                            })
                            .log_err();
                    })
            }))
    }

    fn entries(&self, cx: &App) -> Vec<Entry> {
        let registry = self.registry.read(cx);
        let roots = self.roots(cx);
        let mut entries = Vec::new();
        for connection in &registry.connections {
            // Connections of projects open in other windows stay there.
            if connection.project.as_ref().is_some_and(|root| !roots.contains(root)) {
                continue;
            }
            let name = connection.config.name.clone();
            let id = NodeId::Connection(name.clone());
            let expanded = self.expanded.contains(&id);
            entries.push(Entry {
                id,
                depth: 0,
                kind: EntryKind::Connection {
                    name: name.clone(),
                    kind: connection.config.kind,
                    summary: connection.config.summary(),
                    status: connection.status(),
                    in_project: connection.project.is_some(),
                },
            });
            if !expanded {
                continue;
            }
            if let Some(error) = &connection.error {
                entries.push(Entry {
                    id: NodeId::Group(name, "__error".into()),
                    depth: 1,
                    kind: EntryKind::Info(error.clone()),
                });
                continue;
            }
            if connection.session.is_none() {
                continue;
            }
            // SQLite has a single schema: show its tables directly.
            let flat = connection.config.kind == DbKind::Sqlite;
            let mut groups: Vec<(&str, Vec<&TableEntry>)> = Vec::new();
            for table in &connection.tables {
                match groups.last_mut() {
                    Some((group, tables)) if *group == table.table.group => tables.push(table),
                    _ => groups.push((&table.table.group, vec![table])),
                }
            }
            for (group, tables) in groups {
                let depth = if flat { 1 } else { 2 };
                if !flat {
                    let group_id = NodeId::Group(name.clone(), group.to_string());
                    let open = self.expanded.contains(&group_id) || groups_single(connection);
                    entries.push(Entry {
                        id: group_id,
                        depth: 1,
                        kind: EntryKind::Group {
                            connection: name.clone(),
                            name: group.to_string(),
                            count: tables.iter().filter(|t| !t.table.name.is_empty()).count(),
                        },
                    });
                    if !open {
                        continue;
                    }
                }
                for table in tables {
                    if table.table.name.is_empty() {
                        continue;
                    }
                    let table_id = NodeId::Table(name.clone(), table.table.clone());
                    let open = self.expanded.contains(&table_id);
                    entries.push(Entry {
                        id: table_id,
                        depth,
                        kind: EntryKind::Table {
                            connection: name.clone(),
                            entry: table.clone(),
                        },
                    });
                    if open {
                        match connection.columns.get(&table.table) {
                            Some(columns) => {
                                for column in columns {
                                    entries.push(Entry {
                                        id: NodeId::Group(name.clone(), format!("{}.{}", table.table.name, column.name)),
                                        depth: depth + 1,
                                        kind: EntryKind::Column {
                                            name: column.name.clone(),
                                            type_name: column.type_name.clone(),
                                            is_key: column.is_key,
                                        },
                                    });
                                }
                            }
                            None => entries.push(Entry {
                                id: NodeId::Group(name.clone(), format!("{}.__loading", table.table.name)),
                                depth: depth + 1,
                                kind: EntryKind::Info("Loading…".into()),
                            }),
                        }
                    }
                }
            }
        }
        entries
    }

    fn toggle(&mut self, id: NodeId, cx: &mut Context<Self>) {
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
        }
        cx.notify();
    }

    fn click_connection(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let id = NodeId::Connection(name.clone());
        self.selected = Some(id.clone());
        self.registry.update(cx, |registry, cx| registry.set_active(&name, None, cx));
        if self.expanded.contains(&id) {
            self.expanded.remove(&id);
            cx.notify();
            return;
        }
        self.expanded.insert(id);
        self.connect(name, window, cx);
    }

    fn connect(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        let task = self.registry.update(cx, |registry, cx| registry.session(&name, None, cx));
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            if let Err(error) = task.await
                && error.downcast_ref::<driver::PasswordRequired>().is_some()
            {
                workspace.update_in(cx, |workspace, window, cx| {
                    password_modal::ask(workspace, name, window, cx);
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn open_table(&mut self, connection: String, table: TableRef, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(NodeId::Table(connection.clone(), table.clone()));
        self.registry.update(cx, |registry, cx| {
            registry.set_active(&connection, Some(table.group.clone()), cx)
        });
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                results::open_table(workspace, connection, table, window, cx);
            });
        }
    }

    fn toggle_table(&mut self, connection: String, table: TableRef, cx: &mut Context<Self>) {
        let id = NodeId::Table(connection.clone(), table.clone());
        if !self.expanded.contains(&id) {
            self.registry
                .update(cx, |registry, cx| registry.load_columns(&connection, &table, false, cx));
        }
        self.toggle(id, cx);
    }

    fn dump(&mut self, connection: String, group: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let registry = self.registry.read(cx);
        let Some(state) = registry.conn(&connection) else {
            return;
        };
        let tables: Vec<TableEntry> = state
            .tables
            .iter()
            .filter(|t| !t.table.name.is_empty())
            .filter(|t| group.as_ref().is_none_or(|g| &t.table.group == g))
            .cloned()
            .collect();
        let kind = state.config.kind;
        let base = group.unwrap_or_else(|| connection.clone());
        let extension = if kind == DbKind::Mongo { "json" } else { "sql" };
        let file_name = format!("{base}-dump.{extension}");
        let workspace = self.workspace.clone();
        results::save_and_run(
            workspace,
            file_name,
            window,
            cx,
            move |registry, path, cx| registry.dump(&connection, tables, path, cx),
        );
    }

    fn export_table(&mut self, connection: String, table: TableRef, format: ExportFormat, window: &mut Window, cx: &mut Context<Self>) {
        let file_name = format!("{}.{}", table.name, format.extension());
        results::save_and_run(
            self.workspace.clone(),
            file_name,
            window,
            cx,
            move |registry, path, cx| registry.export_table(&connection, table, String::new(), format, path, cx),
        );
    }

    fn render_entry(&self, index: usize, entry: &Entry, cx: &mut Context<Self>) -> AnyElement {
        let selected = self.selected.as_ref() == Some(&entry.id);
        let item = ListItem::new(("db-entry", index))
            .indent_level(entry.depth)
            .indent_step_size(px(12.))
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected);
        match &entry.kind {
            EntryKind::Connection { name, kind, summary, status, in_project } => {
                let in_project = *in_project;
                let (color, tooltip) = match status {
                    ConnStatus::Connected => (Color::Success, "Connected"),
                    ConnStatus::Connecting => (Color::Accent, "Connecting…"),
                    ConnStatus::Error => (Color::Error, "Error"),
                    ConnStatus::Idle => (Color::Muted, "Not connected"),
                };
                let open = self.expanded.contains(&entry.id);
                let click_name = name.clone();
                let menu_name = name.clone();
                let workspace = self.workspace.clone();
                let panel = cx.entity().downgrade();
                let summary = summary.clone();
                let label = name.to_string();
                let kind = *kind;
                let gear = {
                    let name = name.clone();
                    let workspace = workspace.clone();
                    IconButton::new(("db-conn-settings", index), IconName::Settings)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tooltip(Tooltip::text("Connection Settings"))
                        .on_click(move |_, window, cx| {
                            workspace
                                .update(cx, |workspace, cx| {
                                    connection_form::open(workspace, Some(name.clone()), window, cx)
                                })
                                .log_err();
                        })
                };
                right_click_menu(("db-conn-menu", index))
                    .trigger(move |_, _, _| {
                        item.toggle(open)
                            .end_slot(gear)
                            .start_slot(Icon::new(IconName::Server).size(IconSize::Small).color(color))
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(Label::new(label))
                                    .child(Label::new(kind.label()).size(LabelSize::XSmall).color(Color::Muted))
                                    .when(in_project, |this| {
                                        this.child(Label::new("project").size(LabelSize::XSmall).color(Color::Accent))
                                    }),
                            )
                            .tooltip(move |_, cx| Tooltip::with_meta(tooltip, None, summary.clone(), cx))
                            .on_click(move |_, window, cx| {
                                if let Some(panel) = panel.upgrade() {
                                    panel.update(cx, |panel, cx| panel.click_connection(click_name.clone(), window, cx));
                                }
                            })
                    })
                    .menu(move |window, cx| {
                        let name = menu_name.clone();
                        let workspace = workspace.clone();
                        ContextMenu::build(window, cx, move |menu, _, _| {
                            let registry_entry = |f: fn(&mut Registry, &str, &mut Context<Registry>)| {
                                let name = name.clone();
                                move |_: &mut Window, cx: &mut App| {
                                    Registry::global(cx).update(cx, |registry, cx| f(registry, &name, cx));
                                }
                            };
                            let new_query = {
                                let name = name.clone();
                                let workspace = workspace.clone();
                                move |window: &mut Window, cx: &mut App| {
                                    workspace
                                        .update(cx, |workspace, cx| open_query_file(workspace, &name, None, window, cx))
                                        .log_err();
                                }
                            };
                            let dump = {
                                let name = name.clone();
                                let workspace = workspace.clone();
                                move |window: &mut Window, cx: &mut App| {
                                    if let Some(panel) = workspace
                                        .upgrade()
                                        .and_then(|w| w.read(cx).panel::<DbPanel>(cx))
                                    {
                                        panel.update(cx, |panel, cx| panel.dump(name.clone(), None, window, cx));
                                    }
                                }
                            };
                            let forget = registry_entry(|registry, name, cx| registry.forget_password(name, cx));
                            let use_for_project = {
                                let name = name.clone();
                                let workspace = workspace.clone();
                                move |_: &mut Window, cx: &mut App| {
                                    let Some(root) = workspace
                                        .upgrade()
                                        .and_then(|w| workspace_roots(w.read(cx), cx).into_iter().next())
                                    else {
                                        return;
                                    };
                                    let result = config_edit::set_project_default(&root, &name);
                                    Registry::global(cx).update(cx, |registry, cx| match result {
                                        Ok(()) => {
                                            registry.reload(cx);
                                            registry.set_status(format!("The project uses {name}"), StatusKind::Info, cx);
                                        }
                                        Err(error) => registry.set_status(format!("{error:#}"), StatusKind::Error, cx),
                                    });
                                }
                            };
                            let edit = {
                                let name = name.clone();
                                let workspace = workspace.clone();
                                move |window: &mut Window, cx: &mut App| {
                                    workspace
                                        .update(cx, |workspace, cx| {
                                            connection_form::open(workspace, Some(name.clone()), window, cx)
                                        })
                                        .log_err();
                                }
                            };
                            menu.entry("New Query", None, new_query)
                                .entry("Use for This Project", None, use_for_project)
                                .entry("Refresh", None, registry_entry(|registry, name, cx| registry.refresh_tables(name, cx)))
                                .entry("Disconnect", None, registry_entry(|registry, name, cx| registry.disconnect(name, cx)))
                                .separator()
                                .entry("Dump Database…", None, dump)
                                .separator()
                                .entry("Edit…", None, edit)
                                .entry("Forget Password", None, forget)
                                .entry("Open databases.json", Some(EditConnections.boxed_clone()), |window, cx| {
                                    window.dispatch_action(EditConnections.boxed_clone(), cx)
                                })
                        })
                    })
                    .into_any_element()
            }
            EntryKind::Group { connection, name, count } => {
                let open = self.expanded.contains(&entry.id);
                let id = entry.id.clone();
                let panel = cx.entity().downgrade();
                let (menu_connection, menu_group) = (connection.clone(), name.clone());
                let active_connection = connection.clone();
                let active_group = name.clone();
                let label = name.clone();
                let count = *count;
                right_click_menu(("db-group-menu", index))
                    .trigger(move |_, _, _| {
                        item.toggle(open)
                            .start_slot(Icon::new(IconName::Folder).size(IconSize::Small).color(Color::Muted))
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .child(Label::new(label))
                                    .child(Label::new(count.to_string()).size(LabelSize::XSmall).color(Color::Muted)),
                            )
                            .on_click(move |_, _, cx| {
                                if let Some(panel) = panel.upgrade() {
                                    panel.update(cx, |panel, cx| {
                                        panel.selected = Some(id.clone());
                                        panel.registry.update(cx, |registry, cx| {
                                            registry.set_active(&active_connection, Some(active_group.clone()), cx)
                                        });
                                        panel.toggle(id.clone(), cx);
                                    });
                                }
                            })
                    })
                    .menu({
                        let panel = cx.entity().downgrade();
                        let workspace = self.workspace.clone();
                        move |window, cx| {
                            let panel = panel.clone();
                            let workspace = workspace.clone();
                            let (connection, group) = (menu_connection.clone(), menu_group.clone());
                            ContextMenu::build(window, cx, move |menu, _, _| {
                                let (c1, g1) = (connection.clone(), group.clone());
                                let (c2, g2) = (connection.clone(), group.clone());
                                menu.entry("New Query", None, move |window, cx| {
                                    workspace
                                        .update(cx, |workspace, cx| open_query_file(workspace, &c1, Some(&g1), window, cx))
                                        .log_err();
                                })
                                .entry("Dump…", None, move |window, cx| {
                                    if let Some(panel) = panel.upgrade() {
                                        panel.update(cx, |panel, cx| panel.dump(c2.clone(), Some(g2.clone()), window, cx));
                                    }
                                })
                            })
                        }
                    })
                    .into_any_element()
            }
            EntryKind::Table { connection, entry: table_entry } => {
                let open = self.expanded.contains(&entry.id);
                let panel = cx.entity().downgrade();
                let toggle_panel = panel.clone();
                let (connection_for_click, table_for_click) = (connection.clone(), table_entry.table.clone());
                let (connection_for_toggle, table_for_toggle) = (connection.clone(), table_entry.table.clone());
                let (menu_connection, menu_table) = (connection.clone(), table_entry.table.clone());
                let label = table_entry.table.name.clone();
                let is_view = table_entry.is_view;
                let is_mongo = self.registry.read(cx).conn(connection).map(|c| c.config.kind) == Some(DbKind::Mongo);
                right_click_menu(("db-table-menu", index))
                    .trigger(move |_, _, _| {
                        item.toggle(open)
                            .start_slot(
                                Icon::new(if is_view { IconName::Eye } else { IconName::Table })
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(Label::new(label))
                            .on_toggle(move |_, _, cx| {
                                if let Some(panel) = toggle_panel.upgrade() {
                                    panel.update(cx, |panel, cx| {
                                        panel.toggle_table(connection_for_toggle.clone(), table_for_toggle.clone(), cx)
                                    });
                                }
                            })
                            .on_click(move |_: &ClickEvent, window, cx| {
                                if let Some(panel) = panel.upgrade() {
                                    panel.update(cx, |panel, cx| {
                                        panel.open_table(connection_for_click.clone(), table_for_click.clone(), window, cx)
                                    });
                                }
                            })
                    })
                    .menu({
                        let panel = cx.entity().downgrade();
                        move |window, cx| {
                            let panel = panel.clone();
                            let (connection, table) = (menu_connection.clone(), menu_table.clone());
                            ContextMenu::build(window, cx, move |menu, _, _| {
                                let action = |f: fn(&mut DbPanel, String, TableRef, &mut Window, &mut Context<DbPanel>)| {
                                    let panel = panel.clone();
                                    let (connection, table) = (connection.clone(), table.clone());
                                    move |window: &mut Window, cx: &mut App| {
                                        if let Some(panel) = panel.upgrade() {
                                            panel.update(cx, |panel, cx| f(panel, connection.clone(), table.clone(), window, cx));
                                        }
                                    }
                                };
                                let name = table.name.clone();
                                menu.entry("Open", None, action(|panel, c, t, window, cx| panel.open_table(c, t, window, cx)))
                                    .separator()
                                    .entry("Export to CSV…", None, action(|panel, c, t, window, cx| panel.export_table(c, t, ExportFormat::Csv, window, cx)))
                                    .entry("Export to JSON…", None, action(|panel, c, t, window, cx| panel.export_table(c, t, ExportFormat::Json, window, cx)))
                                    .entry(if is_mongo { "Dump Collection…" } else { "Dump Table…" }, None, action(|panel, c, t, window, cx| {
                                        let kind = panel.registry.read(cx).conn(&c).map(|c| c.config.kind);
                                        let is_view = panel.registry.read(cx).conn(&c).and_then(|s| s.tables.iter().find(|e| e.table == t)).is_some_and(|e| e.is_view);
                                        let extension = if kind == Some(DbKind::Mongo) { "json" } else { "sql" };
                                        let file_name = format!("{}-dump.{extension}", t.name);
                                        let entry = TableEntry { table: t, is_view };
                                        results::save_and_run(panel.workspace.clone(), file_name, window, cx, move |registry, path, cx| {
                                            registry.dump(&c, vec![entry], path, cx)
                                        });
                                    }))
                                    .separator()
                                    .entry("Copy Name", None, move |_, cx| {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(name.clone()))
                                    })
                            })
                        }
                    })
                    .into_any_element()
            }
            EntryKind::Column { name, type_name, is_key } => item
                .start_slot(
                    Icon::new(if *is_key { IconName::Lock } else { IconName::Dash })
                        .size(IconSize::XSmall)
                        .color(if *is_key { Color::Warning } else { Color::Muted }),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .child(Label::new(name.clone()).size(LabelSize::Small))
                        .child(Label::new(type_name.clone()).size(LabelSize::XSmall).color(Color::Muted)),
                )
                .into_any_element(),
            EntryKind::Info(text) => item
                .child(Label::new(text.clone()).size(LabelSize::Small).color(Color::Muted))
                .into_any_element(),
        }
    }
}

fn groups_single(connection: &registry::ConnState) -> bool {
    let mut groups = connection.tables.iter().map(|t| &t.table.group);
    match groups.next() {
        Some(first) => groups.all(|g| g == first),
        None => false,
    }
}

impl Render for DbPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entries = Arc::new(self.entries(cx));
        let registry = self.registry.read(cx);
        let config_error = registry.config_error.clone();
        let status = registry.status.clone();
        let empty = registry.connections.is_empty();
        let count = entries.len();
        let detected = self.new_detected(cx);

        v_flex()
            .id("db-panel")
            .key_context("DbPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(
                h_flex()
                    .px_2()
                    .h(Tab::container_height(cx))
                    .flex_none()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .child(Label::new("Databases").size(LabelSize::Small).color(Color::Muted))
                    .child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                IconButton::new("db-new-query", IconName::FileCode)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("New Query"))
                                    .on_click(|_, window, cx| window.dispatch_action(NewQuery.boxed_clone(), cx)),
                            )
                            .child(
                                IconButton::new("db-refresh", IconName::RotateCw)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Refresh"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.registry.update(cx, |registry, cx| registry.refresh_all(cx));
                                        this.detect(cx);
                                    })),
                            )
                            .child(
                                IconButton::new("db-edit", IconName::Plus)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Add Connection"))
                                    .on_click(|_, window, cx| window.dispatch_action(AddConnection.boxed_clone(), cx)),
                            ),
                    ),
            )
            .when_some(config_error, |this, error| {
                this.child(
                    div()
                        .px_2()
                        .py_1()
                        .child(Label::new(error).size(LabelSize::Small).color(Color::Error)),
                )
            })
            .when(empty, |this| {
                this.child(
                    v_flex()
                        .p_3()
                        .gap_2()
                        .child(Label::new("No connections yet").color(Color::Muted))
                        .child(
                            Button::new("db-add-first", "Add Connection")
                                .start_icon(Icon::new(IconName::Plus))
                                .on_click(|_, window, cx| window.dispatch_action(AddConnection.boxed_clone(), cx)),
                        ),
                )
            })
            .child(
                uniform_list(
                    "db-tree",
                    count,
                    cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                        range
                            .filter_map(|index| {
                                let entry = entries.get(index)?;
                                Some(this.render_entry(index, entry, cx))
                            })
                            .collect()
                    }),
                )
                .flex_1()
                .track_scroll(&self.scroll_handle),
            )
            .when(!detected.is_empty(), |this| this.child(self.render_detected(detected, cx)))
            .when_some(status, |this, status| {
                let color = match status.kind {
                    StatusKind::Error => Color::Error,
                    StatusKind::Progress => Color::Accent,
                    StatusKind::Info => Color::Muted,
                };
                this.child(
                    h_flex()
                        .px_2()
                        .py_1()
                        .gap_1()
                        .border_t_1()
                        .border_color(cx.theme().colors().border)
                        .child(div().flex_1().child(Label::new(status.text).size(LabelSize::Small).color(color)))
                        .child(
                            IconButton::new("db-status-close", IconName::Close)
                                .icon_size(IconSize::XSmall)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.registry.update(cx, |registry, cx| registry.clear_status(cx));
                                })),
                        ),
                )
            })
    }
}

impl Focusable for DbPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for DbPanel {}

impl Panel for DbPanel {
    fn persistent_name() -> &'static str {
        "Database Panel"
    }

    fn panel_key() -> &'static str {
        PANEL_KEY
    }

    fn position(&self, _window: &Window, _cx: &App) -> DockPosition {
        self.position
    }

    fn position_is_valid(&self, _position: DockPosition) -> bool {
        true
    }

    fn set_position(&mut self, position: DockPosition, _window: &mut Window, cx: &mut Context<Self>) {
        self.position = position;
        let value = match position {
            DockPosition::Left => "left",
            DockPosition::Bottom => "bottom",
            DockPosition::Right => "right",
        };
        let kvp = KeyValueStore::global(cx);
        db::write_and_log(cx, move || async move {
            kvp.write_kvp(POSITION_KEY.to_string(), value.to_string()).await
        });
        cx.notify();
    }

    fn default_size(&self, _window: &Window, _cx: &App) -> Pixels {
        px(300.)
    }

    fn icon(&self, _window: &Window, _cx: &App) -> Option<IconName> {
        Some(IconName::Server)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Database")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        9
    }
}

/// Called by results views and the panel to show progress of a long job.
pub(crate) fn notify_done(workspace: &WeakEntity<Workspace>, path: PathBuf, cx: &mut AsyncWindowContext) {
    workspace
        .update_in(cx, |workspace, window, cx| open_path(workspace, path, window, cx))
        .log_err();
}
