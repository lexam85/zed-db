//! A tab with a table's rows or a query result: grid with resizable columns, cell editing,
//! apply / discard / undo, paging, filter, export and dump.

use crate::config::DbKind;
use crate::driver::{
    self, Cell, ExportFormat, Grid, Op, RowKey, TableEntry, TableRef, mongo_value_from_text,
};
use crate::registry::{Registry, StatusKind};
use anyhow::{Result, anyhow, bail};
use collections::{BTreeSet, HashMap};
use editor::{Editor, EditorEvent};
use gpui::{
    AbsoluteLength, AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle,
    Focusable, Render, SharedString, Subscription, Task, WeakEntity, Window,
};
use gpui_tokio::Tokio;
use mongodb::bson::{Bson, Document};
use std::path::PathBuf;
use std::sync::Arc;
use ui::{
    ColumnWidthConfig, ResizableColumnsState, Table, TableInteractionState, TableResizeBehavior,
    Tooltip, prelude::*,
};
use workspace::{
    SplitDirection, Workspace,
    item::{Item, ItemEvent},
};

const PAGE: usize = 200;

#[derive(Clone, Debug, PartialEq)]
enum Mode {
    Table(TableRef),
    Query {
        text: String,
        database: Option<String>,
    },
}

struct Editing {
    row: usize,
    column: usize,
    editor: Entity<Editor>,
    _subscription: Subscription,
}

pub struct ResultsView {
    workspace: WeakEntity<Workspace>,
    registry: Entity<Registry>,
    focus_handle: FocusHandle,
    connection: String,
    kind: DbKind,
    read_only: bool,
    mode: Mode,
    grid: Arc<Grid>,
    key: RowKey,
    loading: bool,
    error: Option<String>,
    info: Option<String>,
    filter: Entity<Editor>,
    offset: usize,
    edits: HashMap<(usize, usize), Cell>,
    deleted: BTreeSet<usize>,
    new_rows: Vec<Vec<Cell>>,
    selected: Option<(usize, usize)>,
    editing: Option<Editing>,
    undo: Option<Vec<Op>>,
    widths: Entity<ResizableColumnsState>,
    table_state: Entity<TableInteractionState>,
    task: Option<Task<()>>,
}

pub fn open_table(
    workspace: &mut Workspace,
    connection: String,
    table: TableRef,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let mode = Mode::Table(table);
    let existing = workspace
        .items_of_type::<ResultsView>(cx)
        .find(|view| {
            let view = view.read(cx);
            view.connection == connection && view.mode == mode
        });
    if let Some(view) = existing {
        workspace.activate_item(&view, true, true, window, cx);
        return;
    }
    let workspace_handle = cx.entity().downgrade();
    let view = cx.new(|cx| ResultsView::new(workspace_handle, connection, mode, window, cx));
    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
}

pub fn show_query(
    workspace: &mut Workspace,
    connection: String,
    database: Option<String>,
    query: String,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let mode = Mode::Query {
        text: query,
        database,
    };
    let existing = workspace
        .items_of_type::<ResultsView>(cx)
        .find(|view| {
            let view = view.read(cx);
            view.connection == connection && matches!(view.mode, Mode::Query { .. })
        });
    if let Some(view) = existing {
        view.update(cx, |view, cx| {
            view.mode = mode;
            view.load(cx);
        });
        workspace.activate_item(&view, true, false, window, cx);
        return;
    }
    let previous_focus = window.focused(cx);
    let workspace_handle = cx.entity().downgrade();
    let view = cx.new(|cx| ResultsView::new(workspace_handle, connection, mode, window, cx));
    workspace.split_item(SplitDirection::Down, Box::new(view), window, cx);
    if let Some(focus) = previous_focus {
        focus.focus(window, cx);
    }
}

fn downloads_dir() -> PathBuf {
    let downloads = paths::home_dir().join("Downloads");
    if downloads.is_dir() {
        downloads
    } else {
        paths::home_dir().clone()
    }
}

