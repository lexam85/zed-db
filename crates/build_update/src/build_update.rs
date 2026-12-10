//! Updates for this fork's own builds, which don't come from zed.dev.
//!
//! A build opts in at compile time:
//! - `ZED_UPDATE_FEED`: `http(s)://host` serving `builds/latest.txt` and `builds/<name>` (Linux
//!   binaries), or `github:owner/repo` whose latest release has `Zed-aarch64.zip` (macOS app);
//! - `ZED_BUILD_NAME`: the name of this build, e.g. `zed-v1.31.0-ce52d70929` (on Linux the binary's
//!   own file name is used when unset).
//!
//! Without a feed nothing runs. With one, the build checks for a newer build after startup and
//! every few hours, offers it in a notification, installs it on request and restarts.

use anyhow::{Context as _, Result, anyhow, bail};
use futures::AsyncReadExt as _;
use gpui::{App, AppContext as _, Context, Entity, Global, Task};
use http_client::{AsyncBody, HttpClient};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use util::ResultExt as _;
use workspace::notifications::simple_message_notification::MessageNotification;
use workspace::notifications::{NotificationId, dismiss_app_notification, show_app_notification};

const FIRST_CHECK_DELAY: Duration = Duration::from_secs(30);
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
const MAC_ASSET: &str = "Zed-aarch64.zip";
const KEEP_LINUX_BUILDS: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Feed {
    /// Base URL serving `builds/latest.txt` and `builds/<name>`.
    Http(String),
    /// `owner/repo` on GitHub, whose latest release carries the app.
    GitHub(String),
}

impl Feed {
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if let Some(repo) = text.strip_prefix("github:") {
            return (repo.split('/').count() == 2).then(|| Feed::GitHub(repo.to_string()));
        }
        (text.starts_with("http://") || text.starts_with("https://"))
            .then(|| Feed::Http(text.trim_end_matches('/').to_string()))
    }
}

#[derive(Clone, Debug)]
struct Release {
    name: String,
    url: String,
}

#[derive(Clone, Debug, PartialEq)]
enum State {
    Idle,
    Checking,
    Installing(String),
    /// Installed, waiting for a restart.
    Installed(String),
}

struct Updater {
    feed: Feed,
    current: String,
    state: State,
    /// A build the user chose not to install now; not offered again until a newer one appears.
    dismissed: Option<String>,
    _poll: Task<()>,
}

struct GlobalUpdater(Entity<Updater>);

impl Global for GlobalUpdater {}

struct BuildUpdateNotification;

fn notification_id() -> NotificationId {
    NotificationId::unique::<BuildUpdateNotification>()
}

/// A valid build name: also a file name on disk and a release tag.
fn valid_name(name: &str) -> bool {
    name.starts_with("zed-v")
        && name.len() < 100
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn current_build_name() -> Option<String> {
    if let Some(name) = option_env!("ZED_BUILD_NAME").filter(|n| valid_name(n)) {
        return Some(name.to_string());
    }
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let name = exe.file_name()?.to_str()?.to_string();
    valid_name(&name).then_some(name)
}

pub fn init(cx: &mut App) {
    let Some(feed) = option_env!("ZED_UPDATE_FEED").and_then(Feed::parse) else {
        return;
    };
    let Some(current) = current_build_name() else {
        log::info!("build_update: no build name, update checks are off");
        return;
    };
    let updater = cx.new(|cx| Updater {
        feed,
        current,
        state: State::Idle,
        dismissed: None,
        _poll: cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FIRST_CHECK_DELAY).await;
            loop {
                if this.update(cx, |this: &mut Updater, cx| this.check(false, cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(CHECK_INTERVAL).await;
            }
        }),
    });
    cx.set_global(GlobalUpdater(updater.clone()));
    cx.set_global(auto_update::ManualCheckHandler(Arc::new(move |_, cx| {
        updater.update(cx, |updater, cx| updater.check(true, cx));
    })));
}

