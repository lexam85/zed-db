use crate::focus_follows_mouse::FocusFollowsMouse as _;
use crate::persistence::model::DockData;
use crate::status_bar::HideStatusItem;
use crate::{DraggedDock, Event, ModalLayer, Pane, StatusBarSettings, WorkspaceSettings};
use crate::{Workspace, status_bar::StatusItemView};
use anyhow::Context as _;
use client::proto;
use db::kvp::KeyValueStore;

use gpui::{
    Action, Anchor, AnyElement, AnyView, App, Axis, Context, DragMoveEvent, Entity, EntityId,
    EventEmitter, FocusHandle, Focusable, Global, IntoElement, KeyContext, MouseButton,
    MouseDownEvent, MouseUpEvent, ParentElement, Render, SharedString, StyleRefinement, Styled,
    Subscription, WeakEntity, Window, deferred, div, px,
};
use serde::{Deserialize, Serialize};
use settings::{PanelButtonsPosition, Settings, SettingsStore, TerminalDockPosition};
use std::{collections::HashMap, sync::Arc};
use ui::{
    ContextMenu, CountBadge, Divider, DividerColor, IconButton, Tooltip, prelude::*,
    right_click_menu,
};
use util::ResultExt as _;

pub(crate) const RESIZE_HANDLE_SIZE: Pixels = px(6.);

pub enum PanelEvent {
    ZoomIn,
    ZoomOut,
    Activate,
    Close,
}

pub use proto::PanelId;

pub trait Panel: Focusable + EventEmitter<PanelEvent> + Render + Sized {
    fn persistent_name() -> &'static str;
    fn panel_key() -> &'static str;
    /// The `Focusable::focus_handle` root identifies the panel's subtree for containment checks
    /// and must be tracked by the panel's root element. This method returns the handle that should
    /// receive focus when the panel is activated, such as a filter, commit, or message editor; it
    /// must be a focus-tree descendant of the root or containment checks such as Zen-mode auto-close
    /// and toggle-focus will misbehave.
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.focus_handle(cx)
    }
    fn position(&self, window: &Window, cx: &App) -> DockPosition;
    fn position_is_valid(&self, position: DockPosition) -> bool;
    fn set_position(&mut self, position: DockPosition, window: &mut Window, cx: &mut Context<Self>);
    fn default_size(&self, window: &Window, cx: &App) -> Pixels;
    fn min_size(&self, _window: &Window, _cx: &App) -> Option<Pixels> {
        None
    }
    fn initial_size_state(&self, _window: &Window, _cx: &App) -> PanelSizeState {
        PanelSizeState::default()
    }
    fn size_state_changed(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn supports_flexible_size(&self) -> bool {
        false
    }
    fn has_flexible_size(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn set_flexible_size(
        &mut self,
        _flexible: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName>;
    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str>;
    fn toggle_action(&self) -> Box<dyn Action>;
    fn icon_label(&self, _window: &Window, _: &App) -> Option<String> {
        None
    }
    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn starts_open(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn set_zoomed(&mut self, _zoomed: bool, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn set_active(&mut self, _active: bool, _window: &mut Window, _cx: &mut Context<Self>) {}
    fn pane(&self) -> Option<Entity<Pane>> {
        None
    }
    fn remote_id() -> Option<proto::PanelId> {
        None
    }
    fn activation_priority(&self) -> u32;
    fn enabled(&self, _cx: &App) -> bool {
        true
    }
    /// Returns metadata describing how to hide this panel's button from the
    /// status bar by writing to user settings. Implementors should return
    /// `None` if the panel button cannot be hidden through settings.
    fn hide_button_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}

pub trait PanelHandle: Send + Sync {
    fn panel_id(&self) -> EntityId;
    fn persistent_name(&self) -> &'static str;
    fn panel_key(&self) -> &'static str;
    fn position(&self, window: &Window, cx: &App) -> DockPosition;
    fn position_is_valid(&self, position: DockPosition, cx: &App) -> bool;
    fn set_position(&self, position: DockPosition, window: &mut Window, cx: &mut App);
    /// Moves the panel from `source` to `target` without waiting for its dock
    /// setting to be persisted and reloaded.
    fn move_to_dock(
        &self,
        source: &Entity<Dock>,
        target: &Entity<Dock>,
        window: &mut Window,
        cx: &mut App,
    );
    fn is_zoomed(&self, window: &Window, cx: &App) -> bool;
    fn set_zoomed(&self, zoomed: bool, window: &mut Window, cx: &mut App);
    fn set_active(&self, active: bool, window: &mut Window, cx: &mut App);
    fn remote_id(&self) -> Option<proto::PanelId>;
    fn pane(&self, cx: &App) -> Option<Entity<Pane>>;
    fn default_size(&self, window: &Window, cx: &App) -> Pixels;
    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels>;
    fn initial_size_state(&self, window: &Window, cx: &App) -> PanelSizeState;
    fn size_state_changed(&self, window: &mut Window, cx: &mut App);
    fn supports_flexible_size(&self, cx: &App) -> bool;
    fn has_flexible_size(&self, window: &Window, cx: &App) -> bool;
    fn set_flexible_size(&self, flexible: bool, window: &mut Window, cx: &mut App);
    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName>;
    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str>;
    fn toggle_action(&self, window: &Window, cx: &App) -> Box<dyn Action>;
    fn icon_label(&self, window: &Window, cx: &App) -> Option<String>;
    fn panel_focus_handle(&self, cx: &App) -> FocusHandle;
    /// See `Panel::activation_focus_handle`.
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle;
    fn to_any(&self) -> AnyView;
    fn activation_priority(&self, cx: &App) -> u32;
    fn enabled(&self, cx: &App) -> bool;
    fn hide_button_setting(&self, cx: &App) -> Option<HideStatusItem>;
    fn move_to_next_position(&self, window: &mut Window, cx: &mut App) {
        let current_position = self.position(window, cx);
        let next_position = [
            DockPosition::Left,
            DockPosition::Bottom,
            DockPosition::Right,
        ]
        .into_iter()
        .filter(|position| self.position_is_valid(*position, cx))
        .skip_while(|valid_position| *valid_position != current_position)
        .nth(1)
        .unwrap_or(DockPosition::Left);

        self.set_position(next_position, window, cx);
    }
}

impl<T> PanelHandle for Entity<T>
where
    T: Panel,
{
    fn panel_id(&self) -> EntityId {
        Entity::entity_id(self)
    }

    fn persistent_name(&self) -> &'static str {
        T::persistent_name()
    }

    fn panel_key(&self) -> &'static str {
        T::panel_key()
    }

    fn position(&self, window: &Window, cx: &App) -> DockPosition {
        self.read(cx).position(window, cx)
    }

    fn move_to_dock(
        &self,
        source: &Entity<Dock>,
        target: &Entity<Dock>,
        window: &mut Window,
        cx: &mut App,
    ) {
        move_panel_between_docks(self, source, target, window, cx);
    }

    fn position_is_valid(&self, position: DockPosition, cx: &App) -> bool {
        self.read(cx).position_is_valid(position)
    }

    fn set_position(&self, position: DockPosition, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_position(position, window, cx))
    }

    fn is_zoomed(&self, window: &Window, cx: &App) -> bool {
        self.read(cx).is_zoomed(window, cx)
    }

    fn set_zoomed(&self, zoomed: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_zoomed(zoomed, window, cx))
    }

    fn set_active(&self, active: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_active(active, window, cx))
    }

    fn pane(&self, cx: &App) -> Option<Entity<Pane>> {
        self.read(cx).pane()
    }

    fn remote_id(&self) -> Option<PanelId> {
        T::remote_id()
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        self.read(cx).default_size(window, cx)
    }

    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        self.read(cx).min_size(window, cx)
    }

    fn initial_size_state(&self, window: &Window, cx: &App) -> PanelSizeState {
        self.read(cx).initial_size_state(window, cx)
    }

    fn size_state_changed(&self, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.size_state_changed(window, cx))
    }

    fn supports_flexible_size(&self, cx: &App) -> bool {
        self.read(cx).supports_flexible_size()
    }

    fn has_flexible_size(&self, window: &Window, cx: &App) -> bool {
        self.read(cx).has_flexible_size(window, cx)
    }

    fn set_flexible_size(&self, flexible: bool, window: &mut Window, cx: &mut App) {
        self.update(cx, |this, cx| this.set_flexible_size(flexible, window, cx))
    }

    fn icon(&self, window: &Window, cx: &App) -> Option<ui::IconName> {
        self.read(cx).icon(window, cx)
    }

    fn icon_tooltip(&self, window: &Window, cx: &App) -> Option<&'static str> {
        self.read(cx).icon_tooltip(window, cx)
    }

    fn toggle_action(&self, _: &Window, cx: &App) -> Box<dyn Action> {
        self.read(cx).toggle_action()
    }

    fn icon_label(&self, window: &Window, cx: &App) -> Option<String> {
        self.read(cx).icon_label(window, cx)
    }

    fn to_any(&self) -> AnyView {
        self.clone().into()
    }

    fn panel_focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).activation_focus_handle(cx)
    }

    fn activation_priority(&self, cx: &App) -> u32 {
        self.read(cx).activation_priority()
    }

    fn enabled(&self, cx: &App) -> bool {
        self.read(cx).enabled(cx)
    }

    fn hide_button_setting(&self, cx: &App) -> Option<HideStatusItem> {
        self.read(cx).hide_button_setting(cx)
    }
}

