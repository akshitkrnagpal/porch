//! Porch's optional native menu. All network/lifecycle work goes through the CLI
//! on a Tokio worker; native UI objects never leave the OS main thread. Opening
//! an app row's URL needs neither, so the tray hands it to the browser itself.
use crate::discovery::{
    hostname_url,
    types::{App, Health, PeerCatalog, Snapshot},
};
use crate::state::ProxySettings;
use anyhow::{bail, Context, Result};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::io::AsyncReadExt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Open {
        app: String,
        peer: Option<String>,
        /// The URL this app's row shows. When present the tray opens it
        /// directly, without the CLI or any peer. `None` means `porch open`
        /// must work it out, as for a relay app whose port is not known yet.
        url: Option<String>,
    },
    Copy {
        app: String,
        peer: Option<String>,
    },
    StartProxy,
    StopProxy,
    /// Show a pairing code (host side of `porch pair`) in the menu.
    Pair,
    /// Put this text on the clipboard: the pairing command, ready to paste
    /// into a terminal on the other machine.
    CopyText(String),
    /// The pointer is on the icon, so the menu is about to open: refresh the
    /// catalog unless it is only seconds old.
    Peek,
    Quit,
}
impl Action {
    /// Pass argument vectors to the existing CLI, never to a shell.
    pub fn cli_args(&self) -> Option<Vec<String>> {
        let args = match self {
            Self::Open { app, peer, .. } | Self::Copy { app, peer } => {
                let mut args = vec![if matches!(self, Self::Open { .. }) {
                    "open"
                } else {
                    "copy"
                }
                .into()];
                // Ids come from paired machines. `--peer=ID` and `--` keep one
                // that starts with "-" from reading as an option.
                if let Some(peer) = peer {
                    args.push(format!("--peer={peer}"));
                }
                args.extend(["--".into(), app.clone()]);
                args
            }
            Self::StartProxy => vec!["proxy".into(), "start".into()],
            Self::StopProxy => vec!["proxy".into(), "stop".into()],
            Self::Pair => vec!["pair".into(), "--no-wait".into(), "--json".into()],
            Self::CopyText(_) | Self::Peek | Self::Quit => return None,
        };
        Some(args)
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub label: String,
    pub enabled: bool,
    pub action: Option<Action>,
    pub children: Vec<Entry>,
    pub separator: bool,
    /// Draw this entry as an on/off switch in the given state. macOS shows a
    /// native switch beside the label; Windows and Linux show a check item.
    pub toggle: Option<bool>,
    /// A second action for this row. macOS swaps the row for this one while
    /// Option is held; elsewhere the row becomes a small submenu of both.
    pub alternate: Option<(String, Action)>,
    /// A section heading such as "On this device": a dimmed, small bold
    /// label that names the machine whose apps follow.
    pub header: bool,
    /// A short status line for a toggle row, such as "Running". macOS
    /// draws it under the title; elsewhere it is a dimmed row of its own
    /// right under the toggle.
    pub detail: Option<String>,
}
impl Entry {
    fn text(label: impl Into<String>) -> Self {
        Self {
            label: clean_label(&label.into()),
            enabled: false,
            action: None,
            children: vec![],
            separator: false,
            toggle: None,
            alternate: None,
            header: false,
            detail: None,
        }
    }
    fn action(label: impl Into<String>, action: Action, enabled: bool) -> Self {
        Self {
            label: label.into(),
            enabled,
            action: Some(action),
            children: vec![],
            separator: false,
            toggle: None,
            alternate: None,
            header: false,
            detail: None,
        }
    }
    fn group(label: impl Into<String>, children: Vec<Entry>) -> Self {
        Self {
            label: clean_label(&label.into()),
            enabled: true,
            action: None,
            children,
            separator: false,
            toggle: None,
            alternate: None,
            header: false,
            detail: None,
        }
    }
    fn header(label: impl Into<String>) -> Self {
        Self {
            header: true,
            ..Self::text(label)
        }
    }
    fn separator() -> Self {
        Self {
            label: String::new(),
            enabled: false,
            action: None,
            children: vec![],
            separator: true,
            toggle: None,
            alternate: None,
            header: false,
            detail: None,
        }
    }
    /// The header row: "Porch" with a switch that starts or stops the proxy,
    /// and a line saying what the switch controls and the state it is in.
    /// Until the first refresh the state is unknown, so the switch is off and
    /// disabled rather than guessing.
    fn proxy_toggle(running: Option<bool>) -> Self {
        let on = running == Some(true);
        Self {
            detail: Some(
                match running {
                    Some(true) => PROXY_ON,
                    Some(false) => PROXY_OFF,
                    None => "Checking…",
                }
                .into(),
            ),
            label: "Porch".into(),
            enabled: running.is_some(),
            action: Some(if on {
                Action::StopProxy
            } else {
                Action::StartProxy
            }),
            children: vec![],
            separator: false,
            toggle: Some(on),
            alternate: None,
            header: false,
        }
    }
}
const PROXY_ON: &str = "Running";
const PROXY_OFF: &str = "Stopped";
fn clean_label(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(140)
        .collect::<String>()
        .replace('&', "&&")
}
/// What a menu row shows for a URL: no scheme, no trailing slash.
fn display_url(url: &str) -> &str {
    url.split_once("://")
        .map_or(url, |(_, rest)| rest)
        .trim_end_matches('/')
}
/// A URL the tray may hand to the browser itself. Every one is built on this
/// machine from its own proxy settings (any TLD, or `.local` in LAN mode); a
/// peer's own `local_url` never gets here. Still require HTTP(S) with a host
/// and no credentials, in canonical form so the opener gets exactly the string
/// that was checked and it can never read as a command-line option. Anything
/// else goes through the CLI.
fn direct_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let ok = matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.as_str().trim_end_matches('/') == url.trim_end_matches('/');
    ok.then(|| url.to_owned())
}
/// Whether an app gets a row. The menu is for opening apps, so one that
/// cannot be opened is left out rather than shown dimmed with a reason:
/// - an app whose process has stopped;
/// - one a paired machine does not share with us (its sharing is off, or the
///   route points somewhere it cannot relay);
/// - one on a paired machine that is not listening yet. Opening it would be a
///   bare "registered app is unavailable" error, and it gets its row when the
///   menu next refreshes after it starts. A local app in that state keeps its
///   row, because the proxy serves a page that waits for it.
fn listed(app: &App, on_peer: bool) -> bool {
    match app.health {
        Health::Stopped => false,
        Health::Unreachable => !on_peer,
        Health::Healthy | Health::Unknown => !on_peer || app.remote_access,
    }
}
/// One app as a single row: its URL, which opens it. The alternate copies it.
/// `peer` is the paired machine the app lives on, `None` for this machine.
///
/// `target` is the app's full URL on this machine's proxy: a local app's
/// `local_url`, or the APP.MACHINE name from `hostname_url`, the helper
/// `porch open --peer` uses. The row shows it and a click opens that same
/// string, so they cannot drift. Path-routed peer apps have no target until
/// `porch open` starts their relay.
fn app_entry(
    app: &App,
    peer: Option<&PeerCatalog>,
    settings: &ProxySettings,
    proxy_running: bool,
) -> Entry {
    let (target, url, enabled) = match peer {
        // A local app that is not listening yet still opens: the proxy shows
        // its "Waiting for the app to start" page, which loads the app when
        // it is up. So the row needs no state of its own.
        None => (
            Some(app.local_url.clone()),
            display_url(&app.local_url).to_owned(),
            proxy_running,
        ),
        Some(peer) => {
            // The same APP.MACHINE name `porch open --peer` serves through the
            // local proxy. Path-routed apps get a relay instead, so name them.
            let target = Some(&peer.slug)
                .filter(|slug| !slug.is_empty())
                .and_then(|slug| hostname_url(settings, slug, &app.name));
            let needs_proxy = target.is_some();
            let url = target.as_deref().map_or_else(
                || format!("{} on {}", app.name, peer.machine.name),
                |target| display_url(target).to_owned(),
            );
            (target, url, proxy_running || !needs_proxy)
        }
    };
    let peer_id = peer.map(|peer| peer.machine.id.clone());
    Entry {
        label: clean_label(&url),
        enabled,
        action: Some(Action::Open {
            app: app.id.clone(),
            peer: peer_id.clone(),
            url: target.as_deref().and_then(direct_url),
        }),
        children: vec![],
        separator: false,
        toggle: None,
        alternate: Some((
            clean_label(&format!("Copy {url}")),
            Action::Copy {
                app: app.id.clone(),
                peer: peer_id,
            },
        )),
        header: false,
        detail: None,
    }
}
/// A pure model makes enabled states and action routing testable without a display.
/// What the tray mark shows: solid or dimmed apps under the roof, plus a
/// badge when a paired machine is reachable. Artwork lives in `assets/icon`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IconState {
    pub proxy_running: bool,
    pub peers: bool,
}

impl IconState {
    /// Before the first refresh nothing is known, so show the stopped mark
    /// rather than claiming the proxy is up.
    pub fn from_snapshot(snapshot: Option<&Snapshot>) -> Self {
        snapshot.map_or(
            Self {
                proxy_running: false,
                peers: false,
            },
            |snapshot| Self {
                proxy_running: snapshot.local.proxy_running,
                peers: snapshot
                    .peers
                    .iter()
                    .any(|peer| peer.catalog.is_some() && peer.error.is_none()),
            },
        )
    }

    /// Raw 8-bit RGBA artwork and its square edge in pixels. macOS gets an 18pt
    /// @2x black template; Linux gets the light grayscale mark at 32px.
    pub fn artwork(self) -> (&'static [u8], u32) {
        macro_rules! art {
            ($platform:literal, $size:literal) => {
                match (self.proxy_running, self.peers) {
                    (true, false) => include_bytes!(concat!(
                        "../assets/icon/rgba/",
                        $platform,
                        "-running-",
                        $size,
                        ".rgba"
                    ))
                    .as_slice(),
                    (false, false) => include_bytes!(concat!(
                        "../assets/icon/rgba/",
                        $platform,
                        "-stopped-",
                        $size,
                        ".rgba"
                    ))
                    .as_slice(),
                    (true, true) => include_bytes!(concat!(
                        "../assets/icon/rgba/",
                        $platform,
                        "-peers-",
                        $size,
                        ".rgba"
                    ))
                    .as_slice(),
                    (false, true) => include_bytes!(concat!(
                        "../assets/icon/rgba/",
                        $platform,
                        "-peers-stopped-",
                        $size,
                        ".rgba"
                    ))
                    .as_slice(),
                }
            };
        }
        // The macOS template art is a dark mark: right for light Windows
        // taskbars too. Dark taskbars and Linux panels get the light mark.
        if cfg!(target_os = "macos") || (cfg!(windows) && light_taskbar()) {
            (art!("macos", "36"), 36)
        } else {
            (art!("linux", "32"), 32)
        }
    }
}

/// Whether the Windows taskbar uses the light theme. Read once: a theme
/// change takes effect when the menu restarts.
fn light_taskbar() -> bool {
    #[cfg(windows)]
    {
        use std::sync::OnceLock;
        static LIGHT: OnceLock<bool> = OnceLock::new();
        *LIGHT.get_or_init(|| {
            use windows_sys::Win32::System::Registry::{
                RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD,
            };
            let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
            let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
            let value = wide("SystemUsesLightTheme");
            let mut data = 0u32;
            let mut size = std::mem::size_of::<u32>() as u32;
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    value.as_ptr(),
                    RRF_RT_REG_DWORD,
                    std::ptr::null_mut(),
                    (&mut data as *mut u32).cast(),
                    &mut size,
                )
            };
            // Missing value: Windows 10 before 1903, whose taskbar is dark.
            status == 0 && data == 1
        })
    }
    #[cfg(not(windows))]
    false
}

/// A machine's name for a section heading, without the `.local` suffix
/// Bonjour hostnames carry.
fn machine_label(name: &str) -> &str {
    let trimmed = name.trim_end_matches('.');
    match trimmed.len().checked_sub(".local".len()) {
        Some(cut)
            if cut > 0
                && trimmed.is_char_boundary(cut)
                && trimmed[cut..].eq_ignore_ascii_case(".local") =>
        {
            &trimmed[..cut]
        }
        _ => trimmed,
    }
}

/// A pairing code this machine is showing, and how long it stays valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pairing<'a> {
    pub code: &'a str,
    pub remaining: Duration,
}
impl Pairing<'_> {
    /// What to type on the other machine.
    fn command(&self) -> String {
        format!("porch pair {}", self.code)
    }
    fn validity(&self) -> String {
        match self.remaining.as_secs().div_ceil(60) {
            0 | 1 => "valid for under a minute".into(),
            minutes => format!("valid for {minutes} more minutes"),
        }
    }
}