impl Updater {
    /// Looks for a newer build; `manual` also reports "up to date" and errors.
    fn check(&mut self, manual: bool, cx: &mut Context<Self>) {
        match &self.state {
            State::Idle => {}
            State::Installed(name) => {
                if manual {
                    show_restart(name.clone(), cx);
                }
                return;
            }
            State::Checking | State::Installing(_) => return,
        }
        self.state = State::Checking;
        let feed = self.feed.clone();
        let http = cx.http_client();
        cx.spawn(async move |this, cx| {
            let result = latest_release(&feed, http).await;
            this.update(cx, |this, cx| {
                this.state = State::Idle;
                match result {
                    Ok(release) if release.name != this.current => {
                        if manual || this.dismissed.as_deref() != Some(release.name.as_str()) {
                            show_available(this.current.clone(), release, cx);
                        }
                    }
                    Ok(_) => {
                        if manual {
                            show_message(format!("This is the latest build: {}", this.current), cx);
                        }
                    }
                    Err(error) => {
                        log::warn!("build_update: checking for a new build: {error:#}");
                        if manual {
                            show_message(format!("Couldn't check for a new build: {error:#}"), cx);
                        }
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn install(&mut self, release: Release, cx: &mut Context<Self>) {
        if !matches!(self.state, State::Idle) {
            return;
        }
        self.state = State::Installing(release.name.clone());
        show_message(format!("Downloading {}…", release.name), cx);
        let http = cx.http_client();
        cx.spawn(async move |this, cx| {
            let name = release.name.clone();
            let result = cx.background_spawn(async move { install(release, http).await }).await;
            this.update(cx, |this, cx| match result {
                Ok(restart_path) => {
                    this.state = State::Installed(name.clone());
                    if let Some(path) = restart_path {
                        cx.set_restart_path(path);
                    }
                    show_restart(name, cx);
                }
                Err(error) => {
                    this.state = State::Idle;
                    log::error!("build_update: installing {name}: {error:#}");
                    show_message(format!("Couldn't install {name}: {error:#}"), cx);
                }
            })
            .ok();
        })
        .detach();
    }
}

fn show_message(text: String, cx: &mut App) {
    dismiss_app_notification(&notification_id(), cx);
    show_app_notification(notification_id(), cx, move |cx| {
        let text = text.clone();
        cx.new(|cx| MessageNotification::new(text, cx).show_suppress_button(false))
    });
}

fn show_available(current: String, release: Release, cx: &mut App) {
    dismiss_app_notification(&notification_id(), cx);
    show_app_notification(notification_id(), cx, move |cx| {
        let release = release.clone();
        let current = current.clone();
        cx.new(|cx| {
            let install = release.clone();
            let later = release.name.clone();
            MessageNotification::new(format!("New build available: {}\nYou have {current}.", release.name), cx)
                .with_title("Zed update")
                .primary_message("Install and Restart")
                .primary_on_click(move |_, cx| {
                    let release = install.clone();
                    if let Some(updater) = cx.try_global::<GlobalUpdater>().map(|g| g.0.clone()) {
                        updater.update(cx, |updater, cx| updater.install(release, cx));
                    }
                })
                .secondary_message("Later")
                .secondary_on_click(move |_, cx| {
                    if let Some(updater) = cx.try_global::<GlobalUpdater>().map(|g| g.0.clone()) {
                        let name = later.clone();
                        updater.update(cx, |updater, _| updater.dismissed = Some(name));
                    }
                    dismiss_app_notification(&notification_id(), cx);
                })
                .show_suppress_button(false)
        })
    });
}

fn show_restart(name: String, cx: &mut App) {
    dismiss_app_notification(&notification_id(), cx);
    show_app_notification(notification_id(), cx, move |cx| {
        let name = name.clone();
        cx.new(|cx| {
            MessageNotification::new(format!("Installed {name}. Restart Zed to use it."), cx)
                .primary_message("Restart Now")
                .primary_on_click(|_, cx| workspace::reload(cx))
                .show_suppress_button(false)
        })
    });
}

async fn read_text(http: &Arc<dyn HttpClient>, url: &str) -> Result<String> {
    let mut response = http.get(url, AsyncBody::default(), true).await?;
    let mut text = String::new();
    response.body_mut().read_to_string(&mut text).await?;
    if !response.status().is_success() {
        bail!("{url}: HTTP {}", response.status());
    }
    Ok(text)
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

async fn latest_release(feed: &Feed, http: Arc<dyn HttpClient>) -> Result<Release> {
    let release = match feed {
        Feed::Http(base) => {
            let name = read_text(&http, &format!("{base}/builds/latest.txt")).await?.trim().to_string();
            let url = format!("{base}/builds/{name}");
            Release { name, url }
        }
        Feed::GitHub(repo) => {
            let text = read_text(&http, &format!("https://api.github.com/repos/{repo}/releases/latest")).await?;
            let release: GitHubRelease = serde_json::from_str(&text).context("GitHub release")?;
            let asset = release
                .assets
                .into_iter()
                .find(|asset| asset.name == MAC_ASSET)
                .ok_or_else(|| anyhow!("release {} has no {MAC_ASSET}", release.tag_name))?;
            Release { name: release.tag_name, url: asset.browser_download_url }
        }
    };
    if !valid_name(&release.name) {
        bail!("unexpected build name {:?}", release.name);
    }
    Ok(release)
}

async fn download(http: &Arc<dyn HttpClient>, url: &str, path: &Path) -> Result<()> {
    let mut response = http.get(url, AsyncBody::default(), true).await?;
    if !response.status().is_success() {
        bail!("{url}: HTTP {}", response.status());
    }
    let mut file = smol::fs::File::create(path).await.with_context(|| format!("creating {}", path.display()))?;
    futures::io::copy(response.body_mut(), &mut file).await.context("downloading")?;
    futures::AsyncWriteExt::flush(&mut file).await?;
    Ok(())
}

/// Installs `release`; returns the path to start on restart, when it differs from the current one.
async fn install(release: Release, http: Arc<dyn HttpClient>) -> Result<Option<PathBuf>> {
    let exe = std::env::current_exe()?.canonicalize()?;
    if cfg!(target_os = "macos") {
        install_mac(&release, &http, &exe).await.map(|()| None)
    } else {
        install_linux(&release, &http, &exe).await.map(Some)
    }
}

/// Linux: `<dir>/<name>` next to the running build, `<dir>/current` pointing at it.
async fn install_linux(release: &Release, http: &Arc<dyn HttpClient>, exe: &Path) -> Result<PathBuf> {
    let dir = exe.parent().context("no build directory")?.to_path_buf();
    let target = dir.join(&release.name);
    if !target.exists() {
        let partial = dir.join(format!("{}.part", release.name));
        download(http, &release.url, &partial).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&partial, &target)?;
    }
    let current = dir.join("current");
    #[cfg(unix)]
    {
        let temporary = dir.join(".current.new");
        std::fs::remove_file(&temporary).ok();
        std::os::unix::fs::symlink(&release.name, &temporary)?;
        std::fs::rename(&temporary, &current)?;
    }
    prune_linux_builds(&dir, &[release.name.as_str(), exe.file_name().and_then(|n| n.to_str()).unwrap_or("")]);
    Ok(current)
}

fn prune_linux_builds(dir: &Path, keep: &[&str]) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut builds: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(|n| valid_name(n) && !n.ends_with(".part")))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    builds.sort_by_key(|build| std::cmp::Reverse(build.0));
    for (_, path) in builds.into_iter().skip(KEEP_LINUX_BUILDS) {
        if !keep.iter().any(|k| path.file_name().and_then(|n| n.to_str()) == Some(k)) {
            std::fs::remove_file(&path).log_err();
        }
    }
}

/// macOS: replaces the running `.app` bundle with the one from the release's zip.
async fn install_mac(release: &Release, http: &Arc<dyn HttpClient>, exe: &Path) -> Result<()> {
    let app = exe
        .ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .context("not running from an .app bundle")?
        .to_path_buf();
    let parent = app.parent().context("no folder around the app")?;
    // Unpack next to the app: a rename across volumes would fail.
    let staging = parent.join(format!(".{}-update", release.name));
    std::fs::remove_dir_all(&staging).ok();
    std::fs::create_dir_all(&staging).with_context(|| format!("can't write to {}", parent.display()))?;
    let result = async {
        let zip = staging.join(MAC_ASSET);
        download(http, &release.url, &zip).await?;
        let output = util::command::new_command("ditto")
            .args(["-x", "-k"])
            .arg(&zip)
            .arg(&staging)
            .output()
            .await?;
        if !output.status.success() {
            bail!("unpacking: {}", String::from_utf8_lossy(&output.stderr));
        }
        let new_app = std::fs::read_dir(&staging)?
            .flatten()
            .map(|entry| entry.path())
            .find(|p| p.extension().is_some_and(|e| e == "app"))
            .context("no app in the archive")?;
        let old = staging.join("previous.app");
        std::fs::rename(&app, &old)?;
        if let Err(error) = std::fs::rename(&new_app, &app) {
            std::fs::rename(&old, &app).log_err();
            return Err(error.into());
        }
        anyhow::Ok(())
    }
    .await;
    std::fs::remove_dir_all(&staging).log_err();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feeds_and_names() {
        assert_eq!(Feed::parse("github:me/zed"), Some(Feed::GitHub("me/zed".into())));
        assert_eq!(Feed::parse("http://10.0.0.2:8090/"), Some(Feed::Http("http://10.0.0.2:8090".into())));
        assert_eq!(Feed::parse("github:nope"), None);
        assert_eq!(Feed::parse("ftp://x"), None);
        assert!(valid_name("zed-v1.31.0-ce52d70929"));
        assert!(!valid_name("zed-v1/../x"));
        assert!(!valid_name("current"));
    }

    #[test]
    fn pruning_keeps_the_newest_and_the_running_build() {
        let dir = tempfile::tempdir().unwrap();
        for (i, name) in ["zed-v1-a", "zed-v1-b", "zed-v1-c", "zed-v1-d", "zed-v1-e"].iter().enumerate() {
            let path = dir.path().join(name);
            std::fs::write(&path, "").unwrap();
            let time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1000 + i as u64);
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(time).unwrap();
        }
        std::fs::write(dir.path().join("other"), "").unwrap();
        prune_linux_builds(dir.path(), &["zed-v1-a"]);
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["other", "zed-v1-a", "zed-v1-c", "zed-v1-d", "zed-v1-e"]);
    }

    fn fake_http() -> Arc<dyn HttpClient> {
        http_client::FakeHttpClient::create(|request| async move {
            let body = match request.uri().to_string().as_str() {
                "http://builds.test/builds/latest.txt" => "zed-v1-new\n".to_string(),
                "http://builds.test/builds/zed-v1-new" => "new binary".to_string(),
                "https://api.github.com/repos/me/zed/releases/latest" => r#"{"tag_name": "zed-v1-mac",
                    "assets": [{"name": "Zed-aarch64.dmg", "browser_download_url": "https://x/dmg"},
                               {"name": "Zed-aarch64.zip", "browser_download_url": "https://x/zip"}]}"#
                    .to_string(),
                _ => return Ok(http_client::Response::builder().status(404).body(AsyncBody::default())?),
            };
            Ok(http_client::Response::builder().status(200).body(AsyncBody::from(body))?)
        })
    }

    #[test]
    fn linux_update() {
        let http = fake_http();
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("zed-v1-old");
        std::fs::write(&exe, "old binary").unwrap();
        std::os::unix::fs::symlink("zed-v1-old", dir.path().join("current")).unwrap();
        smol::block_on(async {
            let feed = Feed::Http("http://builds.test".into());
            let release = latest_release(&feed, http.clone()).await.unwrap();
            assert_eq!(release.name, "zed-v1-new");
            let restart = install_linux(&release, &http, &exe).await.unwrap();
            assert_eq!(restart, dir.path().join("current"));
        });
        assert_eq!(std::fs::read_link(dir.path().join("current")).unwrap(), Path::new("zed-v1-new"));
        assert_eq!(std::fs::read_to_string(dir.path().join("current")).unwrap(), "new binary");
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(std::fs::metadata(dir.path().join("zed-v1-new")).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(!dir.path().join("zed-v1-new.part").exists());
    }

    #[test]
    fn github_release() {
        let http = fake_http();
        let release = smol::block_on(latest_release(&Feed::GitHub("me/zed".into()), http.clone())).unwrap();
        assert_eq!((release.name.as_str(), release.url.as_str()), ("zed-v1-mac", "https://x/zip"));
        assert!(smol::block_on(latest_release(&Feed::GitHub("me/missing".into()), http)).is_err());
    }
}
