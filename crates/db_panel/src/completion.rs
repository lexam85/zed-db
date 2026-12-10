//! Completion of tables, columns and keywords from the live schema: in query files and in SQL
//! string literals of code. Wraps the editor's own provider, so language-server completions
//! stay as they are and these are added to them.

use crate::config::DbKind;
use crate::driver::{Schema, SchemaTable};
use crate::registry::{ConnStatus, Registry};
use crate::sql_context::{self, SqlSpan};
use crate::sql_text;
use editor::{CompletionProvider, Editor};
use gpui::{App, AppContext as _, Context, Entity, SharedString, Task, Window};
use language::{Anchor, Buffer, BufferSnapshot, CodeLabel, ToOffset as _};
use project::lsp_store::CompletionDocumentation;
use project::{Completion, CompletionDisplayOptions, CompletionResponse, CompletionSource};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use ui::IconName;

pub struct DbCompletionProvider {
    inner: Option<Rc<dyn CompletionProvider>>,
}

impl DbCompletionProvider {
    pub fn install(editor: &mut Editor) {
        let inner = editor.completion_provider();
        editor.set_completion_provider(Some(Rc::new(Self { inner })));
    }
}

/// Absolute path and extension of the buffer's file.
pub fn buffer_file(buffer: &Buffer, cx: &App) -> Option<(PathBuf, String)> {
    let path = buffer.file()?.as_local()?.abs_path(cx);
    let extension = path.extension()?.to_string_lossy().to_lowercase();
    Some((path, extension))
}

/// The SQL around `offset`: the statement of a query file, or the SQL string literal of code.
pub fn sql_at(snapshot: &BufferSnapshot, offset: usize, is_query_file: bool) -> Option<SqlSpan> {
    if is_query_file {
        let text = snapshot.text();
        return sql_context::file_statements(&text)
            .into_iter()
            .find(|span| span.range.start <= offset && offset <= span.range.end)
            .or_else(|| {
                // Typing a new statement after the last one.
                let start = text[..offset].rfind(';').map_or(0, |i| i + 1);
                let range = start..offset;
                Some(SqlSpan { text: text[range.clone()].to_string(), range, in_code: false })
            });
    }
    let mut node = snapshot.syntax_ancestor(offset..offset)?;
    loop {
        if sql_context::is_string_node(node.kind()) {
            break;
        }
        node = node.parent()?;
    }
    let range = node.byte_range();
    let literal: String = snapshot.text_for_range(range.clone()).collect();
    let content = sql_context::string_content(&literal);
    let range = range.start + content.start..range.start + content.end;
    if offset < range.start || offset > range.end {
        return None;
    }
    let text = literal[content].to_string();
    sql_context::looks_like_sql(&text).then_some(SqlSpan { range, text, in_code: true })
}

/// The connection (and database) SQL in this buffer goes to.
pub fn target_for(buffer: &Buffer, path: &std::path::Path, is_query_file: bool, cx: &App) -> Option<(String, Option<String>)> {
    if is_query_file
        && let Some(target) = sql_text::header_target(&buffer.text())
    {
        return Some(target);
    }
    let registry = cx.try_global::<crate::registry::GlobalRegistry>()?.0.read(cx);
    registry.connection_for_path(path).map(|name| (name, None))
}

/// The cached schema of `name`; connects quietly when it is not connected yet.
pub fn schema_of(name: &str, cx: &mut App) -> Option<(Arc<Schema>, DbKind)> {
    let registry = Registry::global(cx);
    let state = registry.read(cx).conn(name)?;
    let kind = state.config.kind;
    if let Some(schema) = state.schema.clone() {
        return Some((schema, kind));
    }
    if state.status() == ConnStatus::Idle {
        let name = name.to_string();
        registry.update(cx, |registry, cx| registry.session(&name, None, cx).detach());
    }
    None
}

fn completion(replace_range: std::ops::Range<Anchor>, label: &str, new_text: String, detail: Option<String>, icon: Option<IconName>) -> Completion {
    Completion {
        replace_range,
        new_text,
        label: CodeLabel::plain(label.to_string(), None),
        documentation: detail.map(|d| CompletionDocumentation::SingleLine(d.into())),
        source: CompletionSource::Custom,
        icon_path: icon.map(|icon| SharedString::from(icon.path())),
        icon_color: None,
        match_start: None,
        snippet_deduplication_key: None,
        insert_text_mode: None,
        confirm: None,
        group: None,
    }
}