impl From<&dyn PanelHandle> for AnyView {
    fn from(val: &dyn PanelHandle) -> Self {
        val.to_any()
    }
}

/// A container with a fixed [`DockPosition`] adjacent to a certain widown edge.
/// Can contain multiple panels and show/hide itself with all contents.
pub struct Dock {
    position: DockPosition,
    panel_entries: Vec<PanelEntry>,
    workspace: WeakEntity<Workspace>,
    is_open: bool,
    active_panel_index: Option<usize>,
    /// With `stack_dock_panels`, panels shown alongside the active panel.
    stacked_panel_ids: Vec<EntityId>,
    focus_handle: FocusHandle,
    restoration: DockRestoreState,
    zoom_layer_open: bool,
    modal_layer: Entity<ModalLayer>,
    _subscriptions: [Subscription; 2],
}

enum DockRestoreState {
    Restoring { pending: Option<DockData> },
    Finished,
}

impl DockRestoreState {
    fn pending(&self) -> Option<&DockData> {
        match self {
            Self::Restoring { pending } => pending.as_ref(),
            Self::Finished => None,
        }
    }

    fn discard_pending(&mut self) {
        if let Self::Restoring { pending } = self {
            *pending = None;
        }
    }
}

impl Focusable for Dock {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum DockPosition {
    Left,
    Bottom,
    Right,
}

impl From<settings::DockPosition> for DockPosition {
    fn from(value: settings::DockPosition) -> Self {
        match value {
            settings::DockPosition::Left => Self::Left,
            settings::DockPosition::Bottom => Self::Bottom,
            settings::DockPosition::Right => Self::Right,
        }
    }
}

impl Into<settings::DockPosition> for DockPosition {
    fn into(self) -> settings::DockPosition {
        match self {
            Self::Left => settings::DockPosition::Left,
            Self::Bottom => settings::DockPosition::Bottom,
            Self::Right => settings::DockPosition::Right,
        }
    }
}

impl From<TerminalDockPosition> for DockPosition {
    fn from(value: TerminalDockPosition) -> Self {
        match value {
            TerminalDockPosition::Left => DockPosition::Left,
            TerminalDockPosition::Bottom => DockPosition::Bottom,
            TerminalDockPosition::Right => DockPosition::Right,
        }
    }
}

impl DockPosition {
    fn label(&self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Bottom => "Bottom",
            Self::Right => "Right",
        }
    }

    pub fn axis(&self) -> Axis {
        match self {
            Self::Left | Self::Right => Axis::Horizontal,
            Self::Bottom => Axis::Vertical,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PanelSizeState {
    pub size: Option<Pixels>,
    #[serde(default)]
    pub flex: Option<f32>,
}

struct PanelEntry {
    panel: Arc<dyn PanelHandle>,
    size_state: PanelSizeState,
    _subscriptions: [Subscription; 4],
}

pub struct PanelButtons {
    dock: Entity<Dock>,
    placement: PanelButtonsPosition,
    _settings_subscription: Subscription,
}

pub(crate) const PANEL_SIZE_STATE_KEY: &str = "dock_panel_size";
const PANEL_ORDER_KEY: &str = "dock_panel_button_order";

/// The order of panel buttons the user arranged by dragging, shared by all workspaces.
/// Only the relative order of panels within one dock matters.
#[derive(Default)]
struct PanelOrder {
    keys: Vec<String>,
}

impl Global for PanelOrder {}

impl PanelOrder {
    fn ensure_loaded(cx: &mut App) {
        if cx.has_global::<Self>() {
            return;
        }
        let keys = KeyValueStore::global(cx)
            .read_kvp(PANEL_ORDER_KEY)
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str::<Vec<String>>(&json).log_err())
            .unwrap_or_default();
        cx.set_global(Self { keys });
    }

    fn rank(&self, panel_key: &str) -> usize {
        self.keys
            .iter()
            .position(|key| key == panel_key)
            .unwrap_or(usize::MAX)
    }

    fn set_dock_order(dock_keys: &[&'static str], cx: &mut App) {
        Self::ensure_loaded(cx);
        let order = cx.global_mut::<Self>();
        order.keys.retain(|key| !dock_keys.contains(&key.as_str()));
        order
            .keys
            .extend(dock_keys.iter().map(|key| key.to_string()));
        let Some(json) = serde_json::to_string(&order.keys).log_err() else {
            return;
        };
        let kvp = KeyValueStore::global(cx);
        db::write_and_log(cx, move || async move {
            kvp.write_kvp(PANEL_ORDER_KEY.to_string(), json).await
        });
    }
}

const PANEL_STACK_KEY: &str = "dock_panel_stack";
const MIN_STACKED_PANEL_SIZE: Pixels = px(60.);
const STACK_RESIZE_HANDLE_SIZE: Pixels = px(6.);

/// Which panels are shown stacked alongside a dock's active panel, and the share of
/// the dock each shown panel takes. Shared by all workspaces, keyed by panel.
#[derive(Default, Serialize, Deserialize)]
struct PanelStack {
    stacked: Vec<String>,
    flexes: HashMap<String, f32>,
}

impl Global for PanelStack {}

impl PanelStack {
    fn ensure_loaded(cx: &mut App) {
        if cx.has_global::<Self>() {
            return;
        }
        let stack = KeyValueStore::global(cx)
            .read_kvp(PANEL_STACK_KEY)
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str::<Self>(&json).log_err())
            .unwrap_or_default();
        cx.set_global(stack);
    }

    fn flex(&self, panel_key: &str) -> f32 {
        self.flexes.get(panel_key).copied().unwrap_or(1.)
    }

    fn save(cx: &mut App) {
        let Some(json) = serde_json::to_string(cx.global::<Self>()).log_err() else {
            return;
        };
        let kvp = KeyValueStore::global(cx);
        db::write_and_log(cx, move || async move {
            kvp.write_kvp(PANEL_STACK_KEY.to_string(), json).await
        });
    }
}

#[derive(Clone)]
struct DraggedStackHandle {
    dock_id: EntityId,
    index: usize,
}

impl Render for DraggedStackHandle {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

#[derive(Clone)]
struct DraggedPanelButton {
    panel: Arc<dyn PanelHandle>,
    icon: ui::IconName,
}

impl Render for DraggedPanelButton {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_1()
            .rounded_sm()
            .bg(cx.theme().colors().element_selected)
            .child(Icon::new(self.icon).size(IconSize::Small))
    }
}

fn move_panel_between_docks<T: Panel>(
    panel: &Entity<T>,
    source: &Entity<Dock>,
    target: &Entity<Dock>,
    window: &mut Window,
    cx: &mut App,
) {
    if source == target {
        return;
    }
    let panel_id = Entity::entity_id(panel);
    let source_dock = source.read(cx);
    let workspace = source_dock.workspace.clone();
    let was_visible = source_dock.is_panel_shown(panel_id, cx);
    let size_state = if source_dock.position.axis() == target.read(cx).position.axis() {
        source_dock
            .panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel_id)
            .map(|entry| entry.size_state)
            .unwrap_or_default()
    } else {
        PanelSizeState::default()
    };

    if !source.update(cx, |dock, cx| dock.remove_panel(panel, window, cx)) {
        // Panel was already moved from this dock
        return;
    }

    let target_position = target.read(cx).position;
    target.update(cx, |dock, cx| {
        let index = dock.add_panel(panel.clone(), workspace.clone(), window, cx);
        if let Some(added_panel) = dock.panel_for_id(panel_id).cloned() {
            dock.set_panel_size_state(added_panel.as_ref(), size_state, cx);
        }
        if was_visible {
            dock.set_open(true, window, cx);
            dock.activate_panel(index, window, cx);
        }
    });

    workspace
        .update(cx, |workspace, cx| {
            if panel.is_zoomed(window, cx) {
                workspace.zoomed_position = Some(target_position);
            }
            workspace.serialize_workspace(window, cx);
        })
        .ok();
}

/// Moves the dragged panel into `target_dock`, placing its button before the
/// button of `before_panel_key`, or last when it is `None`.
fn drop_panel_button(
    dragged: &DraggedPanelButton,
    target_dock: &Entity<Dock>,
    before_panel_key: Option<&'static str>,
    window: &mut Window,
    cx: &mut App,
) {
    let dragged_key = dragged.panel.panel_key();
    if before_panel_key == Some(dragged_key) {
        return;
    }
    let target_position = target_dock.read(cx).position;
    if !dragged.panel.position_is_valid(target_position, cx) {
        return;
    }

    let mut dock_keys = target_dock.read(cx).panel_keys();
    dock_keys.retain(|key| *key != dragged_key);
    let insert_index = before_panel_key
        .and_then(|before| dock_keys.iter().position(|key| *key == before))
        .unwrap_or(dock_keys.len());
    dock_keys.insert(insert_index, dragged_key);
    PanelOrder::set_dock_order(&dock_keys, cx);

    let source_position = dragged.panel.position(window, cx);
    if source_position == target_position {
        target_dock.update(cx, |dock, cx| {
            dock.apply_panel_order(cx);
            cx.notify();
        });
        return;
    }

    let Some(workspace) = target_dock.read(cx).workspace.upgrade() else {
        return;
    };
    let source_dock = workspace.read(cx).dock_at_position(source_position).clone();
    // Persist the new dock; the move itself happens now so it does not wait
    // for the settings file to be written and reloaded.
    dragged.panel.set_position(target_position, window, cx);
    dragged
        .panel
        .move_to_dock(&source_dock, target_dock, window, cx);
}

fn panel_uses_flexible_width(
    position: DockPosition,
    panel: &dyn PanelHandle,
    window: &Window,
    cx: &App,
) -> bool {
    position.axis() == Axis::Horizontal && panel.has_flexible_size(window, cx)
}

fn resize_panel_entry(
    position: DockPosition,
    entry: &mut PanelEntry,
    size: Option<Pixels>,
    flex: Option<f32>,
    window: &mut Window,
    cx: &mut App,
) -> (&'static str, PanelSizeState) {
    let size = size.map(|size| size.max(RESIZE_HANDLE_SIZE).round());
    let uses_flexible_width = panel_uses_flexible_width(position, entry.panel.as_ref(), window, cx);
    if uses_flexible_width {
        entry.size_state.flex = flex;
    } else {
        entry.size_state.size = size;
    }
    entry.panel.size_state_changed(window, cx);
    (entry.panel.panel_key(), entry.size_state)
}

impl Dock {
    pub fn new(
        position: DockPosition,
        modal_layer: Entity<ModalLayer>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let focus_handle = cx.focus_handle();
        let workspace = cx.entity();
        let dock = cx.new(|cx| {
            let focus_subscription =
                cx.on_focus(&focus_handle, window, |dock: &mut Dock, window, cx| {
                    if let Some(active_entry) = dock.active_panel_entry() {
                        active_entry
                            .panel
                            .activation_focus_handle(cx)
                            .focus(window, cx)
                    }
                });
            let zoom_subscription = cx.subscribe(&workspace, |dock, workspace, e: &Event, cx| {
                if matches!(e, Event::ZoomChanged) {
                    let is_zoomed = workspace.read(cx).zoomed.is_some();
                    dock.zoom_layer_open = is_zoomed;
                }
            });
            Self {
                position,
                workspace: workspace.downgrade(),
                panel_entries: Default::default(),
                active_panel_index: None,
                stacked_panel_ids: Vec::new(),
                is_open: false,
                focus_handle: focus_handle.clone(),
                _subscriptions: [focus_subscription, zoom_subscription],
                restoration: DockRestoreState::Restoring { pending: None },
                zoom_layer_open: false,
                modal_layer,
            }
        });

        cx.on_focus_in(&focus_handle, window, {
            let dock = dock.downgrade();
            move |workspace, window, cx| {
                let Some(dock) = dock.upgrade() else {
                    return;
                };
                let Some(panel) = dock.read(cx).active_panel() else {
                    return;
                };
                if panel.is_zoomed(window, cx) {
                    workspace.zoomed = Some(panel.to_any().downgrade());
                    workspace.zoomed_position = Some(position);
                } else {
                    workspace.zoomed = None;
                    workspace.zoomed_position = None;
                }
                cx.emit(Event::ZoomChanged);
                workspace.dismiss_zoomed_items_to_reveal(Some(position), window, cx);
                workspace.update_active_view_for_followers(window, cx)
            }
        })
        .detach();

        cx.observe_in(&dock, window, move |workspace, dock, window, cx| {
            if dock.read(cx).is_open()
                && let Some(panel) = dock.read(cx).active_panel()
                && panel.is_zoomed(window, cx)
            {
                workspace.zoomed = Some(panel.to_any().downgrade());
                workspace.zoomed_position = Some(position);
                cx.emit(Event::ZoomChanged);
                return;
            }
            if workspace.zoomed_position == Some(position) {
                workspace.zoomed = None;
                workspace.zoomed_position = None;
                cx.emit(Event::ZoomChanged);
            }
        })
        .detach();

        dock
    }

