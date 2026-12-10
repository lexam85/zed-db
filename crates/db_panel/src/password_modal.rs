//! Asks for a database password; on a successful connection it is saved to the keychain.

use crate::registry::Registry;
use editor::Editor;
use gpui::{DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Task};
use ui::{Label, LabelSize, prelude::*};
use workspace::{ModalView, Workspace};

pub fn ask(workspace: &mut Workspace, name: String, window: &mut Window, cx: &mut Context<Workspace>) {
    workspace.toggle_modal(window, cx, |window, cx| PasswordModal::new(name, window, cx));
}

pub struct PasswordModal {
    name: String,
    editor: Entity<Editor>,
    error: Option<String>,
    connecting: bool,
    task: Option<Task<()>>,
}

impl PasswordModal {
    fn new(name: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_masked(true, cx);
            editor.set_placeholder_text("Password", window, cx);
            editor
        });
        editor.focus_handle(cx).focus(window, cx);
        Self {
            name,
            editor,
            error: None,
            connecting: false,
            task: None,
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let password = self.editor.read(cx).text(cx);
        let name = self.name.clone();
        let session = Registry::global(cx).update(cx, |registry, cx| registry.session(&name, Some(password), cx));
        self.connecting = true;
        self.error = None;
        cx.notify();
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = session.await;
            this.update(cx, |this, cx| match result {
                Ok(_) => cx.emit(DismissEvent),
                Err(error) => {
                    this.connecting = false;
                    this.error = Some(format!("{error:#}"));
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

impl EventEmitter<DismissEvent> for PasswordModal {}

impl Focusable for PasswordModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl ModalView for PasswordModal {}

impl Render for PasswordModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("DbPasswordModal")
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .w(rems(28.))
            .p_3()
            .gap_2()
            .elevation_3(cx)
            .child(Label::new(format!("Password for {}", self.name)))
            .child(
                div()
                    .px_2()
                    .py_1()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .rounded_sm()
                    .child(self.editor.clone()),
            )
            .child(
                Label::new(if self.connecting {
                    "Connecting…".to_string()
                } else {
                    self.error.clone().unwrap_or_else(|| {
                        "Enter to connect. Saved to the system keychain.".to_string()
                    })
                })
                .size(LabelSize::Small)
                .color(if self.error.is_some() { Color::Error } else { Color::Muted }),
            )
    }
}
