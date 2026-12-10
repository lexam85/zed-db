//! Checks SQL against the live database without running it: statements of query files and SQL
//! string literals of code are prepared on the server; mistakes (unknown table or column,
//! syntax errors) are underlined and explained under the line.

use crate::completion::{buffer_file, schema_of, target_for};
use crate::config::DbKind;
use crate::driver::CheckError;
use crate::registry::Registry;
use crate::sql_context::{self, SqlSpan};
use editor::display_map::{BlockPlacement, BlockProperties, BlockStyle, CustomBlockId, HighlightKey};
use editor::{Addon, Editor, EditorEvent};
use gpui::{
    App, AppContext as _, Entity, HighlightStyle, Subscription, Task, UnderlineStyle, WeakEntity, px,
};
use gpui_tokio::Tokio;
use editor::MultiBufferOffset;
use language::BufferSnapshot;
use regex::Regex;
use language::ToOffset as _;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use ui::{Color, Icon, IconName, IconSize, Label, LabelSize, prelude::*};

/// Turned off with `db_panel: toggle query checks`.
pub static ENABLED: AtomicBool = AtomicBool::new(true);

const MAX_SPANS: usize = 200;
const MAX_FILE_LEN: usize = 2_000_000;

pub fn install(editor: &mut Editor, cx: &mut gpui::Context<Editor>) {
    let editor_handle = cx.entity().downgrade();
    let in_sql = Rc::new(Cell::new(false));
    let checker = cx.new(|cx| QueryChecker::new(editor_handle, in_sql.clone(), cx));
    editor.register_addon(CheckerAddon { _checker: checker, in_sql });
}

struct CheckerAddon {
    _checker: Entity<QueryChecker>,
    /// The cursor is in an SQL string literal of code: `in_sql_string` in the key context,
    /// so Ctrl+Enter can run it there and nowhere else.
    in_sql: Rc<Cell<bool>>,
}

impl Addon for CheckerAddon {
    fn extend_key_context(&self, context: &mut gpui::KeyContext, _: &App) {
        if self.in_sql.get() {
            context.add("in_sql_string");
        }
    }

    fn to_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Turns checks on or off in every open editor.
pub fn toggle(cx: &mut App) {
    let enabled = !ENABLED.fetch_xor(true, Ordering::SeqCst);
    // Checkers watch the registry and notice the change.
    Registry::global(cx).update(cx, |registry, cx| {
        let text = if enabled { "Query checks on" } else { "Query checks off" };
        registry.set_status(text, crate::registry::StatusKind::Info, cx);
    });
}

pub struct QueryChecker {
    editor: WeakEntity<Editor>,
    in_sql: Rc<Cell<bool>>,
    blocks: Vec<CustomBlockId>,
    schema_version: usize,
    enabled: bool,
    task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

struct Found {
    span: SqlSpan,
    error: CheckError,
}

impl QueryChecker {
    fn new(editor: WeakEntity<Editor>, in_sql: Rc<Cell<bool>>, cx: &mut gpui::Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        if let Some(editor) = editor.upgrade() {
            subscriptions.push(cx.subscribe(&editor, |this, _, event: &EditorEvent, cx| match event {
                EditorEvent::BufferEdited => this.schedule(Duration::from_millis(900), cx),
                EditorEvent::Saved { .. } | EditorEvent::TitleChanged => this.schedule(Duration::ZERO, cx),
                EditorEvent::SelectionsChanged { .. } => this.track_cursor(cx),
                _ => {}
            }));
        }
        let registry = Registry::global(cx);
        subscriptions.push(cx.observe(&registry, |this, registry, cx| {
            let version = registry.read(cx).schema_version;
            let enabled = ENABLED.load(Ordering::SeqCst);
            if version != this.schema_version || enabled != this.enabled {
                this.schema_version = version;
                this.enabled = enabled;
                this.schedule(Duration::ZERO, cx);
            }
        }));
        let mut this = Self {
            editor,
            in_sql,
            blocks: Vec::new(),
            schema_version: registry.read(cx).schema_version,
            enabled: ENABLED.load(Ordering::SeqCst),
            task: None,
            _subscriptions: subscriptions,
        };
        // The file is often attached right after the editor is created.
        this.schedule(Duration::from_millis(500), cx);
        this
    }