pub fn menu_model(
    snapshot: Option<&Snapshot>,
    settings: &ProxySettings,
    error: Option<&str>,
    notice: Option<&str>,
    pairing: Option<Pairing>,
) -> Vec<Entry> {
    let mut entries = vec![Entry::proxy_toggle(
        snapshot.map(|snapshot| snapshot.local.proxy_running),
    )];
    if let Some(pairing) = pairing {
        // Its own section, so no other message can push the code out while
        // it is valid. The command is a row: a click copies it.
        let command = pairing.command();
        entries.extend([
            Entry::separator(),
            Entry::header("Run on the other machine"),
            Entry::action(command.clone(), Action::CopyText(command), true),
            Entry::text(format!("Click to copy · {}", pairing.validity())),
        ]);
    }
    if let Some(notice) = notice {
        entries.push(Entry::text(notice));
    }
    if let Some(error) = error {
        entries.push(Entry::text(format!("Could not refresh: {error}")));
    }
    entries.push(Entry::separator());
    if let Some(snapshot) = snapshot {
        // Apps on this machine first, then one section per paired machine,
        // each under a heading that names it.
        let running = snapshot.local.proxy_running;
        entries.push(Entry::header("On this device"));
        if !snapshot.local.apps.iter().any(|app| listed(app, false)) {
            entries.push(Entry::text("No apps running; run porch in a project"));
        }
        entries.extend(
            snapshot
                .local
                .apps
                .iter()
                .filter(|app| listed(app, false))
                .take(100)
                .map(|app| app_entry(app, None, settings, running)),
        );
        for peer in snapshot.peers.iter().take(50) {
            entries.push(Entry::separator());
            entries.push(Entry::header(format!(
                "On {}",
                machine_label(&peer.machine.name)
            )));
            // Nothing to click: the menu keeps retrying on its own (see
            // `RETRY`), and a machine that answers gets its apps back.
            if let Some(error) = &peer.error {
                entries.push(Entry::text(format!("Can't reach it ({error}); retrying")));
            }
            match &peer.catalog {
                Some(catalog) if !catalog.apps.iter().any(|app| listed(app, true)) => {
                    entries.push(Entry::text("No apps"))
                }
                Some(catalog) => entries.extend(
                    catalog
                        .apps
                        .iter()
                        .filter(|app| listed(app, true))
                        .take(100)
                        .map(|app| app_entry(app, Some(peer), settings, running)),
                ),
                None if peer.error.is_none() => entries.push(Entry::text("Connecting…")),
                None => {}
            }
        }
        if !snapshot.candidates.is_empty() {
            entries.push(Entry::separator());
            let mut found = vec![Entry::text(
                "Choose Pair a device on one machine, then run porch pair CODE on the other",
            )];
            for candidate in snapshot.candidates.iter().take(30) {
                found.push(Entry::text(format!(
                    "{}: {}",
                    candidate.name, candidate.endpoint
                )));
            }
            entries.push(Entry::group("Found nearby (not paired)", found));
        }
        for warning in snapshot.warnings.iter().take(3) {
            entries.push(Entry::text(warning));
        }
        entries.push(Entry::separator());
    } else {
        entries.push(Entry::text(if error.is_some() {
            "Check the porch CLI and state directory"
        } else {
            "Loading apps…"
        }));
    }
    entries.extend([
        // Pairing turns on sharing, so it takes a second, explicit click.
        // A submenu, so no ellipsis: that marks a command that opens a dialog.
        Entry::group(
            "Pair a device",
            vec![
                Entry::text("Turns on sharing so a paired machine can open your apps"),
                Entry::action("Show a pairing code", Action::Pair, true),
            ],
        ),
        Entry::separator(),
        Entry::action("Quit Porch menu", Action::Quit, true),
    ]);
    entries
}

pub fn cli_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("PORCH_BIN") {
        let path = PathBuf::from(path);
        if !path.is_file() {
            bail!("PORCH_BIN does not name a Porch CLI executable");
        }
        return Ok(path);
    }
    let cli = format!("porch{}", std::env::consts::EXE_SUFFIX);
    let current = std::env::current_exe()?;
    if let Some(parent) = current.parent() {
        let sibling = parent.join(&cli);
        if sibling.is_file() {
            return Ok(sibling);
        }
    }
    let installed = if cfg!(windows) {
        let base = std::env::var_os("LOCALAPPDATA")
            .context("LOCALAPPDATA is unavailable; set PORCH_BIN to the CLI")?;
        PathBuf::from(base).join(r"Programs\Porch\bin").join(&cli)
    } else {
        let home =
            std::env::var_os("HOME").context("HOME is unavailable; set PORCH_BIN to the CLI")?;
        PathBuf::from(home).join(".local/bin/porch")
    };
    if installed.is_file() {
        return Ok(installed);
    }
    bail!("Porch CLI not found. Install porch beside porch-tray or set PORCH_BIN")
}
async fn invoke(cli: &Path, args: &[String]) -> Result<Vec<u8>> {
    let mut command = tokio::process::Command::new(cli);
    // The menu has no console, so each CLI call would open its own window.
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("launch Porch CLI")?;
    let stdout = child.stdout.take().context("CLI stdout")?;
    let stderr = child.stderr.take().context("CLI stderr")?;
    let read_capped = |mut pipe: tokio::process::ChildStdout, limit: usize| async move {
        let mut buf = Vec::new();
        (&mut pipe)
            .take(limit as u64 + 1)
            .read_to_end(&mut buf)
            .await?;
        if buf.len() > limit {
            let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
        }
        Ok::<Vec<u8>, std::io::Error>(buf)
    };
    let read_capped_err = |mut pipe: tokio::process::ChildStderr, limit: usize| async move {
        let mut buf = Vec::new();
        (&mut pipe)
            .take(limit as u64 + 1)
            .read_to_end(&mut buf)
            .await?;
        if buf.len() > limit {
            let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
        }
        Ok::<Vec<u8>, std::io::Error>(buf)
    };
    let result = tokio::time::timeout(Duration::from_secs(35), async {
        let (status, out, err) = tokio::try_join!(
            child.wait(),
            read_capped(stdout, 4 * 1024 * 1024),
            read_capped_err(stderr, 64 * 1024)
        )?;
        if out.len() > 4 * 1024 * 1024 || err.len() > 64 * 1024 {
            bail!("Porch CLI response is too large");
        }
        if !status.success() {
            let message = String::from_utf8_lossy(&err)
                .lines()
                .next()
                .unwrap_or("Porch command failed")
                .to_owned();
            bail!("{}", message);
        }
        Ok(out)
    })
    .await
    .context("Porch command timed out; try it in a terminal")?;
    result
}