    pub fn position(&self) -> DockPosition {
        self.position
    }

    pub fn is_open(&self) -> bool {
        self.is_open
    }

    fn resizable(&self, cx: &App) -> bool {
        !(self.zoom_layer_open || self.modal_layer.read(cx).has_active_modal())
    }

    pub fn panel<T: Panel>(&self) -> Option<Entity<T>> {
        self.panel_entries
            .iter()
            .find_map(|entry| entry.panel.to_any().downcast().ok())
    }

    pub fn panel_index_for_type<T: Panel>(&self) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.to_any().downcast::<T>().is_ok())
    }

    pub fn panel_index_for_persistent_name(&self, ui_name: &str, _cx: &App) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.persistent_name() == ui_name)
    }

    pub fn panel_index_for_proto_id(&self, panel_id: PanelId) -> Option<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.remote_id() == Some(panel_id))
    }

    pub fn panel_for_id(&self, panel_id: EntityId) -> Option<&Arc<dyn PanelHandle>> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel_id)
            .map(|entry| &entry.panel)
    }

    pub fn first_enabled_panel_idx(&mut self, cx: &mut Context<Self>) -> anyhow::Result<usize> {
        self.panel_entries
            .iter()
            .position(|entry| entry.panel.enabled(cx))
            .with_context(|| {
                format!(
                    "Couldn't find any enabled panel for the {} dock.",
                    self.position.label()
                )
            })
    }

    fn active_panel_entry(&self) -> Option<&PanelEntry> {
        self.active_panel_index
            .and_then(|index| self.panel_entries.get(index))
    }

    fn active_panel_entry_mut(&mut self) -> Option<&mut PanelEntry> {
        self.active_panel_index
            .and_then(|index| self.panel_entries.get_mut(index))
    }

    pub fn active_panel_index(&self) -> Option<usize> {
        self.active_panel_index
    }

    pub fn set_open(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open != self.is_open {
            self.restoration.discard_pending();
        }
        self.set_open_internal(open, window, cx);
    }

    fn set_open_internal(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if open != self.is_open {
            self.is_open = open;
            if let Some(active_panel) = self.active_panel_entry() {
                active_panel.panel.set_active(open, window, cx);
            }
            if Self::stacking_enabled(cx) {
                for entry in &self.panel_entries {
                    if self.stacked_panel_ids.contains(&entry.panel.panel_id()) {
                        entry.panel.set_active(open, window, cx);
                    }
                }
            }

            cx.notify();
        }
    }

    pub fn set_panel_zoomed(
        &mut self,
        panel: &AnyView,
        zoomed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for entry in &mut self.panel_entries {
            if entry.panel.panel_id() == panel.entity_id() {
                if zoomed != entry.panel.is_zoomed(window, cx) {
                    entry.panel.set_zoomed(zoomed, window, cx);
                }
            } else if entry.panel.is_zoomed(window, cx) {
                entry.panel.set_zoomed(false, window, cx);
            }
        }

        self.workspace
            .update(cx, |workspace, cx| {
                workspace.serialize_workspace(window, cx);
            })
            .ok();
        cx.notify();
    }

    pub fn zoom_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for entry in &mut self.panel_entries {
            if entry.panel.is_zoomed(window, cx) {
                entry.panel.set_zoomed(false, window, cx);
            }
        }
    }

    pub(crate) fn add_panel<T: Panel>(
        &mut self,
        panel: Entity<T>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let subscriptions = [
            cx.observe(&panel, |_, _, cx| cx.notify()),
            cx.observe_global_in::<SettingsStore>(window, {
                let workspace = workspace.clone();
                let panel = panel.clone();

                move |this, window, cx| {
                    let new_position = panel.read(cx).position(window, cx);
                    if new_position == this.position {
                        return;
                    }

                    let Ok(new_dock) = workspace.update(cx, |workspace, cx| {
                        if panel.is_zoomed(window, cx) {
                            workspace.zoomed_position = Some(new_position);
                        }
                        match new_position {
                            DockPosition::Left => &workspace.left_dock,
                            DockPosition::Bottom => &workspace.bottom_dock,
                            DockPosition::Right => &workspace.right_dock,
                        }
                        .clone()
                    }) else {
                        return;
                    };

                    let source = cx.entity();
                    // Deferred because both docks are updated while this one is borrowed.
                    let panel = panel.clone();
                    window.defer(cx, move |window, cx| {
                        move_panel_between_docks(&panel, &source, &new_dock, window, cx);
                    });
                }
            }),
            {
                let panel = panel.clone();
                let mut last_default_size = panel.read(cx).default_size(window, cx);

                cx.observe_global_in::<SettingsStore>(window, move |this, window, cx| {
                    let default_size = panel.read(cx).default_size(window, cx);
                    if default_size == last_default_size {
                        return;
                    }
                    last_default_size = default_size;

                    let panel_id = Entity::entity_id(&panel);
                    if let Some(entry) = this
                        .panel_entries
                        .iter_mut()
                        .find(|entry| entry.panel.panel_id() == panel_id)
                    {
                        entry.size_state.size = None;
                        entry.panel.size_state_changed(window, cx);
                        cx.notify();
                    }
                })
            },
            cx.subscribe_in(
                &panel,
                window,
                move |this, panel, event, window, cx| match event {
                    PanelEvent::ZoomIn => {
                        this.set_panel_zoomed(&panel.to_any(), true, window, cx);
                        if !PanelHandle::panel_focus_handle(panel, cx).contains_focused(window, cx)
                        {
                            window.focus(&panel.read(cx).activation_focus_handle(cx), cx);
                        }
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace.zoomed = Some(panel.downgrade().into());
                                workspace.zoomed_position =
                                    Some(panel.read(cx).position(window, cx));
                                cx.emit(Event::ZoomChanged);
                            })
                            .ok();
                    }
                    PanelEvent::ZoomOut => {
                        this.set_panel_zoomed(&panel.to_any(), false, window, cx);
                        workspace
                            .update(cx, |workspace, cx| {
                                if workspace.zoomed_position == Some(this.position) {
                                    workspace.zoomed = None;
                                    workspace.zoomed_position = None;
                                    cx.emit(Event::ZoomChanged);
                                }
                                cx.notify();
                            })
                            .ok();
                    }
                    PanelEvent::Activate => {
                        if let Some(ix) = this
                            .panel_entries
                            .iter()
                            .position(|entry| entry.panel.panel_id() == Entity::entity_id(panel))
                        {
                            this.activate_panel(ix, window, cx);
                            this.set_open(true, window, cx);
                            window.focus(&panel.read(cx).activation_focus_handle(cx), cx);
                        }
                    }
                    PanelEvent::Close => {
                        let panel_id = Entity::entity_id(panel);
                        if Self::stacking_enabled(cx) {
                            this.hide_panel(panel_id, window, cx);
                        } else if this
                            .visible_panel()
                            .is_some_and(|p| p.panel_id() == panel_id)
                        {
                            this.set_open(false, window, cx);
                        }
                    }
                },
            ),
        ];

        let index = match self
            .panel_entries
            .binary_search_by_key(&panel.read(cx).activation_priority(), |entry| {
                entry.panel.activation_priority(cx)
            }) {
            Ok(ix) => {
                if cfg!(debug_assertions) {
                    panic!(
                        "Panels `{}` and `{}` have the same activation priority. Each panel must have a unique priority so the status bar order is deterministic.",
                        T::panel_key(),
                        self.panel_entries[ix].panel.panel_key()
                    );
                }
                ix
            }
            Err(ix) => ix,
        };
        if let Some(active_index) = self.active_panel_index.as_mut()
            && *active_index >= index
        {
            *active_index += 1;
        }
        let size_state = panel.read(cx).initial_size_state(window, cx);

        self.panel_entries.insert(
            index,
            PanelEntry {
                panel: Arc::new(panel.clone()),
                size_state,
                _subscriptions: subscriptions,
            },
        );
        self.apply_panel_order(cx);
        let panel_id = Entity::entity_id(&panel);
        PanelStack::ensure_loaded(cx);
        if cx
            .global::<PanelStack>()
            .stacked
            .iter()
            .any(|key| key == T::panel_key())
            && !self.stacked_panel_ids.contains(&panel_id)
        {
            self.stacked_panel_ids.push(panel_id);
        }
        let index = self
            .panel_entries
            .iter()
            .position(|entry| entry.panel.panel_id() == panel_id)
            .unwrap_or(index);

        self.replay_pending_serialized_state(window, cx);

        if panel.read(cx).starts_open(window, cx) {
            self.activate_panel_internal(index, window, cx);
            self.set_open_internal(true, window, cx);
        }

        cx.notify();
        index
    }

    /// Sorts panels by the order the user arranged their buttons in, falling back to
    /// activation priority for panels that were never rearranged.
    fn apply_panel_order(&mut self, cx: &mut App) {
        PanelOrder::ensure_loaded(cx);
        let order = cx.global::<PanelOrder>();
        if order.keys.is_empty() {
            return;
        }
        let active_panel_id = self
            .active_panel_index
            .and_then(|index| self.panel_entries.get(index))
            .map(|entry| entry.panel.panel_id());
        self.panel_entries.sort_by_cached_key(|entry| {
            (
                order.rank(entry.panel.panel_key()),
                entry.panel.activation_priority(cx),
            )
        });
        self.active_panel_index = active_panel_id.and_then(|panel_id| {
            self.panel_entries
                .iter()
                .position(|entry| entry.panel.panel_id() == panel_id)
        });
    }

    fn panel_keys(&self) -> Vec<&'static str> {
        self.panel_entries
            .iter()
            .map(|entry| entry.panel.panel_key())
            .collect()
    }

    pub(crate) fn restore_serialized_state(
        &mut self,
        serialized: DockData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &mut self.restoration {
            DockRestoreState::Restoring { pending } => {
                *pending = Some(serialized);
                self.replay_pending_serialized_state(window, cx);
            }
            DockRestoreState::Finished => {
                let active_panel_missing = serialized
                    .active_panel
                    .as_deref()
                    .filter(|_| serialized.visible)
                    .is_some_and(|name| self.panel_index_for_persistent_name(name, cx).is_none());
                if !active_panel_missing {
                    self.apply_serialized_state(&serialized, window, cx);
                }
            }
        }
    }

    fn replay_pending_serialized_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(serialized) = self.restoration.pending().cloned() else {
            return;
        };
        let waiting_for_active_panel = serialized
            .active_panel
            .as_deref()
            .filter(|_| serialized.visible)
            .is_some_and(|name| self.panel_index_for_persistent_name(name, cx).is_none());
        if waiting_for_active_panel {
            self.set_open_internal(serialized.visible, window, cx);
        } else {
            self.apply_serialized_state(&serialized, window, cx);
            self.restoration.discard_pending();
        }
    }

    fn apply_serialized_state(
        &mut self,
        serialized: &DockData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_panel) = serialized
            .active_panel
            .as_deref()
            .filter(|_| serialized.visible)
            && let Some(idx) = self.panel_index_for_persistent_name(active_panel, cx)
        {
            self.activate_panel_internal(idx, window, cx);
        }
        if serialized.zoom
            && let Some(panel) = self.active_panel()
        {
            panel.set_zoomed(true, window, cx)
        }
        self.set_open_internal(serialized.visible, window, cx);
    }

    pub(crate) fn finish_restoration(&mut self) {
        self.restoration = DockRestoreState::Finished;
    }

    pub fn remove_panel<T: Panel>(
        &mut self,
        panel: &Entity<T>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(panel_ix) = self
            .panel_entries
            .iter()
            .position(|entry| entry.panel.panel_id() == Entity::entity_id(panel))
        {
            if let Some(active_panel_index) = self.active_panel_index.as_mut() {
                match panel_ix.cmp(active_panel_index) {
                    std::cmp::Ordering::Less => {
                        *active_panel_index -= 1;
                    }
                    std::cmp::Ordering::Equal => {
                        self.active_panel_index = None;
                        self.set_open(false, window, cx);
                    }
                    std::cmp::Ordering::Greater => {}
                }
            }

            self.panel_entries.remove(panel_ix);
            self.stacked_panel_ids
                .retain(|id| *id != Entity::entity_id(panel));
            cx.notify();

            true
        } else {
            false
        }
    }

    pub fn panels_len(&self) -> usize {
        self.panel_entries.len()
    }

    pub fn activate_panel(&mut self, panel_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if Some(panel_ix) != self.active_panel_index {
            self.restoration.discard_pending();
        }
        let Some(new_panel_id) = self
            .panel_entries
            .get(panel_ix)
            .map(|entry| entry.panel.panel_id())
        else {
            return;
        };
        let was_stacked = self.stacked_panel_ids.contains(&new_panel_id);
        self.stacked_panel_ids.retain(|id| *id != new_panel_id);

        // While the dock is shown, keep the previous panel shown next to the new one.
        let previous_panel_id = self
            .active_panel_entry()
            .map(|entry| entry.panel.panel_id())
            .filter(|id| *id != new_panel_id && self.is_open && Self::stacking_enabled(cx));
        if let Some(previous_panel_id) = previous_panel_id {
            self.stacked_panel_ids.push(previous_panel_id);
            self.active_panel_index = Some(panel_ix);
            if let Some(entry) = self.active_panel_entry() {
                entry.panel.set_active(true, window, cx);
            }
            self.save_stack(cx);
            cx.notify();
        } else {
            self.activate_panel_internal(panel_ix, window, cx);
            if was_stacked {
                self.save_stack(cx);
            }
        }
    }

    fn stacking_enabled(cx: &App) -> bool {
        WorkspaceSettings::get_global(cx).stack_dock_panels
    }

    /// The panels currently shown in the dock, in button order: the active panel
    /// and, with `stack_dock_panels`, the panels stacked alongside it.
    fn shown_entries(&self, cx: &App) -> Vec<&PanelEntry> {
        if !self.is_open {
            return Vec::new();
        }
        let active_panel_id = self
            .active_panel_entry()
            .map(|entry| entry.panel.panel_id());
        let stacking = Self::stacking_enabled(cx);
        self.panel_entries
            .iter()
            .filter(|entry| {
                let panel_id = entry.panel.panel_id();
                Some(panel_id) == active_panel_id
                    || (stacking && self.stacked_panel_ids.contains(&panel_id))
            })
            .collect()
    }

    pub fn is_panel_shown(&self, panel_id: EntityId, cx: &App) -> bool {
        self.shown_entries(cx)
            .iter()
            .any(|entry| entry.panel.panel_id() == panel_id)
    }

    /// Hides one shown panel, keeping the other stacked panels shown. Closes the
    /// dock when it was the last one.
    pub fn hide_panel(&mut self, panel_id: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        if self.stacked_panel_ids.contains(&panel_id) {
            self.stacked_panel_ids.retain(|id| *id != panel_id);
            if let Some(entry) = self
                .panel_entries
                .iter()
                .find(|entry| entry.panel.panel_id() == panel_id)
            {
                entry.panel.set_active(false, window, cx);
            }
        } else if self
            .active_panel_entry()
            .is_some_and(|entry| entry.panel.panel_id() == panel_id)
        {
            let next_index = self
                .panel_entries
                .iter()
                .position(|entry| self.stacked_panel_ids.contains(&entry.panel.panel_id()));
            match next_index.and_then(|index| Some((index, self.panel_entries.get(index)?))) {
                Some((index, entry)) => {
                    let next_panel_id = entry.panel.panel_id();
                    self.stacked_panel_ids.retain(|id| *id != next_panel_id);
                    self.activate_panel_internal(index, window, cx);
                }
                None => self.set_open(false, window, cx),
            }
        } else {
            return;
        }
        self.save_stack(cx);
        cx.notify();
    }

    fn save_stack(&self, cx: &mut App) {
        PanelStack::ensure_loaded(cx);
        let dock_keys = self.panel_keys();
        let stacked_keys: Vec<String> = self
            .panel_entries
            .iter()
            .filter(|entry| self.stacked_panel_ids.contains(&entry.panel.panel_id()))
            .map(|entry| entry.panel.panel_key().to_string())
            .collect();
        let stack = cx.global_mut::<PanelStack>();
        stack
            .stacked
            .retain(|key| !dock_keys.contains(&key.as_str()));
        stack.stacked.extend(stacked_keys);
        PanelStack::save(cx);
    }

    fn resize_stack(
        &mut self,
        event: &DragMoveEvent<DraggedStackHandle>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let handle = event.drag(cx).clone();
        if handle.dock_id != cx.entity_id() {
            return;
        }
        let keys: Vec<&'static str> = self
            .shown_entries(cx)
            .iter()
            .map(|entry| entry.panel.panel_key())
            .collect();
        let (Some(first_key), Some(second_key)) =
            (keys.get(handle.index), keys.get(handle.index + 1))
        else {
            return;
        };
        let (start, length, pointer) = match self.position.axis() {
            Axis::Horizontal => (
                event.bounds.origin.y,
                event.bounds.size.height,
                event.event.position.y,
            ),
            Axis::Vertical => (
                event.bounds.origin.x,
                event.bounds.size.width,
                event.event.position.x,
            ),
        };
        if length <= px(0.) {
            return;
        }

        PanelStack::ensure_loaded(cx);
        let stack = cx.global_mut::<PanelStack>();
        let flexes: Vec<f32> = keys.iter().map(|key| stack.flex(key)).collect();
        let total: f32 = flexes.iter().sum();
        let before: f32 = flexes.iter().take(handle.index).sum();
        let pair = stack.flex(first_key) + stack.flex(second_key);
        let min_flex = (total * (MIN_STACKED_PANEL_SIZE / length)).min(pair / 2.);
        let pointer_flex = (pointer - start) / length * total;
        let first_flex = (pointer_flex - before).clamp(min_flex, pair - min_flex);
        stack.flexes.insert(first_key.to_string(), first_flex);
        stack
            .flexes
            .insert(second_key.to_string(), pair - first_flex);
        cx.notify();
    }

    fn reset_stack_sizes(&mut self, cx: &mut Context<Self>) {
        PanelStack::ensure_loaded(cx);
        let keys = self.panel_keys();
        let stack = cx.global_mut::<PanelStack>();
        for key in keys {
            stack.flexes.remove(key);
        }
        PanelStack::save(cx);
        cx.notify();
    }

    fn render_panel_stack(&self, entries: &[&PanelEntry], cx: &mut Context<Self>) -> AnyElement {
        PanelStack::ensure_loaded(cx);
        let stack = cx.global::<PanelStack>();
        let colors = cx.theme().colors();
        let stacked_vertically = self.position.axis() == Axis::Horizontal;
        let dock_id = cx.entity_id();
        let mut children = Vec::with_capacity(entries.len() * 2);
        for (index, entry) in entries.iter().enumerate() {
            if index > 0 {
                let handle = div()
                    .id(("panel-stack-resize-handle", index))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(colors.panel_background)
                    .hover(|style| style.bg(colors.border_focused))
                    .map(|this| {
                        if stacked_vertically {
                            this.w_full()
                                .h(STACK_RESIZE_HANDLE_SIZE)
                                .flex_col()
                                .cursor_row_resize()
                                .child(div().w_full().h(px(1.)).bg(colors.border))
                        } else {
                            this.h_full()
                                .w(STACK_RESIZE_HANDLE_SIZE)
                                .flex_row()
                                .cursor_col_resize()
                                .child(div().h_full().w(px(1.)).bg(colors.border))
                        }
                    })
                    .on_drag(
                        DraggedStackHandle {
                            dock_id,
                            index: index - 1,
                        },
                        |handle, _, _, cx| {
                            cx.stop_propagation();
                            cx.new(|_| handle.clone())
                        },
                    )
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|dock, event: &MouseUpEvent, _, cx| {
                            if event.click_count == 2 {
                                dock.reset_stack_sizes(cx);
                            }
                        }),
                    );
                children.push(handle.into_any_element());
            }
            let panel_wrapper = div()
                .id(SharedString::from(entry.panel.panel_key()))
                .relative()
                .overflow_hidden()
                .flex_grow(stack.flex(entry.panel.panel_key()))
                .flex_shrink(1.)
                .flex_basis(relative(0.))
                .map(|this| {
                    if stacked_vertically {
                        this.w_full()
                    } else {
                        this.h_full()
                    }
                })
                .child(
                    entry
                        .panel
                        .to_any()
                        .cached(StyleRefinement::default().v_flex().size_full()),
                );
            children.push(panel_wrapper.into_any_element());
        }

        div()
            .size_full()
            .flex()
            .map(|this| {
                if stacked_vertically {
                    this.flex_col()
                } else {
                    this.flex_row()
                }
            })
            .on_drag_move(cx.listener(Self::resize_stack))
            .on_drop(cx.listener(|_, _: &DraggedStackHandle, _, cx| PanelStack::save(cx)))
            .children(children)
            .into_any_element()
    }

    fn activate_panel_internal(
        &mut self,
        panel_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if Some(panel_ix) != self.active_panel_index {
            if let Some(active_panel) = self.active_panel_entry() {
                active_panel.panel.set_active(false, window, cx);
            }

            self.active_panel_index = Some(panel_ix);
            if let Some(active_panel) = self.active_panel_entry() {
                active_panel.panel.set_active(true, window, cx);
            }

            cx.notify();
        }
    }

    pub fn visible_panel(&self) -> Option<&Arc<dyn PanelHandle>> {
        let entry = self.visible_entry()?;
        Some(&entry.panel)
    }

    pub fn active_panel(&self) -> Option<&Arc<dyn PanelHandle>> {
        let panel_entry = self.active_panel_entry()?;
        Some(&panel_entry.panel)
    }

    fn visible_entry(&self) -> Option<&PanelEntry> {
        if self.is_open {
            self.active_panel_entry()
        } else {
            None
        }
    }

    pub fn zoomed_panel(&self, window: &Window, cx: &App) -> Option<Arc<dyn PanelHandle>> {
        let entry = self.visible_entry()?;
        if entry.panel.is_zoomed(window, cx) {
            Some(entry.panel.clone())
        } else {
            None
        }
    }

    /// Panel buttons focus this before dispatching their action. A zoomed panel isn't rendered
    /// inside its dock, so the dock's own handle would be outside the frame and the action dropped.
    pub(crate) fn panel_button_focus_handle(&self, window: &Window, cx: &App) -> FocusHandle {
        self.zoomed_panel(window, cx)
            .map(|panel| panel.panel_focus_handle(cx))
            .unwrap_or_else(|| self.focus_handle.clone())
    }

    pub fn active_panel_size(&self) -> Option<PanelSizeState> {
        if self.is_open {
            self.active_panel_entry().map(|entry| entry.size_state)
        } else {
            None
        }
    }

    pub fn stored_panel_size(
        &self,
        panel: &dyn PanelHandle,
        window: &Window,
        cx: &App,
    ) -> Option<Pixels> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
            .map(|entry| {
                entry
                    .size_state
                    .size
                    .unwrap_or_else(|| entry.panel.default_size(window, cx))
            })
    }

    pub fn stored_panel_size_state(&self, panel: &dyn PanelHandle) -> Option<PanelSizeState> {
        self.panel_entries
            .iter()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
            .map(|entry| entry.size_state)
    }

    pub fn stored_active_panel_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        if self.is_open {
            self.active_panel_entry().map(|entry| {
                entry
                    .size_state
                    .size
                    .unwrap_or_else(|| entry.panel.default_size(window, cx))
            })
        } else {
            None
        }
    }

    pub fn set_panel_size_state(
        &mut self,
        panel: &dyn PanelHandle,
        size_state: PanelSizeState,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(entry) = self
            .panel_entries
            .iter_mut()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
        {
            entry.size_state = size_state;
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn toggle_panel_flexible_size(
        &mut self,
        panel: &dyn PanelHandle,
        current_size: Option<Pixels>,
        current_flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self
            .panel_entries
            .iter_mut()
            .find(|entry| entry.panel.panel_id() == panel.panel_id())
        else {
            return;
        };
        let currently_flexible = entry.panel.has_flexible_size(window, cx);
        if currently_flexible {
            entry.size_state.size = current_size;
        } else {
            entry.size_state.flex = current_flex;
        }
        let panel_key = entry.panel.panel_key();
        let size_state = entry.size_state;
        let workspace = self.workspace.clone();
        entry
            .panel
            .set_flexible_size(!currently_flexible, window, cx);
        entry.panel.size_state_changed(window, cx);
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    workspace.persist_panel_size_state(panel_key, size_state, cx);
                });
            }
        });
        cx.notify();
    }

    fn resize_active_panel(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let position = self.position;
        if let Some(entry) = self.active_panel_entry_mut() {
            let (panel_key, size_state) =
                resize_panel_entry(position, entry, size, flex, window, cx);

            let workspace = self.workspace.clone();
            cx.defer(move |cx| {
                if let Some(workspace) = workspace.upgrade() {
                    workspace.update(cx, |workspace, cx| {
                        workspace.persist_panel_size_state(panel_key, size_state, cx);
                    });
                }
            });
            cx.notify();
        }
    }

    /// Resizes the active panel and, when this dock is included in
    /// `resize_all_panels_in_dock`, all panels using the same sizing mode.
    pub fn resize_panel_sizes(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.should_resize_all_panels(cx) {
            self.resize_all_panels(size, flex, window, cx);
        } else {
            self.resize_active_panel(size, flex, window, cx);
        }
    }

    /// Resets the active panel and, when this dock is included in
    /// `resize_all_panels_in_dock`, all panels using the same sizing mode.
    pub fn reset_panel_sizes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.should_resize_all_panels(cx) {
            self.reset_all_panel_sizes(window, cx);
        } else {
            self.reset_active_panel_size(window, cx);
        }
    }

    fn reset_active_panel_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = PanelSizeState::default();
        self.resize_active_panel(state.size, state.flex, window, cx);
    }

    fn reset_all_panel_sizes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active_entry) = self.active_panel_entry() else {
            return;
        };
        let size =
            (!panel_uses_flexible_width(self.position, active_entry.panel.as_ref(), window, cx))
                .then(|| active_entry.panel.default_size(window, cx));
        self.resize_all_panels(size, None, window, cx);
    }

    fn should_resize_all_panels(&self, cx: &App) -> bool {
        WorkspaceSettings::get_global(cx)
            .resize_all_panels_in_dock
            .contains(&self.position)
    }

    fn resize_all_panels(
        &mut self,
        size: Option<Pixels>,
        flex: Option<f32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(active_panel_index) = self.active_panel_index else {
            return;
        };

        let active_panel_uses_flexible_width = {
            let Some(active_entry) = self.panel_entries.get(active_panel_index) else {
                return;
            };
            panel_uses_flexible_width(self.position, active_entry.panel.as_ref(), window, cx)
        };
        let mut size_states_to_persist = Vec::new();
        for entry in &mut self.panel_entries {
            if panel_uses_flexible_width(self.position, entry.panel.as_ref(), window, cx)
                == active_panel_uses_flexible_width
            {
                size_states_to_persist.push(resize_panel_entry(
                    self.position,
                    entry,
                    size,
                    flex,
                    window,
                    cx,
                ));
            }
        }

        let workspace = self.workspace.clone();
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    for (panel_key, size_state) in size_states_to_persist {
                        workspace.persist_panel_size_state(panel_key, size_state, cx);
                    }
                });
            }
        });

        cx.notify();
    }

    pub fn toggle_action(&self) -> Box<dyn Action> {
        match self.position {
            DockPosition::Left => crate::ToggleLeftDock.boxed_clone(),
            DockPosition::Bottom => crate::ToggleBottomDock.boxed_clone(),
            DockPosition::Right => crate::ToggleRightDock.boxed_clone(),
        }
    }

    fn dispatch_context(cx: &App) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("Dock");

        dispatch_context
    }

    pub fn clamp_panel_size(&mut self, max_size: Pixels, window: &Window, cx: &mut Context<Self>) {
        let max_size = (max_size - RESIZE_HANDLE_SIZE).abs();
        let mut clamped = false;
        for entry in &mut self.panel_entries {
            let uses_flexible_width =
                panel_uses_flexible_width(self.position, entry.panel.as_ref(), window, cx);
            if uses_flexible_width {
                continue;
            }

            let size = entry
                .size_state
                .size
                .unwrap_or_else(|| entry.panel.default_size(window, cx));
            if size > max_size {
                entry.size_state.size = Some(max_size.max(RESIZE_HANDLE_SIZE));
                clamped = true;
            }
        }
        if clamped {
            cx.notify();
        }
    }

    pub(crate) fn load_persisted_size_state(
        workspace: &Workspace,
        panel_key: &'static str,
        cx: &App,
    ) -> Option<PanelSizeState> {
        let workspace_id = workspace
            .database_id()
            .map(|id| i64::from(id).to_string())
            .or(workspace.session_id())?;
        let kvp = KeyValueStore::global(cx);
        let scope = kvp.scoped(PANEL_SIZE_STATE_KEY);
        scope
            .read(&format!("{workspace_id}:{panel_key}"))
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str::<PanelSizeState>(&json).log_err())
    }
}

