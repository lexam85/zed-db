//! Form for adding and editing a connection: database type, fields or a one-line URL,
//! SSH tunnel, "Test connection". Saves one entry of `databases.json` in place.

use crate::config::{self, ConnectionConfig, DbKind};
use std::path::PathBuf;
use crate::config_edit::{self, SshParts, UrlParts};
use crate::driver::{self, PasswordRequired};
use crate::registry::Registry;
use anyhow::{Result, bail};
use editor::{Editor, EditorEvent};
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, PathPromptOptions, Render, Subscription, Task,
};
use gpui_tokio::Tokio;
use ui::{
    Checkbox, Divider, Label, LabelSize, Switch, ToggleButtonGroup, ToggleButtonGroupStyle, ToggleButtonSimple,
    ToggleState, Tooltip, prelude::*,
};
use workspace::{ModalView, Workspace};

const PASSWORD_HINT: &str = "Stored in the system keychain unless “Save password in file” is checked";

const KINDS: [DbKind; 4] = [DbKind::Mysql, DbKind::Postgres, DbKind::Sqlite, DbKind::Mongo];

pub fn open(workspace: &mut Workspace, existing: Option<String>, window: &mut Window, cx: &mut Context<Workspace>) {
    let registry = Registry::global(cx);
    let state = existing.and_then(|name| {
        registry
            .read(cx)
            .conn(&name)
            .map(|state| (state.config.clone(), state.project.clone()))
    });
    let project_root = crate::workspace_roots(workspace, cx).into_iter().next();
    let place = match state {
        Some((config, original_project)) => {
            let to_project = original_project.is_some();
            let project_root = original_project.clone().or(project_root);
            workspace.toggle_modal(window, cx, |window, cx| {
                ConnectionForm::new(
                    Some(config),
                    None,
                    Place { original_project, project_root, to_project },
                    window,
                    cx,
                )
            });
            return;
        }
        None => Place { original_project: None, project_root, to_project: false },
    };
    workspace.toggle_modal(window, cx, |window, cx| ConnectionForm::new(None, None, place, window, cx));
}

/// A new connection with fields filled in (from `.env`, docker-compose…), saved to the project.
pub fn open_prefilled(
    workspace: &mut Workspace,
    config: ConnectionConfig,
    password: Option<String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project_root = crate::workspace_roots(workspace, cx).into_iter().next();
    let to_project = project_root.is_some();
    workspace.toggle_modal(window, cx, |window, cx| {
        ConnectionForm::new(
            None,
            Some((config, password)),
            Place { original_project: None, project_root, to_project },
            window,
            cx,
        )
    });
}

/// Which `databases.json` the connection lives in and goes to.
struct Place {
    original_project: Option<PathBuf>,
    project_root: Option<PathBuf>,
    to_project: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Fields,
    Url,
}

struct Message {
    text: String,
    color: Color,
}

pub struct ConnectionForm {
    original: Option<ConnectionConfig>,
    place: Place,
    kind: DbKind,
    mode: Mode,
    use_ssh: bool,
    password_in_file: bool,
    read_only: bool,
    name: Entity<Editor>,
    host: Entity<Editor>,
    port: Entity<Editor>,
    user: Entity<Editor>,
    password: Entity<Editor>,
    database: Entity<Editor>,
    url: Entity<Editor>,
    path: Entity<Editor>,
    ssh_host: Entity<Editor>,
    ssh_user: Entity<Editor>,
    ssh_port: Entity<Editor>,
    ssh_key: Entity<Editor>,
    ssh_extra: Entity<Editor>,
    ssh_hosts: Vec<String>,
    message: Option<Message>,
    testing: bool,
    confirm_delete: bool,
    task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

fn field(text: &str, placeholder: &str, window: &mut Window, cx: &mut Context<ConnectionForm>) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_placeholder_text(placeholder, window, cx);
        editor.set_text(text, window, cx);
        editor
    })
}

fn text_of(editor: &Entity<Editor>, cx: &App) -> String {
    editor.read(cx).text(cx).trim().to_string()
}

fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

