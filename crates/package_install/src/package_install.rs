//! Quick fixes for imports of packages that are not installed: the language server reports the
//! import (Pyright's `reportMissingImports`, TypeScript's 2307/7016), and the fix runs the
//! project's package manager in a terminal, then restarts the language server.

use collections::{HashMap, HashSet};
use editor::{CodeActionProvider, Editor};
use gpui::{App, Entity, Task, WeakEntity, Window};
use language::{Buffer, Point, ToOffset as _, ToPoint as _};
use lsp::{LanguageServerId, NumberOrString};
use project::{CodeAction, LspAction, Project, ProjectTransaction};
use std::cell::RefCell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use task::{RevealStrategy, SpawnInTerminal, TaskId};

pub fn init(cx: &mut App) {
    cx.observe_new(|editor: &mut Editor, _window, cx| {
        if !editor.mode().is_full() {
            return;
        }
        let Some(project) = editor.project().map(|project| project.downgrade()) else {
            return;
        };
        editor.add_code_action_provider(Rc::new(InstallProvider {
            project,
            editor: cx.entity().downgrade(),
            plans: RefCell::default(),
        }));
    })
    .detach();
}

/// Not a real server: marks actions of this provider.
const SERVER_ID: LanguageServerId = LanguageServerId(usize::MAX - 0x50);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Missing {
    /// A Python module, by its import name.
    Python(String),
    /// An npm package; `dev` for type declarations.
    Node { package: String, dev: bool },
}

/// What a diagnostic with `code` over `text` (the import's module) asks to install.
pub fn missing_from(code: &str, text: &str) -> Option<Missing> {
    let valid = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '@' | '/'))
    };
    match code {
        "reportMissingImports" | "reportMissingModuleSource" | "import-error" | "unresolved-import" => {
            let module = text.trim().split('.').next()?.to_string();
            valid(&module).then_some(Missing::Python(module))
        }
        "2307" | "2792" | "7016" => {
            let spec = text.trim().trim_matches(|c| matches!(c, '\'' | '"' | '`'));
            if spec.starts_with('.') || spec.starts_with('/') || !valid(spec.trim_start_matches("node:")) {
                return None;
            }
            let (package, dev) = node_package(spec, code == "7016");
            Some(Missing::Node { package, dev })
        }
        _ => None,
    }
}

const NODE_BUILTINS: &[&str] = &[
    "assert", "buffer", "child_process", "crypto", "dns", "events", "fs", "http", "https", "net", "os",
    "path", "process", "readline", "stream", "timers", "tls", "url", "util", "worker_threads", "zlib",
];

/// The npm package of an import specifier, and whether it goes to dev dependencies.
fn node_package(spec: &str, types: bool) -> (String, bool) {
    let mut parts = spec.split('/');
    let first = parts.next().unwrap_or_default();
    let package = if first.starts_with('@') {
        format!("{first}/{}", parts.next().unwrap_or_default())
    } else {
        first.to_string()
    };
    if spec.starts_with("node:") || NODE_BUILTINS.contains(&package.as_str()) {
        return ("@types/node".into(), true);
    }
    if types {
        let name = package.trim_start_matches('@').replace('/', "__");
        return (format!("@types/{name}"), true);
    }
    (package, false)
}

/// PyPI names of modules whose import name differs.
pub fn python_package(module: &str) -> &str {
    match module {
        "PIL" => "Pillow",
        "yaml" => "PyYAML",
        "cv2" => "opencv-python",
        "sklearn" => "scikit-learn",
        "bs4" => "beautifulsoup4",
        "dotenv" => "python-dotenv",
        "jwt" => "PyJWT",
        "MySQLdb" => "mysqlclient",
        "psycopg2" => "psycopg2-binary",
        "dateutil" => "python-dateutil",
        "google" => "google-api-python-client",
        "attr" => "attrs",
        "magic" => "python-magic",
        "serial" => "pyserial",
        "usb" => "pyusb",
        "Crypto" => "pycryptodome",
        "OpenSSL" => "pyOpenSSL",
        "docx" => "python-docx",
        "fitz" => "PyMuPDF",
        "gi" => "PyGObject",
        "win32api" | "win32con" | "win32gui" => "pywin32",
        other => other,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub title: String,
    pub command: String,
    pub cwd: PathBuf,
    /// `requirements.txt` to add the package to once installed.
    pub requirements: Option<(PathBuf, String)>,
}

/// Directories from `dir` up to `root` (or just `dir` when it is outside `root`).
fn ancestors_within<'a>(dir: &'a Path, root: &'a Path) -> impl Iterator<Item = &'a Path> {
    let inside = dir.starts_with(root);
    dir.ancestors().take_while(move |d| if inside { d.starts_with(root) } else { *d == dir })
}

fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) { venv.join("Scripts").join("python.exe") } else { venv.join("bin").join("python") }
}