impl Render for Dock {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dispatch_context = Self::dispatch_context(cx);
        let panel_stack = {
            let shown_entries = self.shown_entries(cx);
            (shown_entries.len() > 1).then(|| self.render_panel_stack(&shown_entries, cx))
        };
        if let Some(entry) = self.visible_entry() {
            let position = self.position;
            let create_resize_handle = || {
                let handle = div()
                    .id("resize-handle")
                    .on_drag(DraggedDock(position), |dock, _, _, cx| {
                        cx.stop_propagation();
                        cx.new(|_| dock.clone())
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_, _: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|dock, e: &MouseUpEvent, window, cx| {
                            if e.click_count == 2 {
                                dock.reset_panel_sizes(window, cx);
                                dock.workspace
                                    .update(cx, |workspace, cx| {
                                        workspace.serialize_workspace(window, cx);
                                    })
                                    .ok();
                                cx.stop_propagation();
                            }
                        }),
                    )
                    .occlude();
                match self.position() {
                    DockPosition::Left => deferred(
                        handle
                            .absolute()
                            .right(-RESIZE_HANDLE_SIZE / 2.)
                            .top(px(0.))
                            .h_full()
                            .w(RESIZE_HANDLE_SIZE)
                            .cursor_col_resize(),
                    ),
                    DockPosition::Bottom => deferred(
                        handle
                            .absolute()
                            .top(-RESIZE_HANDLE_SIZE / 2.)
                            .left(px(0.))
                            .w_full()
                            .h(RESIZE_HANDLE_SIZE)
                            .cursor_row_resize(),
                    ),
                    DockPosition::Right => deferred(
                        handle
                            .absolute()
                            .top(px(0.))
                            .left(-RESIZE_HANDLE_SIZE / 2.)
                            .h_full()
                            .w(RESIZE_HANDLE_SIZE)
                            .cursor_col_resize(),
                    ),
                }
            };

            let dock = cx.entity();
            div()
                .id("dock-panel")
                .key_context(dispatch_context)
                .track_focus(&self.focus_handle(cx))
                .focus_follows_mouse(WorkspaceSettings::get_global(cx).focus_follows_mouse, cx)
                .relative()
                .flex()
                .bg(cx.theme().colors().panel_background)
                .border_color(cx.theme().colors().border)
                .overflow_hidden()
                .map(|this| match self.position().axis() {
                    // Width and height are always set on the workspace wrapper in
                    // render_dock, so fill whatever space the wrapper provides.
                    Axis::Horizontal => this.w_full().h_full().flex_row(),
                    Axis::Vertical => this.h_full().w_full().flex_col(),
                })
                .map(|this| match self.position() {
                    DockPosition::Left => this.border_r_1(),
                    DockPosition::Right => this.border_l_1(),
                    DockPosition::Bottom => this.border_t_1(),
                })
                .child({
                    if let Some(panel_stack) = panel_stack {
                        panel_stack
                    } else {
                        div()
                            .map(|this| match self.position().axis() {
                                Axis::Horizontal => this.w_full().h_full(),
                                Axis::Vertical => this.h_full().w_full(),
                            })
                            .child(
                                entry
                                    .panel
                                    .to_any()
                                    .cached(StyleRefinement::default().v_flex().size_full()),
                            )
                            .into_any_element()
                    }
                })
                .when(self.resizable(cx), |this| {
                    this.child(create_resize_handle())
                })
                .child(
                    div()
                        .invisible()
                        .absolute()
                        .inset_0()
                        .bg(cx.theme().colors().drop_target_background)
                        .drag_over::<DraggedPanelButton>(|this, _, _, _| this.visible())
                        .on_drop(move |dragged: &DraggedPanelButton, window, cx| {
                            drop_panel_button(dragged, &dock, None, window, cx);
                        }),
                )
        } else {
            div()
                .id("dock-panel")
                .key_context(dispatch_context)
                .track_focus(&self.focus_handle(cx))
        }
    }
}