impl ConnectionForm {
    fn new(
        original: Option<ConnectionConfig>,
        prefill: Option<(ConnectionConfig, Option<String>)>,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (prefill, prefill_password) = prefill.unzip();
        let config = original.clone().or(prefill);
        let get = |f: fn(&ConnectionConfig) -> Option<String>| config.as_ref().and_then(f).unwrap_or_default();
        let kind = config.as_ref().map_or(DbKind::Postgres, |c| c.kind);
        let ssh = parse_ssh_of(config.as_ref());

        let name = field(&get(|c| Some(c.name.clone())), "e.g. prod-db", window, cx);
        let host = field(&get(|c| c.host.clone()), "127.0.0.1", window, cx);
        let port = field(&get(|c| c.port.map(|p| p.to_string())), "", window, cx);
        let user = field(&get(|c| c.user.clone()), "", window, cx);
        let password = field(&get(|c| c.password.clone()), "", window, cx);
        password.update(cx, |editor, cx| {
            editor.set_masked(true, cx);
            if let Some(Some(prefilled)) = &prefill_password {
                editor.set_text(prefilled.as_str(), window, cx);
            }
        });
        let database = field(&get(|c| c.database.clone()), "", window, cx);
        let url = field(&get(|c| c.url.clone()), "", window, cx);
        let path = field(&get(|c| c.path.clone()), "~/projects/app/db.sqlite", window, cx);
        let ssh_host = field(&ssh.host, "alias or address", window, cx);
        let ssh_user = field(&ssh.user, "from ssh config", window, cx);
        let ssh_port = field(&ssh.port, "22", window, cx);
        let ssh_key = field(&ssh.key, "ssh-agent / default key", window, cx);
        let ssh_extra = field(&ssh.extra, "-J jump-host", window, cx);

        let editors = [
            &name, &host, &port, &user, &password, &database, &url, &path, &ssh_host, &ssh_user, &ssh_port,
            &ssh_key, &ssh_extra,
        ];
        let subscriptions = editors
            .into_iter()
            .map(|editor| {
                cx.subscribe(editor, |this: &mut Self, _, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::BufferEdited) {
                        this.confirm_delete = false;
                        cx.notify();
                    }
                })
            })
            .collect();

        let editing = config.is_some();
        let mut this = Self {
            kind,
            mode: if config.as_ref().is_some_and(|c| c.url.is_some()) { Mode::Url } else { Mode::Fields },
            use_ssh: config.as_ref().is_some_and(|c| c.ssh.is_some()),
            password_in_file: config.as_ref().is_some_and(|c| c.password.is_some()),
            read_only: config.as_ref().is_some_and(|c| c.read_only),
            original,
            place,
            name,
            host,
            port,
            user,
            password,
            database,
            url,
            path,
            ssh_host,
            ssh_user,
            ssh_port,
            ssh_key,
            ssh_extra,
            ssh_hosts: config_edit::ssh_config_hosts(),
            message: None,
            testing: false,
            confirm_delete: false,
            task: None,
            _subscriptions: subscriptions,
        };
        this.update_placeholders(editing, window, cx);
        this.name.focus_handle(cx).focus(window, cx);
        this
    }

    fn update_placeholders(&mut self, editing: bool, window: &mut Window, cx: &mut Context<Self>) {
        let kind = self.kind;
        let port = kind.default_port().to_string();
        self.port.update(cx, |e, cx| e.set_placeholder_text(&port, window, cx));
        let (user, database) = match kind {
            DbKind::Mysql => ("root", "optional"),
            DbKind::Postgres => ("postgres", "postgres"),
            _ => ("optional", "admin"),
        };
        self.user.update(cx, |e, cx| e.set_placeholder_text(user, window, cx));
        self.database.update(cx, |e, cx| e.set_placeholder_text(database, window, cx));
        self.url
            .update(cx, |e, cx| e.set_placeholder_text(config_edit::url_example(kind), window, cx));
        let password = if editing && !self.password_in_file {
            "empty keeps the saved one"
        } else {
            "optional"
        };
        self.password.update(cx, |e, cx| e.set_placeholder_text(password, window, cx));
    }

    fn target_project(&self) -> Option<&std::path::Path> {
        self.place.to_project.then_some(self.place.project_root.as_deref()).flatten()
    }

    fn editing(&self) -> bool {
        self.original.is_some()
    }

    fn set_kind(&mut self, kind: DbKind, window: &mut Window, cx: &mut Context<Self>) {
        if kind == self.kind {
            return;
        }
        // A port that was just the old default follows the type.
        if text_of(&self.port, cx) == self.kind.default_port().to_string() {
            self.port.update(cx, |e, cx| e.set_text("", window, cx));
        }
        if self.mode == Mode::Url {
            let url = text_of(&self.url, cx);
            if !url.is_empty() && let Some((_, rest)) = url.split_once("://") {
                let url = format!("{}://{rest}", config_edit::schemes(kind)[0]);
                self.url.update(cx, |e, cx| e.set_text(url, window, cx));
            }
        }
        self.kind = kind;
        self.message = None;
        let editing = self.editing();
        self.update_placeholders(editing, window, cx);
        cx.notify();
    }

    fn url_parts_from_fields(&self, cx: &App) -> UrlParts {
        UrlParts {
            host: non_empty(text_of(&self.host, cx)),
            port: text_of(&self.port, cx).parse().ok(),
            user: non_empty(text_of(&self.user, cx)),
            password: None,
            database: non_empty(text_of(&self.database, cx)),
        }
    }

    fn set_mode(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if mode == self.mode {
            return;
        }
        match mode {
            Mode::Url => {
                let url = config_edit::build_url(self.kind, &self.url_parts_from_fields(cx));
                self.url.update(cx, |e, cx| e.set_text(url, window, cx));
            }
            Mode::Fields => {
                let url = text_of(&self.url, cx);
                if !url.is_empty() {
                    match config_edit::parse_url(self.kind, &url) {
                        Ok(parts) => {
                            let set = |editor: &Entity<Editor>, value: Option<String>, window: &mut Window, cx: &mut Context<Self>| {
                                editor.update(cx, |e, cx| e.set_text(value.unwrap_or_default(), window, cx))
                            };
                            set(&self.host, parts.host, window, cx);
                            set(&self.port, parts.port.map(|p| p.to_string()), window, cx);
                            set(&self.user, parts.user, window, cx);
                            set(&self.database, parts.database, window, cx);
                            if parts.password.is_some() {
                                set(&self.password, parts.password, window, cx);
                            }
                        }
                        Err(error) => {
                            self.message = Some(Message {
                                text: format!("Can't split into fields: {error:#}"),
                                color: Color::Warning,
                            });
                            cx.notify();
                            return;
                        }
                    }
                }
            }
        }
        self.mode = mode;
        self.message = None;
        cx.notify();
    }

    fn ssh_parts(&self, cx: &App) -> SshParts {
        SshParts {
            host: text_of(&self.ssh_host, cx),
            user: text_of(&self.ssh_user, cx),
            port: text_of(&self.ssh_port, cx),
            key: text_of(&self.ssh_key, cx),
            extra: text_of(&self.ssh_extra, cx),
        }
    }

    /// The entry to write, and the password that goes to the keychain instead of the file.
    fn build(&self, cx: &App) -> Result<(ConnectionConfig, Option<String>)> {
        let name = text_of(&self.name, cx);
        if name.is_empty() {
            bail!("Name is required");
        }
        if name.contains('/') {
            bail!("Name can't contain “/”");
        }
        let kind = self.kind;
        let mut config = ConnectionConfig {
            name,
            kind,
            host: None,
            port: None,
            user: None,
            password: None,
            database: None,
            path: None,
            ssh: None,
            url: None,
            read_only: self.read_only,
        };
        let mut password = non_empty(self.password.read(cx).text(cx));
        if kind == DbKind::Sqlite {
            let path = text_of(&self.path, cx);
            if path.is_empty() {
                bail!("Database file is required");
            }
            config.path = Some(path);
            return Ok((config, None));
        }
        match self.mode {
            Mode::Url => {
                let url = text_of(&self.url, cx);
                if url.is_empty() {
                    bail!("URL is required, e.g. {}", config_edit::url_example(kind));
                }
                let (url, url_password) = config_edit::split_url_password(kind, &url)?;
                config.url = Some(url);
                password = password.or(url_password);
            }
            Mode::Fields => {
                config.host = non_empty(text_of(&self.host, cx));
                let port = text_of(&self.port, cx);
                if !port.is_empty() {
                    config.port = Some(port.parse().map_err(|_| anyhow::anyhow!("Port must be a number"))?);
                }
                config.user = non_empty(text_of(&self.user, cx));
                config.database = non_empty(text_of(&self.database, cx));
            }
        }
        if self.use_ssh {
            let ssh = self.ssh_parts(cx);
            if ssh.host.is_empty() {
                bail!("SSH host is required");
            }
            if !ssh.port.is_empty() && ssh.port.parse::<u16>().is_err() {
                bail!("SSH port must be a number");
            }
            config.ssh = config_edit::build_ssh(&ssh);
        }
        if self.password_in_file {
            config.password = password.take();
        }
        Ok((config, password))
    }

    fn show(&mut self, text: impl Into<String>, color: Color, cx: &mut Context<Self>) {
        self.message = Some(Message { text: text.into(), color });
        cx.notify();
    }

    fn test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (config, password) = match self.build(cx) {
            Ok(built) => built,
            Err(error) => return self.show(format!("{error:#}"), Color::Error, cx),
        };
        // An empty password field while editing means "the one already saved".
        let stored = match (&password, &self.original) {
            (None, Some(original)) if config.password.is_none() => Some(
                Registry::global(cx).update(cx, |registry, cx| registry.stored_password(original, cx)),
            ),
            _ => None,
        };
        self.testing = true;
        self.show(
            if config.ssh.is_some() { "Opening SSH tunnel…" } else { "Connecting…" },
            Color::Muted,
            cx,
        );
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let password = match stored {
                Some(stored) => stored.await,
                None => password,
            };
            let result = Tokio::spawn_result(cx, async move { driver::probe(config, password).await }).await;
            this.update(cx, |this, cx| {
                this.testing = false;
                match result {
                    Ok(text) => this.show(text, Color::Success, cx),
                    Err(error) if error.downcast_ref::<PasswordRequired>().is_some() => this.show(
                        "Authentication failed: check the password",
                        Color::Error,
                        cx,
                    ),
                    Err(error) => this.show(format!("{error:#}"), Color::Error, cx),
                }
            })
            .ok();
        }));
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let (config, password) = match self.build(cx) {
            Ok(built) => built,
            Err(error) => return self.show(format!("{error:#}"), Color::Error, cx),
        };
        let target = config::config_path_for(self.target_project());
        let source = config::config_path_for(self.place.original_project.as_deref());
        let result = match &self.original {
            // Moved between the global and the project file.
            Some(original) if source != target => config_edit::save_connection(&target, None, Some(&config))
                .and_then(|()| config_edit::save_connection(&source, Some(&original.name), None)),
            original => {
                config_edit::save_connection(&target, original.as_ref().map(|c| c.name.as_str()), Some(&config))
            }
        };
        if let Err(error) = result {
            return self.show(format!("{error:#}"), Color::Error, cx);
        }
        let original = self.original.clone();
        Registry::global(cx).update(cx, |registry, cx| {
            registry.connection_saved(original.as_ref(), Some(&config), password, cx)
        });
        cx.emit(DismissEvent);
    }

    fn delete(&mut self, cx: &mut Context<Self>) {
        let Some(original) = self.original.clone() else {
            return;
        };
        if !self.confirm_delete {
            self.confirm_delete = true;
            cx.notify();
            return;
        }
        let source = config::config_path_for(self.place.original_project.as_deref());
        if let Err(error) = config_edit::save_connection(&source, Some(&original.name), None) {
            return self.show(format!("{error:#}"), Color::Error, cx);
        }
        Registry::global(cx).update(cx, |registry, cx| registry.connection_saved(Some(&original), None, None, cx));
        cx.emit(DismissEvent);
    }

    fn browse_path(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select".into()),
        });
        let path_editor = self.path.clone();
        cx.spawn_in(window, async move |_, cx| {
            if let Ok(Ok(Some(paths))) = paths.await
                && let Some(path) = paths.into_iter().next()
            {
                let home = paths::home_dir();
                let text = match path.strip_prefix(home) {
                    Ok(rest) => format!("~/{}", rest.display()),
                    Err(_) => path.display().to_string(),
                };
                path_editor.update_in(cx, |e, window, cx| e.set_text(text, window, cx)).ok();
            }
        })
        .detach();
    }

    fn visible_editors(&self) -> Vec<Entity<Editor>> {
        let mut editors = vec![self.name.clone()];
        if self.kind == DbKind::Sqlite {
            editors.push(self.path.clone());
            return editors;
        }
        match self.mode {
            Mode::Url => editors.extend([self.url.clone(), self.password.clone()]),
            Mode::Fields => editors.extend([
                self.host.clone(),
                self.port.clone(),
                self.user.clone(),
                self.password.clone(),
                self.database.clone(),
            ]),
        }
        if self.use_ssh {
            editors.extend([
                self.ssh_host.clone(),
                self.ssh_user.clone(),
                self.ssh_port.clone(),
                self.ssh_key.clone(),
                self.ssh_extra.clone(),
            ]);
        }
        editors
    }

    fn move_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let editors = self.visible_editors();
        let current = editors
            .iter()
            .position(|e| e.focus_handle(cx).contains_focused(window, cx));
        let next = match (current, forward) {
            (Some(i), true) => (i + 1) % editors.len(),
            (Some(i), false) => (i + editors.len() - 1) % editors.len(),
            (None, _) => 0,
        };
        editors[next].focus_handle(cx).focus(window, cx);
    }

    // -- rendering ----------------------------------------------------------------------------

    fn input(&self, editor: &Entity<Editor>, cx: &App) -> Div {
        div()
            .flex_1()
            .min_w_0()
            .px_2()
            .py_1()
            .rounded_sm()
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().editor_background)
            .child(editor.clone())
    }

    fn row(&self, label: &'static str, hint: Option<&'static str>, content: impl IntoElement) -> impl IntoElement {
        h_flex()
            .gap_2()
            .child(
                h_flex()
                    .w(rems(8.5))
                    .flex_none()
                    .gap_0p5()
                    .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                    .when_some(hint, |this, hint| this.child(help(label, hint))),
            )
            .child(content)
    }

    fn render_fields(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_1p5()
            .when(self.mode == Mode::Fields, |this| {
                this.child(
                    self.row(
                        "Host / Port",
                        self.use_ssh.then_some("As seen from the SSH server, usually 127.0.0.1"),
                        h_flex()
                            .flex_1()
                            .gap_1()
                            .child(self.input(&self.host, cx))
                            .child(self.input(&self.port, cx).flex_none().w(rems(6.))),
                    ),
                )
                .child(self.row("User", None, self.input(&self.user, cx)))
                .child(self.row("Password", Some(PASSWORD_HINT), self.input(&self.password, cx)))
                .child(self.row("Database", None, self.input(&self.database, cx)))
            })
            .when(self.mode == Mode::Url, |this| {
                this.child(self.row(
                    "URL",
                    Some("A password in the URL is moved to the keychain on save"),
                    self.input(&self.url, cx),
                ))
                .child(self.row("Password", Some(PASSWORD_HINT), self.input(&self.password, cx)))
            })
    }

    fn render_ssh(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        v_flex()
            .gap_1p5()
            .child(self.row(
                "SSH Tunnel",
                Some("Forwards the database port over ssh -L. Key-based auth only."),
                Switch::new("db-form-ssh", ToggleState::from(self.use_ssh)).on_click({
                    let this = this.clone();
                    move |state, _, cx| {
                        this.update(cx, |this, cx| {
                            this.use_ssh = *state == ToggleState::Selected;
                            this.message = None;
                            cx.notify();
                        })
                        .ok();
                    }
                }),
            ))
            .when(self.use_ssh, |el| {
                el.child(self.row(
                    "SSH Host",
                    Some("Host alias from ~/.ssh/config or an address"),
                    self.input(&self.ssh_host, cx),
                ))
                    .when(!self.ssh_hosts.is_empty(), |el| {
                        el.child(
                            h_flex()
                                .pl(rems(9.))
                                .gap_1()
                                .flex_wrap()
                                .children(self.ssh_hosts.iter().take(10).enumerate().map(|(index, host)| {
                                    let host = host.clone();
                                    let this = this.clone();
                                    Button::new(("db-form-ssh-host", index), host.clone())
                                        .label_size(LabelSize::XSmall)
                                        .style(ButtonStyle::Subtle)
                                        .tooltip(Tooltip::text("From ~/.ssh/config"))
                                        .on_click(move |_, window, cx| {
                                            this.update(cx, |this, cx| {
                                                this.ssh_host.update(cx, |e, cx| e.set_text(host.as_str(), window, cx));
                                                cx.notify();
                                            })
                                            .ok();
                                        })
                                })),
                        )
                    })
                    .child(
                        self.row(
                            "User / Port",
                            None,
                            h_flex()
                                .flex_1()
                                .gap_1()
                                .child(self.input(&self.ssh_user, cx))
                                .child(self.input(&self.ssh_port, cx).flex_none().w(rems(6.))),
                        ),
                    )
                    .child(self.row("Identity File", None, self.input(&self.ssh_key, cx)))
                    .child(self.row(
                        "Extra Args",
                        Some("Passed to ssh as is"),
                        self.input(&self.ssh_extra, cx),
                    ))
            })
    }

    fn render_preview(&self, cx: &App) -> Option<AnyElement> {
        let (config, _) = self.build(cx).ok()?;
        let url = (self.kind != DbKind::Sqlite && self.mode == Mode::Fields)
            .then(|| config_edit::build_url(self.kind, &self.url_parts_from_fields(cx)));
        Some(
            v_flex()
                .gap_0p5()
                .p_2()
                .rounded_sm()
                .bg(cx.theme().colors().editor_background)
                .child(Label::new("databases.json").size(LabelSize::XSmall).color(Color::Muted))
                .child(Label::new(config_edit::entry_json(&config)).size(LabelSize::XSmall).buffer_font(cx))
                .when_some(url, |this, url| {
                    this.child(Label::new("URL").size(LabelSize::XSmall).color(Color::Muted))
                        .child(Label::new(url).size(LabelSize::XSmall).buffer_font(cx))
                })
                .into_any_element(),
        )
    }
}