    fn track_cursor(&mut self, cx: &mut gpui::Context<Self>) {
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let editor = editor.read(cx);
        let inside = editor.buffer().read(cx).as_singleton().is_some_and(|buffer| {
            let buffer = buffer.read(cx);
            let is_code = buffer_file(buffer, cx).is_some_and(|(_, ext)| !sql_context::is_query_file(&ext));
            let snapshot = buffer.snapshot();
            let offset = editor.selections.newest_anchor().head().text_anchor_in(&snapshot).to_offset(&snapshot);
            is_code && crate::completion::sql_at(&snapshot, offset, false).is_some()
        });
        if self.in_sql.replace(inside) != inside {
            log::debug!("db_panel: cursor in an SQL string of code: {inside}");
        }
    }

    fn schedule(&mut self, delay: Duration, cx: &mut gpui::Context<Self>) {
        self.task = Some(cx.spawn(async move |this, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            let Ok(Some(job)) = this.update(cx, |this, cx| this.prepare(cx)) else {
                return;
            };
            let found = job.await;
            this.update(cx, |this, cx| this.show(found, cx)).ok();
        }));
    }

    /// Collects the SQL of the buffer and starts checking it on its connection.
    fn prepare(&mut self, cx: &mut gpui::Context<Self>) -> Option<Task<Option<(BufferSnapshot, Vec<Found>)>>> {
        let editor = self.editor.upgrade()?;
        let buffer = editor.read(cx).buffer().read(cx).as_singleton();
        let Some(buffer) = buffer.filter(|_| ENABLED.load(Ordering::SeqCst)) else {
            self.clear(cx);
            return None;
        };
        let Some((path, extension)) = buffer_file(buffer.read(cx), cx) else {
            self.clear(cx);
            return None;
        };
        let is_query_file = sql_context::is_query_file(&extension);
        let snapshot = buffer.read(cx).snapshot();
        if snapshot.len() > MAX_FILE_LEN || extension == "mongodb" {
            self.clear(cx);
            return None;
        }
        let spans = if is_query_file {
            sql_context::file_statements(&snapshot.text())
        } else {
            code_sql_spans(&snapshot)
        };
        if spans.is_empty() {
            self.clear(cx);
            return None;
        }
        let Some((name, _)) = target_for(buffer.read(cx), &path, is_query_file, cx) else {
            log::debug!("db_panel: no connection for {}, not checking", path.display());
            self.clear(cx);
            return None;
        };
        // Loads the schema (and connects) on first use; checks run again when it arrives.
        let (_, kind) = schema_of(&name, cx)?;
        if kind == DbKind::Mongo {
            return None;
        }
        let session = Registry::global(cx).read(cx).conn(&name)?.session.clone()?;
        let dialect = session.dialect()?;
        let created = if is_query_file { created_names(&snapshot.text()) } else { Vec::new() };
        let jobs: Vec<(SqlSpan, String)> = spans
            .into_iter()
            .take(MAX_SPANS)
            .filter_map(|span| {
                let sql = if span.in_code {
                    sql_context::normalize_placeholders(&span.text, dialect)?
                } else {
                    span.text.clone()
                };
                Some((span, sql))
            })
            .collect();
        let task = Tokio::spawn_result(cx, async move {
            let mut found = Vec::new();
            for (span, sql) in jobs {
                match session.check(&sql).await {
                    Ok(Some(error)) => {
                        // Tables the same file creates before using them.
                        let lower = error.message.to_lowercase();
                        if created.iter().any(|name| lower.contains(name.as_str())) {
                            continue;
                        }
                        // Positions in rewritten code SQL don't match the source.
                        let error = if span.in_code { CheckError { position: None, ..error } } else { error };
                        found.push(Found { span, error });
                    }
                    Ok(None) => {}
                    Err(error) => {
                        log::debug!("db_panel: query check: {error:#}");
                        break;
                    }
                }
            }
            Ok(found)
        });
        Some(cx.background_spawn(async move { task.await.ok().map(|found| (snapshot, found)) }))
    }

    fn clear(&mut self, cx: &mut App) {
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        let blocks = std::mem::take(&mut self.blocks);
        editor.update(cx, |editor, cx| {
            if !blocks.is_empty() {
                editor.remove_blocks(blocks.into_iter().collect(), None, cx);
            }
            editor.clear_highlights(HighlightKey::DatabaseQueryCheck, cx);
        });
    }