/// How long a notice stays in the menu: a confirmation briefly, a failure
/// long enough to read.
const NOTICE_TTL: Duration = Duration::from_secs(8);
const ERROR_TTL: Duration = Duration::from_secs(30);
/// How often the catalog and discovery refresh on their own. Hovering over
/// the icon or using the menu refreshes the catalog sooner. Linux tray hosts
/// report no hover or click, so the menu there cannot refresh as it opens and
/// polls more often instead.
const POLL: Duration = Duration::from_secs(if cfg!(target_os = "linux") { 15 } else { 60 });
const DISCOVERY: Duration = Duration::from_secs(300);
/// A hover refreshes only a catalog at least this old.
const PEEK_AFTER: Duration = Duration::from_secs(3);
/// How soon discovery runs again while a paired machine is out of reach,
/// instead of every `DISCOVERY`. With the refresh as the menu opens, this
/// stands in for a manual "refresh" and "reconnect".
const RETRY: Duration = Duration::from_secs(15);
/// The code stays valid in the agent after the CLI returns; the menu shows it
/// until it expires. `None` when the CLI's answer holds no usable code.
fn pairing_code(out: &[u8]) -> Option<(String, Duration)> {
    let value = serde_json::from_slice::<serde_json::Value>(out).ok()?;
    let code = value["code"]
        .as_str()
        .filter(|c| c.len() == 6 && c.bytes().all(|b| b.is_ascii_digit()))?
        .to_owned();
    let valid = value["expires_in"]
        .as_u64()
        .filter(|s| *s > 0)
        .map_or(Duration::from_secs(300), |s| {
            Duration::from_secs(s.min(600))
        });
    Some((code, valid))
}
/// True when any paired machine could not be reached or has no catalog yet.
fn peers_down(snapshot: &Snapshot) -> bool {
    snapshot
        .peers
        .iter()
        .any(|peer| peer.error.is_some() || peer.catalog.is_none())
}
/// Called after each update is queued, so the menu wakes only when there is
/// something new instead of polling.
pub type Waker = Arc<dyn Fn() + Send + Sync>;
/// Queues updates for the menu and wakes it.
#[derive(Clone)]
struct Notify {
    tx: Sender<Update>,
    wake: Waker,
}
impl Notify {
    fn send(&self, update: Update) {
        if self.tx.send(update).is_ok() {
            (self.wake)();
        }
    }
}
enum Update {
    Snapshot(Result<Snapshot, String>),
    /// A message for the menu, shown for `ttl`.
    Notice {
        text: String,
        ttl: Duration,
    },
    /// A pairing code to show until it expires in `valid`.
    Pairing {
        code: String,
        valid: Duration,
    },
    /// The proxy reached (or failed to reach) the state the switch asked for,
    /// settling `flips` clicks at once.
    ProxyDone {
        flips: usize,
        error: Option<String>,
    },
    /// The browser launcher failed for the direct open started by menu click
    /// number `click`. Shown only if nothing was clicked since.
    OpenFailed {
        click: u64,
        error: String,
    },
}
/// Whether a direct open's late failure is still news: only if no click came
/// after the one that started it. A launcher that fails slowly must not
/// replace the answer to a newer click, such as a pairing code.
fn still_latest(open_click: u64, latest_click: u64) -> bool {
    open_click == latest_click
}
/// Opens a URL in the browser, or copies text to the clipboard:
/// `crate::discovery::{open_url, copy_url}` outside tests.
type Opener = fn(&str) -> Result<()>;
/// Route a clicked menu action. An app row with a URL opens it straight away:
/// no CLI, no peer query, on its own thread so a slow `open`/`xdg-open` blocks
/// neither the menu nor queued CLI work. Copying text is as direct. Everything
/// else, including relay apps that have no URL until `porch open` starts the
/// relay, queues for the CLI worker.
/// `click` numbers this click, so a late failure can be told from newer news.
fn dispatch(
    action: Action,
    click: u64,
    commands: &Sender<Action>,
    notices: &Notify,
    opener: Opener,
    copier: Opener,
) {
    if let Action::CopyText(text) = action {
        let notices = notices.clone();
        std::thread::spawn(move || {
            let (text, ttl) = match copier(&text) {
                Ok(()) => ("Copied".to_owned(), NOTICE_TTL),
                Err(error) => (format!("{error:#}"), ERROR_TTL),
            };
            notices.send(Update::Notice { text, ttl });
        });
        return;
    }
    if let Action::Open { url: Some(url), .. } = &action {
        if let Some(url) = direct_url(url) {
            let notices = notices.clone();
            // Success needs no message: the browser is the message.
            std::thread::spawn(move || {
                if let Err(error) = opener(&url) {
                    let error = format!("{error:#}");
                    notices.send(Update::OpenFailed { click, error });
                }
            });
            return;
        }
    }
    let _ = commands.send(action);
}
fn worker(cli: PathBuf, wake: Waker) -> (Sender<Action>, Notify, Receiver<Update>) {
    worker_with_intervals(cli, POLL, DISCOVERY, RETRY, wake)
}
/// The command queue, a sender for notices from outside the worker (direct
/// opens), and the updates the menu draws from. `wake` runs after each update.
fn worker_with_intervals(
    cli: PathBuf,
    poll: Duration,
    discovery: Duration,
    retry: Duration,
    wake: Waker,
) -> (Sender<Action>, Notify, Receiver<Update>) {
    let (commands, command_rx) = mpsc::channel();
    let (tx, update_rx) = mpsc::channel();
    let updates = Notify { tx, wake };
    let notices = updates.clone();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                updates.send(Update::Snapshot(Err(error.to_string())));
                return;
            }
        };
        let fetch = |discover: bool| {
            runtime
                .block_on(async {
                    let args = if discover {
                        vec!["peers".into(), "refresh".into(), "--json".into()]
                    } else {
                        vec!["list".into(), "--all".into(), "--json".into()]
                    };
                    let bytes = invoke(&cli, &args).await?;
                    serde_json::from_slice::<Snapshot>(&bytes)
                        .context("Porch returned an incompatible catalog")
                })
                .map_err(|error| format!("{error:#}"))
        };
        // Whether the last catalog had a paired machine out of reach. While
        // one is, discovery reruns every `retry` instead of every `discovery`.
        let troubled = std::cell::Cell::new(false);
        let retry = retry.min(discovery);
        let refresh = |updates: &Notify, discover: bool| {
            let result = fetch(discover);
            if let Ok(snapshot) = &result {
                troubled.set(peers_down(snapshot));
            }
            updates.send(Update::Snapshot(result));
        };
        let discovery_due =
            |last: Instant| last.elapsed() >= if troubled.get() { retry } else { discovery };
        // Commands read while gathering queued switch flips wait here.
        let mut backlog = std::collections::VecDeque::new();
        // Take every queued flip, keeping the last wanted state and how many
        // flips it settles; anything else waits its turn in the backlog.
        let gather = |backlog: &mut std::collections::VecDeque<Action>| {
            let mut latest = None;
            let mut flips = 0;
            for queued in command_rx.try_iter() {
                match queued {
                    Action::StartProxy => (latest, flips) = (Some(true), flips + 1),
                    Action::StopProxy => (latest, flips) = (Some(false), flips + 1),
                    other => backlog.push_back(other),
                }
            }
            (latest, flips)
        };
        refresh(&updates, true);
        let mut last_discovery = Instant::now();
        // The catalog refreshes `poll` after the last refresh, whatever caused it.
        let mut last_refresh = Instant::now();
        loop {
            let next = match backlog.pop_front() {
                Some(action) => Ok(action),
                None => command_rx.recv_timeout(poll.saturating_sub(last_refresh.elapsed())),
            };
            match next {
                Ok(Action::Quit) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(action @ (Action::StartProxy | Action::StopProxy)) => {
                    // The switch says what state the user wants, not a list of
                    // commands. Fold rapid flips into the last one, skip work
                    // when the proxy is already there, and pick up flips that
                    // arrive while a start or stop runs.
                    let mut want = action == Action::StartProxy;
                    let mut flips = 1;
                    let mut error;
                    loop {
                        let (latest, more) = gather(&mut backlog);
                        if let Some(latest) = latest {
                            want = latest;
                        }
                        flips += more;
                        let running = fetch(false).ok().map(|s| s.local.proxy_running);
                        error = if running == Some(want) {
                            None
                        } else {
                            let action = if want {
                                Action::StartProxy
                            } else {
                                Action::StopProxy
                            };
                            let args = action.cli_args().expect("proxy actions run the CLI");
                            runtime
                                .block_on(invoke(&cli, &args))
                                .err()
                                .map(|error| format!("{error:#}"))
                        };
                        let (latest, more) = gather(&mut backlog);
                        if more == 0 {
                            break;
                        }
                        want = latest.unwrap_or(want);
                        flips += more;
                    }
                    // Send the fresh state first, then settle the switch, so it
                    // never redraws from a catalog taken before the change.
                    refresh(&updates, false);
                    last_refresh = Instant::now();
                    updates.send(Update::ProxyDone { flips, error });
                }
                Ok(Action::Peek) => {
                    // The menu is about to open. This is the only "refresh"
                    // there is, so it also looks again for a machine that was
                    // out of reach.
                    if last_refresh.elapsed() >= PEEK_AFTER {
                        let discover = discovery_due(last_discovery);
                        refresh(&updates, discover);
                        last_refresh = Instant::now();
                        if discover {
                            last_discovery = Instant::now();
                        }
                    }
                }
                Ok(action) => {
                    if let Some(args) = action.cli_args() {
                        let update = match runtime.block_on(invoke(&cli, &args)) {
                            Ok(out) if action == Action::Pair => match pairing_code(&out) {
                                Some((code, valid)) => Update::Pairing { code, valid },
                                None => Update::Notice {
                                    text: "Porch did not return a pairing code".into(),
                                    ttl: ERROR_TTL,
                                },
                            },
                            Ok(_) => Update::Notice {
                                text: match action {
                                    Action::Copy { .. } => "URL copied",
                                    Action::Open { .. } => "Opened in browser",
                                    _ => "Updated",
                                }
                                .to_owned(),
                                ttl: NOTICE_TTL,
                            },
                            Err(error) => Update::Notice {
                                text: format!("{error:#}"),
                                ttl: ERROR_TTL,
                            },
                        };
                        updates.send(update);
                    }
                    let discover = discovery_due(last_discovery);
                    refresh(&updates, discover);
                    last_refresh = Instant::now();
                    if discover {
                        last_discovery = Instant::now();
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let discover = discovery_due(last_discovery);
                    refresh(&updates, discover);
                    last_refresh = Instant::now();
                    if discover {
                        last_discovery = Instant::now();
                    }
                }
            }
        }
    });
    (commands, notices, update_rx)
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod native {
    use super::*;
    #[cfg(not(target_os = "macos"))]
    use tray_icon::menu::CheckMenuItem;
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
        Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    /// What the loop does after a tick: exit, or sleep until something wakes
    /// it or, when set, until this deadline (a notice expiring).
    pub enum Next {
        Quit,
        Wait(Option<Instant>),
    }
    /// Menu clicks arrive through a channel, and each one wakes the loop.
    fn menu_events(wake: Waker) -> Receiver<MenuEvent> {
        let (tx, rx) = mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        MenuEvent::set_event_handler(Some(move |event| {
            if tx.lock().is_ok_and(|tx| tx.send(event).is_ok()) {
                wake();
            }
        }));
        rx
    }
    /// The pointer reaching the icon means the menu is about to open: ask the
    /// worker for a fresh catalog. Linux tray hosts report no such events.
    fn peek_on_hover(commands: &Sender<Action>) {
        let commands = std::sync::Mutex::new(commands.clone());
        TrayIconEvent::set_event_handler(Some(move |event| {
            if matches!(
                event,
                TrayIconEvent::Enter { .. } | TrayIconEvent::Click { .. }
            ) {
                if let Ok(commands) = commands.lock() {
                    let _ = commands.send(Action::Peek);
                }
            }
        }));
    }

    /// The live control behind a toggle row, kept so its state can be read at
    /// click time and updated in place without rebuilding the menu.
    #[cfg(target_os = "macos")]
    type Toggle = mac::SwitchRow;
    #[cfg(not(target_os = "macos"))]
    type Toggle = CheckRow;
    /// Elsewhere a toggle is a check item with its status line, a dimmed row
    /// right under it, standing in for the macOS header's switch and detail.
    #[cfg(not(target_os = "macos"))]
    pub struct CheckRow {
        check: CheckMenuItem,
        detail: MenuItem,
    }
    /// Native menu items one toggle entry takes: macOS draws the status line
    /// inside the header row, other menus give it a row of its own.
    const TOGGLE_ITEMS: usize = if cfg!(target_os = "macos") { 1 } else { 2 };

    fn toggle_is_on(toggle: &Toggle) -> bool {
        #[cfg(target_os = "macos")]
        return toggle.is_on();
        #[cfg(not(target_os = "macos"))]
        return toggle.check.is_checked();
    }
    fn set_toggle(toggle: &Toggle, on: bool, enabled: bool) {
        #[cfg(target_os = "macos")]
        toggle.set(on, enabled);
        #[cfg(not(target_os = "macos"))]
        {
            if toggle.check.is_checked() != on {
                toggle.check.set_checked(on);
            }
            if toggle.check.is_enabled() != enabled {
                toggle.check.set_enabled(enabled);
            }
        }
    }
    /// Show that a start or stop is in flight. macOS spins beside the switch;
    /// the Linux check item has no room for it.
    fn set_busy(toggle: &Toggle, busy: bool) {
        #[cfg(target_os = "macos")]
        toggle.set_busy(busy);
        #[cfg(not(target_os = "macos"))]
        let _ = (toggle, busy);
    }
    /// Show a toggle row's status line: in the row on macOS, in the dimmed
    /// row under it elsewhere.
    fn set_detail(toggle: &Toggle, detail: &str) {
        #[cfg(target_os = "macos")]
        toggle.set_detail(detail);
        #[cfg(not(target_os = "macos"))]
        if toggle.detail.text() != detail {
            toggle.detail.set_text(detail);
        }
    }
    /// True while a menu is open: AppKit runs the main loop in event-tracking
    /// mode then. Rebuilding rows under the pointer at that moment makes the
    /// menu jump, so wait for it to close.
    fn menu_is_open() -> bool {
        #[cfg(target_os = "macos")]
        return mac::menu_is_open();
        #[cfg(not(target_os = "macos"))]
        return false;
    }

    /// True when two models draw the same menu apart from toggle state, so the
    /// switch can be updated in place instead of tearing the menu down.
    /// True when two models have the same rows doing the same things, and
    /// differ at most in what rows say and whether they are enabled. macOS
    /// can apply that to an open menu without moving anything under the
    /// pointer, as when the proxy stops and every app row dims.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(super) fn same_rows(a: &[Entry], b: &[Entry]) -> bool {
        a.len() == b.len()
            && a.iter().zip(b).all(|(a, b)| {
                a.toggle.is_none()
                    && b.toggle.is_none()
                    && a.separator == b.separator
                    && a.header == b.header
                    && a.children == b.children
                    && a.action == b.action
                    && a.alternate == b.alternate
            })
    }

    pub(super) fn same_layout(a: &[Entry], b: &[Entry]) -> bool {
        a.len() == b.len()
            && a.iter().zip(b).all(|(a, b)| match (a.toggle, b.toggle) {
                (Some(_), Some(_)) => a.label == b.label,
                _ => a == b,
            })
    }

    struct Built {
        actions: HashMap<String, Action>,
        toggles: HashMap<String, Toggle>,
        /// macOS: ids of toggle rows in menu order, given switches afterwards.
        #[cfg(target_os = "macos")]
        toggle_ids: Vec<String>,
    }

    pub struct Ui {
        tray: TrayIcon,
        icon_state: IconState,
        // Drop `toggles` before `menu`: on macOS, each switch targets a menu
        // item owned by `menu`.
        toggles: HashMap<String, Toggle>,
        menu: Menu,
        actions: HashMap<String, Action>,
        model: Vec<Entry>,
        snapshot: Option<Snapshot>,
        /// The local proxy's naming, used to label paired machines' app URLs.
        settings: ProxySettings,
        error: Option<String>,
        /// A message and when it leaves the menu.
        notice: Option<(String, Instant)>,
        /// The pairing code on show and when it expires. Kept apart from
        /// `notice`, so another message cannot replace a code still in use.
        pairing: Option<(String, Instant)>,
        /// Proxy starts/stops sent but not yet finished, and the state the user
        /// last asked for. While any are in flight the switch keeps showing
        /// that state instead of whatever an older catalog says.
        pending: usize,
        wanted: bool,
        /// Menu clicks so far, numbering each for `still_latest`.
        clicks: u64,
        /// Rows below the header changed while the menu was open; redraw them
        /// once it closes.
        stale: bool,
    }
    fn icon(state: IconState) -> Result<Icon> {
        let (pixels, size) = state.artwork();
        Ok(Icon::from_rgba(pixels.to_vec(), size, size)?)
    }
    /// Append `entries` to `menu`, whose first `offset` items are already there.
    fn fill_menu(menu: &Menu, entries: &[Entry], offset: usize) -> Result<Built> {
        fn append_entries(
            entries: &[Entry],
            append: &dyn Fn(&dyn tray_icon::menu::IsMenuItem) -> tray_icon::menu::Result<()>,
            built: &mut Built,
        ) -> Result<()> {
            for entry in entries {
                if entry.separator {
                    append(&PredefinedMenuItem::separator())?;
                } else if !entry.children.is_empty() {
                    let submenu = Submenu::new(&entry.label, entry.enabled);
                    append(&submenu)?;
                    append_entries(&entry.children, &|item| submenu.append(item), built)?;
                } else if entry.toggle.is_some() {
                    // macOS replaces this row with a switch (see `attach_switches`).
                    // Use a plain item there: a checked item makes NSMenu indent
                    // every row for a checkmark column. It stays enabled so the
                    // switch can fire its action.
                    #[cfg(target_os = "macos")]
                    let item = MenuItem::new(&entry.label, true, None);
                    #[cfg(not(target_os = "macos"))]
                    let item = CheckMenuItem::new(
                        &entry.label,
                        entry.enabled,
                        entry.toggle == Some(true),
                        None,
                    );
                    if let Some(action) = &entry.action {
                        built.actions.insert(item.id().0.clone(), action.clone());
                    }
                    #[cfg(target_os = "macos")]
                    built.toggle_ids.push(item.id().0.clone());
                    append(&item)?;
                    // The status line, as the macOS header draws under the
                    // title. Always present, so the header keeps a fixed
                    // number of items and its text can change in place.
                    #[cfg(not(target_os = "macos"))]
                    {
                        let detail =
                            MenuItem::new(entry.detail.as_deref().unwrap_or_default(), false, None);
                        append(&detail)?;
                        built.toggles.insert(
                            item.id().0.clone(),
                            CheckRow {
                                check: item.clone(),
                                detail,
                            },
                        );
                    }
                } else if let (Some(action), Some((alt_label, alt_action))) =
                    (&entry.action, &entry.alternate)
                {
                    // macOS: the row, then its Option-key twin right after it
                    // (made an alternate in `attach_alternates`).
                    #[cfg(target_os = "macos")]
                    {
                        let item = MenuItem::new(&entry.label, entry.enabled, None);
                        built.actions.insert(item.id().0.clone(), action.clone());
                        append(&item)?;
                        let alt = MenuItem::new(alt_label, entry.enabled, None);
                        built.actions.insert(alt.id().0.clone(), alt_action.clone());
                        append(&alt)?;
                    }
                    // Other menus have no modifier alternates: offer both in a
                    // small submenu instead.
                    #[cfg(not(target_os = "macos"))]
                    {
                        let submenu = Submenu::new(&entry.label, true);
                        append(&submenu)?;
                        let open = MenuItem::new("Open in browser", entry.enabled, None);
                        built.actions.insert(open.id().0.clone(), action.clone());
                        submenu.append(&open)?;
                        let copy = MenuItem::new("Copy URL", entry.enabled, None);
                        built
                            .actions
                            .insert(copy.id().0.clone(), alt_action.clone());
                        submenu.append(&copy)?;
                        let _ = alt_label;
                    }
                } else {
                    // ⌘Q while the menu is open, as macOS menu bar apps offer.
                    #[cfg(target_os = "macos")]
                    let accelerator = (entry.action == Some(Action::Quit)).then(|| {
                        use tray_icon::menu::accelerator::{Accelerator, Code, Modifiers};
                        Accelerator::new(Modifiers::META, Code::KeyQ)
                    });
                    #[cfg(not(target_os = "macos"))]
                    let accelerator = None;
                    let item = MenuItem::new(&entry.label, entry.enabled, accelerator);
                    if let Some(action) = &entry.action {
                        built.actions.insert(item.id().0.clone(), action.clone());
                    }
                    append(&item)?;
                }
            }
            Ok(())
        }
        let mut built = Built {
            actions: HashMap::new(),
            toggles: HashMap::new(),
            #[cfg(target_os = "macos")]
            toggle_ids: Vec::new(),
        };
        append_entries(entries, &|item| menu.append(item), &mut built)?;
        #[cfg(target_os = "macos")]
        {
            mac::attach_switches(menu, entries, offset, &mut built);
            mac::attach_alternates(menu, entries, offset);
            mac::style_headers(menu, entries, offset);
            mac::hide_state_column(menu);
        }
        // Windows menus have no header style, but draw their default item
        // bold: give that to the header, as the macOS title stands out.
        #[cfg(windows)]
        if offset == 0 && entries.first().is_some_and(|entry| entry.toggle.is_some()) {
            win::bold_first_item(menu);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = offset;
        Ok(built)
    }

    #[cfg(windows)]
    mod win {
        use super::Menu;
        use std::sync::atomic::{AtomicU8, Ordering};
        use tray_icon::menu::ContextMenu;
        use windows_sys::Win32::{
            System::{
                LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
                Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD},
            },
            UI::WindowsAndMessaging::SetMenuDefaultItem,
        };

        fn wide(text: &str) -> Vec<u16> {
            text.encode_utf16().chain(Some(0)).collect()
        }

        /// Draw the menu's first item bold, the way Windows marks a default.
        pub fn bold_first_item(menu: &Menu) {
            // SAFETY: muda owns this menu handle for the lifetime of `menu`.
            unsafe { SetMenuDefaultItem(menu.hpopupmenu() as _, 0, 1) };
        }

        /// True when Settings > Personalization > Colors has apps in dark mode.
        fn apps_use_dark() -> bool {
            let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
            let value = wide("AppsUseLightTheme");
            let mut light: u32 = 1;
            let mut size = std::mem::size_of::<u32>() as u32;
            // SAFETY: valid NUL-terminated strings and a DWORD-sized buffer.
            let status = unsafe {
                RegGetValueW(
                    HKEY_CURRENT_USER,
                    key.as_ptr(),
                    value.as_ptr(),
                    RRF_RT_REG_DWORD,
                    std::ptr::null_mut(),
                    (&mut light as *mut u32).cast(),
                    &mut size,
                )
            };
            status == 0 && light == 0
        }

        /// Pop-up menus stay light unless the process opts in, through
        /// uxtheme exports that have only ordinals (135 SetPreferredAppMode,
        /// 136 FlushMenuThemes; Windows 10 1903 and later, as Explorer and
        /// Notepad++ use them). Force the mode the user picked for apps, and
        /// redo it when that setting changes. Older systems simply stay light.
        pub fn follow_system_theme() {
            // 0 unknown, 1 light, 2 dark: what the menus were last set to.
            static APPLIED: AtomicU8 = AtomicU8::new(0);
            let dark = apps_use_dark();
            let want = if dark { 2 } else { 1 };
            if APPLIED.swap(want, Ordering::Relaxed) == want {
                return;
            }
            // Resolve once and cache the function pointers so theme toggles
            // never leak `uxtheme.dll` module refcounts.
            type SetMode = unsafe extern "system" fn(i32) -> i32;
            type Flush = unsafe extern "system" fn();
            static UXTHEME: std::sync::OnceLock<Option<(SetMode, Flush)>> =
                std::sync::OnceLock::new();
            let fns = UXTHEME.get_or_init(|| unsafe {
                let module = LoadLibraryExW(
                    wide("uxtheme.dll").as_ptr(),
                    std::ptr::null_mut(),
                    LOAD_LIBRARY_SEARCH_SYSTEM32,
                );
                if module.is_null() {
                    return None;
                }
                let set_mode = GetProcAddress(module, 135usize as *const u8);
                let flush = GetProcAddress(module, 136usize as *const u8);
                match (set_mode, flush) {
                    (Some(s), Some(f)) => Some((
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, SetMode>(s),
                        std::mem::transmute::<unsafe extern "system" fn() -> isize, Flush>(f),
                    )),
                    _ => None,
                }
            });
            if let Some((set_mode, flush)) = *fns {
                // SAFETY: uxtheme is a system library; 2 = ForceDark, 3 = ForceLight.
                unsafe {
                    set_mode(if dark { 2 } else { 3 });
                    flush();
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    mod mac {
        use super::{Built, Entry, Menu};
        use objc2::{
            define_class, msg_send, rc::Retained, runtime::AnyObject, DefinedClass as _,
            MainThreadMarker, MainThreadOnly,
        };
        use objc2_app_kit::{
            NSAutoresizingMaskOptions, NSColor, NSControlSize, NSControlStateValueOff,
            NSControlStateValueOn, NSEvent, NSEventModifierFlags, NSFont, NSMenu,
            NSProgressIndicator, NSProgressIndicatorStyle, NSResponder, NSSwitch, NSTextField,
            NSView, NSVisualEffectMaterial, NSVisualEffectState, NSVisualEffectView,
        };
        use objc2_foundation::{
            NSDefaultRunLoopMode, NSObject, NSPoint, NSRect, NSRunLoop, NSSize, NSString,
        };
        use std::cell::{Cell, OnceCell};
        use tray_icon::menu::ContextMenu;

        // The header row's geometry, after Tailscale's: 270pt wide (the
        // menu's minimum width; longer rows still widen it), the title on the
        // rows' own left edge and the switch on their right edge. 35pt tall
        // holds the title and the status line close under it.
        const WIDTH: f64 = 270.0;
        const HEIGHT: f64 = 35.0;
        const INSET: f64 = 14.0;
        const TRAILING: f64 = 15.0;
        const GAP: f64 = 8.0;
        /// A section heading's row: small text and little air.
        const SECTION_HEIGHT: f64 = 18.0;
        /// Between the title and the status line under it.
        const LINE_GAP: f64 = 0.0;
        /// The hover highlight's inset from the menu's sides and its corner
        /// radius, matching the highlight AppKit draws on ordinary rows.
        const HIGHLIGHT_INSET: f64 = 5.0;
        const HIGHLIGHT_RADIUS: f64 = 6.0;

        /// What a switch row needs to reach after it is built: the switch it
        /// clicks, and the pieces it recolors when the menu highlights it.
        #[derive(Default)]
        struct RowParts {
            switch: OnceCell<Retained<NSSwitch>>,
            highlight: OnceCell<Retained<NSVisualEffectView>>,
            labels: OnceCell<[Retained<NSTextField>; 2]>,
            highlighted: Cell<bool>,
        }

        define_class!(
            /// A menu row that owns its clicks. Left to itself, NSSwitch runs
            /// its own drag-tracking loop inside the menu's, and when the
            /// menu redraws mid-click it can be left stuck half pressed. The
            /// row swallows the mouse instead and flips the switch with
            /// `performClick:`, which animates and fires its action. The whole
            /// row is clickable, as in Control Center.
            #[unsafe(super(NSView, NSResponder, NSObject))]
            #[thread_kind = MainThreadOnly]
            #[name = "PorchSwitchRowView"]
            #[ivars = RowParts]
            struct RowView;

            impl RowView {
                /// AppKit leaves a view row to draw its own highlight, and
                /// redraws it when the menu highlights or unhighlights it.
                /// Show the selection backdrop and white text then, as an
                /// ordinary row (and Tailscale's header) does.
                #[unsafe(method(drawRect:))]
                fn draw_rect(&self, _dirty: NSRect) {
                    let on = self
                        .enclosingMenuItem()
                        .is_some_and(|item| item.isHighlighted());
                    let parts = self.ivars();
                    if parts.highlighted.replace(on) == on {
                        return;
                    }
                    if let Some(highlight) = parts.highlight.get() {
                        highlight.setHidden(!on);
                    }
                    if let Some([title, detail]) = parts.labels.get() {
                        if on {
                            let white = NSColor::selectedMenuItemTextColor();
                            title.setTextColor(Some(&white));
                            detail.setTextColor(Some(&white));
                        } else {
                            title.setTextColor(Some(&NSColor::labelColor()));
                            detail.setTextColor(Some(&NSColor::secondaryLabelColor()));
                        }
                    }
                }
                /// A menu's window is never key, so AppKit draws the switch
                /// inactive: grey and white even when on. Telling the window
                /// it became key (the notification, not `makeKeyWindow`)
                /// draws its controls active, so the switch takes the accent
                /// color when on. Focus stays with the frontmost app.
                /// Tailscale's menu header does the same.
                #[unsafe(method(viewWillMoveToWindow:))]
                fn view_will_move_to_window(&self, window: *mut AnyObject) {
                    unsafe {
                        let _: () = msg_send![super(self), viewWillMoveToWindow: window];
                        if let Some(window) = window.as_ref() {
                            let responds: bool =
                                msg_send![window, respondsToSelector: objc2::sel!(becomeKeyWindow)];
                            if responds {
                                let _: () = msg_send![window, becomeKeyWindow];
                            }
                        }
                    }
                }
                #[unsafe(method(hitTest:))]
                fn hit_test(&self, point: NSPoint) -> *mut NSView {
                    let hit: *mut NSView = unsafe { msg_send![super(self), hitTest: point] };
                    if hit.is_null() {
                        hit
                    } else {
                        self as *const Self as *mut NSView
                    }
                }
                #[unsafe(method(mouseDown:))]
                fn mouse_down(&self, _event: &NSEvent) {}
                #[unsafe(method(mouseUp:))]
                fn mouse_up(&self, event: &NSEvent) {
                    let point = self.convertPoint_fromView(event.locationInWindow(), None);
                    let bounds = self.bounds();
                    let inside = point.x >= 0.0
                        && point.y >= 0.0
                        && point.x <= bounds.size.width
                        && point.y <= bounds.size.height;
                    if let Some(switch) = self.ivars().switch.get() {
                        if inside && switch.isEnabled() {
                            unsafe { switch.performClick(None) };
                        }
                    }
                }
            }
        );

        /// The switch and spinner of one toggle row.
        pub struct SwitchRow {
            switch: Retained<NSSwitch>,
            spinner: Retained<NSProgressIndicator>,
            detail: Retained<NSTextField>,
            busy: std::cell::Cell<bool>,
        }
        impl SwitchRow {
            pub fn is_on(&self) -> bool {
                self.switch.state() == NSControlStateValueOn
            }
            pub fn set(&self, on: bool, enabled: bool) {
                let state = if on {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                };
                if self.switch.state() != state {
                    self.switch.setState(state);
                }
                if self.switch.isEnabled() != enabled {
                    self.switch.setEnabled(enabled);
                }
            }
            pub fn set_detail(&self, detail: &str) {
                let detail = NSString::from_str(detail);
                if *self.detail.stringValue() != *detail {
                    self.detail.setStringValue(&detail);
                }
            }
            pub fn set_busy(&self, busy: bool) {
                if self.busy.replace(busy) == busy {
                    return;
                }
                unsafe {
                    if busy {
                        self.spinner.startAnimation(None);
                    } else {
                        self.spinner.stopAnimation(None);
                    }
                }
            }
        }
        impl Drop for SwitchRow {
            fn drop(&mut self) {
                // Detach from the menu item target before either is released.
                unsafe {
                    self.switch.setTarget(None);
                    self.switch.setAction(None);
                }
            }
        }

        fn ns_menu(menu: &Menu) -> Option<&NSMenu> {
            let ptr = menu.ns_menu() as *const NSMenu;
            // SAFETY: muda owns this NSMenu for the lifetime of `menu`, and
            // callers have already verified `MainThreadMarker::new().is_some()`.
            unsafe { ptr.as_ref() }
        }

        fn item_at(ns_menu: &NSMenu, index: isize) -> Option<Retained<objc2_app_kit::NSMenuItem>> {
            if index < 0 || index >= ns_menu.numberOfItems() {
                return None;
            }
            ns_menu.itemAtIndex(index)
        }

        /// Each top-level entry with the NSMenu index of its row. A row with
        /// an alternate takes two native items.
        fn native_indices(entries: &[Entry], offset: usize) -> Vec<(usize, &Entry)> {
            let mut index = offset;
            entries
                .iter()
                .map(|entry| {
                    let at = index;
                    index += if entry.alternate.is_some() && entry.children.is_empty() {
                        2
                    } else {
                        1
                    };
                    (at, entry)
                })
                .collect()
        }

        /// Turn each row's twin into its Option-key alternate: holding Option
        /// swaps "web.localhost" for "Copy web.localhost" in place.
        pub fn attach_alternates(menu: &Menu, entries: &[Entry], offset: usize) {
            if MainThreadMarker::new().is_none() {
                return;
            }
            let Some(ns_menu) = ns_menu(menu) else {
                return;
            };
            for (index, entry) in native_indices(entries, offset) {
                if entry.alternate.is_none() || !entry.children.is_empty() {
                    continue;
                }
                if let Some(alt) = item_at(ns_menu, index as isize + 1) {
                    alt.setKeyEquivalentModifierMask(NSEventModifierFlags::Option);
                    alt.setAlternate(true);
                }
                // Nothing on the row says Option does anything; say it here.
                if let Some(item) = item_at(ns_menu, index as isize) {
                    item.setToolTip(Some(&NSString::from_str("Hold ⌥ to copy the URL")));
                }
            }
        }

        /// Apply `entries` to rows already in the menu: same rows, new text
        /// and enabled state (see `same_rows`). Nothing is added or removed,
        /// so this is safe while the menu is open.
        pub fn update_rows(menu: &Menu, entries: &[Entry], offset: usize) {
            if MainThreadMarker::new().is_none() {
                return;
            }
            let Some(ns_menu) = ns_menu(menu) else {
                return;
            };
            for (index, entry) in native_indices(entries, offset) {
                if entry.separator || !entry.children.is_empty() {
                    continue;
                }
                let Some(item) = item_at(ns_menu, index as isize) else {
                    continue;
                };
                let title = NSString::from_str(&entry.label.replace("&&", "&"));
                if entry.header {
                    // The heading is a label in the row's view (see
                    // `style_headers`); the title stays in step for
                    // accessibility.
                    item.setTitle(&title);
                    if let Some(view) = item.view() {
                        for sub in view.subviews().iter() {
                            if let Ok(label) = sub.downcast::<NSTextField>() {
                                label.setStringValue(&title);
                            }
                        }
                    }
                    continue;
                }
                item.setTitle(&title);
                item.setEnabled(entry.enabled);
                if entry.alternate.is_some() {
                    if let Some(alt) = item_at(ns_menu, index as isize + 1) {
                        alt.setEnabled(entry.enabled);
                    }
                }
            }
        }

        /// Section headings ("On this device") as short rows of small, dimmed
        /// text. AppKit's own section header (macOS 14) is as tall as an app
        /// row and sits a full row below the separator above it, which made
        /// each heading read as an item with a gap over it. A view row sets
        /// its own height, so the heading sits close to the rows it names.
        pub fn style_headers(menu: &Menu, entries: &[Entry], offset: usize) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let Some(ns_menu) = ns_menu(menu) else {
                return;
            };
            for (index, entry) in native_indices(entries, offset) {
                if !entry.header {
                    continue;
                }
                let Some(item) = item_at(ns_menu, index as isize) else {
                    continue;
                };
                let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, SECTION_HEIGHT));
                let view = NSView::initWithFrame(NSView::alloc(mtm), frame);
                view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
                let label = NSTextField::labelWithString(
                    &NSString::from_str(&entry.label.replace("&&", "&")),
                    mtm,
                );
                label.setFont(Some(&NSFont::boldSystemFontOfSize(
                    NSFont::smallSystemFontSize() - 1.0,
                )));
                label.setTextColor(Some(&NSColor::tertiaryLabelColor()));
                label.sizeToFit();
                let height = label.frame().size.height;
                // Nearer the rows below it than the separator above.
                label.setFrame(NSRect::new(
                    NSPoint::new(INSET, 2.0),
                    NSSize::new(WIDTH - INSET - TRAILING, height),
                ));
                label.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
                view.addSubview(&label);
                item.setView(Some(&view));
            }
        }

        /// Drop the checkmark column so rows start at the menu's edge
        /// padding, as in PortlessBar. No row shows a checkmark on macOS.
        pub fn hide_state_column(menu: &Menu) {
            if MainThreadMarker::new().is_none() {
                return;
            }
            if let Some(ns_menu) = ns_menu(menu) {
                ns_menu.setShowsStateColumn(false);
            }
        }

        pub fn menu_is_open() -> bool {
            let run_loop = NSRunLoop::currentRunLoop();
            run_loop
                .currentMode()
                .is_some_and(|mode| &*mode != unsafe { NSDefaultRunLoopMode })
        }

        /// Give each top-level toggle row a custom view: its label on the left
        /// and a native switch on the right, with a spinner beside the switch
        /// while a change is in flight. The switch borrows the menu item's own
        /// target and action, so flipping it raises the same `MenuEvent` a
        /// click on the item would, and the menu stays open. Only top-level
        /// toggle rows are supported; the model puts the one switch in the
        /// header.
        pub fn attach_switches(menu: &Menu, entries: &[Entry], offset: usize, built: &mut Built) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let Some(ns_menu) = ns_menu(menu) else {
                return;
            };
            let mut ids = std::mem::take(&mut built.toggle_ids).into_iter();
            for (index, entry) in native_indices(entries, offset) {
                let Some(on) = entry.toggle else { continue };
                let Some(id) = ids.next() else { return };
                let Some(item) = item_at(ns_menu, index as isize) else {
                    continue;
                };
                let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(WIDTH, HEIGHT));
                let view = RowView::alloc(mtm).set_ivars(RowParts::default());
                let view: Retained<RowView> =
                    unsafe { msg_send![super(view), initWithFrame: frame] };
                view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);

                // The hover highlight: the system's selection material, as
                // ordinary rows use, inset and rounded like theirs. Hidden
                // until the menu highlights the row (see `draw_rect`).
                let highlight = NSVisualEffectView::initWithFrame(
                    NSVisualEffectView::alloc(mtm),
                    NSRect::new(
                        NSPoint::new(HIGHLIGHT_INSET, 0.0),
                        NSSize::new(WIDTH - 2.0 * HIGHLIGHT_INSET, HEIGHT),
                    ),
                );
                highlight.setMaterial(NSVisualEffectMaterial::Selection);
                highlight.setState(NSVisualEffectState::Active);
                highlight.setEmphasized(true);
                highlight.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
                highlight.setWantsLayer(true);
                // SAFETY: a layer-backed view has a CALayer, which takes these.
                unsafe {
                    let layer: *mut AnyObject = msg_send![&*highlight, layer];
                    if let Some(layer) = layer.as_ref() {
                        let _: () = msg_send![layer, setCornerRadius: HIGHLIGHT_RADIUS];
                        let _: () = msg_send![layer, setMasksToBounds: true];
                    }
                }
                highlight.setHidden(true);
                view.addSubview(&highlight);
                let _ = view.ivars().highlight.set(highlight);

                // The app's name in the menu's own font, as Tailscale's
                // header has it.
                let label = NSTextField::labelWithString(
                    &NSString::from_str(&entry.label.replace("&&", "&")),
                    mtm,
                );
                label.setFont(Some(&NSFont::menuFontOfSize(0.0)));
                label.sizeToFit();
                let size = label.frame().size;

                // The proxy's state in a word, under the title.
                let detail = NSTextField::labelWithString(
                    &NSString::from_str(entry.detail.as_deref().unwrap_or_default()),
                    mtm,
                );
                detail.setFont(Some(&NSFont::systemFontOfSize(
                    NSFont::smallSystemFontSize(),
                )));
                detail.setTextColor(Some(&NSColor::secondaryLabelColor()));
                detail.sizeToFit();
                let detail_height = detail.frame().size.height;
                // The pair is centred in the row; AppKit's y axis points up.
                let bottom = ((HEIGHT - size.height - LINE_GAP - detail_height) / 2.0).round();
                label.setFrameOrigin(NSPoint::new(INSET, bottom + detail_height + LINE_GAP));
                view.addSubview(&label);
                // Wide enough for any status line, since the text changes.
                detail.setFrame(NSRect::new(
                    NSPoint::new(INSET, bottom),
                    NSSize::new(WIDTH - INSET - 64.0, detail_height),
                ));
                detail.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
                view.addSubview(&detail);

                let switch = NSSwitch::new(mtm);
                switch.setControlSize(NSControlSize::Regular);
                switch.sizeToFit();
                let size = switch.frame().size;
                let switch_x = WIDTH - TRAILING - size.width;
                switch.setFrameOrigin(NSPoint::new(
                    switch_x,
                    ((HEIGHT - size.height) / 2.0).round(),
                ));
                switch.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
                switch.setState(if on {
                    NSControlStateValueOn
                } else {
                    NSControlStateValueOff
                });
                switch.setEnabled(entry.enabled);
                // SAFETY: the target is the retained menu item, which outlives
                // the switch it hosts; the selector is the one muda installed.
                unsafe {
                    switch.setTarget(item.target().as_deref());
                    switch.setAction(item.action());
                }
                view.addSubview(&switch);

                let spinner = NSProgressIndicator::new(mtm);
                spinner.setStyle(NSProgressIndicatorStyle::Spinning);
                spinner.setControlSize(NSControlSize::Small);
                spinner.setDisplayedWhenStopped(false);
                spinner.sizeToFit();
                let size = spinner.frame().size;
                spinner.setFrameOrigin(NSPoint::new(
                    (switch_x - GAP - size.width).round(),
                    ((HEIGHT - size.height) / 2.0).round(),
                ));
                spinner.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
                view.addSubview(&spinner);

                let _ = view.ivars().switch.set(switch.clone());
                let _ = view.ivars().labels.set([label, detail.clone()]);
                item.setView(Some(&view));
                built.toggles.insert(
                    id,
                    SwitchRow {
                        switch,
                        spinner,
                        detail,
                        busy: std::cell::Cell::new(false),
                    },
                );
            }
        }
    }
    impl Ui {
        pub fn new() -> Result<Self> {
            #[cfg(windows)]
            win::follow_system_theme();
            let settings = crate::state::proxy_settings().unwrap_or_default();
            let model = menu_model(None, &settings, None, None, None);
            let menu = Menu::new();
            let Built {
                actions, toggles, ..
            } = fill_menu(&menu, &model, 0)?;
            let builder = TrayIconBuilder::new().with_menu(Box::new(menu.clone()));
            // No tooltip on macOS. AppKit can leave a status item's tooltip on
            // screen after the menu opens or the icon changes under it, and
            // Porch never becomes the active app, so nothing dismisses it.
            // Menu bar extras there don't usually have one anyway.
            #[cfg(not(target_os = "macos"))]
            let builder = builder.with_tooltip("Porch — your dev apps");
            let icon_state = IconState::from_snapshot(None);
            #[cfg(target_os = "macos")]
            let builder = builder.with_icon_templated(icon(icon_state)?);
            #[cfg(not(target_os = "macos"))]
            let builder = builder.with_icon(icon(icon_state)?);
            let tray = builder.build().context("create native Porch menu")?;
            Ok(Self {
                tray,
                icon_state,
                menu,
                actions,
                toggles,
                model,
                snapshot: None,
                settings,
                error: None,
                notice: None,
                pairing: None,
                pending: 0,
                wanted: false,
                clicks: 0,
                stale: false,
            })
        }
        pub fn tick(
            &mut self,
            clicks: &Receiver<MenuEvent>,
            updates: &Receiver<Update>,
            commands: &Sender<Action>,
            notices: &Notify,
        ) -> Next {
            // The menu opens straight after a hover asks for a refresh, so a
            // theme change is picked up before the next time it shows.
            #[cfg(windows)]
            win::follow_system_theme();
            // Clicks first. A switch flip has already moved the control, so
            // read it before a snapshot that arrived in the same tick redraws
            // the switch from the older state.
            let mut changed = false;
            while let Ok(event) = clicks.try_recv() {
                self.clicks += 1;
                if let Some(toggle) = self.toggles.get(&event.id.0) {
                    // Redraw now, so the header says "Starting…" at once.
                    changed = true;
                    // The control has already flipped itself. Ask for the state it
                    // now shows, not the action captured when the menu was drawn,
                    // so quick on-off-on flips each send the right command.
                    let on = toggle_is_on(toggle);
                    self.wanted = on;
                    self.pending += 1;
                    let _ = commands.send(if on {
                        Action::StartProxy
                    } else {
                        Action::StopProxy
                    });
                } else if let Some(action) = self.actions.get(&event.id.0) {
                    if *action == Action::Quit {
                        let _ = commands.send(Action::Quit);
                        return Next::Quit;
                    }
                    dispatch(
                        action.clone(),
                        self.clicks,
                        commands,
                        notices,
                        crate::discovery::open_url,
                        crate::discovery::copy_url,
                    );
                }
            }
            let now = Instant::now();
            for update in updates.try_iter() {
                match update {
                    Update::Snapshot(Ok(snapshot)) => {
                        // A machine that was not paired a moment ago used the
                        // code: it has done its job, so take it down.
                        if let (Some(_), Some(old)) = (&self.pairing, &self.snapshot) {
                            if let Some(new) = snapshot.peers.iter().find(|peer| {
                                old.peers.iter().all(|o| o.machine.id != peer.machine.id)
                            }) {
                                self.pairing = None;
                                self.notice = Some((
                                    format!("Paired with {}", machine_label(&new.machine.name)),
                                    now + NOTICE_TTL,
                                ));
                            }
                        }
                        self.snapshot = Some(snapshot);
                        if let Ok(settings) = crate::state::proxy_settings() {
                            self.settings = settings;
                        }
                        self.error = None;
                    }
                    Update::Snapshot(Err(error)) => self.error = Some(error),
                    Update::Notice { text, ttl } => self.notice = Some((text, now + ttl)),
                    Update::Pairing { code, valid } => self.pairing = Some((code, now + valid)),
                    Update::OpenFailed { click, error } => {
                        if still_latest(click, self.clicks) {
                            self.notice = Some((error, now + ERROR_TTL));
                        }
                    }
                    Update::ProxyDone { flips, error } => {
                        self.pending = self.pending.saturating_sub(flips);
                        // Success needs no message: the switch is the message.
                        // It must not clear one either, such as a failed open.
                        if let Some(error) = error {
                            self.notice = Some((error, now + ERROR_TTL));
                        }
                    }
                }
                changed = true;
            }
            if self.notice.as_ref().is_some_and(|(_, until)| *until <= now) {
                self.notice = None;
                changed = true;
            }
            if self
                .pairing
                .as_ref()
                .is_some_and(|(_, until)| *until <= now)
            {
                self.pairing = None;
                changed = true;
            }
            let open = menu_is_open();
            if self.stale && !open {
                changed = true;
            }
            if changed {
                let icon_state = IconState::from_snapshot(self.snapshot.as_ref());
                if icon_state != self.icon_state {
                    #[cfg(target_os = "macos")]
                    let result = icon(icon_state)
                        .and_then(|icon| Ok(self.tray.set_icon_templated(Some(icon))?));
                    #[cfg(not(target_os = "macos"))]
                    let result =
                        icon(icon_state).and_then(|icon| Ok(self.tray.set_icon(Some(icon))?));
                    match result {
                        Ok(()) => self.icon_state = icon_state,
                        Err(error) => eprintln!("Porch: update icon: {error:#}"),
                    }
                }
                let mut model = menu_model(
                    self.snapshot.as_ref(),
                    &self.settings,
                    self.error.as_deref(),
                    self.notice.as_ref().map(|(text, _)| text.as_str()),
                    self.pairing.as_ref().map(|(code, until)| Pairing {
                        code,
                        remaining: until.saturating_duration_since(now),
                    }),
                );
                if self.pending > 0 {
                    for entry in model.iter_mut().filter(|entry| entry.toggle.is_some()) {
                        entry.toggle = Some(self.wanted);
                        entry.detail = Some(
                            if self.wanted {
                                "Starting…"
                            } else {
                                "Stopping…"
                            }
                            .into(),
                        );
                    }
                }
                // Leading toggle rows (the header) survive every redraw: update
                // their switches in place so a flip animates once and is never
                // replaced mid-animation by a fresh control.
                let keep = model
                    .iter()
                    .zip(&self.model)
                    .take_while(|(new, old)| {
                        new.toggle.is_some() && old.toggle.is_some() && new.label == old.label
                    })
                    .count();
                for entry in model[..keep].iter() {
                    for toggle in self.toggles.values() {
                        set_toggle(toggle, entry.toggle == Some(true), entry.enabled);
                        set_detail(toggle, entry.detail.as_deref().unwrap_or_default());
                    }
                }
                if same_layout(&model[keep..], &self.model[keep.min(self.model.len())..]) {
                    self.model = model;
                    self.stale = false;
                } else if open && keep > 0 {
                    // Rows cannot be added or removed under the pointer, but
                    // macOS can dim them or change what they say in place.
                    #[cfg(target_os = "macos")]
                    if same_rows(&model[keep..], &self.model[keep.min(self.model.len())..]) {
                        mac::update_rows(&self.menu, &model[keep..], keep);
                        self.model = model;
                        self.stale = false;
                    } else {
                        self.stale = true;
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        self.stale = true;
                    }
                } else {
                    // AppIndicator keeps the initial menu object. Mutate its contents
                    // instead of replacing it so refresh works on Linux as on macOS.
                    // Clear switches targeting items we are about to remove.
                    if keep == 0 {
                        self.toggles.clear();
                    }
                    while self.menu.remove_at(keep * TOGGLE_ITEMS).is_some() {}
                    match fill_menu(&self.menu, &model[keep..], keep) {
                        Ok(built) => {
                            self.actions = built.actions;
                            if keep == 0 {
                                self.toggles = built.toggles;
                            } else {
                                self.toggles.extend(built.toggles);
                            }
                            self.model = model;
                            self.stale = false;
                        }
                        Err(error) => eprintln!("Porch: update menu: {error:#}"),
                    }
                }
            }
            for toggle in self.toggles.values() {
                set_busy(toggle, self.pending > 0);
            }
            // Wake for the notice to leave, and, while rows wait for an open
            // menu to close, often enough to redraw them soon after.
            let mut next = [&self.notice, &self.pairing]
                .into_iter()
                .filter_map(|message| message.as_ref().map(|(_, until)| *until))
                .min();
            if self.stale {
                let soon = now + Duration::from_millis(250);
                next = Some(next.map_or(soon, |next| next.min(soon)));
            }
            Next::Wait(next)
        }
    }
    #[cfg(any(target_os = "macos", windows))]
    pub fn run(cli: PathBuf) -> Result<()> {
        use tao::{
            event::{Event, StartCause},
            event_loop::{ControlFlow, EventLoopBuilder},
        };
        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut event_loop = EventLoopBuilder::<()>::with_user_event().build();
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
            event_loop.set_activation_policy(ActivationPolicy::Accessory);
        }
        // The worker and menu clicks wake the loop with a user event; it
        // never polls.
        let proxy = std::sync::Mutex::new(event_loop.create_proxy());
        let wake: Waker = Arc::new(move || {
            if let Ok(proxy) = proxy.lock() {
                let _ = proxy.send_event(());
            }
        });
        let (commands, notices, updates) = worker(cli, wake.clone());
        let clicks = menu_events(wake);
        peek_on_hover(&commands);
        let mut ui: Option<Ui> = None;
        event_loop.run(move |event, _, control_flow| {
            match event {
                Event::NewEvents(StartCause::Init) => match Ui::new() {
                    Ok(native) => ui = Some(native),
                    Err(error) => {
                        eprintln!("Porch: {error:#}");
                        *control_flow = ControlFlow::Exit;
                        return;
                    }
                },
                Event::UserEvent(()) | Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {}
                // Window, device and redraw events don't concern the menu.
                _ => return,
            }
            let Some(ui) = &mut ui else { return };
            *control_flow = match ui.tick(&clicks, &updates, &commands, &notices) {
                Next::Quit => ControlFlow::Exit,
                Next::Wait(Some(deadline)) => ControlFlow::WaitUntil(deadline),
                Next::Wait(None) => ControlFlow::Wait,
            };
        });
    }
    /// The GTK main thread's menu, reached from glib callbacks.
    #[cfg(target_os = "linux")]
    struct Linux {
        ui: Ui,
        clicks: Receiver<MenuEvent>,
        updates: Receiver<Update>,
        commands: Sender<Action>,
        notices: Notify,
        timer: Option<gtk::glib::SourceId>,
    }
    #[cfg(target_os = "linux")]
    thread_local! {
        static LINUX: std::cell::RefCell<Option<Linux>> = const { std::cell::RefCell::new(None) };
    }
    /// Tick the menu on the GTK thread and arm a timer for its next deadline.
    #[cfg(target_os = "linux")]
    fn linux_tick() {
        use gtk::glib;
        let quit = LINUX.with(|cell| {
            let Ok(mut cell) = cell.try_borrow_mut() else {
                return false;
            };
            let Some(tray) = cell.as_mut() else {
                return false;
            };
            match tray
                .ui
                .tick(&tray.clicks, &tray.updates, &tray.commands, &tray.notices)
            {
                Next::Quit => true,
                Next::Wait(next) => {
                    if let Some(timer) = tray.timer.take() {
                        timer.remove();
                    }
                    tray.timer = next.map(|at| {
                        glib::timeout_add_local_once(
                            at.saturating_duration_since(Instant::now()),
                            || {
                                LINUX.with(|cell| {
                                    if let Some(tray) = cell.borrow_mut().as_mut() {
                                        tray.timer = None;
                                    }
                                });
                                linux_tick();
                            },
                        )
                    });
                    false
                }
            }
        });
        if quit {
            gtk::main_quit();
        }
    }
    #[cfg(target_os = "linux")]
    pub fn run(cli: PathBuf) -> Result<()> {
        use gtk::glib::{self, variant::ToVariant};
        use std::sync::atomic::{AtomicBool, Ordering};
        gtk::init()
            .context("No graphical desktop is available. Use `porch list --all` in this session")?;
        let connection =
            gtk::gio::bus_get_sync(gtk::gio::BusType::Session, gtk::gio::Cancellable::NONE)
                .context("No desktop session bus is available. Use `porch list --all`")?;
        let mut watcher = false;
        for name in [
            "org.kde.StatusNotifierWatcher",
            "org.freedesktop.StatusNotifierWatcher",
        ] {
            if let Ok(reply) = connection.call_sync(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "NameHasOwner",
                Some(&(name,).to_variant()),
                None,
                gtk::gio::DBusCallFlags::NONE,
                2000,
                gtk::gio::Cancellable::NONE,
            ) {
                watcher |= reply.get::<(bool,)>().is_some_and(|(present,)| present);
            }
        }
        if !watcher {
            bail!("This desktop has no system tray host. On GNOME enable an AppIndicator extension, or use `porch list --all`");
        }
        // The AppIndicator crate loads its backend dynamically and panics when
        // missing. Probe it first so an optional desktop dependency fails with
        // the same actionable CLI fallback as an absent tray host.
        let indicator_library = [
            "libayatana-appindicator3.so.1",
            "libappindicator3.so.1",
            "libayatana-appindicator3.so",
            "libappindicator3.so",
        ]
        .iter()
        .any(|name| {
            let name = std::ffi::CString::new(*name).expect("static library name");
            // SAFETY: a valid NUL-terminated name. RTLD_NODELETE keeps the
            // GLib/GObject library resident so dlclose never unloads GTypes
            // right before tray-icon reloads it.
            unsafe {
                let handle = libc::dlopen(
                    name.as_ptr(),
                    libc::RTLD_LAZY | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
                );
                if handle.is_null() {
                    false
                } else {
                    libc::dlclose(handle);
                    true
                }
            }
        });
        if !indicator_library {
            bail!("AppIndicator is unavailable. Install libayatana-appindicator3-1, or use `porch list --all`");
        }
        // Any thread may wake the menu; the tick runs once on the GTK thread
        // however many wakes arrive before it.
        static SCHEDULED: AtomicBool = AtomicBool::new(false);
        let wake: Waker = Arc::new(|| {
            if !SCHEDULED.swap(true, Ordering::SeqCst) {
                glib::idle_add_once(|| {
                    SCHEDULED.store(false, Ordering::SeqCst);
                    linux_tick();
                });
            }
        });
        let (commands, notices, updates) = worker(cli, wake.clone());
        let clicks = menu_events(wake);
        peek_on_hover(&commands);
        let ui = Ui::new()?;
        LINUX.with(|cell| {
            *cell.borrow_mut() = Some(Linux {
                ui,
                clicks,
                updates,
                commands,
                notices,
                timer: None,
            })
        });
        gtk::main();
        Ok(())
    }
}