/// A "?" icon that explains a field in a tooltip.
fn help(id: &'static str, text: &'static str) -> impl IntoElement {
    div()
        .id(SharedString::new_static(id))
        .child(Icon::new(IconName::CircleHelp).size(IconSize::XSmall).color(Color::Muted))
        .tooltip(Tooltip::text(text))
}

fn parse_ssh_of(config: Option<&ConnectionConfig>) -> SshParts {
    config
        .and_then(|c| c.ssh.as_deref())
        .map(config_edit::parse_ssh)
        .unwrap_or_default()
}

impl EventEmitter<DismissEvent> for ConnectionForm {}

impl Focusable for ConnectionForm {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.name.focus_handle(cx)
    }
}

impl ModalView for ConnectionForm {}

impl Render for ConnectionForm {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        let kind_index = KINDS.iter().position(|k| *k == self.kind).unwrap_or(0);
        let kinds = KINDS.map(|kind| {
            let this = this.clone();
            ToggleButtonSimple::new(kind.label(), move |_, window, cx| {
                this.update(cx, |this, cx| this.set_kind(kind, window, cx)).ok();
            })
        });
        let modes = [(Mode::Fields, "Fields"), (Mode::Url, "URL")].map(|(mode, label)| {
            let this = this.clone();
            ToggleButtonSimple::new(label, move |_, window, cx| {
                this.update(cx, |this, cx| this.set_mode(mode, window, cx)).ok();
            })
        });
        let title = match &self.original {
            Some(original) => format!("Edit Connection: {}", original.name),
            None => "New Connection".to_string(),
        };
        let preview = self.render_preview(cx);

