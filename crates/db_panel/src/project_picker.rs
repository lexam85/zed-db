//! Picks the database of the open project: an existing connection becomes the project's
//! `"default"` in `.zed/databases.json`; a database found in the project's files opens the
//! connection form to save it there.

use crate::config_edit;
use crate::detect::{self, Detected};
use crate::registry::{Registry, StatusKind};
use crate::{RunQuery, connection_form};
use gpui::{Action as _, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Task, WeakEntity};
use picker::{Picker, PickerDelegate};
use std::path::PathBuf;
use std::sync::Arc;
use ui::{ListItem, ListItemSpacing, prelude::*};
use util::ResultExt as _;
use workspace::{ModalView, Workspace};

/// Opens the picker; `then_run` runs the query under the cursor once a connection is chosen.
pub fn open(workspace: &mut Workspace, then_run: bool, window: &mut Window, cx: &mut Context<Workspace>) {
    let Some(root) = crate::workspace_roots(workspace, cx).into_iter().next() else {
        Registry::global(cx).update(cx, |registry, cx| {
            registry.set_status("Open a project folder first", StatusKind::Error, cx)
        });
        return;
    };
    let registry = Registry::global(cx);
    let current = registry.read(cx).connection_for_path(&root.join("_"));
    let connections = registry
        .read(cx)
        .connections
        .iter()
        .filter(|c| c.project.is_none() || c.project.as_ref() == Some(&root))
        .map(|c| Item::Connection {
            name: c.config.name.clone(),
            detail: format!("{} · {}", c.config.kind.label(), c.config.summary()),
        })
        .collect::<Vec<_>>();
    let workspace_handle = workspace.weak_handle();
    workspace.toggle_modal(window, cx, move |window, cx| {
        ProjectPicker::new(workspace_handle, root, connections, current, then_run, window, cx)
    });
}

#[derive(Clone)]
enum Item {
    Connection { name: String, detail: String },
    Detected(Detected),
}

impl Item {
    fn name(&self) -> &str {
        match self {
            Item::Connection { name, .. } => name,
            Item::Detected(found) => &found.config.name,
        }
    }
}

pub struct ProjectPicker {
    picker: Entity<Picker<Delegate>>,
    _detect: Task<()>,
}

impl ProjectPicker {
    fn new(
        workspace: WeakEntity<Workspace>,
        root: PathBuf,
        items: Vec<Item>,
        current: Option<String>,
        then_run: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let project_name = root.file_name().map_or_else(|| root.display().to_string(), |n| n.to_string_lossy().into_owned());
        let delegate = Delegate {
            modal: cx.entity().downgrade(),
            workspace,
            root: root.clone(),
            project_name,
            all: items.clone(),
            matches: items,
            current,
            selected: 0,
            then_run,
        };
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx));
        let found = cx.background_spawn(async move { detect::detect(&root) });
        let detect = cx.spawn_in(window, {
            let picker = picker.downgrade();
            async move |_, cx| {
                let found = found.await;
                picker
                    .update_in(cx, |picker, window, cx| {
                        let registry = Registry::global(cx);
                        let registry = registry.read(cx);
                        let new = found.into_iter().filter(|found| {
                            !registry.connections.iter().any(|c| detect::same_database(&found.config, &c.config))
                        });
                        picker.delegate.all.extend(new.map(Item::Detected));
                        picker.refresh(window, cx);
                    })
                    .ok();
            }
        });
        Self { picker, _detect: detect }
    }
}

impl Render for ProjectPicker {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().w(rems(34.)).child(self.picker.clone())
    }
}

impl Focusable for ProjectPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for ProjectPicker {}
impl ModalView for ProjectPicker {}

struct Delegate {
    modal: WeakEntity<ProjectPicker>,
    workspace: WeakEntity<Workspace>,
    root: PathBuf,
    project_name: String,
    all: Vec<Item>,
    matches: Vec<Item>,
    current: Option<String>,
    selected: usize,
    then_run: bool,
}

impl PickerDelegate for Delegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "database project picker"
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        format!("Database for {}…", self.project_name).into()
    }

    fn no_matches_text(&self, _window: &mut Window, _cx: &mut App) -> Option<SharedString> {
        Some("No connections. Add one in the Database panel.".into())
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected
    }

    fn set_selected_index(&mut self, ix: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected = ix;
    }

    fn update_matches(&mut self, query: String, _: &mut Window, _: &mut Context<Picker<Self>>) -> Task<()> {
        let query = query.to_lowercase();
        self.matches = self
            .all
            .iter()
            .filter(|item| query.is_empty() || item.name().to_lowercase().contains(&query))
            .cloned()
            .collect();
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
        Task::ready(())
    }

    fn confirm(&mut self, _secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let Some(item) = self.matches.get(self.selected).cloned() else {
            return;
        };
        self.dismissed(window, cx);
        match item {
            Item::Connection { name, .. } => {
                let registry = Registry::global(cx);
                match config_edit::set_project_default(&self.root, &name) {
                    Ok(()) => registry.update(cx, |registry, cx| {
                        registry.reload(cx);
                        registry.set_status(format!("{} uses {name}", self.project_name), StatusKind::Info, cx);
                    }),
                    Err(error) => {
                        registry.update(cx, |registry, cx| registry.set_status(format!("{error:#}"), StatusKind::Error, cx));
                        return;
                    }
                }
                if self.then_run {
                    window.defer(cx, |window, cx| window.dispatch_action(RunQuery.boxed_clone(), cx));
                }
            }
            Item::Detected(found) => {
                self.workspace
                    .update(cx, |workspace, cx| {
                        connection_form::open_prefilled(workspace, found.config, found.password, window, cx)
                    })
                    .log_err();
            }
        }
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal.update(cx, |_, cx| cx.emit(DismissEvent)).ok();
    }

    fn render_match(&self, ix: usize, selected: bool, _: &mut Window, _: &mut Context<Picker<Self>>) -> Option<Self::ListItem> {
        let item = self.matches.get(ix)?;
        let (name, detail, icon) = match item {
            Item::Connection { name, detail } => (name.clone(), detail.clone(), IconName::Server),
            Item::Detected(found) => (
                found.config.name.clone(),
                format!("{} · new, from {}", found.config.kind.label(), found.source),
                IconName::Plus,
            ),
        };
        let mut row = ListItem::new(ix)
            .inset(true)
            .spacing(ListItemSpacing::Sparse)
            .toggle_state(selected)
            .start_slot(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(Label::new(name.clone()))
                    .child(Label::new(detail).size(LabelSize::Small).color(Color::Muted).truncate()),
            );
        if self.current.as_deref() == Some(name.as_str()) && matches!(item, Item::Connection { .. }) {
            row = row.end_slot(Icon::new(IconName::Check).size(IconSize::Small).color(Color::Muted));
        }
        Some(row)
    }
}