/// One menu per state directory, so a second `porch tray` doesn't add a
/// second icon. `None` when another menu holds the lock; the returned file
/// holds it until it is dropped or the process exits.
fn single_instance(dir: &Path) -> Result<Option<std::fs::File>> {
    use fs2::FileExt;
    std::fs::create_dir_all(dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("tray.lock"))?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(error)
            if error.kind() == std::io::ErrorKind::WouldBlock
                || error.raw_os_error() == fs2::lock_contended_error().raw_os_error() =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

pub fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        println!("Porch menu bar / tray {}\n\nUsage: porch-tray [--state-dir DIR]\n\nLists local and paired dev apps. Open or copy an app's URL, pair a machine, and control the proxy.\nThe menu keeps itself up to date.\nQuit closes only the menu. Sharing and login startup are never enabled automatically.\nUse `porch-login enable|disable` for explicit login startup.", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.iter().any(|arg| arg == "--version") {
        println!("porch-tray {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    match args.as_slice() {
        [] => {}
        [flag, dir] if flag == "--state-dir" => std::env::set_var("PORCH_STATE_DIR", dir),
        _ => bail!("usage: porch-tray [--state-dir DIR]"),
    }
    let cli = cli_path()?;
    // Held until the menu exits. A state directory Porch can't write to still
    // gets a menu, just without the guard.
    let _instance = match single_instance(&crate::state::dir()) {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => {
            eprintln!("Porch: the menu is already running");
            return Ok(());
        }
        Err(_) => None,
    };
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    return native::run(cli);
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = cli;
        bail!("Porch tray supports macOS, Linux and Windows; use the headless Porch CLI on this platform")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::types::{Catalog, Machine, Source, PROTOCOL_VERSION};
    fn model(snapshot: Option<&Snapshot>, error: Option<&str>, notice: Option<&str>) -> Vec<Entry> {
        menu_model(snapshot, &ProxySettings::default(), error, notice, None)
    }
    fn row<'a>(entries: &'a [Entry], label: &str) -> &'a Entry {
        entries
            .iter()
            .find(|entry| entry.label.starts_with(label))
            .unwrap_or_else(|| panic!("no row {label:?} in {entries:#?}"))
    }
    /// A per-process counter for fixture directories: the clock (microseconds
    /// on macOS) can give parallel tests the same name.
    #[cfg(unix)]
    fn unique() -> usize {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }
    fn app(remote: bool) -> App {
        App {
            id: "app-stable-id".into(),
            name: "web".into(),
            local_url: "http://web.localhost:7462".into(),
            health: Health::Healthy,
            remote_access: remote,
            unavailable_reason: None,
        }
    }
    fn catalog(remote: bool) -> Catalog {
        Catalog {
            version: PROTOCOL_VERSION,
            machine: Machine {
                id: "local".into(),
                name: "Laptop".into(),
            },
            apps: vec![app(remote)],
            proxy_running: true,
            generated_at: 1,
        }
    }
    fn snapshot() -> Snapshot {
        Snapshot {
            version: PROTOCOL_VERSION,
            local: catalog(false),
            peers: vec![PeerCatalog {
                machine: Machine {
                    id: "peer-stable-id".into(),
                    name: "Workbench".into(),
                },
                slug: "workbench".into(),
                endpoint: "https://192.168.1.9:7463".into(),
                sources: vec![Source::Lan, Source::Tailscale],
                last_seen: 1,
                catalog: Some(catalog(true)),
                error: None,
            }],
            candidates: vec![],
            warnings: vec![],
        }
    }
    fn no_wake() -> Waker {
        Arc::new(|| {})
    }
    /// A `Notify` whose updates a test reads directly.
    fn notify() -> (Notify, Receiver<Update>) {
        let (tx, rx) = mpsc::channel();
        (
            Notify {
                tx,
                wake: no_wake(),
            },
            rx,
        )
    }
    #[test]
    fn ids_that_look_like_options_stay_arguments() {
        let open = Action::Open {
            app: "-rf".into(),
            peer: Some("--help".into()),
            url: None,
        };
        assert_eq!(
            open.cli_args().unwrap(),
            vec!["open", "--peer=--help", "--", "-rf"]
        );
        let copy = Action::Copy {
            app: "-x".into(),
            peer: None,
        };
        assert_eq!(copy.cli_args().unwrap(), vec!["copy", "--", "-x"]);
    }
    #[test]
    fn a_second_menu_finds_the_first_one_running() {
        let dir = std::env::temp_dir().join(format!(
            "porch-tray-lock-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let first = single_instance(&dir).unwrap();
        assert!(first.is_some());
        assert!(single_instance(&dir).unwrap().is_none());
        drop(first);
        assert!(single_instance(&dir).unwrap().is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
    /// Hovering over the icon refreshes a catalog only once it is a few
    /// seconds old, so passing the pointer over it doesn't run the CLI.
    #[cfg(unix)]
    #[test]
    fn a_peek_right_after_a_refresh_runs_nothing() {
        use std::fs;
        let directory = std::env::temp_dir().join(format!(
            "porch-tray-peek-{}-{}",
            std::process::id(),
            unique()
        ));
        fs::create_dir(&directory).unwrap();
        let cli = directory.join("porch");
        let log = directory.join("calls");
        let quoted_log = format!("'{}'", log.display());
        let json = serde_json::to_string(&snapshot()).unwrap();
        crate::test_support::write_executable(&cli, &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {quoted_log}\ncat <<'PORCH_SNAPSHOT'\n{json}\nPORCH_SNAPSHOT\n"));
        let (commands, _, updates) = worker_with_intervals(
            cli,
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_secs(60),
            no_wake(),
        );
        assert!(matches!(
            updates.recv_timeout(Duration::from_secs(5)).unwrap(),
            Update::Snapshot(Ok(_))
        ));
        commands.send(Action::Peek).unwrap();
        commands.send(Action::Quit).unwrap();
        while updates.recv_timeout(Duration::from_secs(5)).is_ok() {}
        let calls = fs::read_to_string(&log).unwrap();
        assert_eq!(calls, "peers refresh --json\n");
        fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn the_menu_refreshes_slowly_on_its_own() {
        // Linux tray hosts never say the menu is opening, so it polls more
        // often there; elsewhere a hover refreshes it.
        let floor = if cfg!(target_os = "linux") { 15 } else { 60 };
        assert!(POLL >= Duration::from_secs(floor));
        assert!(DISCOVERY >= Duration::from_secs(300));
        assert!(RETRY >= Duration::from_secs(15));
    }
    #[test]
    fn apps_are_flat_url_rows_that_open_and_copy_on_their_machine() {
        let entries = model(Some(&snapshot()), None, None);
        assert!(
            entries
                .iter()
                .all(|entry| entry.children.is_empty() || entry.label == "Pair a device"),
            "no machine submenus: {entries:#?}"
        );
        let local = row(&entries, "web.localhost:7462");
        assert_eq!(
            local.action.as_ref().unwrap().cli_args().unwrap(),
            vec!["open", "--", "app-stable-id"]
        );
        let (copy_label, copy) = local.alternate.as_ref().unwrap();
        assert_eq!(copy_label, "Copy web.localhost:7462");
        assert_eq!(
            copy.cli_args().unwrap(),
            vec!["copy", "--", "app-stable-id"]
        );
        assert!(
            local.enabled,
            "local app stays usable when remote sharing is off"
        );

        // The paired machine's app is named the way `porch open --peer` serves it.
        let remote = row(&entries, "web.workbench.localhost:");
        assert_eq!(
            remote.action.as_ref().unwrap().cli_args().unwrap(),
            vec!["open", "--peer=peer-stable-id", "--", "app-stable-id"]
        );
        assert_eq!(
            remote.alternate.as_ref().unwrap().1.cli_args().unwrap(),
            vec!["copy", "--peer=peer-stable-id", "--", "app-stable-id"]
        );
        assert!(remote.enabled);
        // Each machine's apps sit under a heading naming it.
        let at = |entry: &Entry| entries.iter().position(|e| e == entry).unwrap();
        let this_device = row(&entries, "On this device");
        let workbench = row(&entries, "On Workbench");
        assert!(this_device.header && workbench.header);
        assert!(!this_device.enabled && this_device.action.is_none());
        assert!(at(this_device) < at(local));
        assert!(at(local) < at(workbench));
        assert!(at(workbench) < at(remote));
        assert!(entries[at(local)..at(workbench)]
            .iter()
            .any(|e| e.separator));
        assert!(!local.header && !remote.header);
    }
    #[test]
    fn peer_headings_drop_the_bonjour_suffix() {
        assert_eq!(machine_label("Akshits-Mac-mini.local"), "Akshits-Mac-mini");
        assert_eq!(machine_label("Studio.LOCAL."), "Studio");
        assert_eq!(machine_label("Workbench"), "Workbench");
        assert_eq!(machine_label(".local"), ".local");
        let mut state = snapshot();
        state.peers[0].machine.name = "Akshits-Mac-mini.local".into();
        state.peers[0].catalog.as_mut().unwrap().apps.clear();
        let entries = model(Some(&state), None, None);
        let heading = row(&entries, "On Akshits-Mac-mini");
        assert_eq!(heading.label, "On Akshits-Mac-mini");
        let next = entries.iter().position(|e| e == heading).unwrap() + 1;
        assert_eq!(entries[next].label, "No apps");
    }
    #[test]
    fn apps_that_cannot_be_opened_get_no_row() {
        let has = |entries: &[Entry], label: &str| entries.iter().any(|e| e.label.contains(label));
        // A paired machine's app that is not shared with us.
        let mut state = snapshot();
        state.peers[0].catalog.as_mut().unwrap().apps[0].remote_access = false;
        let entries = model(Some(&state), None, None);
        assert!(!has(&entries, "web.workbench.localhost"), "{entries:#?}");
        let heading = entries.iter().position(|e| e.label == "On Workbench");
        assert_eq!(entries[heading.unwrap() + 1].label, "No apps");
        // An app whose process has stopped, here or there.
        let mut state = snapshot();
        state.local.apps[0].health = Health::Stopped;
        state.peers[0].catalog.as_mut().unwrap().apps[0].health = Health::Stopped;
        let entries = model(Some(&state), None, None);
        assert!(!has(&entries, "web."), "{entries:#?}");
        row(&entries, "No apps running");
        // Every row left is one a click opens: no dimmed, annotated rows.
        assert!(!has(&entries, " — "));
        // A local app that is not listening yet opens to the proxy's waiting
        // page, so its row is a plain, enabled one.
        let mut state = snapshot();
        state.local.apps[0].health = Health::Unreachable;
        let entries = model(Some(&state), None, None);
        let starting = row(&entries, "web.localhost:7462");
        assert!(starting.enabled);
        assert_eq!(starting.label, "web.localhost:7462");
        // On a paired machine there is no such page, so it waits off the menu.
        state.peers[0].catalog.as_mut().unwrap().apps[0].health = Health::Unreachable;
        let entries = model(Some(&state), None, None);
        assert!(!has(&entries, "web.workbench.localhost"), "{entries:#?}");
        assert!(!has(&entries, " — "));
    }
    #[test]
    fn unreachable_peer_and_path_routed_app_are_labelled() {
        let mut state = snapshot();
        state.peers[0].catalog.as_mut().unwrap().apps[0].name = "web/admin".into();
        let entries = model(Some(&state), None, None);
        assert!(row(&entries, "web/admin on Workbench").enabled);
        state.peers[0].catalog = None;
        state.peers[0].error = Some("timed out".into());
        let entries = model(Some(&state), None, None);
        row(&entries, "On Workbench");
        // It says the menu is retrying; there is nothing for the user to do.
        let down = row(&entries, "Can't reach it (timed out); retrying");
        assert!(!down.enabled && down.action.is_none());
        assert!(peers_down(&state));
        assert!(!peers_down(&snapshot()));
        // Paired but not yet answered, with no error to show.
        state.peers[0].error = None;
        row(&model(Some(&state), None, None), "Connecting…");
        assert!(peers_down(&state));
    }
    /// The menu keeps itself current, so it has no refresh or reconnect rows:
    /// only pairing and quitting are left below the apps.
    #[test]
    fn nothing_asks_the_user_to_refresh() {
        let mut state = snapshot();
        state.peers[0].catalog = None;
        state.peers[0].error = Some("timed out".into());
        for entries in [
            model(Some(&state), None, None),
            model(Some(&snapshot()), Some("peer timed out"), None),
            model(None, None, None),
        ] {
            let actions: Vec<_> = entries
                .iter()
                .filter(|e| e.enabled && !e.separator && e.alternate.is_none())
                .map(|e| e.label.as_str())
                .collect();
            assert_eq!(actions.last(), Some(&"Quit Porch menu"), "{actions:?}");
            assert!(
                entries.iter().all(|e| {
                    let label = e.label.to_lowercase();
                    e.action.is_none()
                        || !(label.contains("refresh") || label.contains("reconnect"))
                }),
                "{entries:#?}"
            );
        }
    }
    /// While a paired machine is out of reach, discovery reruns every `retry`
    /// rather than every `discovery`, so it comes back without a click.
    #[cfg(unix)]
    #[test]
    fn an_unreachable_machine_is_looked_for_again_soon() {
        use std::fs;
        let directory = std::env::temp_dir().join(format!(
            "porch-tray-retry-{}-{}",
            std::process::id(),
            unique()
        ));
        fs::create_dir(&directory).unwrap();
        let cli = directory.join("porch");
        let log = directory.join("calls");
        let quoted_log = format!("'{}'", log.display());
        let mut state = snapshot();
        state.peers[0].catalog = None;
        state.peers[0].error = Some("timed out".into());
        let json = serde_json::to_string(&state).unwrap();
        crate::test_support::write_executable(&cli, &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {quoted_log}\ncat <<'PORCH_SNAPSHOT'\n{json}\nPORCH_SNAPSHOT\n"));
        let (commands, _, updates) = worker_with_intervals(
            cli,
            Duration::from_millis(30),
            Duration::from_secs(600),
            Duration::from_millis(60),
            no_wake(),
        );
        let scans = || {
            fs::read_to_string(&log)
                .unwrap_or_default()
                .matches("peers refresh --json")
                .count()
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while scans() < 2 && std::time::Instant::now() < deadline {
            let _ = updates.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        commands.send(Action::Quit).unwrap();
        while updates.recv_timeout(Duration::from_secs(5)).is_ok() {}
        assert!(scans() >= 2, "discovery reran: {}", scans());
        fs::remove_dir_all(directory).unwrap();
    }
    #[test]
    fn icon_reflects_proxy_and_reachable_peers() {
        let state = |running, peers| IconState {
            proxy_running: running,
            peers,
        };
        assert_eq!(IconState::from_snapshot(None), state(false, false));
        let mut snap = snapshot();
        assert_eq!(IconState::from_snapshot(Some(&snap)), state(true, true));
        snap.local.proxy_running = false;
        assert_eq!(IconState::from_snapshot(Some(&snap)), state(false, true));
        // A paired machine that cannot be reached does not earn the badge.
        snap.peers[0].error = Some("timed out".into());
        assert_eq!(IconState::from_snapshot(Some(&snap)), state(false, false));
        snap.peers[0].error = None;
        snap.peers[0].catalog = None;
        assert_eq!(IconState::from_snapshot(Some(&snap)), state(false, false));
    }
    #[test]
    fn every_icon_state_has_distinct_square_rgba_artwork() {
        let mut seen = Vec::new();
        for running in [true, false] {
            for peers in [true, false] {
                let (pixels, size) = IconState {
                    proxy_running: running,
                    peers,
                }
                .artwork();
                assert_eq!(pixels.len(), (size * size * 4) as usize);
                assert!(
                    pixels.chunks(4).any(|px| px[3] == 255),
                    "mark is opaque somewhere"
                );
                assert!(!seen.contains(&pixels), "states must look different");
                seen.push(pixels);
            }
        }
    }
    #[test]
    fn stopped_proxy_empty_error_and_quit_are_clear() {
        let mut state = snapshot();
        state.local.proxy_running = false;
        state.local.apps.clear();
        state.peers.clear();
        let entries = model(Some(&state), Some("peer timed out"), None);
        assert!(entries
            .iter()
            .any(|entry| entry.label.contains("peer timed out")));
        assert!(entries
            .iter()
            .any(|entry| entry.action == Some(Action::StartProxy)));
        row(&entries, "No apps running");
        assert_eq!(entries.last().unwrap().action, Some(Action::Quit));
        assert_eq!(Action::Quit.cli_args(), None);
        assert_eq!(Action::StopProxy.cli_args().unwrap(), vec!["proxy", "stop"]);
    }
    #[cfg(unix)]
    #[test]
    fn worker_discovers_initially_refreshes_and_dispatches_real_cli_arguments() {
        use std::fs;
        let directory = std::env::temp_dir().join(format!(
            "porch-tray-worker-{}-{}",
            std::process::id(),
            unique()
        ));
        fs::create_dir(&directory).unwrap();
        let cli = directory.join("porch");
        let log = directory.join("calls");
        let quoted_log = format!("'{}'", log.display().to_string().replace('\'', "'\"'\"'"));
        let json = serde_json::to_string(&snapshot()).unwrap();
        crate::test_support::write_executable(&cli, &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {quoted_log}\ncat <<'PORCH_SNAPSHOT'\n{json}\nPORCH_SNAPSHOT\n"));
        // Discovery is due far less often than the catalog poll, so catalog
        // refreshes happen in between even when each CLI call is slow.
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wake: Waker = {
            let woken = woken.clone();
            Arc::new(move || {
                woken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        };
        let (commands, _, updates) = worker_with_intervals(
            cli,
            Duration::from_millis(30),
            Duration::from_millis(400),
            Duration::from_millis(400),
            wake,
        );
        assert!(matches!(
            updates.recv_timeout(Duration::from_secs(5)).unwrap(),
            Update::Snapshot(Ok(_))
        ));
        // Each update wakes the menu, which never polls for them.
        assert!(woken.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        commands
            .send(Action::Open {
                app: "app-stable-id".into(),
                peer: Some("peer-stable-id".into()),
                url: None,
            })
            .unwrap();
        // Wait for the observable outcome, not a number of updates: a catalog
        // refresh and a periodic discovery, both after the open.
        let (mut found_catalog, mut found_scan) = (false, false);
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !(found_catalog && found_scan) && std::time::Instant::now() < deadline {
            let _ = updates.recv_timeout(Duration::from_secs(5)).unwrap();
            let calls = fs::read_to_string(&log).unwrap();
            let after_open = calls
                .split_once("open --peer=peer-stable-id -- app-stable-id\n")
                .map_or("", |(_, after)| after);
            found_catalog = after_open.lines().any(|line| line == "list --all --json");
            found_scan = after_open
                .lines()
                .any(|line| line == "peers refresh --json");
        }
        commands.send(Action::Quit).unwrap();
        while updates.recv_timeout(Duration::from_secs(5)).is_ok() {}
        let calls = fs::read_to_string(&log).unwrap();
        assert!(
            calls.starts_with("peers refresh --json\n"),
            "initial discovery: {calls}"
        );
        assert!(
            calls.contains("open --peer=peer-stable-id -- app-stable-id\n"),
            "remote open: {calls}"
        );
        assert!(found_catalog, "catalog refresh: {calls}");
        assert!(found_scan, "periodic discovery: {calls}");
        assert!(!calls.contains("proxy stop"), "quit must not stop proxy");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pair_a_device_runs_host_side_and_shows_the_code() {
        let entries = model(Some(&snapshot()), None, None);
        // Pairing turns on sharing, so the top-level row only opens a submenu
        // that says so; the code needs a second click.
        let group = row(&entries, "Pair a device");
        assert_eq!(group.label, "Pair a device", "a submenu takes no ellipsis");
        assert_eq!(group.action, None);
        assert!(entries.iter().all(|e| e.action != Some(Action::Pair)));
        assert!(group.children[0].label.contains("sharing"));
        let pair = &group.children[1];
        assert_eq!(pair.action, Some(Action::Pair));
        assert!(pair.enabled);
        assert_eq!(
            Action::Pair.cli_args().unwrap(),
            vec!["pair", "--no-wait", "--json"]
        );
        let (code, valid) =
            pairing_code(br#"{"version":1,"code":"482913","expires":1,"expires_in":120}"#).unwrap();
        assert_eq!(code, "482913");
        // The code leaves the menu when it expires.
        assert_eq!(valid, Duration::from_secs(120));
        assert_eq!(
            pairing_code(br#"{"code":"482913"}"#).unwrap().1,
            Duration::from_secs(300)
        );
        assert_eq!(pairing_code(b"{}"), None);
        assert_eq!(pairing_code(br#"{"code":"48291x"}"#), None);
    }
    #[test]
    fn the_pairing_code_has_its_own_section_with_a_command_to_copy() {
        let pairing = |secs| Pairing {
            code: "482913",
            remaining: Duration::from_secs(secs),
        };
        let shown = |notice, secs| {
            menu_model(
                Some(&snapshot()),
                &ProxySettings::default(),
                None,
                notice,
                Some(pairing(secs)),
            )
        };
        // Another message does not push the code out of the menu.
        let entries = shown(Some("URL copied"), 120);
        row(&entries, "URL copied");
        assert!(row(&entries, "Run on the other machine").header);
        let command = row(&entries, "porch pair 482913");
        assert!(command.enabled);
        assert_eq!(
            command.action,
            Some(Action::CopyText("porch pair 482913".into()))
        );
        assert_eq!(Action::CopyText("x".into()).cli_args(), None);
        // It says how long the code really has left, not always five minutes.
        row(&entries, "Click to copy · valid for 2 more minutes");
        row(
            &shown(None, 290),
            "Click to copy · valid for 5 more minutes",
        );
        row(&shown(None, 61), "Click to copy · valid for 2 more minutes");
        row(&shown(None, 40), "Click to copy · valid for under a minute");
        // No row is so long that it stretches the menu.
        assert!(entries.iter().all(|e| e.label.chars().count() <= 45));
        assert!(model(Some(&snapshot()), None, None)
            .iter()
            .all(|e| !e.label.contains("porch pair 4")));
    }
    #[test]
    fn copying_the_pairing_command_skips_the_cli_and_confirms() {
        static COPIED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        fn record_copy(text: &str) -> Result<()> {
            COPIED.lock().unwrap().push(text.to_owned());
            Ok(())
        }
        let copy = Action::CopyText("porch pair 482913".into());
        for (copier, expected) in [
            (record_copy as Opener, "Copied"),
            (failing_open as Opener, "browser could not open"),
        ] {
            let (commands, command_rx) = mpsc::channel();
            let (notices, notice_rx) = notify();
            dispatch(copy.clone(), 1, &commands, &notices, record_open, copier);
            let Update::Notice { text, .. } =
                notice_rx.recv_timeout(Duration::from_secs(5)).unwrap()
            else {
                panic!("expected a notice")
            };
            assert!(text.contains(expected), "{text}");
            assert!(command_rx.try_recv().is_err(), "copying runs no CLI");
        }
        assert_eq!(*COPIED.lock().unwrap(), ["porch pair 482913"]);
    }
    #[test]
    fn header_switch_tracks_and_flips_the_proxy() {
        let loading = &model(None, None, None)[0];
        assert_eq!(loading.label, "Porch");
        assert_eq!(loading.detail.as_deref(), Some("Checking…"));
        assert_eq!(loading.toggle, Some(false));
        assert!(!loading.enabled, "unknown state cannot be toggled");

        let mut state = snapshot();
        let on = &model(Some(&state), None, None)[0];
        assert_eq!((on.toggle, on.enabled), (Some(true), true));
        assert_eq!(on.action, Some(Action::StopProxy));
        // The header says what the switch controls and the state it is in.
        assert_eq!(on.detail.as_deref(), Some(PROXY_ON));

        state.local.proxy_running = false;
        let entries = model(Some(&state), None, None);
        assert_eq!(entries[0].toggle, Some(false));
        assert_eq!(entries[0].action, Some(Action::StartProxy));
        assert_eq!(entries[0].detail.as_deref(), Some(PROXY_OFF));
        assert_eq!(
            entries
                .iter()
                .filter(|e| matches!(e.action, Some(Action::StartProxy | Action::StopProxy)))
                .count(),
            1,
            "the switch replaces the old Start/Stop proxy item"
        );
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn flipping_the_switch_updates_in_place_but_other_changes_rebuild() {
        let mut state = snapshot();
        let on = model(Some(&state), None, None);
        state.local.proxy_running = false;
        let off = model(Some(&state), None, None);
        // App rows are disabled when the proxy stops: not the same menu, but
        // the same rows, so an open menu on macOS dims them where they are.
        assert!(!native::same_layout(&on, &off));
        assert_eq!(on.len(), off.len());
        assert!(native::same_rows(&on[1..], &off[1..]));
        let mut flipped = on.clone();
        flipped[0].toggle = Some(false);
        flipped[0].action = Some(Action::StartProxy);
        assert!(native::same_layout(&on, &flipped));
        let noticed = model(Some(&snapshot()), None, Some("URL copied"));
        assert!(!native::same_layout(&on, &noticed));
        // A row that comes or goes, or does something else, is a rebuild.
        assert!(!native::same_rows(&on[1..], &noticed[1..]));
        let mut state = snapshot();
        state.local.apps[0].id = "another-app".into();
        let other = model(Some(&state), None, None);
        assert!(!native::same_rows(&on[1..], &other[1..]));
    }
    #[cfg(unix)]
    #[test]
    fn proxy_switch_gets_fresh_state_before_it_settles() {
        use std::fs;
        let directory = std::env::temp_dir().join(format!(
            "porch-tray-toggle-{}-{}",
            std::process::id(),
            unique()
        ));
        fs::create_dir(&directory).unwrap();
        let cli = directory.join("porch");
        let json = serde_json::to_string(&snapshot()).unwrap();
        crate::test_support::write_executable(
            &cli,
            &format!("#!/bin/sh\ncase \"$1\" in proxy) exit 0;; esac\ncat <<'PORCH_SNAPSHOT'\n{json}\nPORCH_SNAPSHOT\n"),
        );
        let (commands, _, updates) = worker_with_intervals(
            cli,
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_secs(60),
            no_wake(),
        );
        assert!(matches!(
            updates.recv_timeout(Duration::from_secs(5)).unwrap(),
            Update::Snapshot(Ok(_))
        ));
        commands.send(Action::StartProxy).unwrap();
        assert!(matches!(
            updates.recv_timeout(Duration::from_secs(5)).unwrap(),
            Update::Snapshot(Ok(_))
        ));
        assert!(matches!(
            updates.recv_timeout(Duration::from_secs(5)).unwrap(),
            Update::ProxyDone {
                flips: 1,
                error: None
            }
        ));
        commands.send(Action::Quit).unwrap();
        fs::remove_dir_all(directory).unwrap();
    }
    /// Flip the switch `flips` times while the worker is busy, starting from a
    /// running proxy, and return the CLI calls and the settled update.
    #[cfg(unix)]
    fn rapid_flips(flips: usize) -> (String, Update) {
        use std::fs;
        let directory = std::env::temp_dir().join(format!(
            "porch-tray-flips-{flips}-{}-{}",
            std::process::id(),
            unique()
        ));
        fs::create_dir(&directory).unwrap();
        let cli = directory.join("porch");
        let log = directory.join("calls");
        let quoted_log = format!("'{}'", log.display());
        let release = directory.join("release");
        let quoted_release = format!("'{}'", release.display());
        let json = serde_json::to_string(&snapshot()).unwrap();
        // The first discovery blocks until every flip is queued behind it.
        crate::test_support::write_executable(
            &cli,
            &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {quoted_log}\ncase \"$1\" in peers) while [ ! -e {quoted_release} ]; do sleep 0.01; done;; proxy) exit 0;; esac\ncat <<'PORCH_SNAPSHOT'\n{json}\nPORCH_SNAPSHOT\n"),
        );
        let (commands, _, updates) = worker_with_intervals(
            cli,
            Duration::from_secs(60),
            Duration::from_secs(60),
            Duration::from_secs(60),
            no_wake(),
        );
        // Queue the flips only once the worker is inside that discovery.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("peers")
        {
            assert!(
                std::time::Instant::now() < deadline,
                "discovery never started"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        for flip in 0..flips {
            commands
                .send(if flip % 2 == 0 {
                    Action::StopProxy
                } else {
                    Action::StartProxy
                })
                .unwrap();
        }
        fs::write(&release, "").unwrap();
        let settled = loop {
            match updates.recv_timeout(Duration::from_secs(30)).unwrap() {
                done @ Update::ProxyDone { .. } => break done,
                _ => continue,
            }
        };
        commands.send(Action::Quit).unwrap();
        let calls = fs::read_to_string(&log).unwrap();
        fs::remove_dir_all(directory).unwrap();
        (calls, settled)
    }
    #[cfg(unix)]
    #[test]
    fn ten_quick_flips_back_to_on_run_nothing() {
        let (calls, settled) = rapid_flips(10);
        assert!(!calls.contains("proxy"), "no start or stop: {calls}");
        assert!(matches!(
            settled,
            Update::ProxyDone {
                flips: 10,
                error: None
            }
        ));
    }
    #[cfg(unix)]
    #[test]
    fn nine_quick_flips_ending_off_stop_once() {
        let (calls, settled) = rapid_flips(9);
        assert_eq!(calls.matches("proxy stop").count(), 1, "{calls}");
        assert!(!calls.contains("proxy start"), "{calls}");
        assert!(matches!(settled, Update::ProxyDone { flips: 9, .. }));
    }
    #[test]
    fn labels_do_not_inject_shortcuts_or_control_characters() {
        assert_eq!(clean_label("A&B\nC\t"), "A&&BC");
        assert!(clean_label(&"x".repeat(500)).len() <= 140);
    }

    type Opened = Vec<(String, std::thread::ThreadId)>;
    static OPENED: std::sync::Mutex<Opened> = std::sync::Mutex::new(Vec::new());
    fn record_open(url: &str) -> Result<()> {
        OPENED
            .lock()
            .unwrap()
            .push((url.to_owned(), std::thread::current().id()));
        Ok(())
    }
    fn failing_open(url: &str) -> Result<()> {
        bail!("browser could not open {url}")
    }
    /// Wait for the opener thread, without sleeping a fixed time.
    fn opened(url: &str) -> std::thread::ThreadId {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some((_, thread)) = OPENED.lock().unwrap().iter().find(|(u, _)| u == url) {
                return *thread;
            }
            assert!(std::time::Instant::now() < deadline, "{url} never opened");
            std::thread::yield_now();
        }
    }
    fn open_url_of(entry: &Entry) -> Option<String> {
        match entry.action.as_ref().unwrap() {
            Action::Open { url, .. } => url.clone(),
            other => panic!("{other:?}"),
        }
    }
    #[test]
    fn clicking_an_app_row_opens_the_url_it_shows_without_the_cli() {
        // A custom-TLD proxy serves its own suffix, for local and peer apps.
        let test_tld = ProxySettings {
            tlds: vec!["test".into()],
            ..ProxySettings::default()
        };
        let mut on_test = snapshot();
        on_test.local.apps[0].local_url = "http://web.test:7462".into();
        for (state, settings, local, remote) in [
            (
                snapshot(),
                ProxySettings::default(),
                "http://web.localhost:7462",
                "http://web.workbench.localhost:7462",
            ),
            (
                on_test,
                test_tld,
                "http://web.test:7462",
                "http://web.workbench.test:7462",
            ),
        ] {
            let entries = menu_model(Some(&state), &settings, None, None, None);
            for expected in [local, remote] {
                let shown = display_url(expected);
                let row = entries
                    .iter()
                    .find(|entry| entry.label == shown)
                    .unwrap_or_else(|| panic!("no row {shown:?} in {entries:#?}"));
                assert_eq!(
                    open_url_of(row).as_deref(),
                    Some(expected),
                    "the row opens the URL it shows"
                );
                let (commands, command_rx) = mpsc::channel();
                let (notices, notice_rx) = notify();
                dispatch(
                    row.action.clone().unwrap(),
                    1,
                    &commands,
                    &notices,
                    record_open,
                    record_open,
                );
                assert_ne!(
                    opened(expected),
                    std::thread::current().id(),
                    "the browser launcher runs off the clicking thread"
                );
                assert!(
                    command_rx.try_recv().is_err(),
                    "a direct open must not run the CLI"
                );
                assert!(notice_rx.try_recv().is_err(), "success needs no notice");
            }
        }
    }
    #[test]
    fn relay_apps_still_open_through_the_cli() {
        // A path-routed app has no URL until `porch open` starts its relay.
        let mut state = snapshot();
        state.peers[0].catalog.as_mut().unwrap().apps[0].name = "web/admin".into();
        let entries = model(Some(&state), None, None);
        let relay = row(&entries, "web/admin on Workbench");
        assert_eq!(open_url_of(relay), None);
        let (commands, command_rx) = mpsc::channel();
        let (notices, notice_rx) = notify();
        let open = relay.action.clone().unwrap();
        dispatch(
            open.clone(),
            1,
            &commands,
            &notices,
            record_open,
            record_open,
        );
        assert_eq!(command_rx.try_recv().unwrap(), open);
        assert_eq!(
            open.cli_args().unwrap(),
            vec!["open", "--peer=peer-stable-id", "--", "app-stable-id"]
        );
        assert!(notice_rx.try_recv().is_err());
    }
    #[test]
    fn a_failed_direct_open_reports_why() {
        let (commands, command_rx) = mpsc::channel();
        let (notices, notice_rx) = notify();
        let open = Action::Open {
            app: "app-stable-id".into(),
            peer: None,
            url: Some("http://web.localhost:7462".into()),
        };
        dispatch(open, 7, &commands, &notices, failing_open, record_open);
        let Update::OpenFailed { click, error } =
            notice_rx.recv_timeout(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected a failed open")
        };
        assert!(error.contains("browser could not open"), "{error}");
        assert!(command_rx.try_recv().is_err());
        // Shown when it is the latest click; dropped once the user clicked on,
        // say to "Pair a device", so it cannot hide the pairing code.
        assert_eq!(click, 7);
        assert!(still_latest(click, 7));
        assert!(!still_latest(click, 8));
    }
    #[test]
    fn only_canonical_credential_free_http_urls_open_directly() {
        for good in [
            "http://web.localhost:7462",
            "https://web.workbench.localhost",
            "http://localhost:3000/app",
            "http://web.test:7462",
            "https://web.workbench.local",
        ] {
            assert_eq!(direct_url(good).as_deref(), Some(good));
        }
        for bad in [
            "http://user:pw@web.localhost",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "-a Calculator",
            "http://WEB.localhost",
            "http://web.localhost\\@evil.com",
        ] {
            assert_eq!(direct_url(bad), None, "{bad}");
        }
        // An unsafe URL is never opened directly; the CLI handles that click.
        let mut state = snapshot();
        state.local.apps[0].local_url = "http://user:pw@web.localhost".into();
        let entries = model(Some(&state), None, None);
        assert_eq!(open_url_of(row(&entries, "user:pw@web.localhost")), None);
    }
}