impl PanelButtons {
    pub fn new(dock: Entity<Dock>, cx: &mut Context<Self>) -> Self {
        Self::new_with_placement(dock, PanelButtonsPosition::StatusBar, cx)
    }

    /// Buttons laid out vertically, for the strips along the window edges.
    pub fn new_for_sides(dock: Entity<Dock>, cx: &mut Context<Self>) -> Self {
        Self::new_with_placement(dock, PanelButtonsPosition::Sides, cx)
    }

    fn new_with_placement(
        dock: Entity<Dock>,
        placement: PanelButtonsPosition,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&dock, |_, _, cx| cx.notify()).detach();
        let settings_subscription = cx.observe_global::<SettingsStore>(|_, cx| cx.notify());
        Self {
            dock,
            placement,
            _settings_subscription: settings_subscription,
        }
    }
}

impl Render for PanelButtons {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if StatusBarSettings::get_global(cx).panel_buttons != self.placement {
            return div().into_any_element();
        }
        let vertical = self.placement == PanelButtonsPosition::Sides;
        let stacking = Dock::stacking_enabled(cx);

        let dock = self.dock.read(cx);
        let active_index = dock.active_panel_index;
        let is_open = dock.is_open;
        let dock_position = dock.position;

        // In the side strips, left and bottom dock buttons live on the left edge and
        // right dock buttons on the right edge, so menus must open towards the center.
        let (menu_anchor, menu_attach) = match (vertical, dock.position) {
            (false, DockPosition::Left) => (Anchor::BottomLeft, Anchor::TopLeft),
            (false, DockPosition::Bottom | DockPosition::Right) => {
                (Anchor::BottomRight, Anchor::TopRight)
            }
            (true, DockPosition::Left) => (Anchor::TopLeft, Anchor::TopRight),
            (true, DockPosition::Bottom) => (Anchor::BottomLeft, Anchor::BottomRight),
            (true, DockPosition::Right) => (Anchor::TopRight, Anchor::TopLeft),
        };