        v_flex()
            .key_context("DbConnectionForm")
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| this.save(cx)))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::SelectNext, window, cx| this.move_focus(true, window, cx)))
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, window, cx| this.move_focus(false, window, cx)))
            .w(rems(40.))
            .elevation_3(cx)
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(Label::new(title)),
            )
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .child(self.row("Name", Some("Used in “-- db: name” headers of query files"), self.input(&self.name, cx)))
                    .when_some(self.place.project_root.clone(), |el, root| {
                        let project_name = root
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "Project".to_string());
                        let places = [(false, "Global".to_string()), (true, format!("Project: {project_name}"))].map(
                            |(to_project, label)| {
                                let this = this.clone();
                                ToggleButtonSimple::new(label, move |_, _, cx| {
                                    this.update(cx, |this, cx| {
                                        this.place.to_project = to_project;
                                        cx.notify();
                                    })
                                    .ok();
                                })
                            },
                        );
                        el.child(self.row(
                            "Save To",
                            Some("Project connections live in .zed/databases.json and can be committed; passwords stay in the keychain"),
                            ToggleButtonGroup::single_row("db-form-place", places)
                                .style(ToggleButtonGroupStyle::Outlined)
                                .label_size(LabelSize::Small)
                                .auto_width()
                                .selected_index(usize::from(self.place.to_project)),
                        ))
                    })
                    .child(
                        self.row(
                            "Type",
                            None,
                            ToggleButtonGroup::single_row("db-form-kind", kinds)
                                .style(ToggleButtonGroupStyle::Outlined)
                                .label_size(LabelSize::Small)
                                .auto_width()
                                .selected_index(kind_index),
                        ),
                    )
                    .when(self.kind == DbKind::Sqlite, |el| {
                        el.child(
                            self.row(
                                "File",
                                None,
                                h_flex().flex_1().gap_1().child(self.input(&self.path, cx)).child(
                                    Button::new("db-form-browse", "Browse…")
                                        .label_size(LabelSize::Small)
                                        .on_click(cx.listener(|this, _, window, cx| this.browse_path(window, cx))),
                                ),
                            ),
                        )
                    })
                    .when(self.kind != DbKind::Sqlite, |el| {
                        el.child(
                            self.row(
                                "Define By",
                                None,
                                ToggleButtonGroup::single_row("db-form-mode", modes)
                                    .style(ToggleButtonGroupStyle::Outlined)
                                    .label_size(LabelSize::Small)
                                    .auto_width()
                                    .selected_index(if self.mode == Mode::Fields { 0 } else { 1 }),
                            ),
                        )
                        .child(self.render_fields(cx))
                    })
                    .child(
                        h_flex()
                            .gap_4()
                            .when(self.kind != DbKind::Sqlite, |el| {
                                el.child(
                                    Checkbox::new("db-form-pw-file", ToggleState::from(self.password_in_file))
                                        .label("Save password in file")
                                        .label_size(LabelSize::Small)
                                        .on_click(cx.listener(|this, state: &ToggleState, window, cx| {
                                            this.password_in_file = *state == ToggleState::Selected;
                                            let editing = this.editing();
                                            this.update_placeholders(editing, window, cx);
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                Checkbox::new("db-form-read-only", ToggleState::from(self.read_only))
                                    .label("Read-only")
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(|this, state: &ToggleState, _, cx| {
                                        this.read_only = *state == ToggleState::Selected;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when(self.kind != DbKind::Sqlite, |el| {
                        el.child(Divider::horizontal()).child(self.render_ssh(cx))
                    })
                    .children(preview)
                    .when_some(self.message.as_ref(), |el, message| {
                        el.child(Label::new(message.text.clone()).size(LabelSize::Small).color(message.color))
                    }),
            )
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_1()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .when(self.editing(), |el| {
                        el.child(
                            Button::new(
                                "db-form-delete",
                                if self.confirm_delete { "Confirm Delete" } else { "Delete" },
                            )
                            .label_size(LabelSize::Small)
                            .color(Color::Error)
                            .on_click(cx.listener(|this, _, _, cx| this.delete(cx))),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("db-form-test", if self.testing { "Testing…" } else { "Test Connection" })
                            .label_size(LabelSize::Small)
                            .disabled(self.testing)
                            .start_icon(Icon::new(IconName::PlayOutlined).size(IconSize::Small))
                            .on_click(cx.listener(|this, _, window, cx| this.test(window, cx))),
                    )
                    .child(
                        Button::new("db-form-cancel", "Cancel")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("db-form-save", "Save")
                            .label_size(LabelSize::Small)
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    ),
            )
    }
}