fn find_table<'a>(schema: &'a Schema, group: Option<&str>, name: &str) -> Option<&'a SchemaTable> {
    schema.tables.iter().find(|t| {
        t.table.name.eq_ignore_ascii_case(name) && group.is_none_or(|g| t.table.group.eq_ignore_ascii_case(g))
    })
}

fn db_completions(buffer: &Entity<Buffer>, position: Anchor, cx: &mut App) -> Option<CompletionResponse> {
    let (path, extension) = buffer_file(buffer.read(cx), cx)?;
    let is_query_file = sql_context::is_query_file(&extension);
    let snapshot = buffer.read(cx).snapshot();
    let offset = position.to_offset(&snapshot);
    let span = sql_at(&snapshot, offset, is_query_file)?;
    let (name, database) = target_for(buffer.read(cx), &path, is_query_file, cx)?;
    let (schema, kind) = schema_of(&name, cx)?;

    let before = &span.text[..(offset - span.range.start).min(span.text.len())];
    let site = sql_context::completion_site(before);
    let replace_range = snapshot.anchor_before(offset - site.word_len)..position;
    let mentions = sql_context::table_mentions(&span.text);
    let default_group = |group: &str| {
        matches!(group, "public" | "main") || database.as_deref() == Some(group)
    };
    let mut items = Vec::new();
    let column_items = |table: &SchemaTable, items: &mut Vec<Completion>| {
        for (column, type_name) in &table.columns {
            items.push(completion(
                replace_range.clone(),
                column,
                column.clone(),
                Some(format!("{type_name} · {}", table.table.name)),
                None,
            ));
        }
    };

    match &site.qualifier {
        Some(qualifier) => {
            let aliased = mentions.iter().find(|m| {
                m.alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(qualifier)) || m.name.eq_ignore_ascii_case(qualifier)
            });
            if let Some(table) = aliased.and_then(|m| find_table(&schema, m.schema.as_deref(), &m.name)) {
                column_items(table, &mut items);
            } else if kind == DbKind::Mongo && qualifier == "db" || schema.tables.iter().any(|t| t.table.group.eq_ignore_ascii_case(qualifier)) {
                for table in schema
                    .tables
                    .iter()
                    .filter(|t| kind == DbKind::Mongo || t.table.group.eq_ignore_ascii_case(qualifier))
                {
                    items.push(completion(
                        replace_range.clone(),
                        &table.table.name,
                        table.table.name.clone(),
                        Some(if table.is_view { "view" } else if kind == DbKind::Mongo { "collection" } else { "table" }.into()),
                        Some(IconName::Table),
                    ));
                }
            } else {
                return None;
            }
        }
        None if kind != DbKind::Mongo => {
            for mention in &mentions {
                if let Some(table) = find_table(&schema, mention.schema.as_deref(), &mention.name) {
                    column_items(table, &mut items);
                }
            }
            for table in &schema.tables {
                let qualified = if default_group(&table.table.group) {
                    table.table.name.clone()
                } else {
                    format!("{}.{}", table.table.group, table.table.name)
                };
                items.push(completion(
                    replace_range.clone(),
                    &qualified,
                    qualified.clone(),
                    Some(if table.is_view { "view" } else { "table" }.into()),
                    Some(IconName::Table),
                ));
            }
            // Keywords keep the case the user started typing in.
            let lower = before[before.len() - site.word_len..].chars().next().is_some_and(char::is_lowercase);
            for keyword in sql_context::KEYWORDS {
                let text = if lower { keyword.to_lowercase() } else { keyword.to_string() };
                items.push(completion(replace_range.clone(), &text, text.clone(), None, None));
            }
        }
        None => return None,
    }
    Some(CompletionResponse {
        completions: items,
        display_options: CompletionDisplayOptions::default(),
        is_incomplete: false,
    })
}

impl CompletionProvider for DbCompletionProvider {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: Anchor,
        trigger: editor::CompletionContext,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<Vec<CompletionResponse>>> {
        let inner = self
            .inner
            .as_ref()
            .map(|inner| inner.completions(buffer, buffer_position, trigger, window, cx));
        let ours = db_completions(buffer, buffer_position, cx);
        cx.background_spawn(async move {
            let mut responses = match inner {
                Some(task) => match task.await {
                    Ok(responses) => responses,
                    Err(error) if ours.is_some() => {
                        log::debug!("db_panel: completions of the language server: {error:#}");
                        Vec::new()
                    }
                    Err(error) => return Err(error),
                },
                None => Vec::new(),
            };
            responses.extend(ours);
            Ok(responses)
        })
    }