        let dock_entity = self.dock.clone();
        let workspace = dock.workspace.clone();
        let mut buttons: Vec<_> = dock
            .panel_entries
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| {
                let icon = entry.panel.icon(window, cx)?;
                let icon_tooltip = entry
                    .panel
                    .icon_tooltip(window, cx)
                    .ok_or_else(|| {
                        anyhow::anyhow!("can't render a panel button without an icon tooltip")
                    })
                    .log_err()?;
                let name = entry.panel.persistent_name();
                let panel = entry.panel.clone();
                let supports_flexible = panel.supports_flexible_size(cx);
                let currently_flexible = panel.has_flexible_size(window, cx);
                let dock_for_menu = dock_entity.clone();
                let dock_for_drop = dock_entity.clone();
                let dock_for_click = dock_entity.clone();
                let panel_for_drag = panel.clone();
                let workspace_for_menu = workspace.clone();

                let panel_id = entry.panel.panel_id();
                let hides_on_click = stacking && dock.is_panel_shown(panel_id, cx);
                let is_active_button = hides_on_click || (Some(i) == active_index && is_open);
                let (action, tooltip) = if hides_on_click {
                    let tooltip: SharedString = format!("Hide {icon_tooltip}").into();
                    (entry.panel.toggle_action(window, cx), tooltip)
                } else if is_active_button {
                    let action = dock.toggle_action();

                    let tooltip: SharedString =
                        format!("Close {} Dock", dock.position.label()).into();

                    (action, tooltip)
                } else {
                    let action = entry.panel.toggle_action(window, cx);

                    (action, icon_tooltip.into())
                };

                let focus_handle = dock.panel_button_focus_handle(window, cx);
                let icon_label = entry.panel.icon_label(window, cx);

                Some(
                    right_click_menu(name)
                        .menu(move |window, cx| {
                            const POSITIONS: [DockPosition; 3] = [
                                DockPosition::Left,
                                DockPosition::Right,
                                DockPosition::Bottom,
                            ];

                            let panel_hide = panel.hide_button_setting(cx);
                            ContextMenu::build(window, cx, |mut menu, _, cx| {
                                let mut has_position_entries = false;
                                for position in POSITIONS {
                                    if panel.position_is_valid(position, cx) {
                                        let is_current = position == dock_position;
                                        let panel = panel.clone();
                                        menu = menu.toggleable_entry(
                                            format!("Dock {}", position.label()),
                                            is_current,
                                            IconPosition::Start,
                                            None,
                                            move |window, cx| {
                                                if !is_current {
                                                    panel.set_position(position, window, cx);
                                                }
                                            },
                                        );
                                        has_position_entries = true;
                                    }
                                }
                                if supports_flexible {
                                    if has_position_entries {
                                        menu = menu.separator();
                                    }
                                    let panel_for_flex = panel.clone();
                                    let dock_for_flex = dock_for_menu.clone();
                                    let workspace_for_flex = workspace_for_menu.clone();
                                    menu = menu.toggleable_entry(
                                        "Flex Width",
                                        currently_flexible,
                                        IconPosition::Start,
                                        None,
                                        move |window, cx| {
                                            if !currently_flexible {
                                                if let Some(ws) = workspace_for_flex.upgrade() {
                                                    ws.update(cx, |workspace, cx| {
                                                        workspace.toggle_dock_panel_flexible_size(
                                                            &dock_for_flex,
                                                            panel_for_flex.as_ref(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }
                                            }
                                        },
                                    );
                                    let panel_for_fixed = panel.clone();
                                    let dock_for_fixed = dock_for_menu.clone();
                                    let workspace_for_fixed = workspace_for_menu.clone();
                                    menu = menu.toggleable_entry(
                                        "Fixed Width",
                                        !currently_flexible,
                                        IconPosition::Start,
                                        None,
                                        move |window, cx| {
                                            if currently_flexible {
                                                if let Some(ws) = workspace_for_fixed.upgrade() {
                                                    ws.update(cx, |workspace, cx| {
                                                        workspace.toggle_dock_panel_flexible_size(
                                                            &dock_for_fixed,
                                                            panel_for_fixed.as_ref(),
                                                            window,
                                                            cx,
                                                        );
                                                    });
                                                }
                                            }
                                        },
                                    );
                                }
                                if let Some(hide) = panel_hide {
                                    menu = crate::status_bar::add_hide_button_entry(
                                        menu.separator(),
                                        hide,
                                    );
                                }
                                menu
                            })
                        })
                        .anchor(menu_anchor)
                        .attach(menu_attach)
                        .trigger(move |is_active, _window, _cx| {
                            // Include active state in element ID to invalidate the cached
                            // tooltip when panel state changes (e.g., via keyboard shortcut)
                            let button = IconButton::new((name, is_active_button as u64), icon)
                                .icon_size(if vertical {
                                    IconSize::Medium
                                } else {
                                    IconSize::Small
                                })
                                .when(vertical, |this| this.size(ButtonSize::Large))
                                .toggle_state(is_active_button)
                                .tab_index(0isize)
                                .aria_label(icon_tooltip)
                                .on_click({
                                    let action = action.boxed_clone();
                                    let dock = dock_for_click.clone();
                                    move |_, window, cx| {
                                        if hides_on_click {
                                            dock.update(cx, |dock, cx| {
                                                dock.hide_panel(panel_id, window, cx)
                                            });
                                            return;
                                        }
                                        window.focus(&focus_handle, cx);
                                        window.dispatch_action(action.boxed_clone(), cx)
                                    }
                                })
                                .when(!is_active, |this| {
                                    this.tooltip(move |_window, cx| {
                                        if hides_on_click {
                                            Tooltip::simple(tooltip.clone(), cx)
                                        } else {
                                            Tooltip::for_action(tooltip.clone(), &*action, cx)
                                        }
                                    })
                                });

                            div()
                                .id(name)
                                .relative()
                                .on_drag(
                                    DraggedPanelButton {
                                        panel: panel_for_drag.clone(),
                                        icon,
                                    },
                                    |dragged, _, _, cx| cx.new(|_| dragged.clone()),
                                )
                                .drag_over::<DraggedPanelButton>(|style, _, _, cx| {
                                    style.bg(cx.theme().colors().drop_target_background)
                                })
                                .on_drop({
                                    let dock = dock_for_drop.clone();
                                    move |dragged: &DraggedPanelButton, window, cx| {
                                        cx.stop_propagation();
                                        drop_panel_button(dragged, &dock, Some(name), window, cx);
                                    }
                                })
                                .child(button)
                                .when_some(
                                    icon_label
                                        .clone()
                                        .filter(|_| !is_active_button)
                                        .and_then(|label| label.parse::<usize>().ok()),
                                    |this, count| this.child(CountBadge::new(count)),
                                )
                        }),
                )
            })
            .collect();

        let drop_area_id = SharedString::from(format!("panel-buttons-{dock_position:?}"));
        let drop_on_area = {
            let dock = dock_entity;
            move |dragged: &DraggedPanelButton, window: &mut Window, cx: &mut App| {
                drop_panel_button(dragged, &dock, None, window, cx);
            }
        };

        if vertical {
            // Keep a minimum size so an empty group can still receive a dropped button.
            return v_flex()
                .id(drop_area_id)
                .when(dock_position != DockPosition::Bottom, |this| this.flex_1())
                .w_full()
                .min_h_6()
                .min_w_6()
                .rounded_sm()
                .gap_1()
                .drag_over::<DraggedPanelButton>(|style, _, _, cx| {
                    style.bg(cx.theme().colors().drop_target_background)
                })
                .on_drop(drop_on_area)
                .children(buttons)
                .into_any_element();
        }

        if dock_position == DockPosition::Right {
            buttons.reverse();
        }

        let has_buttons = !buttons.is_empty();

        h_flex()
            .id(drop_area_id)
            .gap_1()
            .min_w_6()
            .min_h_6()
            .rounded_sm()
            .drag_over::<DraggedPanelButton>(|style, _, _, cx| {
                style.bg(cx.theme().colors().drop_target_background)
            })
            .on_drop(drop_on_area)
            .when(
                has_buttons
                    && (dock.position == DockPosition::Bottom
                        || dock.position == DockPosition::Right),
                |this| this.child(Divider::vertical().color(DividerColor::Border)),
            )
            .children(buttons)
            .when(has_buttons && dock.position == DockPosition::Left, |this| {
                this.child(Divider::vertical().color(DividerColor::Border))
            })
            .into_any_element()
    }
}

impl StatusItemView for PanelButtons {
    fn set_active_pane_item(
        &mut self,
        _active_pane_item: Option<&dyn crate::ItemHandle>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        // Nothing to do, panel buttons don't depend on the active center item
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        // Panel buttons are hidden on a per-panel basis through each panel
        // button's own context menu.
        None
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test {
    use super::*;
    use gpui::{App, Context, Window, actions, div};

    pub struct TestPanel {
        pub position: DockPosition,
        pub zoomed: bool,
        pub active: bool,
        /// Keeps track of the values provided to [`Self::set_active`], to allow
        /// inspecting whether the panel was activated or deactivated.
        pub activation_history: Vec<bool>,
        pub focus_handle: FocusHandle,
        pub activation_focus_handle: Option<FocusHandle>,
        pub default_size: Pixels,
        pub flexible: bool,
        pub activation_priority: u32,
        pub pane: Option<Entity<Pane>>,
    }
    actions!(test_only, [ToggleTestPanel]);

    impl EventEmitter<PanelEvent> for TestPanel {}

    impl TestPanel {
        pub fn new(position: DockPosition, activation_priority: u32, cx: &mut App) -> Self {
            Self {
                position,
                zoomed: false,
                active: false,
                activation_history: Vec::new(),
                focus_handle: cx.focus_handle(),
                activation_focus_handle: None,
                default_size: px(300.),
                flexible: false,
                activation_priority,
                pane: None,
            }
        }

        pub fn new_flexible(
            position: DockPosition,
            activation_priority: u32,
            cx: &mut App,
        ) -> Self {
            Self {
                flexible: true,
                ..Self::new(position, activation_priority, cx)
            }
        }

        pub fn new_with_activation_child(
            position: DockPosition,
            activation_priority: u32,
            cx: &mut App,
        ) -> Self {
            Self {
                activation_focus_handle: Some(cx.focus_handle()),
                ..Self::new(position, activation_priority, cx)
            }
        }
    }

    impl Render for TestPanel {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("test")
                .track_focus(&self.focus_handle(cx))
                .children(self.activation_focus_handle.iter().map(|focus_handle| {
                    div().id("test-activation-child").track_focus(focus_handle)
                }))
        }
    }

    impl Panel for TestPanel {
        fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
            self.activation_focus_handle
                .clone()
                .unwrap_or_else(|| self.focus_handle(cx))
        }

        fn persistent_name() -> &'static str {
            "TestPanel"
        }

        fn panel_key() -> &'static str {
            "TestPanel"
        }

        fn position(&self, _window: &Window, _: &App) -> super::DockPosition {
            self.position
        }

        fn position_is_valid(&self, _: super::DockPosition) -> bool {
            true
        }

        fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
            self.position = position;
            cx.update_global::<SettingsStore, _>(|_, _| {});
        }

