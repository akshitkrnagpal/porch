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
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        mpsc::{self, Receiver, Sender},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::io::AsyncReadExt;

#[cfg(target_os = "macos")]
mod login;
#[cfg(target_os = "macos")]
mod pairing_window;
mod prefs;
#[cfg(target_os = "macos")]
mod settings_window;
use prefs::{Prefs, UpdateStatus};

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairDialog {
    Show,
    Enter(Option<crate::discovery::types::JoinCandidate>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Open {
        app: String,
        peer: Option<String>,
        /// The URL the row shows, opened directly without the CLI. `None`
        /// leaves it to `porch open`, as for a relay app with no port yet.
        url: Option<String>,
    },
    Copy {
        app: String,
        peer: Option<String>,
    },
    StartProxy,
    StopProxy,
    #[cfg(target_os = "macos")]
    OpenPairing(PairDialog),
    #[cfg(target_os = "macos")]
    ResumePairing,
    #[cfg(target_os = "macos")]
    Unpair {
        id: String,
        name: String,
    },
    #[cfg(target_os = "macos")]
    Refresh,
    /// Show a pairing code (host side of `porch pair`) in the menu.
    Pair,
    /// Put this text (the pairing command) on the clipboard.
    CopyText(String),
    /// The menu is about to open: refresh unless the catalog is seconds old.
    Peek,
    /// Show the settings window (macOS).
    OpenSettings,
    /// Ask GitHub whether a newer release exists.
    CheckUpdates,
    /// Install the newer release with `porch self-update`.
    InstallUpdate,
    /// Start the freshly installed menu in place of this one.
    Relaunch,
    Quit,
}
impl Action {
    /// What the proxy switch sends to reach the `on` state.
    fn proxy(on: bool) -> Self {
        if on {
            Self::StartProxy
        } else {
            Self::StopProxy
        }
    }
    /// Pass argument vectors to the existing CLI, never to a shell.
    pub fn cli_args(&self) -> Option<Vec<String>> {
        let (verb, app, peer) = match self {
            Self::Open { app, peer, .. } => ("open", app, peer),
            Self::Copy { app, peer } => ("copy", app, peer),
            Self::StartProxy => return Some(strings(&["proxy", "start"])),
            Self::StopProxy => return Some(strings(&["proxy", "stop"])),
            #[cfg(target_os = "macos")]
            Self::OpenPairing(_) | Self::ResumePairing | Self::Refresh => return None,
            #[cfg(target_os = "macos")]
            Self::Unpair { id, .. } => return Some(strings(&["unpair", "--json", "--", id])),
            Self::Pair => return Some(strings(&["pair", "--no-wait", "--json"])),
            Self::CopyText(_)
            | Self::Peek
            | Self::OpenSettings
            | Self::CheckUpdates
            | Self::InstallUpdate
            | Self::Relaunch
            | Self::Quit => return None,
        };
        // Ids come from paired machines. `--peer=ID` and `--` keep one
        // that starts with "-" from reading as an option.
        let mut args = vec![verb.to_owned()];
        args.extend(peer.as_ref().map(|peer| format!("--peer={peer}")));
        args.extend(["--".into(), app.clone()]);
        Some(args)
    }
}
fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|&arg| arg.into()).collect()
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub label: String,
    pub enabled: bool,
    pub action: Option<Action>,
    pub children: Vec<Entry>,
    pub separator: bool,
    /// An on/off switch in this state: native on macOS, a check item elsewhere.
    pub toggle: Option<bool>,
    /// A second action: macOS shows it while Option is held; elsewhere the
    /// row becomes a small submenu of both.
    pub alternate: Option<(String, Action)>,
    /// A section heading naming the machine whose apps follow.
    pub header: bool,
    /// A toggle row's status line ("Running"): under the title on macOS, a
    /// dimmed row of its own elsewhere.
    pub detail: Option<String>,
}
impl Entry {
    fn text(label: impl Into<String>) -> Self {
        Self {
            label: clean_label(&label.into()),
            ..Self::default()
        }
    }
    fn action(label: impl Into<String>, action: Action, enabled: bool) -> Self {
        Self {
            label: label.into(),
            enabled,
            action: Some(action),
            ..Self::default()
        }
    }
    fn group(label: impl Into<String>, children: Vec<Entry>) -> Self {
        Self {
            enabled: true,
            children,
            ..Self::text(label)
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
            separator: true,
            ..Self::default()
        }
    }
    /// "Porch" with the proxy switch and its state. Until the first refresh
    /// the state is unknown, so the switch is off and disabled.
    fn proxy_toggle(running: Option<bool>) -> Self {
        let on = running == Some(true);
        let detail = match running {
            Some(true) => PROXY_ON,
            Some(false) => PROXY_OFF,
            None => "Checking…",
        };
        Self {
            detail: Some(detail.into()),
            toggle: Some(on),
            ..Self::action("Porch", Action::proxy(!on), running.is_some())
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
/// A URL the tray may hand to the browser itself. Each is built here from
/// this machine's proxy settings, never a peer's `local_url`. Still require
/// HTTP(S) with a host, no credentials, and canonical form, so the opener gets
/// exactly the checked string and it never reads as an option. Anything else
/// goes through the CLI.
fn direct_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let ok = matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.as_str().trim_end_matches('/') == url.trim_end_matches('/');
    ok.then(|| url.to_owned())
}
/// Whether an app gets a row. One that cannot be opened is left out: a
/// stopped app, one a paired machine does not share, and one on a paired
/// machine that is not listening yet (opening it would only error). A local
/// app that is not listening keeps its row: the proxy serves a waiting page.
fn listed(app: &App, on_peer: bool) -> bool {
    match app.health {
        Health::Stopped => false,
        Health::Unreachable => !on_peer,
        Health::Healthy | Health::Unknown => !on_peer || app.remote_access,
    }
}
/// One app as a row showing its URL, which a click opens; the alternate
/// copies it. `peer` is the machine the app lives on, `None` for this one.
/// `target` is its URL on this machine's proxy (`local_url`, or the
/// APP.MACHINE name `porch open --peer` uses), so row and click cannot drift.
/// Path-routed peer apps have none until `porch open` starts their relay.
fn app_entry(
    app: &App,
    peer: Option<&PeerCatalog>,
    settings: &ProxySettings,
    proxy_running: bool,
) -> Entry {
    let (target, url, enabled) = match peer {
        // A local app opens even before it listens: the proxy shows a page
        // that waits for it.
        None => (
            Some(app.local_url.clone()),
            display_url(&app.local_url).to_owned(),
            proxy_running,
        ),
        Some(peer) => {
            // Path-routed apps get a relay instead, so name them.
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
    let peer = peer.map(|peer| peer.machine.id.clone());
    let copy = Action::Copy {
        app: app.id.clone(),
        peer: peer.clone(),
    };
    let open = Action::Open {
        app: app.id.clone(),
        peer,
        url: target.as_deref().and_then(direct_url),
    };
    Entry {
        alternate: Some((clean_label(&format!("Copy {url}")), copy)),
        ..Entry::action(clean_label(&url), open, enabled)
    }
}
/// The tray mark: solid or dimmed apps, plus a badge when a paired machine
/// is reachable. Artwork lives in `assets/icon`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IconState {
    pub proxy_running: bool,
    pub peers: bool,
}

impl IconState {
    /// Before the first refresh, the stopped mark.
    pub fn from_snapshot(snapshot: Option<&Snapshot>) -> Self {
        snapshot.map_or(Self::default(), |snapshot| Self {
            proxy_running: snapshot.local.proxy_running,
            peers: snapshot
                .peers
                .iter()
                .any(|peer| peer.catalog.is_some() && peer.error.is_none()),
        })
    }

    /// Raw 8-bit RGBA artwork and its square edge in pixels. macOS gets an 18pt
    /// @2x black template; Linux gets the light grayscale mark at 32px.
    pub fn artwork(self) -> (&'static [u8], u32) {
        macro_rules! art {
            ($platform:literal, $size:literal) => {
                art!($platform, $size: "stopped", "running", "peers-stopped", "peers")
            };
            ($platform:literal, $size:literal: $($state:literal),*) => {
                [$(include_bytes!(concat!(
                    "../assets/icon/rgba/", $platform, "-", $state, "-", $size, ".rgba"
                ))
                .as_slice()),*]
            };
        }
        // Indexed by `peers`, then `proxy_running`.
        let index = 2 * usize::from(self.peers) + usize::from(self.proxy_running);
        // The macOS template art is a dark mark: right for light Windows
        // taskbars too. Dark taskbars and Linux panels get the light mark.
        if cfg!(target_os = "macos") || (cfg!(windows) && light_taskbar()) {
            (art!("macos", "36")[index], 36)
        } else {
            (art!("linux", "32")[index], 32)
        }
    }
}

/// Encode text for a Windows API: UTF-16, NUL-terminated.
#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// A DWORD from the user's theme settings, `None` when it is unset.
#[cfg(windows)]
fn theme_setting(name: &str) -> Option<u32> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = wide(name);
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: valid NUL-terminated strings and a DWORD-sized buffer.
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
    (status == 0).then_some(data)
}

/// Whether the Windows taskbar uses the light theme. Read once: a theme
/// change takes effect when the menu restarts.
fn light_taskbar() -> bool {
    #[cfg(windows)]
    {
        static LIGHT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        // Missing value: Windows 10 before 1903, whose taskbar is dark.
        *LIGHT.get_or_init(|| theme_setting("SystemUsesLightTheme") == Some(1))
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

/// A device's menu name, with `detail` added when another device shares it.
#[cfg(target_os = "macos")]
fn device_label<'a>(name: &str, mut others: impl Iterator<Item = &'a str>, detail: &str) -> String {
    let name = machine_label(name);
    if others.any(|other| machine_label(other) == name) {
        format!("{name} ({detail})")
    } else {
        name.to_owned()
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

#[cfg(target_os = "macos")]
fn pairing_menu(snapshot: Option<&Snapshot>) -> Entry {
    use crate::discovery::types::JoinCandidate;
    let mut rows = vec![
        Entry::action(
            "Show pairing code…",
            Action::OpenPairing(PairDialog::Show),
            true,
        ),
        Entry::action(
            "Enter pairing code…",
            Action::OpenPairing(PairDialog::Enter(None)),
            true,
        ),
    ];
    // A machine may advertise several interfaces. Keep one shortcut per
    // device and omit our own advertisement, even during an active invite.
    let mut seen = std::collections::HashSet::new();
    let devices: Vec<_> = snapshot
        .into_iter()
        .flat_map(|s| {
            s.candidates
                .iter()
                .filter(|c| c.machine_id.as_ref() != Some(&s.local.machine.id))
        })
        .filter(|c| {
            seen.insert(
                c.machine_id
                    .as_ref()
                    .or(c.node.as_ref())
                    .unwrap_or(&c.endpoint),
            )
        })
        .take(30)
        .collect();
    if !devices.is_empty() {
        rows.extend([Entry::separator(), Entry::text("Nearby devices")]);
        for c in &devices {
            let others = devices.iter().filter(|d| d.endpoint != c.endpoint);
            let label = device_label(&c.name, others.map(|d| &*d.name), display_url(&c.endpoint));
            let target = JoinCandidate {
                name: label.clone(),
                endpoint: c.endpoint.clone(),
                source: c.source.clone(),
            };
            rows.push(Entry::action(
                clean_label(&format!("{label}…")),
                Action::OpenPairing(PairDialog::Enter(Some(target))),
                true,
            ));
        }
    }
    Entry::group("Pair a device", rows)
}

/// A pure model makes enabled states and action routing testable without a display.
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
    entries.extend(notice.map(Entry::text));
    entries.extend(error.map(|error| Entry::text(format!("Could not refresh: {error}"))));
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
            let name = machine_label(&peer.machine.name);
            entries.extend([Entry::separator(), Entry::header(format!("On {name}"))]);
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
        #[cfg(not(target_os = "macos"))]
        if !snapshot.candidates.is_empty() {
            let hint = Entry::text(
                "Choose Pair a device on one machine, then run porch pair CODE on the other",
            );
            let found = snapshot.candidates.iter().take(30).map(|candidate| {
                Entry::text(format!("{}: {}", candidate.name, candidate.endpoint))
            });
            entries.extend([
                Entry::separator(),
                Entry::group(
                    "Found nearby (not paired)",
                    [hint].into_iter().chain(found).collect(),
                ),
            ]);
        }
        entries.extend(snapshot.warnings.iter().take(3).map(Entry::text));
        entries.push(Entry::separator());
    } else {
        entries.push(Entry::text(if error.is_some() {
            "Check the porch CLI and state directory"
        } else {
            "Loading apps…"
        }));
    }
    #[cfg(target_os = "macos")]
    {
        entries.push(pairing_menu(snapshot));
        if let Some(snapshot) = snapshot.filter(|s| !s.peers.is_empty()) {
            let devices = snapshot
                .peers
                .iter()
                .map(|peer| {
                    let others = snapshot
                        .peers
                        .iter()
                        .filter(|p| p.machine.id != peer.machine.id);
                    let label = device_label(
                        &peer.machine.name,
                        others.map(|p| &*p.machine.name),
                        &peer.slug,
                    );
                    Entry::action(
                        clean_label(&format!("{label}…")),
                        Action::Unpair {
                            id: peer.machine.id.clone(),
                            name: label,
                        },
                        true,
                    )
                })
                .collect();
            entries.push(Entry::group("Unpair a device", devices));
        }
    }
    entries.extend([
        #[cfg(not(target_os = "macos"))]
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
    if let Some(sibling) = current.parent().map(|parent| parent.join(&cli)) {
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
/// Read at most `limit` bytes and one more to spot an overlong answer, then
/// drain the rest so the CLI never blocks on a full pipe.
async fn read_capped(
    mut pipe: impl tokio::io::AsyncRead + Unpin,
    limit: usize,
) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    (&mut pipe)
        .take(limit as u64 + 1)
        .read_to_end(&mut buf)
        .await?;
    if buf.len() > limit {
        let _ = tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await;
    }
    Ok(buf)
}
async fn invoke(cli: &Path, args: &[String]) -> Result<Vec<u8>> {
    invoke_with(cli, args, Duration::from_secs(35), &[0]).await
}
/// Run the CLI, taking its stdout when it exits with one of `accept`.
async fn invoke_with(
    cli: &Path,
    args: &[String],
    limit: Duration,
    accept: &[i32],
) -> Result<Vec<u8>> {
    const OUT_LIMIT: usize = 4 * 1024 * 1024;
    const ERR_LIMIT: usize = 64 * 1024;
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
    tokio::time::timeout(limit, async {
        let (status, out, err) = tokio::try_join!(
            child.wait(),
            read_capped(stdout, OUT_LIMIT),
            read_capped(stderr, ERR_LIMIT)
        )?;
        if out.len() > OUT_LIMIT || err.len() > ERR_LIMIT {
            bail!("Porch CLI response is too large");
        }
        if !status.code().is_some_and(|code| accept.contains(&code)) {
            let err = String::from_utf8_lossy(&err);
            bail!("{}", err.lines().next().unwrap_or("Porch command failed"));
        }
        Ok(out)
    })
    .await
    .context("Porch command timed out; try it in a terminal")?
}

/// The first automatic update check waits this long after launch, and a
/// failed one is retried after `AUTO_CHECK_RETRY`.
const AUTO_CHECK_DELAY: Duration = Duration::from_secs(10);
const AUTO_CHECK_RETRY: Duration = Duration::from_secs(60 * 60);
/// How long a confirmation and a failure stay in the menu.
const NOTICE_TTL: Duration = Duration::from_secs(8);
const ERROR_TTL: Duration = Duration::from_secs(30);
/// How often the catalog and discovery refresh on their own; a hover or a
/// click refreshes sooner. Linux tray hosts report neither, so poll more there.
const POLL: Duration = Duration::from_secs(if cfg!(target_os = "linux") { 15 } else { 60 });
const DISCOVERY: Duration = Duration::from_secs(300);
/// A hover refreshes only a catalog at least this old.
const PEEK_AFTER: Duration = Duration::from_secs(3);
/// Discovery's interval while a paired machine is out of reach, standing in
/// for a manual "reconnect".
const RETRY: Duration = Duration::from_secs(15);
/// The code from `porch pair --json` and how long the menu shows it.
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
/// The `porch` that `self-update` should replace. The copy inside Porch.app
/// is updated with the app, so from there prefer the one in `~/.local/bin`
/// that the installer put beside it.
fn update_cli(cli: &Path) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    update_cli_in(cli, home.as_deref())
}
fn update_cli_in(cli: &Path, home: Option<&Path>) -> PathBuf {
    let in_app = cli
        .ancestors()
        .any(|dir| dir.extension().is_some_and(|ext| ext == "app"));
    let installed = home
        .map(|home| home.join(".local/bin/porch"))
        .filter(|path| path.is_file());
    match installed {
        Some(installed) if in_app => installed,
        _ => cli.to_owned(),
    }
}
/// Check for (or, with `install`, install) a new release on a thread of its
/// own: an install can take minutes and must not hold up the catalog.
fn spawn_update(cli: PathBuf, install: Option<String>, manual: bool, notify: Notify) {
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let run = |args: &[&str], limit, accept: &[i32]| {
            let args = strings(args);
            match &runtime {
                Ok(runtime) => runtime
                    .block_on(invoke_with(&cli, &args, limit, accept))
                    .map_err(|error| format!("{error:#}")),
                Err(error) => Err(error.to_string()),
            }
        };
        notify.send(match install {
            Some(version) => Update::ReleaseInstalled(
                run(&["self-update"], Duration::from_secs(15 * 60), &[0]).map(|_| version),
            ),
            None => Update::ReleaseChecked {
                result: run(
                    &["self-update", "--check", "--json"],
                    Duration::from_secs(60),
                    &[0, 1],
                )
                .and_then(|out| {
                    serde_json::from_slice(&out)
                        .map_err(|_| "Porch returned an unexpected update check".to_owned())
                }),
                manual,
            },
        });
    });
}
/// Start this menu's executable again, then quit: after an update it is the
/// new build. The new menu waits for this one to let go of its lock.
fn relaunch() -> Result<()> {
    let exe = std::env::current_exe().context("cannot locate porch-tray")?;
    std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env(RELAUNCH_ENV, "1")
        .stdin(Stdio::null())
        .spawn()
        .context("cannot restart the menu")?;
    Ok(())
}
const RELAUNCH_ENV: &str = "PORCH_TRAY_RELAUNCH";
/// The settings and update rows, added to `menu_model`'s before Quit.
pub fn app_entries(entries: &mut Vec<Entry>, update: &UpdateStatus) {
    let Some(quit) = entries.pop() else { return };
    let separator = entries.pop();
    if cfg!(target_os = "macos") {
        entries.push(Entry::action("Settings…", Action::OpenSettings, true));
    } else {
        entries.push(Entry::action(
            "Check for Updates…",
            Action::CheckUpdates,
            !update.busy(),
        ));
    }
    entries.extend(separator);
    entries.extend(match update {
        UpdateStatus::Available(version) => Some(Entry::action(
            format!("Update to Porch {version}"),
            Action::InstallUpdate,
            true,
        )),
        UpdateStatus::Installing(version) => Some(Entry::action(
            format!("Installing Porch {version}…"),
            Action::InstallUpdate,
            false,
        )),
        UpdateStatus::Installed(_) => Some(Entry::action(
            "Restart Menu to Finish Updating",
            Action::Relaunch,
            true,
        )),
        _ => None,
    });
    entries.push(quit);
}
/// Called after each update is queued, so the menu never polls.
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
    #[cfg(target_os = "macos")]
    Unpaired {
        name: String,
        result: Result<Vec<u8>, String>,
    },
    /// A pairing code to show until it expires in `valid`.
    Pairing {
        code: String,
        valid: Duration,
    },
    /// The proxy reached (or failed to reach) the switch's state, settling
    /// `flips` clicks. `running` is the local proxy's state afterwards, when
    /// Porch could tell.
    ProxyDone {
        flips: usize,
        error: Option<String>,
        running: Option<bool>,
    },
    /// The direct open from menu click number `click` failed.
    OpenFailed {
        click: u64,
        error: String,
    },
    /// An update check finished; `manual` when the user asked for it.
    ReleaseChecked {
        result: Result<prefs::Check, String>,
        manual: bool,
    },
    /// `porch self-update` finished, installing this version.
    ReleaseInstalled(Result<String, String>),
}
/// Whether a direct open's late failure is still news: a slow failure must
/// not replace the answer to a newer click, such as a pairing code.
fn still_latest(open_click: u64, latest_click: u64) -> bool {
    open_click == latest_click
}
/// Opens a URL in the browser, or copies text to the clipboard:
/// `crate::discovery::{open_url, copy_url}` outside tests.
type Opener = fn(&str) -> Result<()>;
/// Route a clicked menu action (number `click`). App rows with a URL, and
/// copying text, run on their own thread so a slow `open`/`xdg-open` blocks
/// neither the menu nor the CLI worker; everything else queues for the worker.
fn dispatch(
    action: Action,
    click: u64,
    commands: &Sender<Action>,
    notices: &Notify,
    opener: Opener,
    copier: Opener,
) {
    let notices = notices.clone();
    if let Action::CopyText(text) = action {
        std::thread::spawn(move || {
            let (text, ttl) = match copier(&text) {
                Ok(()) => ("Copied".to_owned(), NOTICE_TTL),
                Err(error) => (format!("{error:#}"), ERROR_TTL),
            };
            notices.send(Update::Notice { text, ttl });
        });
    } else if let Some(url) = match &action {
        Action::Open { url: Some(url), .. } => direct_url(url),
        _ => None,
    } {
        // Success needs no message: the browser is the message.
        std::thread::spawn(move || {
            if let Err(error) = opener(&url) {
                let error = format!("{error:#}");
                notices.send(Update::OpenFailed { click, error });
            }
        });
    } else {
        let _ = commands.send(action);
    }
}
fn worker(cli: PathBuf, wake: Waker) -> (Sender<Action>, Notify, Receiver<Update>) {
    worker_with_intervals(cli, POLL, DISCOVERY, RETRY, wake)
}
/// What the last proxy start or stop left the local proxy doing, numbered so
/// a catalog fetched across it can tell its own view is older.
#[derive(Default)]
struct Settled {
    generation: u64,
    running: Option<bool>,
}
/// Lock `settled`, which a panicking holder cannot leave inconsistent.
fn settled(settled: &Mutex<Settled>) -> std::sync::MutexGuard<'_, Settled> {
    settled
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
/// The local proxy's state from `porch list --json`, which asks no paired machine.
#[derive(serde::Deserialize)]
struct LocalStatus {
    running: bool,
}
/// Asks for a catalog refresh: `Peek` (the menu is opening) only when the
/// catalog is a few seconds old, `Now` after a command.
enum Refresh {
    Peek,
    Now,
}
/// The command queue, a sender for notices from direct opens, and the
/// updates the menu draws from. `wake` runs after each update.
///
/// Commands and catalog refreshes run on threads of their own: the catalog
/// asks paired machines, and a slow or unreachable one must not hold up
/// starting or stopping the local proxy.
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
            Ok(runtime) => Arc::new(runtime),
            Err(error) => {
                updates.send(Update::Snapshot(Err(error.to_string())));
                return;
            }
        };
        let local = Arc::new(Mutex::new(Settled::default()));
        let (refreshes, refresh_rx) = mpsc::channel();
        {
            let (cli, runtime, updates, local) =
                (cli.clone(), runtime.clone(), updates.clone(), local.clone());
            std::thread::spawn(move || {
                let intervals = [poll, discovery, retry];
                refresher(&cli, &runtime, &updates, &local, &refresh_rx, intervals);
            });
        }
        let run = |args: &[String]| {
            runtime
                .block_on(invoke(&cli, args))
                .map_err(|error| format!("{error:#}"))
        };
        let local_running = || {
            let out = run(&strings(&["list", "--json"])).ok()?;
            serde_json::from_slice::<LocalStatus>(&out)
                .ok()
                .map(|status| status.running)
        };
        // Take every queued flip: the last wanted state and how many flips it
        // settles. Other commands wait in the backlog.
        let mut backlog = VecDeque::new();
        let gather = |backlog: &mut VecDeque<Action>| {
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
        loop {
            let next = match backlog.pop_front() {
                Some(action) => Ok(action),
                None => command_rx.recv(),
            };
            match next {
                Ok(Action::Quit) | Err(mpsc::RecvError) => break,
                Ok(action @ (Action::StartProxy | Action::StopProxy)) => {
                    // The switch states a wish, not commands: fold rapid flips,
                    // skip work when the proxy is already there, and pick up
                    // flips that arrive while a start or stop runs. Only the
                    // local proxy is asked, never a paired machine.
                    let mut want = action == Action::StartProxy;
                    let mut flips = 1;
                    let error = loop {
                        let running = local_running();
                        let (latest, more) = gather(&mut backlog);
                        want = latest.unwrap_or(want);
                        flips += more;
                        let error = if running == Some(want) {
                            None
                        } else {
                            let args = Action::proxy(want).cli_args();
                            run(&args.expect("proxy actions run the CLI")).err()
                        };
                        let (latest, more) = gather(&mut backlog);
                        if more == 0 {
                            break error;
                        }
                        want = latest.unwrap_or(want);
                        flips += more;
                    };
                    // Settle the switch on the local proxy's own state. Under
                    // the lock, so a catalog fetched before this cannot reach
                    // the menu after it without being corrected.
                    let running = local_running();
                    {
                        let mut local = settled(&local);
                        local.generation += 1;
                        local.running = running;
                        updates.send(Update::ProxyDone {
                            flips,
                            error,
                            running,
                        });
                    }
                    let _ = refreshes.send(Refresh::Now);
                }
                #[cfg(target_os = "macos")]
                Ok(ref action @ Action::Unpair { ref name, .. }) => {
                    let (name, args) = (name.clone(), action.cli_args().unwrap());
                    let (cli, updates, refreshes) =
                        (cli.clone(), updates.clone(), refreshes.clone());
                    // A peer may take seconds to answer. Don't block proxy controls.
                    runtime.spawn(async move {
                        let result = invoke(&cli, &args).await.map_err(|e| format!("{e:#}"));
                        updates.send(Update::Unpaired { name, result });
                        let _ = refreshes.send(Refresh::Now);
                    });
                }
                #[cfg(target_os = "macos")]
                Ok(Action::Refresh) => {
                    let _ = refreshes.send(Refresh::Now);
                }
                Ok(Action::Peek) => {
                    let _ = refreshes.send(Refresh::Peek);
                }
                Ok(action) => {
                    if let Some(args) = action.cli_args() {
                        let notice = |text: &str, ttl| Update::Notice {
                            text: text.to_owned(),
                            ttl,
                        };
                        updates.send(match run(&args) {
                            Ok(out) if action == Action::Pair => match pairing_code(&out) {
                                Some((code, valid)) => Update::Pairing { code, valid },
                                None => notice("Porch did not return a pairing code", ERROR_TTL),
                            },
                            Ok(_) => notice(
                                match action {
                                    Action::Copy { .. } => "URL copied",
                                    Action::Open { .. } => "Opened in browser",
                                    _ => "Updated",
                                },
                                NOTICE_TTL,
                            ),
                            Err(error) => notice(&error, ERROR_TTL),
                        });
                    }
                    let _ = refreshes.send(Refresh::Now);
                }
            }
        }
        // Dropping `refreshes` stops the refresher once its fetch returns.
    });
    (commands, notices, update_rx)
}
/// Discover at once, then refresh the catalog `poll` after the last refresh
/// or when asked, discovering every `discovery` (every `retry` while a paired
/// machine is out of reach). Returns once the command thread is gone.
fn refresher(
    cli: &Path,
    runtime: &tokio::runtime::Runtime,
    updates: &Notify,
    local: &Mutex<Settled>,
    requests: &Receiver<Refresh>,
    [poll, discovery, retry]: [Duration; 3],
) {
    let fetch = |discover: bool| {
        let args = if discover {
            strings(&["peers", "refresh", "--json"])
        } else {
            strings(&["list", "--all", "--json"])
        };
        let bytes = runtime
            .block_on(invoke(cli, &args))
            .map_err(|error| format!("{error:#}"))?;
        serde_json::from_slice::<Snapshot>(&bytes)
            .context("Porch returned an incompatible catalog")
            .map_err(|error| format!("{error:#}"))
    };
    let retry = retry.min(discovery);
    let mut troubled = false;
    let mut last_discovery: Option<Instant> = None;
    loop {
        let discover = last_discovery
            .is_none_or(|at| at.elapsed() >= if troubled { retry } else { discovery });
        let seen = settled(local).generation;
        let mut result = fetch(discover);
        let last_refresh = Instant::now();
        if discover {
            last_discovery = Some(last_refresh);
        }
        if let Ok(snapshot) = &result {
            troubled = peers_down(snapshot);
        }
        {
            // A proxy start or stop finished while this fetch ran: its
            // result is newer than the catalog's view of the local proxy.
            let local = settled(local);
            if let (true, Ok(snapshot), Some(running)) =
                (local.generation != seen, &mut result, local.running)
            {
                snapshot.local.proxy_running = running;
            }
            updates.send(Update::Snapshot(result));
        }
        loop {
            match requests.recv_timeout(poll.saturating_sub(last_refresh.elapsed())) {
                // The menu is opening, but the catalog is only seconds old.
                Ok(Refresh::Peek) if last_refresh.elapsed() < PEEK_AFTER => continue,
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
        // One refresh answers every request queued meanwhile.
        while requests.try_recv().is_ok() {}
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
mod native {
    use super::*;
    #[cfg(not(target_os = "macos"))]
    use tray_icon::menu::CheckMenuItem;
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu},
        Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
    };

    /// After a tick: exit, or sleep until woken or until the deadline.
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
    /// The pointer on the icon means the menu is about to open: ask for a
    /// fresh catalog. Linux tray hosts report no such events.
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

    /// The live control behind a toggle row, read at click time and updated
    /// in place.
    #[cfg(target_os = "macos")]
    type Toggle = mac::SwitchRow;
    #[cfg(not(target_os = "macos"))]
    type Toggle = CheckRow;
    /// Elsewhere a toggle is a check item over a dimmed status row.
    #[cfg(not(target_os = "macos"))]
    pub struct CheckRow {
        check: CheckMenuItem,
        detail: MenuItem,
    }
    #[cfg(not(target_os = "macos"))]
    impl CheckRow {
        fn is_on(&self) -> bool {
            self.check.is_checked()
        }
        fn set(&self, on: bool, enabled: bool) {
            if self.check.is_checked() != on {
                self.check.set_checked(on);
            }
            if self.check.is_enabled() != enabled {
                self.check.set_enabled(enabled);
            }
        }
        /// No room for the spinner macOS shows.
        fn set_busy(&self, _busy: bool) {}
        fn set_detail(&self, detail: &str) {
            if self.detail.text() != detail {
                self.detail.set_text(detail);
            }
        }
    }
    /// Native items per toggle entry: elsewhere the status line is its own row.
    const TOGGLE_ITEMS: usize = if cfg!(target_os = "macos") { 1 } else { 2 };

    /// True while a menu is open (AppKit is in event-tracking mode), when
    /// rebuilding rows would make it jump under the pointer.
    fn menu_is_open() -> bool {
        #[cfg(target_os = "macos")]
        return mac::menu_is_open();
        #[cfg(not(target_os = "macos"))]
        return false;
    }

    /// True when two models differ at most in rows' text and enabled state,
    /// which macOS can apply to an open menu (as when the proxy stops).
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

    /// True when two models differ only in toggle state, updated in place.
    pub(super) fn same_layout(a: &[Entry], b: &[Entry]) -> bool {
        a.len() == b.len()
            && a.iter().zip(b).all(|(a, b)| match (a.toggle, b.toggle) {
                (Some(_), Some(_)) => a.label == b.label,
                _ => a == b,
            })
    }

    #[derive(Default)]
    struct Built {
        actions: HashMap<String, Action>,
        toggles: HashMap<String, Toggle>,
        /// macOS: toggle row ids in menu order, for `attach_switches`.
        #[cfg(target_os = "macos")]
        toggle_ids: Vec<String>,
    }
    impl Built {
        fn bind(&mut self, id: &MenuId, action: &Action) {
            self.actions.insert(id.0.clone(), action.clone());
        }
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
        /// Proxy starts/stops in flight, and the state last asked for, which
        /// the switch shows over an older catalog meanwhile.
        pending: usize,
        wanted: bool,
        /// Menu clicks so far, numbering each for `still_latest`.
        clicks: u64,
        /// Rows changed while the menu was open; redraw them once it closes.
        stale: bool,
        /// The CLI, for update checks and installs.
        cli: PathBuf,
        prefs: Prefs,
        update: UpdateStatus,
        /// No automatic update check starts before this (a short wait after
        /// launch, an hour after a failed check).
        auto_after: Instant,
        #[cfg(target_os = "macos")]
        settings_window: Option<settings_window::SettingsWindow>,
        #[cfg(target_os = "macos")]
        pairing_window: Option<pairing_window::PairingWindow>,
        #[cfg(target_os = "macos")]
        settings_events: (
            Sender<settings_window::Event>,
            Receiver<settings_window::Event>,
        ),
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        wake: Waker,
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
                    // macOS replaces this row with a switch. A plain, enabled
                    // item there: a checked one makes NSMenu indent every row.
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
                        built.bind(item.id(), action);
                    }
                    #[cfg(target_os = "macos")]
                    built.toggle_ids.push(item.id().0.clone());
                    append(&item)?;
                    // The status line, always present so the header keeps a
                    // fixed number of items.
                    #[cfg(not(target_os = "macos"))]
                    {
                        let detail =
                            MenuItem::new(entry.detail.as_deref().unwrap_or_default(), false, None);
                        append(&detail)?;
                        let check = item.clone();
                        built
                            .toggles
                            .insert(item.id().0.clone(), CheckRow { check, detail });
                    }
                } else if let (Some(action), Some((alt_label, alt_action))) =
                    (&entry.action, &entry.alternate)
                {
                    // macOS: the row, then its Option-key twin.
                    #[cfg(target_os = "macos")]
                    for (label, action) in [(&entry.label, action), (alt_label, alt_action)] {
                        let item = MenuItem::new(label, entry.enabled, None);
                        built.bind(item.id(), action);
                        append(&item)?;
                    }
                    // Other menus have no modifier alternates: use a submenu.
                    #[cfg(not(target_os = "macos"))]
                    {
                        let submenu = Submenu::new(&entry.label, true);
                        append(&submenu)?;
                        for (label, action) in
                            [("Open in browser", action), ("Copy URL", alt_action)]
                        {
                            let item = MenuItem::new(label, entry.enabled, None);
                            built.bind(item.id(), action);
                            submenu.append(&item)?;
                        }
                        let _ = alt_label;
                    }
                } else {
                    // ⌘Q while the menu is open, as macOS menu bar apps offer.
                    #[cfg(target_os = "macos")]
                    let accelerator = match entry.action {
                        Some(Action::Quit) => Some(tray_icon::menu::accelerator::Code::KeyQ),
                        Some(Action::OpenSettings) => {
                            Some(tray_icon::menu::accelerator::Code::Comma)
                        }
                        _ => None,
                    }
                    .map(|code| {
                        use tray_icon::menu::accelerator::{Accelerator, Modifiers};
                        Accelerator::new(Modifiers::META, code)
                    });
                    #[cfg(not(target_os = "macos"))]
                    let accelerator = None;
                    let item = MenuItem::new(&entry.label, entry.enabled, accelerator);
                    if let Some(action) = &entry.action {
                        built.bind(item.id(), action);
                    }
                    append(&item)?;
                }
            }
            Ok(())
        }
        let mut built = Built::default();
        append_entries(entries, &|item| menu.append(item), &mut built)?;
        #[cfg(target_os = "macos")]
        {
            mac::attach_switches(menu, entries, offset, &mut built);
            mac::attach_alternates(menu, entries, offset);
            mac::style_headers(menu, entries, offset);
            mac::hide_state_column(menu);
        }
        // Windows draws its default item bold: give that to the header.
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
        use crate::tray::{theme_setting, wide};
        use std::sync::atomic::{AtomicU8, Ordering};
        use tray_icon::menu::ContextMenu;
        use windows_sys::Win32::{
            System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
            UI::WindowsAndMessaging::SetMenuDefaultItem,
        };

        /// Draw the menu's first item bold, the way Windows marks a default.
        pub fn bold_first_item(menu: &Menu) {
            // SAFETY: muda owns this menu handle for the lifetime of `menu`.
            unsafe { SetMenuDefaultItem(menu.hpopupmenu() as _, 0, 1) };
        }

        /// Pop-up menus stay light unless the process opts in through uxtheme
        /// ordinals 135 (SetPreferredAppMode) and 136 (FlushMenuThemes), on
        /// Windows 10 1903+. Follow the apps mode, redoing it when it changes.
        pub fn follow_system_theme() {
            // 0 unknown, 1 light, 2 dark: what the menus were last set to.
            static APPLIED: AtomicU8 = AtomicU8::new(0);
            // Settings > Personalization > Colors has apps in dark mode.
            let dark = theme_setting("AppsUseLightTheme") == Some(0);
            let want = if dark { 2 } else { 1 };
            if APPLIED.swap(want, Ordering::Relaxed) == want {
                return;
            }
            // Resolve once so theme toggles never leak `uxtheme.dll` refcounts.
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
            NSAutoresizingMaskOptions, NSColor, NSControlSize, NSControlStateValue,
            NSControlStateValueOff, NSControlStateValueOn, NSEvent, NSEventModifierFlags, NSFont,
            NSMenu, NSMenuItem, NSProgressIndicator, NSProgressIndicatorStyle, NSResponder,
            NSSwitch, NSTextField, NSView, NSVisualEffectMaterial, NSVisualEffectState,
            NSVisualEffectView,
        };
        use objc2_foundation::{
            NSDefaultRunLoopMode, NSObject, NSPoint, NSRect, NSRunLoop, NSSize, NSString,
        };
        use std::cell::{Cell, OnceCell};
        use tray_icon::menu::ContextMenu;

        // The header row's geometry, after Tailscale's: the menu's minimum
        // width, title and switch on the rows' edges, two lines tall.
        const WIDTH: f64 = 270.0;
        const HEIGHT: f64 = 35.0;
        const INSET: f64 = 14.0;
        const TRAILING: f64 = 15.0;
        const GAP: f64 = 8.0;
        /// A section heading's row: small text and little air.
        const SECTION_HEIGHT: f64 = 18.0;
        /// Between the title and the status line under it.
        const LINE_GAP: f64 = 0.0;
        /// The hover highlight's inset and radius, as AppKit draws on rows.
        const HIGHLIGHT_INSET: f64 = 5.0;
        const HIGHLIGHT_RADIUS: f64 = 6.0;

        fn rect(x: f64, y: f64, width: f64, height: f64) -> NSRect {
            NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
        }
        fn state(on: bool) -> NSControlStateValue {
            if on {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            }
        }
        /// A row's text as AppKit shows it: muda's `&&` escape undone.
        fn menu_text(label: &str) -> Retained<NSString> {
            NSString::from_str(&label.replace("&&", "&"))
        }

        /// The switch a row clicks and the pieces it recolors when highlighted.
        #[derive(Default)]
        struct RowParts {
            switch: OnceCell<Retained<NSSwitch>>,
            highlight: OnceCell<Retained<NSVisualEffectView>>,
            labels: OnceCell<[Retained<NSTextField>; 2]>,
            highlighted: Cell<bool>,
        }

        define_class!(
            /// A menu row that owns its clicks: NSSwitch's own tracking loop
            /// can stick half pressed when the menu redraws mid-click, so the
            /// row swallows the mouse and calls `performClick:` instead.
            #[unsafe(super(NSView, NSResponder, NSObject))]
            #[thread_kind = MainThreadOnly]
            #[name = "PorchSwitchRowView"]
            #[ivars = RowParts]
            struct RowView;

            impl RowView {
                /// A view row draws its own highlight: the selection backdrop
                /// and white text, as an ordinary row has.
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
                        let (title_color, detail_color) = if on {
                            let white = NSColor::selectedMenuItemTextColor();
                            (white.clone(), white)
                        } else {
                            (NSColor::labelColor(), NSColor::secondaryLabelColor())
                        };
                        title.setTextColor(Some(&title_color));
                        detail.setTextColor(Some(&detail_color));
                    }
                }
                /// A menu's window is never key, so the switch draws grey even
                /// when on. Sending `becomeKeyWindow` (not `makeKeyWindow`)
                /// gives it the accent color; focus stays with the frontmost app.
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
                    let size = self.bounds().size;
                    let inside = (0.0..=size.width).contains(&point.x)
                        && (0.0..=size.height).contains(&point.y);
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
            busy: Cell<bool>,
        }
        impl SwitchRow {
            pub fn is_on(&self) -> bool {
                self.switch.state() == NSControlStateValueOn
            }
            pub fn set(&self, on: bool, enabled: bool) {
                if self.switch.state() != state(on) {
                    self.switch.setState(state(on));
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
            /// Show that a start or stop is in flight: spin beside the switch.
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

        /// The NSMenu behind `menu`, and proof that this is the main thread.
        fn ns_menu(menu: &Menu) -> Option<(MainThreadMarker, &NSMenu)> {
            let mtm = MainThreadMarker::new()?;
            let ptr = menu.ns_menu() as *const NSMenu;
            // SAFETY: muda owns this NSMenu for the lifetime of `menu`, and
            // `mtm` shows we are on the main thread.
            Some((mtm, unsafe { ptr.as_ref() }?))
        }

        fn item_at(ns_menu: &NSMenu, index: usize) -> Option<Retained<NSMenuItem>> {
            let index = isize::try_from(index).ok()?;
            (index < ns_menu.numberOfItems())
                .then(|| ns_menu.itemAtIndex(index))
                .flatten()
        }

        /// Whether an entry is a row followed by its Option-key twin.
        fn has_twin(entry: &Entry) -> bool {
            entry.alternate.is_some() && entry.children.is_empty()
        }

        /// Each top-level entry with the NSMenu index of its row. A row with
        /// an alternate takes two native items.
        fn native_indices(entries: &[Entry], offset: usize) -> Vec<(usize, &Entry)> {
            let mut index = offset;
            entries
                .iter()
                .map(|entry| {
                    let at = index;
                    index += 1 + usize::from(has_twin(entry));
                    (at, entry)
                })
                .collect()
        }

        /// Turn each row's twin into its Option-key alternate: holding Option
        /// swaps "web.localhost" for "Copy web.localhost" in place.
        pub fn attach_alternates(menu: &Menu, entries: &[Entry], offset: usize) {
            let Some((_, ns_menu)) = ns_menu(menu) else {
                return;
            };
            for (index, entry) in native_indices(entries, offset) {
                if !has_twin(entry) {
                    continue;
                }
                if let Some(alt) = item_at(ns_menu, index + 1) {
                    alt.setKeyEquivalentModifierMask(NSEventModifierFlags::Option);
                    alt.setAlternate(true);
                }
                // Nothing on the row says Option does anything; say it here.
                if let Some(item) = item_at(ns_menu, index) {
                    item.setToolTip(Some(&NSString::from_str("Hold ⌥ to copy the URL")));
                }
            }
        }

        /// Apply `entries` to rows already in the menu: same rows, new text
        /// and enabled state (see `same_rows`). Nothing is added or removed,
        /// so this is safe while the menu is open.
        pub fn update_rows(menu: &Menu, entries: &[Entry], offset: usize) {
            let Some((_, ns_menu)) = ns_menu(menu) else {
                return;
            };
            for (index, entry) in native_indices(entries, offset) {
                if entry.separator || !entry.children.is_empty() {
                    continue;
                }
                let Some(item) = item_at(ns_menu, index) else {
                    continue;
                };
                let title = menu_text(&entry.label);
                item.setTitle(&title);
                if entry.header {
                    // The heading is a label in the row's view (see
                    // `style_headers`); the title stays in step for
                    // accessibility.
                    if let Some(view) = item.view() {
                        for sub in view.subviews().iter() {
                            if let Ok(label) = sub.downcast::<NSTextField>() {
                                label.setStringValue(&title);
                            }
                        }
                    }
                    continue;
                }
                item.setEnabled(entry.enabled);
                if entry.alternate.is_some() {
                    if let Some(alt) = item_at(ns_menu, index + 1) {
                        alt.setEnabled(entry.enabled);
                    }
                }
            }
        }

        /// Section headings as short rows of small, dimmed text. AppKit's own
        /// (macOS 14) is a full row tall with a gap above, reading as an item.
        pub fn style_headers(menu: &Menu, entries: &[Entry], offset: usize) {
            let Some((mtm, ns_menu)) = ns_menu(menu) else {
                return;
            };
            for (index, entry) in native_indices(entries, offset) {
                let Some(item) = item_at(ns_menu, index).filter(|_| entry.header) else {
                    continue;
                };
                let view = NSView::initWithFrame(
                    NSView::alloc(mtm),
                    rect(0.0, 0.0, WIDTH, SECTION_HEIGHT),
                );
                view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
                let label = NSTextField::labelWithString(&menu_text(&entry.label), mtm);
                label.setFont(Some(&NSFont::boldSystemFontOfSize(
                    NSFont::smallSystemFontSize() - 1.0,
                )));
                label.setTextColor(Some(&NSColor::tertiaryLabelColor()));
                label.sizeToFit();
                let height = label.frame().size.height;
                // Nearer the rows below it than the separator above.
                label.setFrame(rect(INSET, 2.0, WIDTH - INSET - TRAILING, height));
                label.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
                view.addSubview(&label);
                item.setView(Some(&view));
            }
        }

        /// Drop the checkmark column; no row shows one on macOS.
        pub fn hide_state_column(menu: &Menu) {
            if let Some((_, ns_menu)) = ns_menu(menu) {
                ns_menu.setShowsStateColumn(false);
            }
        }

        /// Draw the icon at its point size. tray-icon 0.26 sizes the image in
        /// points equal to its pixels (capped at 22pt), so the 36px @2x art
        /// came out at 22pt, bigger than the system's 18pt items.
        pub fn fit_icon(tray: &tray_icon::TrayIcon, pixels: u32) {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let Some(item) = tray.ns_status_item() else {
                return;
            };
            let Some(image) = item.button(mtm).and_then(|button| button.image()) else {
                return;
            };
            let points = f64::from(pixels) / 2.0;
            image.setSize(NSSize::new(points, points));
        }

        pub fn menu_is_open() -> bool {
            NSRunLoop::currentRunLoop()
                .currentMode()
                .is_some_and(|mode| &*mode != unsafe { NSDefaultRunLoopMode })
        }

        /// Give each top-level toggle row a view: label, status line, switch
        /// and spinner. The switch borrows the item's target and action, so
        /// flipping it raises the item's `MenuEvent` and the menu stays open.
        pub fn attach_switches(menu: &Menu, entries: &[Entry], offset: usize, built: &mut Built) {
            let Some((mtm, ns_menu)) = ns_menu(menu) else {
                return;
            };
            // Vertically centred in the row; AppKit's y axis points up.
            let centred = |height: f64| ((HEIGHT - height) / 2.0).round();
            let mut ids = std::mem::take(&mut built.toggle_ids).into_iter();
            for (index, entry) in native_indices(entries, offset) {
                let Some(on) = entry.toggle else { continue };
                let Some(id) = ids.next() else { return };
                let Some(item) = item_at(ns_menu, index) else {
                    continue;
                };
                let view = RowView::alloc(mtm).set_ivars(RowParts::default());
                let frame = rect(0.0, 0.0, WIDTH, HEIGHT);
                let view: Retained<RowView> =
                    unsafe { msg_send![super(view), initWithFrame: frame] };
                view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);

                // The hover highlight, hidden until `draw_rect` shows it.
                let highlight = NSVisualEffectView::initWithFrame(
                    NSVisualEffectView::alloc(mtm),
                    rect(HIGHLIGHT_INSET, 0.0, WIDTH - 2.0 * HIGHLIGHT_INSET, HEIGHT),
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

                let label = NSTextField::labelWithString(&menu_text(&entry.label), mtm);
                label.setFont(Some(&NSFont::menuFontOfSize(0.0)));
                label.sizeToFit();
                let label_height = label.frame().size.height;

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
                // The pair is centred in the row.
                let bottom = centred(label_height + LINE_GAP + detail_height);
                label.setFrameOrigin(NSPoint::new(INSET, bottom + detail_height + LINE_GAP));
                view.addSubview(&label);
                // Wide enough for any status line, since the text changes.
                detail.setFrame(rect(INSET, bottom, WIDTH - INSET - 64.0, detail_height));
                detail.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
                view.addSubview(&detail);

                let switch = NSSwitch::new(mtm);
                switch.setControlSize(NSControlSize::Regular);
                switch.sizeToFit();
                let size = switch.frame().size;
                let switch_x = WIDTH - TRAILING - size.width;
                switch.setFrameOrigin(NSPoint::new(switch_x, centred(size.height)));
                switch.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
                switch.setState(state(on));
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
                    centred(size.height),
                ));
                spinner.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
                view.addSubview(&spinner);

                let _ = view.ivars().switch.set(switch.clone());
                let _ = view.ivars().labels.set([label, detail.clone()]);
                item.setView(Some(&view));
                let busy = Cell::new(false);
                built.toggles.insert(
                    id,
                    SwitchRow {
                        switch,
                        spinner,
                        detail,
                        busy,
                    },
                );
            }
        }
    }
    impl Ui {
        pub fn new(cli: PathBuf, wake: Waker) -> Result<Self> {
            #[cfg(windows)]
            win::follow_system_theme();
            let settings = crate::state::proxy_settings().unwrap_or_default();
            let update = UpdateStatus::default();
            let mut model = menu_model(None, &settings, None, None, None);
            app_entries(&mut model, &update);
            let menu = Menu::new();
            let Built {
                actions, toggles, ..
            } = fill_menu(&menu, &model, 0)?;
            let builder = TrayIconBuilder::new().with_menu(Box::new(menu.clone()));
            // No tooltip on macOS: AppKit can leave it on screen, and nothing
            // dismisses it since Porch never becomes the active app.
            #[cfg(not(target_os = "macos"))]
            let builder = builder.with_tooltip("Porch — your dev apps");
            let icon_state = IconState::from_snapshot(None);
            #[cfg(target_os = "macos")]
            let builder = builder.with_icon_templated(icon(icon_state)?);
            #[cfg(not(target_os = "macos"))]
            let builder = builder.with_icon(icon(icon_state)?);
            let tray = builder.build().context("create native Porch menu")?;
            #[cfg(target_os = "macos")]
            mac::fit_icon(&tray, icon_state.artwork().1);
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
                cli,
                prefs: Prefs::load(),
                update,
                auto_after: Instant::now() + AUTO_CHECK_DELAY,
                #[cfg(target_os = "macos")]
                settings_window: None,
                #[cfg(target_os = "macos")]
                pairing_window: None,
                #[cfg(target_os = "macos")]
                settings_events: mpsc::channel(),
                wake,
            })
        }
        /// Start an update check, unless one is running or an install is.
        fn check_updates(&mut self, manual: bool, notices: &Notify) {
            if self.update.busy() || matches!(self.update, UpdateStatus::Installed(_)) {
                return;
            }
            if !manual {
                self.auto_after = Instant::now() + AUTO_CHECK_RETRY;
            }
            self.update = UpdateStatus::Checking;
            spawn_update(self.cli.clone(), None, manual, notices.clone());
        }
        fn install_update(&mut self, notices: &Notify) {
            if let UpdateStatus::Available(version) = &self.update {
                let version = version.clone();
                self.update = UpdateStatus::Installing(version.clone());
                spawn_update(update_cli(&self.cli), Some(version), true, notices.clone());
            }
        }
        /// When the next automatic check is due, if checks are on.
        fn auto_check_at(&self) -> Option<Instant> {
            let due = self.prefs.check_due_in(prefs::now())?;
            Some((Instant::now() + due).max(self.auto_after))
        }
        /// The settings window's view of things.
        #[cfg(target_os = "macos")]
        fn settings_view(&self) -> settings_window::View<'_> {
            settings_window::View {
                login: login::enabled(),
                check_updates: self.prefs.check_updates,
                update: &self.update,
            }
        }
        #[cfg(target_os = "macos")]
        fn open_settings(&mut self) {
            if self.settings_window.is_none() {
                self.settings_window = settings_window::SettingsWindow::new(
                    self.settings_events.0.clone(),
                    self.wake.clone(),
                    &self.settings_view(),
                );
            } else if let Some(window) = &self.settings_window {
                window.update(&self.settings_view());
            }
            if let Some(window) = &self.settings_window {
                window.show();
            }
        }
        /// Act on the settings window's controls. True when the menu quits.
        #[cfg(target_os = "macos")]
        fn settings_event(
            &mut self,
            event: settings_window::Event,
            notices: &Notify,
            commands: &Sender<Action>,
        ) -> bool {
            use settings_window::Event;
            match event {
                Event::LaunchAtLogin(on) => {
                    if let Err(error) = login::set(on) {
                        settings_window::alert(
                            "Porch couldn't change Launch at Login",
                            &format!("{error:#}"),
                        );
                    }
                }
                Event::CheckAutomatically(on) => {
                    self.prefs.check_updates = on;
                    if let Err(error) = self.prefs.save() {
                        self.prefs.check_updates = !on;
                        settings_window::alert(
                            "Porch couldn't save this setting",
                            &format!("{error:#}"),
                        );
                    }
                }
                Event::UpdateButton => match self.update {
                    UpdateStatus::Available(_) => self.install_update(notices),
                    UpdateStatus::Installed(_) => return self.restart(commands),
                    _ => self.check_updates(true, notices),
                },
            }
            false
        }
        /// Let a pairing window cancel its live code before the worker exits.
        fn quit(&mut self, commands: &Sender<Action>) {
            #[cfg(target_os = "macos")]
            if let Some(window) = &mut self.pairing_window {
                window.shutdown();
            }
            let _ = commands.send(Action::Quit);
        }
        /// Start the new build and quit. True when the menu quits.
        fn restart(&mut self, commands: &Sender<Action>) -> bool {
            match relaunch() {
                Ok(()) => {
                    self.quit(commands);
                    true
                }
                Err(error) => {
                    self.notice = Some((format!("{error:#}"), Instant::now() + ERROR_TTL));
                    false
                }
            }
        }
        pub fn tick(
            &mut self,
            clicks: &Receiver<MenuEvent>,
            updates: &Receiver<Update>,
            commands: &Sender<Action>,
            notices: &Notify,
        ) -> Next {
            // Pick up a theme change before the menu next shows.
            #[cfg(windows)]
            win::follow_system_theme();
            // Clicks first: read a flipped switch before a snapshot in the same
            // tick redraws it from the older state.
            let mut changed = false;
            while let Ok(event) = clicks.try_recv() {
                self.clicks += 1;
                if let Some(toggle) = self.toggles.get(&event.id.0) {
                    // Redraw now, so the header says "Starting…" at once.
                    changed = true;
                    // Ask for the state the control now shows, not the action
                    // captured when drawn, so quick flips each send the right one.
                    self.wanted = toggle.is_on();
                    self.pending += 1;
                    let _ = commands.send(Action::proxy(self.wanted));
                } else if let Some(action) = self.actions.get(&event.id.0) {
                    match action {
                        Action::Quit => {
                            self.quit(commands);
                            return Next::Quit;
                        }
                        #[cfg(target_os = "macos")]
                        Action::OpenPairing(dialog) => {
                            if self.pairing_window.is_none() {
                                self.pairing_window = Some(pairing_window::PairingWindow::new(
                                    self.cli.clone(),
                                    self.wake.clone(),
                                    dialog.clone(),
                                ));
                                changed = true;
                            }
                            if let Some(window) = &mut self.pairing_window {
                                window.show();
                            }
                            continue;
                        }
                        #[cfg(target_os = "macos")]
                        Action::ResumePairing => {
                            if let Some(window) = &mut self.pairing_window {
                                window.show();
                            }
                            continue;
                        }
                        #[cfg(target_os = "macos")]
                        Action::Unpair { name, .. } => {
                            if pairing_window::confirm_unpair(name) {
                                let _ = commands.send(action.clone());
                            }
                            continue;
                        }
                        Action::OpenSettings => {
                            #[cfg(target_os = "macos")]
                            self.open_settings();
                            continue;
                        }
                        Action::CheckUpdates => {
                            self.check_updates(true, notices);
                            changed = true;
                            continue;
                        }
                        Action::InstallUpdate => {
                            self.install_update(notices);
                            changed = true;
                            continue;
                        }
                        Action::Relaunch => {
                            if self.restart(commands) {
                                return Next::Quit;
                            }
                            changed = true;
                            continue;
                        }
                        _ => {}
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
            #[cfg(target_os = "macos")]
            while let Ok(event) = self.settings_events.1.try_recv() {
                if self.settings_event(event, notices, commands) {
                    return Next::Quit;
                }
                changed = true;
            }
            #[cfg(target_os = "macos")]
            if self
                .pairing_window
                .as_mut()
                .is_some_and(|w| w.tick(commands))
            {
                self.pairing_window = None;
                changed = true;
            }
            if self.auto_check_at().is_some_and(|at| at <= Instant::now()) {
                self.check_updates(false, notices);
                changed = true;
            }
            let now = Instant::now();
            for update in updates.try_iter() {
                match update {
                    Update::Snapshot(Ok(snapshot)) => {
                        // A newly paired machine used the code: take it down.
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
                    #[cfg(target_os = "macos")]
                    Update::Unpaired { name, result } => {
                        if let Some((title, detail)) = pairing_window::unpair_warning(&name, result)
                        {
                            settings_window::alert(&title, &detail);
                        } else {
                            self.notice = Some((format!("Unpaired {name}"), now + NOTICE_TTL));
                        }
                    }
                    Update::Pairing { code, valid } => self.pairing = Some((code, now + valid)),
                    Update::OpenFailed { click, error } => {
                        if still_latest(click, self.clicks) {
                            self.notice = Some((error, now + ERROR_TTL));
                        }
                    }
                    Update::ReleaseChecked { result, manual } => {
                        self.update = match result {
                            Ok(check) => {
                                self.prefs = Prefs {
                                    last_check: Some(prefs::now()),
                                    ..Prefs::load()
                                };
                                let _ = self.prefs.save();
                                if check.update_available {
                                    UpdateStatus::Available(check.latest)
                                } else {
                                    UpdateStatus::UpToDate
                                }
                            }
                            // A failed automatic check stays quiet and retries later.
                            Err(_) if !manual => UpdateStatus::Unknown,
                            Err(error) => UpdateStatus::Failed(error),
                        };
                    }
                    Update::ReleaseInstalled(result) => {
                        self.update = match result {
                            Ok(version) => UpdateStatus::Installed(version),
                            Err(error) => {
                                self.notice =
                                    Some((format!("Update failed: {error}"), now + ERROR_TTL));
                                UpdateStatus::Failed(error)
                            }
                        };
                    }
                    Update::ProxyDone {
                        flips,
                        error,
                        running,
                    } => {
                        self.pending = self.pending.saturating_sub(flips);
                        // Settle on the local proxy's state, not on a catalog
                        // that may still be waiting for a paired machine.
                        if let (Some(snapshot), Some(running)) = (&mut self.snapshot, running) {
                            snapshot.local.proxy_running = running;
                        }
                        // Success says nothing, nor clears a message.
                        if let Some(error) = error {
                            self.notice = Some((error, now + ERROR_TTL));
                        }
                    }
                }
                changed = true;
            }
            for message in [&mut self.notice, &mut self.pairing] {
                if message.as_ref().is_some_and(|(_, until)| *until <= now) {
                    *message = None;
                    changed = true;
                }
            }
            let open = menu_is_open();
            if changed || (self.stale && !open) {
                self.redraw(now, open);
                #[cfg(target_os = "macos")]
                if let Some(window) = self.settings_window.as_ref().filter(|w| w.is_visible()) {
                    window.update(&self.settings_view());
                }
            }
            for toggle in self.toggles.values() {
                toggle.set_busy(self.pending > 0);
            }
            // Wake for a message to leave, and soon while rows are stale.
            let soon = self.stale.then(|| now + Duration::from_millis(250));
            let next = [&self.notice, &self.pairing]
                .into_iter()
                .filter_map(|message| message.as_ref().map(|(_, until)| *until))
                .chain(soon)
                .chain(self.auto_check_at().filter(|_| !self.update.busy()))
                .min();
            Next::Wait(next)
        }
        fn redraw(&mut self, now: Instant, open: bool) {
            let icon_state = IconState::from_snapshot(self.snapshot.as_ref());
            if icon_state != self.icon_state {
                #[cfg(target_os = "macos")]
                let result = icon(icon_state)
                    .and_then(|icon| Ok(self.tray.set_icon_templated(Some(icon))?))
                    .map(|()| mac::fit_icon(&self.tray, icon_state.artwork().1));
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
            // A second click should bring the live dialog forward, never
            // silently replace an invitation or discard a typed code.
            #[cfg(target_os = "macos")]
            if self.pairing_window.is_some() {
                if let Some(row) = model.iter_mut().find(|e| {
                    matches!(
                        e.children.first().and_then(|c| c.action.as_ref()),
                        Some(Action::OpenPairing(_))
                    )
                }) {
                    *row = Entry::action("Resume pairing…", Action::ResumePairing, true);
                }
            }
            app_entries(&mut model, &self.update);
            if self.pending > 0 {
                let detail = if self.wanted {
                    "Starting…"
                } else {
                    "Stopping…"
                };
                for entry in model.iter_mut().filter(|entry| entry.toggle.is_some()) {
                    entry.toggle = Some(self.wanted);
                    entry.detail = Some(detail.into());
                }
            }
            // Leading toggle rows survive every redraw, so a flip animates
            // once and is never replaced mid-animation.
            let keep = model
                .iter()
                .zip(&self.model)
                .take_while(|(new, old)| {
                    new.toggle.is_some() && old.toggle.is_some() && new.label == old.label
                })
                .count();
            for entry in &model[..keep] {
                for toggle in self.toggles.values() {
                    toggle.set(entry.toggle == Some(true), entry.enabled);
                    toggle.set_detail(entry.detail.as_deref().unwrap_or_default());
                }
            }
            let old = keep.min(self.model.len());
            if same_layout(&model[keep..], &self.model[old..]) {
                self.model = model;
                self.stale = false;
            } else if open && keep > 0 {
                // Rows cannot come or go under the pointer, but macOS can
                // change them in place.
                let in_place =
                    cfg!(target_os = "macos") && same_rows(&model[keep..], &self.model[old..]);
                if in_place {
                    #[cfg(target_os = "macos")]
                    mac::update_rows(&self.menu, &model[keep..], keep);
                    self.model = model;
                }
                self.stale = !in_place;
            } else {
                // AppIndicator keeps the initial menu object, so mutate it.
                // Clear switches targeting items about to go.
                if keep == 0 {
                    self.toggles.clear();
                }
                while self.menu.remove_at(keep * TOGGLE_ITEMS).is_some() {}
                match fill_menu(&self.menu, &model[keep..], keep) {
                    Ok(built) => {
                        self.actions = built.actions;
                        self.toggles.extend(built.toggles);
                        self.model = model;
                        self.stale = false;
                    }
                    Err(error) => eprintln!("Porch: update menu: {error:#}"),
                }
            }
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
        let (commands, notices, updates) = worker(cli.clone(), wake.clone());
        let clicks = menu_events(wake.clone());
        peek_on_hover(&commands);
        let mut ui: Option<Ui> = None;
        event_loop.run(move |event, _, control_flow| {
            match event {
                Event::NewEvents(StartCause::Init) => match Ui::new(cli.clone(), wake.clone()) {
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
        let (commands, notices, updates) = worker(cli.clone(), wake.clone());
        let clicks = menu_events(wake.clone());
        peek_on_hover(&commands);
        let ui = Ui::new(cli, wake)?;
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
    // A menu restarting after an update waits for the old one to quit.
    let relaunched = std::env::var_os(RELAUNCH_ENV).is_some();
    std::env::remove_var(RELAUNCH_ENV);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut instance = single_instance(&crate::state::dir());
    while relaunched && matches!(instance, Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        instance = single_instance(&crate::state::dir());
    }
    let _instance = match instance {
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
    /// A snapshot whose paired machine timed out.
    fn peer_down() -> Snapshot {
        let mut state = snapshot();
        state.peers[0].catalog = None;
        state.peers[0].error = Some("timed out".into());
        state
    }
    fn no_wake() -> Waker {
        Arc::new(|| {})
    }
    /// A `Notify` whose updates a test reads directly.
    fn notify() -> (Notify, Receiver<Update>) {
        let (tx, rx) = mpsc::channel();
        let wake = no_wake();
        (Notify { tx, wake }, rx)
    }

    /// A stub CLI in a fresh directory: it logs each call's arguments to
    /// `calls` beside it, runs the shell `case`, then prints `state`.
    #[cfg(unix)]
    fn stub_cli(name: &str, state: &Snapshot, case: &str) -> PathBuf {
        // A per-process counter: the clock (microseconds on macOS) can give
        // parallel tests the same name.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "porch-tray-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let json = serde_json::to_string(state).unwrap();
        crate::test_support::write_executable(
            &directory.join("porch"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/calls\"\n{case}cat <<'PORCH_SNAPSHOT'\n{json}\nPORCH_SNAPSHOT\n"),
        );
        directory
    }
    /// Start a worker on the stub CLI in `directory`, with its poll,
    /// discovery and retry intervals in milliseconds.
    #[cfg(unix)]
    fn start(
        directory: &Path,
        [poll, discovery, retry]: [u64; 3],
        wake: Waker,
    ) -> (Sender<Action>, Receiver<Update>) {
        let ms = Duration::from_millis;
        let cli = directory.join("porch");
        let (commands, _, updates) =
            worker_with_intervals(cli, ms(poll), ms(discovery), ms(retry), wake);
        (commands, updates)
    }
    #[cfg(unix)]
    fn calls(directory: &Path) -> String {
        std::fs::read_to_string(directory.join("calls")).unwrap_or_default()
    }
    fn next_update(updates: &Receiver<Update>) -> Update {
        updates.recv_timeout(Duration::from_secs(5)).unwrap()
    }
    /// Quit the worker and wait for it to finish.
    #[cfg(unix)]
    fn quit(commands: &Sender<Action>, updates: &Receiver<Update>) {
        commands.send(Action::Quit).unwrap();
        while updates.recv_timeout(Duration::from_secs(5)).is_ok() {}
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
        // A child process another test forks while `first` is open holds a
        // copy of its descriptor, and so the lock, until that child execs.
        // Give such a child a moment instead of failing on it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let again = loop {
            let again = single_instance(&dir).unwrap();
            if again.is_some() || std::time::Instant::now() > deadline {
                break again;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(again.is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
    /// Hovering over the icon refreshes a catalog only once it is a few
    /// seconds old, so passing the pointer over it doesn't run the CLI.
    #[cfg(unix)]
    #[test]
    fn a_peek_right_after_a_refresh_runs_nothing() {
        let directory = stub_cli("peek", &snapshot(), "");
        let (commands, updates) = start(&directory, [60_000; 3], no_wake());
        assert!(matches!(next_update(&updates), Update::Snapshot(Ok(_))));
        commands.send(Action::Peek).unwrap();
        quit(&commands, &updates);
        assert_eq!(calls(&directory), "peers refresh --json\n");
        std::fs::remove_dir_all(directory).unwrap();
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
            entries.iter().all(|entry| entry.children.is_empty()
                || matches!(entry.label.as_str(), "Pair a device" | "Unpair a device")),
            "no machine submenus: {entries:#?}"
        );
        let local = row(&entries, "web.localhost:7462");
        let args = |action: &Action| action.cli_args().unwrap();
        assert_eq!(
            args(local.action.as_ref().unwrap()),
            ["open", "--", "app-stable-id"]
        );
        let (copy_label, copy) = local.alternate.as_ref().unwrap();
        assert_eq!(copy_label, "Copy web.localhost:7462");
        assert_eq!(args(copy), ["copy", "--", "app-stable-id"]);
        assert!(
            local.enabled,
            "local app stays usable when remote sharing is off"
        );

        // The paired machine's app is named the way `porch open --peer` serves it.
        let remote = row(&entries, "web.workbench.localhost:");
        assert_eq!(
            args(remote.action.as_ref().unwrap()),
            ["open", "--peer=peer-stable-id", "--", "app-stable-id"]
        );
        assert_eq!(
            args(&remote.alternate.as_ref().unwrap().1),
            ["copy", "--peer=peer-stable-id", "--", "app-stable-id"]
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
        let mut state = peer_down();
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
        for entries in [
            model(Some(&peer_down()), None, None),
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
        let directory = stub_cli("retry", &peer_down(), "");
        let (commands, updates) = start(&directory, [30, 600_000, 60], no_wake());
        let scans = || calls(&directory).matches("peers refresh --json").count();
        let deadline = Instant::now() + Duration::from_secs(20);
        while scans() < 2 && Instant::now() < deadline {
            next_update(&updates);
        }
        quit(&commands, &updates);
        assert!(scans() >= 2, "discovery reran: {}", scans());
        std::fs::remove_dir_all(directory).unwrap();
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
        for (proxy_running, peers) in [(true, true), (true, false), (false, true), (false, false)] {
            let (pixels, size) = IconState {
                proxy_running,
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
        let directory = stub_cli("worker", &snapshot(), "");
        // Discovery is due far less often than the catalog poll, so catalog
        // refreshes happen in between even when each CLI call is slow.
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let wake: Waker = {
            let woken = woken.clone();
            Arc::new(move || {
                woken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        };
        let (commands, updates) = start(&directory, [30, 400, 400], wake);
        assert!(matches!(next_update(&updates), Update::Snapshot(Ok(_))));
        // Each update wakes the menu, which never polls for them. The worker
        // wakes it just after queueing the update, so this can see the update
        // a moment before the wake.
        let deadline = Instant::now() + Duration::from_secs(5);
        while woken.load(std::sync::atomic::Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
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
        let open = "open --peer=peer-stable-id -- app-stable-id\n";
        let (mut found_catalog, mut found_scan) = (false, false);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !(found_catalog && found_scan) && Instant::now() < deadline {
            next_update(&updates);
            let calls = calls(&directory);
            let after_open = calls.split_once(open).map_or("", |(_, after)| after);
            found_catalog = after_open.lines().any(|line| line == "list --all --json");
            found_scan = after_open
                .lines()
                .any(|line| line == "peers refresh --json");
        }
        quit(&commands, &updates);
        let calls = calls(&directory);
        assert!(
            calls.starts_with("peers refresh --json\n"),
            "initial discovery: {calls}"
        );
        assert!(calls.contains(open), "remote open: {calls}");
        assert!(found_catalog, "catalog refresh: {calls}");
        assert!(found_scan, "periodic discovery: {calls}");
        assert!(!calls.contains("proxy stop"), "quit must not stop proxy");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pairing_shortcuts_skip_this_mac_and_distinguish_duplicate_names() {
        let mut state = snapshot();
        assert_eq!(pairing_menu(Some(&state)).children.len(), 2);
        for (id, ip) in [("local", 1), ("a", 2), ("a", 3), ("b", 4)] {
            state.candidates.push(crate::discovery::types::Candidate {
                machine_id: Some(id.to_owned()),
                name: "Studio.local".into(),
                endpoint: format!("https://192.168.1.{ip}:7463/"),
                source: Source::Lan,
                last_seen: 0,
                node: None,
            });
        }
        let menu = pairing_menu(Some(&state));
        assert_eq!(menu.children.len(), 6);
        assert_eq!(menu.children[4].label, "Studio (192.168.1.2:7463)…");
        assert_eq!(menu.children[5].label, "Studio (192.168.1.4:7463)…");
    }

    #[test]
    fn pairing_requires_an_explicit_action_and_parses_the_one_time_code() {
        let mut state = snapshot();
        state.candidates.push(crate::discovery::types::Candidate {
            machine_id: None,
            name: "nearby".into(),
            endpoint: "https://192.168.1.10:7463/".into(),
            source: Source::Lan,
            last_seen: 0,
            node: None,
        });
        let entries = model(Some(&state), None, None);
        #[cfg(target_os = "macos")]
        {
            assert!(!entries
                .iter()
                .any(|entry| entry.label.starts_with("Found nearby")));
            assert!(entries.iter().all(|e| e.action != Some(Action::Pair)));
            let group = row(&entries, "Pair a device");
            assert_eq!(group.action, None);
            assert_eq!(group.children[0].label, "Show pairing code…");
            assert_eq!(
                group.children[0].action,
                Some(Action::OpenPairing(PairDialog::Show))
            );
            assert_eq!(group.children[1].label, "Enter pairing code…");
            assert_eq!(
                group.children[1].action,
                Some(Action::OpenPairing(PairDialog::Enter(None)))
            );
            assert!(group.children[2].separator);
            assert_eq!(group.children[3].label, "Nearby devices");
            let nearby = row(&group.children, "nearby…");
            let Some(Action::OpenPairing(PairDialog::Enter(Some(target)))) = &nearby.action else {
                panic!("missing targeted entry")
            };
            assert_eq!(target.endpoint, state.candidates[0].endpoint);
            assert_eq!(target.name, "nearby");
            let unpair = &row(&entries, "Unpair a device").children[0];
            assert_eq!(
                unpair.action.as_ref().unwrap().cli_args().unwrap(),
                ["unpair", "--json", "--", &snapshot().peers[0].machine.id]
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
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
        }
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
    fn settings_and_update_rows_sit_above_quit() {
        let labels = |update: &UpdateStatus| {
            let mut entries = menu_model(None, &ProxySettings::default(), None, None, None);
            app_entries(&mut entries, update);
            entries
                .iter()
                .rev()
                .take(4)
                .map(|entry| (entry.label.clone(), entry.action.clone(), entry.enabled))
                .collect::<Vec<_>>()
        };
        let settings = if cfg!(target_os = "macos") {
            ("Settings…".to_owned(), Some(Action::OpenSettings), true)
        } else {
            (
                "Check for Updates…".to_owned(),
                Some(Action::CheckUpdates),
                true,
            )
        };
        let quit = ("Quit Porch menu".to_owned(), Some(Action::Quit), true);
        let rows = labels(&UpdateStatus::UpToDate);
        assert_eq!(rows[0], quit);
        assert!(rows[1].0.is_empty(), "a separator before Quit: {rows:?}");
        assert_eq!(rows[2], settings);

        let rows = labels(&UpdateStatus::Available("9.9.9".into()));
        assert_eq!(
            rows[1],
            (
                "Update to Porch 9.9.9".to_owned(),
                Some(Action::InstallUpdate),
                true
            )
        );
        assert!(rows[2].0.is_empty());
        let rows = labels(&UpdateStatus::Installing("9.9.9".into()));
        assert!(!rows[1].2, "no second install while one runs");
        let rows = labels(&UpdateStatus::Installed("9.9.9".into()));
        assert_eq!(rows[1].1, Some(Action::Relaunch));
        for action in [
            Action::OpenSettings,
            Action::CheckUpdates,
            Action::InstallUpdate,
            Action::Relaunch,
        ] {
            assert_eq!(
                action.cli_args(),
                None,
                "the menu handles {action:?} itself"
            );
        }
    }

    #[test]
    fn self_update_runs_the_installed_cli_rather_than_the_app_copy() {
        let home = std::env::temp_dir().join(format!("porch-update-cli-{}", std::process::id()));
        let installed = home.join(".local/bin/porch");
        std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
        std::fs::write(&installed, b"").unwrap();
        let app = Path::new("/Applications/Porch.app/Contents/MacOS/porch");
        assert_eq!(update_cli_in(app, Some(&home)), installed);
        let plain = Path::new("/opt/porch/bin/porch");
        assert_eq!(update_cli_in(plain, Some(&home)), plain);
        // Without an installed CLI, the app's copy updates itself.
        assert_eq!(update_cli_in(app, None), app);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_pairing_code_has_its_own_section_with_a_command_to_copy() {
        let shown = |notice, secs| {
            let pairing = Pairing {
                code: "482913",
                remaining: Duration::from_secs(secs),
            };
            let settings = ProxySettings::default();
            menu_model(Some(&snapshot()), &settings, None, notice, Some(pairing))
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
        for (secs, validity) in [
            (290, "valid for 5 more minutes"),
            (61, "valid for 2 more minutes"),
            (40, "valid for under a minute"),
        ] {
            row(&shown(None, secs), &format!("Click to copy · {validity}"));
        }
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
            let Update::Notice { text, .. } = next_update(&notice_rx) else {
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
    fn proxy_switch_settles_on_the_local_proxy_then_refreshes() {
        let directory = proxy_stub("toggle", r#"touch "$d/running"; exit 0"#);
        std::fs::write(directory.join("release"), "").unwrap();
        let (commands, updates) = start(&directory, [60_000; 3], no_wake());
        assert!(matches!(next_update(&updates), Update::Snapshot(Ok(_))));
        commands.send(Action::StartProxy).unwrap();
        assert!(matches!(
            next_update(&updates),
            Update::ProxyDone {
                flips: 1,
                error: None,
                running: Some(true)
            }
        ));
        assert!(matches!(
            next_update(&updates),
            Update::Snapshot(Ok(snapshot)) if snapshot.local.proxy_running
        ));
        quit(&commands, &updates);
        let calls = calls(&directory);
        assert!(calls.contains("proxy start"), "{calls}");
        std::fs::remove_dir_all(directory).unwrap();
    }
    /// Flip the switch `flips` times while the worker is busy, starting from a
    /// running proxy, and return the CLI calls and the settled update.
    #[cfg(unix)]
    fn rapid_flips(flips: usize) -> (String, Update) {
        // The first flip's look at the proxy waits until every flip is queued.
        let directory = stub_cli(
            &format!("flips-{flips}"),
            &snapshot(),
            "case \"$1 $2\" in \"list --json\") while [ ! -e \"$(dirname \"$0\")/release\" ]; do sleep 0.01; done; echo '{\"running\":true}'; exit 0;; \"proxy \"*) exit 0;; esac\n",
        );
        let (commands, updates) = start(&directory, [60_000; 3], no_wake());
        commands.send(Action::proxy(false)).unwrap();
        wait_for_call(&directory, "list --json");
        for flip in 1..flips {
            commands.send(Action::proxy(flip % 2 == 1)).unwrap();
        }
        std::fs::write(directory.join("release"), "").unwrap();
        let settled = proxy_done(&updates);
        quit(&commands, &updates);
        let calls = calls(&directory);
        std::fs::remove_dir_all(directory).unwrap();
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
                error: None,
                ..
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
    /// A failed start says why, while the catalog still waits on a paired
    /// machine, and the switch settles on the proxy being stopped.
    #[cfg(unix)]
    #[test]
    fn a_failed_start_reports_the_local_error_while_a_paired_machine_is_slow() {
        let directory = proxy_stub("start-fails", "echo 'Port 443 is in use' >&2; exit 1");
        let (commands, updates) = start(&directory, [60_000; 3], no_wake());
        wait_for_call(&directory, "peers refresh --json");
        commands.send(Action::StartProxy).unwrap();
        match proxy_done(&updates) {
            Update::ProxyDone {
                flips: 1,
                error: Some(error),
                running: Some(false),
            } => assert!(error.contains("Port 443 is in use"), "{error}"),
            _ => panic!("the start should fail"),
        }
        std::fs::write(directory.join("release"), "").unwrap();
        quit(&commands, &updates);
        std::fs::remove_dir_all(directory).unwrap();
    }
    /// A stub whose proxy is a `running` file beside it, `proxy start` runs
    /// the shell `start` (a `case` arm), and `porch list --json` reports the
    /// proxy without asking paired machines. The catalog (discovery and
    /// `list --all`) waits for a `release` file, like a paired machine that
    /// doesn't answer, and then reports the proxy as it was when it began.
    #[cfg(unix)]
    fn proxy_stub(name: &str, start: &str) -> PathBuf {
        let mut stopped = snapshot();
        stopped.local.proxy_running = false;
        let directory = stub_cli(
            name,
            &stopped,
            &format!(
                r#"d="$(dirname "$0")"
case "$1 $2" in
"list --json") if [ -e "$d/running" ]; then echo '{{"running":true}}'; else echo '{{"running":false}}'; fi; exit 0;;
"proxy start") {start};;
"proxy stop") rm -f "$d/running"; exit 0;;
"peers refresh"|"list --all") [ -e "$d/running" ] && on=1
  while [ ! -e "$d/release" ]; do sleep 0.01; done
  [ -n "$on" ] && cat "$d/running.json" && exit 0;;
esac
"#
            ),
        );
        let running = serde_json::to_string(&snapshot()).unwrap();
        std::fs::write(directory.join("running.json"), running).unwrap();
        directory
    }
    /// Wait for the worker to settle the switch, skipping other updates.
    #[cfg(unix)]
    fn proxy_done(updates: &Receiver<Update>) -> Update {
        loop {
            match updates.recv_timeout(Duration::from_secs(30)).unwrap() {
                done @ Update::ProxyDone { .. } => return done,
                _ => continue,
            }
        }
    }
    /// Wait until the stub has been called with `call`.
    #[cfg(unix)]
    fn wait_for_call(directory: &Path, call: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !calls(directory).contains(call) {
            assert!(Instant::now() < deadline, "never called {call}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    /// A paired machine that doesn't answer holds up the catalog, but not the
    /// switch: it starts and stops the local proxy, settles after every flip,
    /// and a catalog begun before the flips doesn't flip it back.
    #[cfg(unix)]
    #[test]
    fn the_switch_settles_while_a_paired_machine_is_slow() {
        let directory = proxy_stub("slow-peer", r#"touch "$d/running"; exit 0"#);
        let (commands, updates) = start(&directory, [60_000; 3], no_wake());
        wait_for_call(&directory, "peers refresh --json");
        // Flip the switch, then wait until every flip has settled; the last
        // settle reports the proxy's state.
        let flip = |wants: &[bool]| {
            for &want in wants {
                commands.send(Action::proxy(want)).unwrap();
            }
            let mut settled = 0;
            loop {
                let Update::ProxyDone {
                    flips,
                    error,
                    running,
                } = proxy_done(&updates)
                else {
                    unreachable!()
                };
                assert_eq!(error, None);
                settled += flips;
                if settled == wants.len() {
                    break running;
                }
            }
        };
        assert_eq!(flip(&[true]), Some(true));
        assert!(directory.join("running").exists());
        assert_eq!(flip(&[false]), Some(false));
        assert!(!directory.join("running").exists());
        // Flip it repeatedly, ending on.
        assert_eq!(flip(&[true, false, true, false, true]), Some(true));
        assert!(directory.join("running").exists());
        // The machine answers: the catalog begun with the proxy stopped
        // arrives, and then a fresh one. Neither says the proxy is stopped.
        std::fs::write(directory.join("release"), "").unwrap();
        let mut snapshots = 0;
        while snapshots < 2 {
            match updates.recv_timeout(Duration::from_secs(30)).unwrap() {
                Update::Snapshot(Ok(snapshot)) => {
                    assert!(snapshot.local.proxy_running, "stale catalog won");
                    snapshots += 1;
                }
                Update::Snapshot(Err(error)) => panic!("{error}"),
                _ => {}
            }
        }
        quit(&commands, &updates);
        std::fs::remove_dir_all(directory).unwrap();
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
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some((_, thread)) = OPENED.lock().unwrap().iter().find(|(u, _)| u == url) {
                return *thread;
            }
            assert!(Instant::now() < deadline, "{url} never opened");
            std::thread::yield_now();
        }
    }
    fn open_url_of(entry: &Entry) -> Option<String> {
        match entry.action.as_ref().unwrap() {
            Action::Open { url, .. } => url.clone(),
            other => panic!("{other:?}"),
        }
    }
    /// Dispatch `action` as click 1 with recording openers; return what
    /// reached the CLI queue and the notices.
    fn click(action: Action) -> (Receiver<Action>, Receiver<Update>) {
        let (commands, command_rx) = mpsc::channel();
        let (notices, notice_rx) = notify();
        dispatch(action, 1, &commands, &notices, record_open, record_open);
        (command_rx, notice_rx)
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
                let (command_rx, notice_rx) = click(row.action.clone().unwrap());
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
        let open = relay.action.clone().unwrap();
        let (command_rx, notice_rx) = click(open.clone());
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
        let Update::OpenFailed { click, error } = next_update(&notice_rx) else {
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