/// Asks where to save, runs the job, reports in the panel's status line and opens the file.
pub fn save_and_run(
    workspace: WeakEntity<Workspace>,
    file_name: String,
    window: &mut Window,
    cx: &mut App,
    job: impl FnOnce(&mut Registry, PathBuf, &mut Context<Registry>) -> Task<Result<String>> + 'static,
) {
    let receiver = cx.prompt_for_new_path(&downloads_dir(), Some(&file_name));
    let registry = Registry::global(cx);
    window
        .spawn(cx, async move |cx| {
            let Ok(Ok(Some(path))) = receiver.await else {
                return;
            };
            let task = registry.update(cx, |registry, cx| job(registry, path.clone(), cx));
            let result = task.await;
            let ok = result.is_ok();
            registry.update(cx, |registry, cx| match result {
                Ok(message) => registry.set_status(
                    format!("{message} → {}", path.display()),
                    StatusKind::Info,
                    cx,
                ),
                Err(error) => registry.set_status(format!("{error:#}"), StatusKind::Error, cx),
            });
            if ok {
                crate::notify_done(&workspace, path, cx);
            }
        })
        .detach();
}

impl ResultsView {
    fn new(
        workspace: WeakEntity<Workspace>,
        connection: String,
        mode: Mode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let registry = Registry::global(cx);
        let config = registry.read(cx).conn(&connection).map(|c| c.config.clone());
        let kind = config.as_ref().map_or(DbKind::Postgres, |c| c.kind);
        let filter = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(
                if kind == DbKind::Mongo {
                    "Filter, e.g. { age: { $gt: 30 } }"
                } else {
                    "WHERE …, e.g. id > 100 AND name LIKE 'a%'"
                },
                window,
                cx,
            );
            editor
        });
        let table_state = cx.new(|cx| {
            TableInteractionState::new(cx)
                .with_custom_scrollbar(ui::Scrollbars::for_settings::<editor::EditorSettingsScrollbarProxy>())
        });
        let widths = cx.new(|_| {
            ResizableColumnsState::new(1, vec![AbsoluteLength::Pixels(px(48.))], vec![TableResizeBehavior::None])
        });
        let mut this = Self {
            workspace,
            registry,
            focus_handle: cx.focus_handle(),
            connection,
            kind,
            read_only: config.is_some_and(|c| c.read_only),
            mode,
            grid: Arc::new(Grid::default()),
            key: RowKey::None,
            loading: false,
            error: None,
            info: None,
            filter,
            offset: 0,
            edits: HashMap::default(),
            deleted: BTreeSet::default(),
            new_rows: Vec::new(),
            selected: None,
            editing: None,
            undo: None,
            widths,
            table_state,
            task: None,
        };
        this.load(cx);
        this
    }

    fn pending_count(&self) -> usize {
        let edited_rows: BTreeSet<usize> = self
            .edits
            .keys()
            .map(|(row, _)| *row)
            .filter(|row| !self.deleted.contains(row))
            .collect();
        edited_rows.len() + self.deleted.len() + self.new_rows.len()
    }

    fn editable(&self) -> bool {
        matches!(self.mode, Mode::Table(_))
            && self.key != RowKey::None
            && !self.read_only
            && !self.loading
    }

    fn row_count(&self) -> usize {
        self.grid.rows.len() + self.new_rows.len()
    }

    fn cell(&self, row: usize, column: usize) -> Cell {
        let existing = self.grid.rows.len();
        if row < existing {
            self.edits
                .get(&(row, column))
                .cloned()
                .unwrap_or_else(|| self.grid.rows[row].get(column).cloned().unwrap_or(Cell::Missing))
        } else {
            self.new_rows
                .get(row - existing)
                .and_then(|r| r.get(column).cloned())
                .unwrap_or(Cell::Missing)
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.error = None;
        self.editing = None;
        cx.notify();
        let session = self
            .registry
            .update(cx, |registry, cx| registry.session(&self.connection, None, cx));
        let mode = self.mode.clone();
        let filter = self.filter.read(cx).text(cx);
        let offset = self.offset;
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let session = session.await?;
                Tokio::spawn_result(cx, async move {
                    match mode {
                        Mode::Table(table) => session.browse(&table, &filter, offset, PAGE).await,
                        Mode::Query { text, database } => session
                            .run_query(&text, database.as_deref())
                            .await
                            .map(|grid| (grid, RowKey::None)),
                    }
                })
                .await
            }
            .await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok((grid, key)) => {
                        this.info = grid.message.clone();
                        this.grid = Arc::new(grid);
                        this.key = key;
                        this.edits.clear();
                        this.deleted.clear();
                        this.new_rows.clear();
                        this.selected = None;
                        this.sync_widths(cx);
                    }
                    Err(error) => this.error = Some(format!("{error:#}")),
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn sync_widths(&mut self, cx: &mut Context<Self>) {
        let columns = &self.grid.columns;
        let mut widths = vec![AbsoluteLength::Pixels(px(48.))];
        let mut behaviors = vec![TableResizeBehavior::None];
        for (index, column) in columns.iter().enumerate() {
            let longest = self
                .grid
                .rows
                .iter()
                .take(50)
                .filter_map(|row| row.get(index))
                .map(|cell| cell.text().map_or(4, |t| t.chars().take(60).count()))
                .max()
                .unwrap_or(0)
                .max(column.name.chars().count() + 2);
            let width = (longest as f32 * 7.5 + 24.).clamp(70., 380.);
            widths.push(AbsoluteLength::Pixels(px(width)));
            behaviors.push(TableResizeBehavior::Resizable);
        }
        let cols = widths.len();
        self.widths.update(cx, |state, _| {
            *state = ResizableColumnsState::new(cols, widths, behaviors);
        });
    }

    fn column_editable(&self, row: usize, column: usize) -> bool {
        let is_new = row >= self.grid.rows.len();
        !(self.kind == DbKind::Mongo
            && !is_new
            && self.grid.columns.get(column).is_some_and(|c| c.name == "_id"))
    }

    fn start_edit(&mut self, row: usize, column: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editable() {
            self.info = Some(self.read_only_reason().to_string());
            cx.notify();
            return;
        }
        if self.deleted.contains(&row) || !self.column_editable(row, column) {
            return;
        }
        let text = self.cell(row, column).text().unwrap_or_default().to_string();
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(text, window, cx);
            editor.select_all(&editor::actions::SelectAll, window, cx);
            editor
        });
        let subscription = cx.subscribe_in(&editor, window, |this, _, event: &EditorEvent, window, cx| {
            if matches!(event, EditorEvent::Blurred) {
                this.commit_edit(window, cx);
            }
        });
        editor.focus_handle(cx).focus(window, cx);
        self.editing = Some(Editing {
            row,
            column,
            editor,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn commit_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.editing.take() else {
            return;
        };
        let text = editing.editor.read(cx).text(cx);
        let current = self.cell(editing.row, editing.column);
        let unchanged = match &current {
            Cell::Text(old) => *old == text,
            Cell::Null | Cell::Missing => text.is_empty(),
        };
        if !unchanged {
            self.set_cell(editing.row, editing.column, Cell::Text(text));
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            self.focus_handle.focus(window, cx);
            cx.notify();
        }
    }

    fn set_cell(&mut self, row: usize, column: usize, value: Cell) {
        let existing = self.grid.rows.len();
        if row < existing {
            if self.grid.rows[row].get(column) == Some(&value) {
                self.edits.remove(&(row, column));
            } else {
                self.edits.insert((row, column), value);
            }
        } else if let Some(cells) = self.new_rows.get_mut(row - existing)
            && let Some(cell) = cells.get_mut(column)
        {
            *cell = value;
        }
    }

    fn read_only_reason(&self) -> &'static str {
        match (&self.mode, &self.key) {
            (Mode::Query { .. }, _) => "Query results are read-only: open the table to edit",
            _ if self.read_only => "Connection is read-only",
            (_, RowKey::None) => "Read-only: table has no primary key",
            _ => "",
        }
    }

    fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editable() {
            return;
        }
        self.new_rows.push(vec![Cell::Missing; self.grid.columns.len()]);
        let row = self.row_count() - 1;
        let column = if self.kind == DbKind::Mongo && self.grid.columns.len() > 1 { 1 } else { 0 };
        self.selected = Some((row, column));
        self.table_state.update(cx, |state, _| {
            let mut offset = state.scroll_offset();
            offset.y = px(-1_000_000.);
            state.set_scroll_offset(offset);
        });
        self.start_edit(row, column, window, cx);
    }

    fn delete_row(&mut self, cx: &mut Context<Self>) {
        let Some((row, _)) = self.selected else {
            return;
        };
        if !self.editable() {
            return;
        }
        let existing = self.grid.rows.len();
        if row >= existing {
            if row - existing < self.new_rows.len() {
                self.new_rows.remove(row - existing);
            }
            self.selected = None;
        } else if !self.deleted.remove(&row) {
            self.deleted.insert(row);
        }
        cx.notify();
    }

    fn set_null(&mut self, cx: &mut Context<Self>) {
        if let Some((row, column)) = self.selected
            && self.editable()
            && self.column_editable(row, column)
        {
            self.set_cell(row, column, Cell::Null);
            cx.notify();
        }
    }

    fn discard(&mut self, cx: &mut Context<Self>) {
        self.edits.clear();
        self.deleted.clear();
        self.new_rows.clear();
        self.editing = None;
        self.error = None;
        self.info = Some("Changes discarded".to_string());
        cx.notify();
    }

    fn build_ops(&self) -> Result<Vec<Op>> {
        let columns = &self.grid.columns;
        let mut rows: BTreeSet<usize> = self.edits.keys().map(|(row, _)| *row).collect();
        rows.retain(|row| !self.deleted.contains(row));
        let mut ops = Vec::new();

        if self.kind == DbKind::Mongo {
            let id_of = |row: usize| -> Result<Bson> {
                self.grid
                    .docs
                    .get(row)
                    .and_then(|doc| doc.get("_id").cloned())
                    .ok_or_else(|| anyhow!("document has no _id"))
            };
            for row in rows {
                let original = &self.grid.docs[row];
                let (mut set, mut unset) = (Document::new(), Vec::new());
                let (mut old_set, mut old_unset) = (Document::new(), Vec::new());
                for (column, info) in columns.iter().enumerate() {
                    let Some(value) = self.edits.get(&(row, column)) else {
                        continue;
                    };
                    let previous = original.get(&info.name);
                    match value {
                        Cell::Missing => unset.push(info.name.clone()),
                        Cell::Null => {
                            set.insert(info.name.clone(), Bson::Null);
                        }
                        Cell::Text(text) => {
                            set.insert(info.name.clone(), mongo_value_from_text(text, previous));
                        }
                    }
                    match previous {
                        Some(previous) => {
                            old_set.insert(info.name.clone(), previous.clone());
                        }
                        None => old_unset.push(info.name.clone()),
                    }
                }
                ops.push(Op::MongoUpdate {
                    id: id_of(row)?,
                    set,
                    unset,
                    old_set,
                    old_unset,
                });
            }
            for &row in &self.deleted {
                ops.push(Op::MongoDelete {
                    id: id_of(row)?,
                    old: self.grid.docs.get(row).cloned(),
                });
            }
            for cells in &self.new_rows {
                let mut doc = Document::new();
                for (info, cell) in columns.iter().zip(cells) {
                    match cell {
                        Cell::Missing => {}
                        Cell::Null => {
                            doc.insert(info.name.clone(), Bson::Null);
                        }
                        Cell::Text(text) => {
                            doc.insert(info.name.clone(), mongo_value_from_text(text, None));
                        }
                    }
                }
                ops.push(Op::MongoInsert { doc });
            }
            return Ok(ops);
        }

        let key_indices: Vec<usize> = match &self.key {
            RowKey::Columns(indices) => indices.clone(),
            RowKey::RowId => Vec::new(),
            _ => bail!("{}", self.read_only_reason()),
        };
        let key_columns: Vec<String> = key_indices.iter().map(|&i| columns[i].name.clone()).collect();
        let key_of = |row: usize| -> Vec<(String, Cell)> {
            key_indices
                .iter()
                .map(|&i| (columns[i].name.clone(), self.grid.rows[row][i].clone()))
                .collect()
        };
        let row_id_of = |row: usize| -> Option<String> {
            (self.key == RowKey::RowId)
                .then(|| self.grid.row_ids.get(row).cloned().flatten())
                .flatten()
        };
        let named = |cells: &[Cell]| -> Vec<(String, Cell)> {
            columns
                .iter()
                .zip(cells)
                .map(|(info, cell)| (info.name.clone(), cell.clone()))
                .collect()
        };
        for row in rows {
            let mut set = Vec::new();
            let mut old = Vec::new();
            for (column, info) in columns.iter().enumerate() {
                if let Some(value) = self.edits.get(&(row, column)) {
                    set.push((info.name.clone(), value.clone()));
                    old.push((info.name.clone(), self.grid.rows[row][column].clone()));
                }
            }
            ops.push(Op::Update {
                key: key_of(row),
                row_id: row_id_of(row),
                set,
                old,
            });
        }
        for &row in &self.deleted {
            ops.push(Op::Delete {
                key: key_of(row),
                row_id: row_id_of(row),
                old_row: named(&self.grid.rows[row]),
                key_columns: key_columns.clone(),
            });
        }
        for cells in &self.new_rows {
            ops.push(Op::Insert {
                values: named(cells),
                key_columns: key_columns.clone(),
            });
        }
        Ok(ops)
    }

    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_edit(window, cx);
        let ops = match self.build_ops() {
            Ok(ops) if ops.is_empty() => return,
            Ok(ops) => ops,
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        let count = self.pending_count();
        self.run_ops(ops, false, count, cx);
    }

    fn undo_applied(&mut self, cx: &mut Context<Self>) {
        if let Some(ops) = self.undo.take() {
            let count = ops.len();
            self.run_ops(ops, true, count, cx);
        }
    }

    fn run_ops(&mut self, ops: Vec<Op>, is_undo: bool, count: usize, cx: &mut Context<Self>) {
        let Mode::Table(table) = self.mode.clone() else {
            return;
        };
        self.loading = true;
        self.error = None;
        cx.notify();
        let session = self
            .registry
            .update(cx, |registry, cx| registry.session(&self.connection, None, cx));
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = async {
                let session = session.await?;
                Tokio::spawn_result(cx, async move { session.apply(&table, ops).await }).await
            }
            .await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok(undo) => {
                        if is_undo {
                            this.undo = None;
                            this.info = Some("Changes reverted".to_string());
                        } else {
                            this.info = Some(match &undo {
                                Some(_) => format!("Applied {count} changes"),
                                None => format!(
                                    "Applied {count} changes (no undo: rows have no key)"
                                ),
                            });
                            this.undo = undo;
                        }
                        let info = this.info.clone();
                        this.load(cx);
                        this.info = info;
                    }
                    Err(error) => {
                        this.error = Some(format!(
                            "{}: {error:#}",
                            if is_undo { "Revert failed" } else { "Apply failed" }
                        ));
                        if is_undo {
                            this.undo = None;
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn export(&mut self, format: ExportFormat, window: &mut Window, cx: &mut Context<Self>) {
        let connection = self.connection.clone();
        match self.mode.clone() {
            Mode::Table(table) => {
                let filter = self.filter.read(cx).text(cx);
                let file_name = format!("{}.{}", table.name, format.extension());
                save_and_run(self.workspace.clone(), file_name, window, cx, move |registry, path, cx| {
                    registry.export_table(&connection, table, filter, format, path, cx)
                });
            }
            Mode::Query { .. } => {
                let grid = self.grid.clone();
                let file_name = format!("{connection}-result.{}", format.extension());
                save_and_run(self.workspace.clone(), file_name, window, cx, move |_, path, cx| {
                    cx.background_spawn(async move {
                        let rows = driver::export_grid(&grid, format, &path)?;
                        Ok(format!("Exported {rows} rows"))
                    })
                });
            }
        }
    }

    fn dump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Mode::Table(table) = self.mode.clone() else {
            return;
        };
        let connection = self.connection.clone();
        let is_view = self
            .registry
            .read(cx)
            .conn(&connection)
            .and_then(|c| c.tables.iter().find(|e| e.table == table))
            .is_some_and(|e| e.is_view);
        let extension = if self.kind == DbKind::Mongo { "json" } else { "sql" };
        let file_name = format!("{}-dump.{extension}", table.name);
        save_and_run(self.workspace.clone(), file_name, window, cx, move |registry, path, cx| {
            registry.dump(&connection, vec![TableEntry { table, is_view }], path, cx)
        });
    }

    fn page(&mut self, forward: bool, cx: &mut Context<Self>) {
        if forward {
            self.offset += PAGE;
        } else {
            self.offset = self.offset.saturating_sub(PAGE);
        }
        self.load(cx);
    }

    // -----------------------------------------------------------------------------------------
    // Rendering

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let editable = self.editable();
        let pending = self.pending_count();
        let is_table = matches!(self.mode, Mode::Table(_));
        let rows = self.grid.rows.len();
        h_flex()
            .flex_wrap()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .when(is_table, |this| {
                this.child(
                    div()
                        .key_context("DbFilter")
                        .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| {
                            this.offset = 0;
                            this.load(cx);
                        }))
                        .flex_1()
                        .min_w(rems(12.))
                        .max_w(rems(26.))
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(self.filter.clone()),
                )
            })
            .when_some(
                match &self.mode {
                    Mode::Query { text, .. } => Some(text.clone()),
                    _ => None,
                },
                |this, text| {
                    let first_line: String = text.lines().next().unwrap_or_default().chars().take(80).collect();
                    this.child(
                        div()
                            .max_w(rems(30.))
                            .overflow_hidden()
                            .child(Label::new(first_line).size(LabelSize::Small).color(Color::Muted)),
                    )
                },
            )
            .child(
                IconButton::new("db-reload", IconName::RotateCw)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text(if is_table { "Reload" } else { "Run Again" }))
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            )
            .when(is_table, |this| {
                this.child(
                    IconButton::new("db-prev", IconName::ChevronLeft)
                        .icon_size(IconSize::Small)
                        .disabled(self.offset == 0)
                        .tooltip(Tooltip::text("Previous Page"))
                        .on_click(cx.listener(|this, _, _, cx| this.page(false, cx))),
                )
                .child(
                    Label::new(if rows == 0 {
                        "no rows".to_string()
                    } else {
                        format!("{}–{}", self.offset + 1, self.offset + rows)
                    })
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .child(
                    IconButton::new("db-next", IconName::ChevronRight)
                        .icon_size(IconSize::Small)
                        .disabled(rows < PAGE)
                        .tooltip(Tooltip::text("Next Page"))
                        .on_click(cx.listener(|this, _, _, cx| this.page(true, cx))),
                )
            })
            .when(editable, |this| {
                this.child(div().w_px().h_4().mx_1().bg(cx.theme().colors().border))
                    .child(
                        IconButton::new("db-add-row", IconName::Plus)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Add Row"))
                            .on_click(cx.listener(|this, _, window, cx| this.add_row(window, cx))),
                    )
                    .child(
                        IconButton::new("db-delete-row", IconName::Trash)
                            .icon_size(IconSize::Small)
                            .disabled(self.selected.is_none())
                            .tooltip(Tooltip::text("Delete Row (click again to undo)"))
                            .on_click(cx.listener(|this, _, _, cx| this.delete_row(cx))),
                    )
                    .child(
                        Button::new("db-null", "NULL")
                            .label_size(LabelSize::Small)
                            .disabled(self.selected.is_none())
                            .tooltip(Tooltip::text("Set Cell to NULL"))
                            .on_click(cx.listener(|this, _, _, cx| this.set_null(cx))),
                    )
                    .child(
                        Button::new(
                            "db-apply",
                            if pending > 0 { format!("Apply ({pending})") } else { "Apply".to_string() },
                        )
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Filled)
                        .disabled(pending == 0 || self.loading)
                        .start_icon(Icon::new(IconName::Check))
                        .tooltip(Tooltip::text("Write changes in one transaction"))
                        .on_click(cx.listener(|this, _, window, cx| this.apply(window, cx))),
                    )
                    .child(
                        Button::new("db-discard", "Discard")
                            .label_size(LabelSize::Small)
                            .disabled(pending == 0)
                            .start_icon(Icon::new(IconName::Close))
                            .tooltip(Tooltip::text("Discard unsaved changes"))
                            .on_click(cx.listener(|this, _, _, cx| this.discard(cx))),
                    )
            })
            .when(self.undo.is_some(), |this| {
                this.child(
                    Button::new("db-undo", "Undo Apply")
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(IconName::Undo))
                        .disabled(self.loading)
                        .tooltip(Tooltip::text("Revert the last applied changes in the database"))
                        .on_click(cx.listener(|this, _, _, cx| this.undo_applied(cx))),
                )
            })
            .child(div().flex_1())
            .child(
                Button::new("db-csv", "CSV")
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(IconName::Download))
                    .tooltip(Tooltip::text(if is_table { "Export table (filtered) to CSV" } else { "Export results to CSV" }))
                    .on_click(cx.listener(|this, _, window, cx| this.export(ExportFormat::Csv, window, cx))),
            )
            .child(
                Button::new("db-json", "JSON")
                    .label_size(LabelSize::Small)
                    .start_icon(Icon::new(IconName::Download))
                    .tooltip(Tooltip::text(if is_table { "Export table (filtered) to JSON" } else { "Export results to JSON" }))
                    .on_click(cx.listener(|this, _, window, cx| this.export(ExportFormat::Json, window, cx))),
            )
            .when(is_table, |this| {
                this.child(
                    Button::new("db-dump", "Dump")
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(IconName::Archive))
                        .tooltip(Tooltip::text(if self.kind == DbKind::Mongo {
                            "Dump collection to JSON"
                        } else {
                            "Dump table: CREATE + INSERT"
                        }))
                        .on_click(cx.listener(|this, _, window, cx| this.dump(window, cx))),
                )
            })
    }

    fn render_row(&self, row: usize, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let colors = cx.theme().colors();
        let status = cx.theme().status();
        let existing = self.grid.rows.len();
        let is_new = row >= existing;
        let is_deleted = self.deleted.contains(&row);
        let row_bg = if is_deleted {
            Some(status.deleted_background)
        } else if is_new {
            Some(status.created_background)
        } else {
            None
        };
        let mut cells = Vec::with_capacity(self.grid.columns.len() + 1);
        cells.push(
            div()
                .w_full()
                .h_6()
                .flex()
                .items_center()
                .px_1()
                .when_some(row_bg, |this, bg| this.bg(bg))
                .child(
                    Label::new(if is_new { "+".to_string() } else { (self.offset + row + 1).to_string() })
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
                .into_any_element(),
        );
        let columns = self.grid.columns.len();
        for column in 0..columns {
            let value = self.cell(row, column);
            let modified = !is_new && self.edits.contains_key(&(row, column));
            let selected = self.selected == Some((row, column));
            let editing = self
                .editing
                .as_ref()
                .filter(|e| e.row == row && e.column == column)
                .map(|e| e.editor.clone());
            let content: AnyElement = match (editing, &value) {
                (Some(editor), _) => div()
                    .key_context("DbCellEditor")
                    .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| this.commit_edit(window, cx)))
                    .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| this.cancel_edit(window, cx)))
                    .on_action(cx.listener(|this, _: &editor::actions::Cancel, window, cx| this.cancel_edit(window, cx)))
                    .w_full()
                    .child(editor)
                    .into_any_element(),
                (None, Cell::Null) => Label::new("NULL")
                    .size(LabelSize::Small)
                    .italic()
                    .color(Color::Muted)
                    .into_any_element(),
                (None, Cell::Missing) => Label::new(if is_new { "default" } else { "—" })
                    .size(LabelSize::Small)
                    .color(Color::Disabled)
                    .into_any_element(),
                (None, Cell::Text(text)) => {
                    let line: String = text.lines().next().unwrap_or_default().chars().take(400).collect();
                    Label::new(line)
                        .size(LabelSize::Small)
                        .single_line()
                        .truncate()
                        .when(is_deleted, |label| label.strikethrough())
                        .into_any_element()
                }
            };
            let id = row * (columns + 1) + column;
            cells.push(
                div()
                    .id(("db-cell", id))
                    .w_full()
                    .h_6()
                    .flex()
                    .items_center()
                    .px_1()
                    .overflow_hidden()
                    .when_some(row_bg, |this, bg| this.bg(bg))
                    .when(modified, |this| this.bg(status.modified_background))
                    .when(selected, |this| {
                        this.border_1().border_color(colors.border_focused)
                    })
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        if this.editing.as_ref().is_some_and(|e| e.row == row && e.column == column) {
                            return;
                        }
                        this.commit_edit(window, cx);
                        this.selected = Some((row, column));
                        if event.click_count() >= 2 {
                            this.start_edit(row, column, window, cx);
                        }
                        cx.notify();
                    }))
                    .child(content)
                    .into_any_element(),
            );
        }
        cells
    }

    fn render_grid(&self, cx: &mut Context<Self>) -> AnyElement {
        let columns = self.grid.columns.len();
        if columns == 0 {
            let text = if self.loading {
                "Loading…".to_string()
            } else {
                self.info.clone().unwrap_or_else(|| "No rows".to_string())
            };
            return div()
                .p_4()
                .child(Label::new(text).color(Color::Muted))
                .into_any_element();
        }
        let mut headers: Vec<AnyElement> = vec![div().into_any_element()];
        for column in self.grid.columns.iter() {
            headers.push(
                h_flex()
                    .gap_1()
                    .overflow_hidden()
                    .when(column.is_key, |this| {
                        this.child(Icon::new(IconName::Lock).size(IconSize::XSmall).color(Color::Warning))
                    })
                    .child(Label::new(column.name.clone()).size(LabelSize::Small).single_line())
                    .child(
                        Label::new(column.type_name.to_lowercase())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .single_line(),
                    )
                    .into_any_element(),
            );
        }
        let row_count = self.row_count();
        Table::new(columns + 1)
            .interactable(&self.table_state)
            .width_config(ColumnWidthConfig::Resizable(self.widths.clone()))
            .header(headers)
            .disable_base_style()
            .uniform_list(
                "db-grid",
                row_count,
                cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                    range.map(|row| this.render_row(row, cx)).collect()
                }),
            )
            .into_any_element()
    }

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (text, color): (SharedString, Color) = if self.loading {
            ("Running…".into(), Color::Accent)
        } else if let Some(error) = &self.error {
            (error.clone().into(), Color::Error)
        } else {
            let mut parts = Vec::new();
            if !self.grid.columns.is_empty() {
                let mut rows = format!("{} rows", self.grid.rows.len());
                if self.grid.truncated {
                    rows.push_str(" (truncated)");
                }
                parts.push(rows);
            }
            if let Some(info) = &self.info {
                parts.push(info.clone());
            }
            if matches!(self.mode, Mode::Table(_)) && !self.editable() && !self.loading {
                parts.push(self.read_only_reason().to_string());
            } else if self.editable() {
                parts.push("Double-click to edit".to_string());
            }
            (parts.join(" · ").into(), Color::Muted)
        };
        h_flex()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(cx.theme().colors().border)
            .child(Label::new(text).size(LabelSize::Small).color(color))
    }
}

impl Render for ResultsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("DbResults")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.render_toolbar(cx))
            .child(div().flex_1().min_h_0().child(self.render_grid(cx)))
            .child(self.render_status(cx))
    }
}

impl Focusable for ResultsView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<ItemEvent> for ResultsView {}

impl Item for ResultsView {
    type Event = ItemEvent;

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Table))
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        match &self.mode {
            Mode::Table(table) => format!("{} · {}", table.name, self.connection).into(),
            Mode::Query { .. } => format!("Results · {}", self.connection).into(),
        }
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        Some(match &self.mode {
            Mode::Table(table) => format!("{}.{} ({})", table.group, table.name, self.connection).into(),
            Mode::Query { text, .. } => text.clone().into(),
        })
    }
}