        fn default_size(&self, _window: &Window, _: &App) -> Pixels {
            self.default_size
        }

        fn initial_size_state(&self, _window: &Window, _: &App) -> PanelSizeState {
            PanelSizeState {
                size: None,
                flex: None,
            }
        }

        fn supports_flexible_size(&self) -> bool {
            self.flexible
        }

        fn has_flexible_size(&self, _window: &Window, _: &App) -> bool {
            self.flexible
        }

        fn set_flexible_size(
            &mut self,
            flexible: bool,
            _window: &mut Window,
            _cx: &mut Context<Self>,
        ) {
            self.flexible = flexible;
        }

        fn icon(&self, _window: &Window, _: &App) -> Option<ui::IconName> {
            None
        }

        fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
            None
        }

        fn toggle_action(&self) -> Box<dyn Action> {
            ToggleTestPanel.boxed_clone()
        }

        fn is_zoomed(&self, _window: &Window, _: &App) -> bool {
            self.zoomed
        }

        fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, _cx: &mut Context<Self>) {
            self.zoomed = zoomed;
        }

        fn set_active(&mut self, active: bool, _window: &mut Window, _cx: &mut Context<Self>) {
            self.active = active;
            self.activation_history.push(active);
        }

        fn activation_priority(&self) -> u32 {
            self.activation_priority
        }

        fn pane(&self) -> Option<Entity<Pane>> {
            self.pane.clone()
        }
    }

    impl Focusable for TestPanel {
        fn focus_handle(&self, _cx: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }
}