    fn resolve_completions(
        &self,
        buffer: Entity<Buffer>,
        completion_indices: Vec<usize>,
        completions: Rc<RefCell<Box<[Completion]>>>,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<bool>> {
        match &self.inner {
            Some(inner) => inner.resolve_completions(buffer, completion_indices, completions, cx),
            None => Task::ready(Ok(false)),
        }
    }

    fn apply_additional_edits_for_completion(
        &self,
        buffer: Entity<Buffer>,
        completions: Rc<RefCell<Box<[Completion]>>>,
        completion_index: usize,
        push_to_history: bool,
        all_commit_ranges: Vec<std::ops::Range<language::Anchor>>,
        cx: &mut Context<Editor>,
    ) -> Task<anyhow::Result<Option<language::Transaction>>> {
        let is_ours = matches!(
            completions.borrow().get(completion_index).map(|c| &c.source),
            Some(CompletionSource::Custom)
        );
        match &self.inner {
            Some(inner) if !is_ours => inner.apply_additional_edits_for_completion(
                buffer,
                completions,
                completion_index,
                push_to_history,
                all_commit_ranges,
                cx,
            ),
            _ => Task::ready(Ok(None)),
        }
    }

    fn is_completion_trigger(
        &self,
        buffer: &Entity<Buffer>,
        position: Anchor,
        text: &str,
        trigger_in_words: bool,
        cx: &mut Context<Editor>,
    ) -> bool {
        if self
            .inner
            .as_ref()
            .is_some_and(|inner| inner.is_completion_trigger(buffer, position, text, trigger_in_words, cx))
        {
            return true;
        }
        let typed_word = trigger_in_words && text.chars().all(|c| c.is_alphanumeric() || c == '_');
        if text != "." && !typed_word {
            return false;
        }
        let Some((_, extension)) = buffer_file(buffer.read(cx), cx) else {
            return false;
        };
        let snapshot = buffer.read(cx).snapshot();
        let offset = position.to_offset(&snapshot);
        sql_at(&snapshot, offset, sql_context::is_query_file(&extension)).is_some()
    }

    fn sort_completions(&self) -> bool {
        self.inner.as_ref().is_none_or(|inner| inner.sort_completions())
    }

    fn filter_completions(&self) -> bool {
        self.inner.as_ref().is_none_or(|inner| inner.filter_completions())
    }

    fn show_snippets(&self) -> bool {
        self.inner.as_ref().is_some_and(|inner| inner.show_snippets())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use language::{Language, LanguageConfig};

    fn language(name: &'static str, grammar: tree_sitter::Language) -> Arc<Language> {
        Arc::new(Language::new(
            LanguageConfig {
                name: name.into(),
                ..Default::default()
            },
            Some(grammar),
        ))
    }

    async fn span_at(text: &str, marker: &str, language: Arc<Language>, cx: &mut TestAppContext) -> Option<String> {
        let offset = text.find(marker).unwrap() + 3;
        let buffer = cx.new(|cx| Buffer::local(text, cx).with_language(language, cx));
        buffer.read_with(cx, |buffer, _| buffer.parsing_idle()).await;
        buffer.read_with(cx, |buffer, _| sql_at(&buffer.snapshot(), offset, false).map(|span| span.text))
    }

    #[gpui::test]
    async fn sql_strings_of_code(cx: &mut TestAppContext) {
        let python = language("Python", tree_sitter_python::LANGUAGE.into());
        let text = "def f(conn):\n    return conn.execute(\"select id, qty from orders\")\n";
        assert_eq!(span_at(text, "select", python.clone(), cx).await.as_deref(), Some("select id, qty from orders"));
        let text = "x = conn.execute(\n    \"select title from products where price > %(p)s\",\n    {\"p\": 1},\n)\n";
        assert_eq!(
            span_at(text, "title", python, cx).await.as_deref(),
            Some("select title from products where price > %(p)s")
        );
        let typescript = language("TypeScript", tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into());
        let text = "db.query(`select p.title from products p where p.id = ${id}`);\n";
        assert_eq!(
            span_at(text, "p.title", typescript, cx).await.as_deref(),
            Some("select p.title from products p where p.id = ${id}")
        );
    }
}