pub fn python_plan(module: &str, file_dir: &Path, root: &Path) -> Plan {
    let package = python_package(module).to_string();
    const MARKERS: &[&str] = &["pyproject.toml", "uv.lock", "poetry.lock", "pdm.lock", "requirements.txt", "setup.py", ".venv", "venv"];
    let dir = ancestors_within(file_dir, root)
        .find(|d| MARKERS.iter().any(|m| d.join(m).exists()))
        .unwrap_or(if file_dir.starts_with(root) { root } else { file_dir })
        .to_path_buf();
    let pyproject = std::fs::read_to_string(dir.join("pyproject.toml")).unwrap_or_default();
    let tool = |name: &str, command: String| Plan {
        title: format!("Install {package} ({name})"),
        command,
        cwd: dir.clone(),
        requirements: None,
    };
    if dir.join("uv.lock").exists() || pyproject.contains("[tool.uv") {
        return tool("uv", format!("uv add {package}"));
    }
    if dir.join("poetry.lock").exists() || pyproject.contains("[tool.poetry") {
        return tool("poetry", format!("poetry add {package}"));
    }
    if dir.join("pdm.lock").exists() || pyproject.contains("[tool.pdm") {
        return tool("pdm", format!("pdm add {package}"));
    }
    let requirements = Some(dir.join("requirements.txt"))
        .filter(|path| path.exists())
        .map(|path| (path, package.clone()));
    let venv = [".venv", "venv", "env"].into_iter().find(|name| venv_python(&dir.join(name)).exists());
    match venv {
        Some(venv) => Plan {
            title: format!("Install {package} into {venv}"),
            command: format!("{} -m pip install {package}", venv_python(Path::new(venv)).display()),
            cwd: dir,
            requirements,
        },
        None => {
            let python = if cfg!(windows) { "python" } else { "python3" };
            Plan {
                title: format!("Create .venv and install {package}"),
                command: format!(
                    "{python} -m venv .venv && {} -m pip install {package}",
                    venv_python(Path::new(".venv")).display()
                ),
                cwd: dir,
                requirements,
            }
        }
    }
}

pub fn node_plan(package: &str, dev: bool, file_dir: &Path, root: &Path) -> Plan {
    let dir = ancestors_within(file_dir, root)
        .find(|d| d.join("package.json").exists())
        .unwrap_or(if file_dir.starts_with(root) { root } else { file_dir })
        .to_path_buf();
    let lock = |name: &str| ancestors_within(&dir, root).any(|d| d.join(name).exists());
    let (tool, add, dev_flag) = if lock("pnpm-lock.yaml") {
        ("pnpm", "pnpm add", "-D")
    } else if lock("yarn.lock") {
        ("yarn", "yarn add", "-D")
    } else if lock("bun.lockb") || lock("bun.lock") {
        ("bun", "bun add", "-d")
    } else {
        ("npm", "npm install", "-D")
    };
    let flag = if dev { format!(" {dev_flag}") } else { String::new() };
    Plan {
        title: format!("Install {package}{} ({tool})", if dev { " as dev dependency" } else { "" }),
        command: format!("{add}{flag} {package}"),
        cwd: dir,
        requirements: None,
    }
}

fn add_requirement(path: &Path, package: &str) -> std::io::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let listed = text.lines().any(|line| {
        let name: String = line
            .trim()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            .collect();
        name.eq_ignore_ascii_case(package)
    });
    if listed {
        return Ok(());
    }
    let separator = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
    std::fs::write(path, format!("{text}{separator}{package}\n"))
}

struct InstallProvider {
    project: WeakEntity<Project>,
    editor: WeakEntity<Editor>,
    /// Plans of the offered actions, by title.
    plans: RefCell<HashMap<String, Plan>>,
}

impl CodeActionProvider for InstallProvider {
    fn id(&self) -> Arc<str> {
        "package_install".into()
    }