    fn show(&mut self, found: Option<(BufferSnapshot, Vec<Found>)>, cx: &mut gpui::Context<Self>) {
        let Some((snapshot, found)) = found else {
            return;
        };
        self.clear(cx);
        let Some(editor) = self.editor.upgrade() else {
            return;
        };
        if found.is_empty() {
            return;
        }
        let error_color = cx.theme().status().error;
        editor.update(cx, |editor, cx| {
            let multibuffer = editor.buffer().read(cx).snapshot(cx);
            let mut ranges = Vec::new();
            let mut blocks = Vec::new();
            for Found { span, error } in found {
                // Underline the word at the error position, or the first line of the query.
                let (start, end) = match error.position {
                    Some(chars) => {
                        let start = span.range.start
                            + span.text.char_indices().nth(chars).map_or(span.text.len(), |(i, _)| i);
                        let rest = &span.text[(start - span.range.start).min(span.text.len())..];
                        let len = rest
                            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.' || c == '"'))
                            .unwrap_or(rest.len())
                            .max(1);
                        (start, (start + len).min(span.range.end))
                    }
                    None => {
                        let leading = span.text.len() - span.text.trim_start().len();
                        let start = span.range.start + leading;
                        let line_end = span.text[leading..].find('\n').map_or(span.text.len(), |i| leading + i);
                        (start, span.range.start + line_end)
                    }
                };
                let (Some(start_anchor), Some(end_anchor)) = (
                    Some(multibuffer.anchor_before(MultiBufferOffset(start))),
                    Some(multibuffer.anchor_after(MultiBufferOffset(end))),
                ) else {
                    continue;
                };
                ranges.push(start_anchor..end_anchor);
                let line_end = snapshot.point_to_offset(language::Point::new(
                    snapshot.offset_to_point(start).row,
                    snapshot.line_len(snapshot.offset_to_point(start).row),
                ));
                let Some(below) = Some(multibuffer.anchor_before(MultiBufferOffset(line_end))) else {
                    continue;
                };
                let message: SharedString = error.message.into();
                blocks.push(BlockProperties {
                    placement: BlockPlacement::Below(below),
                    height: Some(1),
                    style: BlockStyle::Flex,
                    priority: 0,
                    render: Arc::new(move |cx| {
                        h_flex()
                            .pl(cx.margins.gutter.full_width())
                            .gap_1()
                            .child(Icon::new(IconName::XCircle).size(IconSize::XSmall).color(Color::Error))
                            .child(Label::new(message.clone()).size(LabelSize::Small).color(Color::Error))
                            .into_any_element()
                    }),
                });
            }
            editor.highlight_text(
                HighlightKey::DatabaseQueryCheck,
                ranges,
                HighlightStyle {
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        color: Some(error_color),
                        wavy: true,
                    }),
                    ..Default::default()
                },
                cx,
            );
            self.blocks = editor.insert_blocks(blocks, None, cx);
        });
    }
}

/// SQL string literals anywhere in a code buffer.
fn code_sql_spans(snapshot: &BufferSnapshot) -> Vec<SqlSpan> {
    let mut spans = Vec::new();
    for layer in snapshot.syntax_layers() {
        let mut stack = vec![layer.node()];
        while let Some(node) = stack.pop() {
            if sql_context::is_string_node(node.kind()) {
                let range = node.byte_range();
                // Short strings are never queries; skip reading them.
                if range.len() >= 10 {
                    let literal: String = snapshot.text_for_range(range.clone()).collect();
                    let content = sql_context::string_content(&literal);
                    let text = &literal[content.clone()];
                    if sql_context::looks_like_sql(text) {
                        spans.push(SqlSpan {
                            range: range.start + content.start..range.start + content.end,
                            text: text.to_string(),
                            in_code: true,
                        });
                    }
                }
                continue;
            }
            let mut cursor = node.walk();
            stack.extend(node.children(&mut cursor));
        }
    }
    spans.sort_by_key(|span| span.range.start);
    spans
}

static CREATED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\bcreate\s+(?:or\s+replace\s+)?(?:temp(?:orary)?\s+)?(?:table|view|materialized\s+view)\s+(?:if\s+not\s+exists\s+)?(?:[`"\w]+\.)?[`"]?(\w+)"#,
    )
    .unwrap()
});

/// Names of tables and views a query file creates itself (lowercase).
fn created_names(text: &str) -> Vec<String> {
    CREATED
        .captures_iter(text)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_lowercase()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn created_tables() {
        assert_eq!(
            created_names("create table if not exists public.\"Items\" (id int);\nCREATE TEMP VIEW v as select 1;"),
            ["items", "v"]
        );
    }
}