    fn code_actions(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<text::Anchor>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Vec<CodeAction>>> {
        let buffer = buffer.read(cx);
        let Some(file) = buffer.file().and_then(|file| file.as_local()) else {
            return Task::ready(Ok(Vec::new()));
        };
        let path = file.abs_path(cx);
        let Some(file_dir) = path.parent() else {
            return Task::ready(Ok(Vec::new()));
        };
        let root = self
            .project
            .upgrade()
            .and_then(|project| project.read(cx).worktree_for_id(file.worktree_id(cx), cx))
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .unwrap_or_else(|| file_dir.to_path_buf());
        let snapshot = buffer.snapshot();
        let start_row = range.start.to_point(&snapshot).row;
        let end_row = range.end.to_point(&snapshot).row;
        let lines = Point::new(start_row, 0).to_offset(&snapshot)
            ..Point::new(end_row, snapshot.line_len(end_row)).to_offset(&snapshot);

        let mut actions = Vec::new();
        let mut seen = HashSet::default();
        let mut plans = self.plans.borrow_mut();
        for entry in snapshot.diagnostics_in_range::<_, usize>(lines, false) {
            let code = match &entry.diagnostic.code {
                Some(NumberOrString::String(code)) => code.clone(),
                Some(NumberOrString::Number(code)) => code.to_string(),
                None => continue,
            };
            let text: String = snapshot.text_for_range(entry.range.clone()).collect();
            let plan = match missing_from(&code, &text) {
                Some(Missing::Python(module)) => python_plan(&module, file_dir, &root),
                Some(Missing::Node { package, dev }) => node_plan(&package, dev, file_dir, &root),
                None => continue,
            };
            if !seen.insert(plan.title.clone()) {
                continue;
            }
            actions.push(CodeAction {
                server_id: SERVER_ID,
                range: snapshot.anchor_before(entry.range.start)..snapshot.anchor_after(entry.range.end),
                lsp_action: LspAction::Action(Box::new(lsp::CodeAction {
                    title: plan.title.clone(),
                    kind: Some(lsp::CodeActionKind::QUICKFIX),
                    ..Default::default()
                })),
                resolved: true,
            });
            plans.insert(plan.title.clone(), plan);
        }
        Task::ready(Ok(actions))
    }

    fn apply_code_action(
        &self,
        buffer: Entity<Buffer>,
        action: CodeAction,
        _push_to_history: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<ProjectTransaction>> {
        let Some(plan) = self.plans.borrow().get(action.lsp_action.title()).cloned() else {
            return Task::ready(Err(anyhow::anyhow!("The install action is out of date")));
        };
        let Some(workspace) = self.editor.upgrade().and_then(|editor| editor.read(cx).workspace()) else {
            return Task::ready(Err(anyhow::anyhow!("No workspace")));
        };
        let spawn = SpawnInTerminal {
            id: TaskId(format!("package_install: {}", plan.command)),
            full_label: plan.command.clone(),
            label: plan.title.clone(),
            command: Some(plan.command.clone()),
            command_label: plan.command.clone(),
            cwd: Some(plan.cwd.clone()),
            reveal: RevealStrategy::Always,
            show_summary: true,
            show_command: true,
            show_rerun: true,
            ..Default::default()
        };
        let run = workspace.update(cx, |workspace, cx| workspace.spawn_in_terminal(spawn, window, cx));
        let project = self.project.clone();
        cx.spawn(async move |cx| {
            let Some(Ok(status)) = run.await else {
                return;
            };
            if !status.success() {
                return;
            }
            if let Some((path, package)) = &plan.requirements
                && let Err(error) = add_requirement(path, package)
            {
                log::error!("package_install: adding {package} to requirements.txt: {error}");
            }
            // Picks up the new packages (and a new .venv).
            project
                .update(cx, |project, cx| {
                    project.restart_language_servers_for_buffers(vec![buffer], HashSet::default(), cx)
                })
                .ok();
        })
        .detach();
        Task::ready(Ok(ProjectTransaction::default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics() {
        assert_eq!(missing_from("reportMissingImports", "psycopg.rows"), Some(Missing::Python("psycopg".into())));
        assert_eq!(missing_from("reportMissingImports", ".local"), None);
        assert_eq!(missing_from("reportUndefinedVariable", "x"), None);
        let node = |package: &str, dev| Some(Missing::Node { package: package.into(), dev });
        assert_eq!(missing_from("2307", "'lodash/fp'"), node("lodash", false));
        assert_eq!(missing_from("2307", "\"@tanstack/react-query/x\""), node("@tanstack/react-query", false));
        assert_eq!(missing_from("2307", "'node:fs'"), node("@types/node", true));
        assert_eq!(missing_from("7016", "'@scope/pkg'"), node("@types/scope__pkg", true));
        assert_eq!(missing_from("2307", "'./local'"), None);
        assert_eq!(python_package("yaml"), "PyYAML");
    }

    #[test]
    fn plans() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let app = root.join("app");
        std::fs::create_dir_all(&app).unwrap();

        let plan = python_plan("psycopg", &app, root);
        assert_eq!(plan.title, "Create .venv and install psycopg");
        assert_eq!(plan.cwd, root);

        std::fs::write(root.join("requirements.txt"), "requests==2.0").unwrap();
        std::fs::create_dir_all(venv_python(&root.join(".venv")).parent().unwrap()).unwrap();
        std::fs::write(venv_python(&root.join(".venv")), "").unwrap();
        let plan = python_plan("yaml", &app, root);
        assert_eq!(plan.title, "Install PyYAML into .venv");
        let (requirements, package) = plan.requirements.unwrap();
        add_requirement(&requirements, &package).unwrap();
        add_requirement(&requirements, &package).unwrap();
        assert_eq!(std::fs::read_to_string(&requirements).unwrap(), "requests==2.0\nPyYAML\n");

        std::fs::write(app.join("pyproject.toml"), "[tool.poetry]\n").unwrap();
        assert_eq!(python_plan("x", &app, root).command, "poetry add x");

        std::fs::write(app.join("package.json"), "{}").unwrap();
        std::fs::write(root.join("pnpm-lock.yaml"), "").unwrap();
        let plan = node_plan("@types/node", true, &app.join("src"), root);
        assert_eq!((plan.command.as_str(), plan.cwd.as_path()), ("pnpm add -D @types/node", app.as_path()));
    }
}
