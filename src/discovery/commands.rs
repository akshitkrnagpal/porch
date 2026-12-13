//! CLI dispatch for the opt-in discovery protocol.
use super::{autostart, client, pairing, server, types::*, *};
use clap::{Args, Subcommand};

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Expose an authenticated catalog on one explicitly selected private interface.
    Enable {
        #[arg(long)]
        bind: String,
        #[arg(long, default_value_t=DEFAULT_PORT, value_parser=clap::value_parser!(u16).range(1..))]
        port: u16,
        /// Grant paired peers browser access to registered development apps.
        #[arg(long)]
        share_apps: bool,
        #[arg(long)]
        no_advertise: bool,
    },
    /// Run the configured agent in the foreground (no startup service is installed).
    Serve {
        /// Used by login startup: exit cleanly if already running or disabled.
        #[arg(long, hide = true)]
        autostart: bool,
    },
    /// Start sharing automatically at login (per-user; no sudo).
    Autostart {
        #[arg(value_enum)]
        action: AutostartAction,
    },
    /// Stop only the discovery agent and remove its exposure configuration.
    Disable,
    /// Show whether the agent is running, where it listens and who is paired
    Status {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Print a short-lived, single-use pairing secret for an explicitly trusted peer.
    PairToken,
    /// Print the certificate fingerprint to compare through a trusted channel.
    Fingerprint,
    /// Revoke every enrolled client. Peers must pair again.
    Revoke,
    /// Stop this machine's remote browser relays; leave apps and proxy running.
    Disconnect,
    #[command(hide = true)]
    Relay {
        #[arg(long)]
        peer: String,
        #[arg(long)]
        app: String,
        #[arg(long, default_value_t = 0)]
        port: u16,
    },
}
#[derive(clap::ValueEnum, Clone, Copy, Debug)]
pub enum AutostartAction {
    /// Start discovery at login
    Enable,
    /// Stop starting discovery at login
    Disable,
    /// Show whether discovery starts at login
    Status,
}
/// Pair two machines. Run `porch pair` on one to show a code, then
/// `porch pair CODE` on the other. Both can then open each other's apps.
#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct PairArgs {
    #[command(subcommand)]
    pub command: Option<PairCommand>,
    /// The 6-digit code shown by `porch pair` on the other machine.
    pub code: Option<String>,
    /// The other machine's name or IP, when it is not discovered automatically.
    #[arg(long)]
    pub host: Option<String>,
    /// Advanced: share on this private IP instead of choosing automatically.
    #[arg(long)]
    pub bind: Option<String>,
    /// Advanced: discovery agent port.
    #[arg(long, default_value_t=DEFAULT_PORT, value_parser=clap::value_parser!(u16).range(1..))]
    pub port: u16,
    /// Show a code and return immediately instead of waiting (for scripts and the tray).
    #[arg(long)]
    pub no_wait: bool,
    /// Machine-readable output
    #[arg(long)]
    pub json: bool,
}
#[derive(Subcommand, Debug)]
pub enum PairCommand {
    /// Find devices currently showing a code, without pairing or enabling sharing.
    Nearby {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Report a code shown with `porch pair --no-wait`: waiting, accepted, paired,
    /// expired, cancelled or replaced.
    Status {
        /// Pairing ID printed by `porch pair --no-wait`
        id: String,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Stop a code from working. Harmless if it already closed.
    Cancel {
        /// Pairing ID printed by `porch pair --no-wait`
        id: String,
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
}
fn print_report(report: &PairStatusReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string(report)?);
        return Ok(());
    }
    let peer = report.peer.as_ref().map(|p| p.name.as_str()).unwrap_or("");
    match report.state {
        PairState::Waiting => println!(
            "waiting (expires in {}s)",
            report.expires_in.unwrap_or_default()
        ),
        PairState::Accepted => println!("accepted by {peer}; waiting for it to connect"),
        PairState::Paired => println!("paired with {peer}"),
        state => println!(
            "{}",
            server::closed_message(state, report.reason.as_deref())
        ),
    }
    Ok(())
}
pub async fn pair(args: PairArgs) -> Result<()> {
    match args.command {
        Some(PairCommand::Nearby { json }) => {
            let candidates = pairing::nearby().await?;
            if json {
                println!("{}", serde_json::to_string(&candidates)?);
            } else {
                for candidate in candidates {
                    println!("{}  {}", candidate.name, candidate.endpoint);
                }
            }
            return Ok(());
        }
        Some(PairCommand::Status { id, json }) => {
            return print_report(&pairing::status(&id)?, json)
        }
        Some(PairCommand::Cancel { id, json }) => {
            return print_report(&pairing::cancel(&id)?, json)
        }
        None => {}
    }
    let (host, bind) = (args.host.as_deref(), args.bind.as_deref());
    if let Some(code) = args.code {
        if args.no_wait {
            bail!("--no-wait applies when showing a code")
        }
        let peer = pairing::join(&code, host, bind, args.port)
            .await
            .inspect_err(|error| {
                if args.json {
                    let failure = error.downcast_ref::<JoinFailure>().cloned();
                    let failure = failure.unwrap_or_else(|| JoinFailure {
                        detail: Some(format!("{error:#}")),
                        ..pairing::failure("local")
                    });
                    let failure = serde_json::json!({"version":PROTOCOL_VERSION,"error":failure});
                    println!("{failure}");
                }
            })?;
        let url = pairing::url_template(&peer.slug);
        if args.json {
            println!(
                "{}",
                serde_json::json!({"version":PROTOCOL_VERSION,"machine":peer.machine,"slug":peer.slug,"endpoint":peer.endpoint,"url":url})
            );
        } else {
            println!("Paired with {}", peer.machine.name);
            eprintln!("Open its apps at {url} (porch list --all shows them).");
            autostart_hint();
        }
        return Ok(());
    }
    if host.is_some() {
        bail!("--host is used with a code: porch pair CODE --host NAME-OR-IP")
    }
    let shown = pairing::show(bind, args.port).await?;
    if args.json {
        let shown = PairShown {
            version: PROTOCOL_VERSION,
            id: shown.id.clone(),
            code: shown.code.clone(),
            expires: shown.expires,
            expires_in: shown.expires.saturating_sub(server::now()),
            machine: shown.machine.clone(),
            endpoint: shown.endpoint.clone(),
        };
        println!("{}", serde_json::to_string(&shown)?);
    } else {
        println!("Pairing code: {}", shown.code);
        eprintln!(
            "On the other machine run:  porch pair {}\n{} is listening on {}. The code works once and expires in 5 minutes.",
            shown.code,
            shown.machine.name,
            shown.endpoint.trim_end_matches('/')
        );
    }
    if args.no_wait {
        return Ok(());
    }
    if !args.json {
        eprintln!("Waiting for the other machine… (Ctrl-C to cancel)");
    }
    match pairing::wait(&shown.id).await? {
        pairing::Waited::Paired(name) => println!("Paired with {name}"),
        pairing::Waited::Unconfirmed(name) => {
            println!("Paired with {name}");
            eprintln!(
                "{name} accepted the code but hasn't connected yet. If it doesn't list this machine, run `porch unpair {name}` and pair again."
            );
        }
    }
    autostart_hint();
    Ok(())
}
/// Sharing started by pairing stops at reboot unless login startup is on.
fn autostart_hint() {
    if server::config().is_ok_and(|c| c.is_some()) && !autostart::installed() {
        eprintln!("To keep sharing after a restart: porch discovery autostart enable");
    }
}
pub async fn unpair(machine: &str, json: bool) -> Result<()> {
    let pairing::Unpaired {
        peer,
        unreached,
        access_unknown,
    } = pairing::unpair(machine).await?;
    let name = &peer.machine.name;
    if json {
        let mut out = serde_json::json!({"version":PROTOCOL_VERSION,"machine":peer.machine,"reached":unreached.is_none(),"access_revoked":!access_unknown});
        if let Some(reason) = &unreached {
            out["error"] = reason.as_str().into();
        }
        println!("{out}");
    } else {
        println!("Unpaired {name}");
        if let Some(reason) = &unreached {
            let revoked = " Its access to this machine is already revoked.";
            let revoked = if access_unknown { "" } else { revoked };
            eprintln!("{name} was unreachable ({reason}); run `porch unpair` there too.{revoked}");
        }
    }
    if access_unknown {
        eprintln!(
            "Porch can't tell which credential {name} uses to reach this machine (machines added with `porch peers add` by Porch 0.5.2 or earlier aren't recorded), so it may still have access. To be sure, run `porch discovery revoke`, which revokes every machine's access; then pair the ones you keep again."
        );
    }
    Ok(())
}
#[derive(Args, Debug)]
pub struct Peers {
    /// Machine-readable output
    #[arg(long)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Option<PeerCommand>,
}
#[derive(Subcommand, Debug)]
pub enum PeerCommand {
    /// List paired machines and their apps
    List {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Fetch the latest app lists from paired machines now
    Refresh {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Advanced/automation: enroll with a fingerprint and one-time token (see `porch pair`).
    #[command(alias = "trust")]
    Add {
        endpoint: String,
        #[arg(long)]
        fingerprint: String,
        /// Read the one-time token from a private file rather than standard input.
        #[arg(long)]
        token_file: Option<PathBuf>,
    },
    /// Forget local trust and stop local relays. Remote authorization is revoked on the server.
    Remove { id: String },
}
pub async fn run(command: Command) -> Result<()> {
    match command {
        Command::Enable {
            bind,
            port,
            share_apps,
            no_advertise,
        } => {
            enable(ServerConfig {
                bind,
                port,
                share_apps,
                advertise: !no_advertise,
            })
            .await?;
            eprintln!("Porch discovery enabled. Pair a machine with `porch pair`.");
        }
        Command::Serve { autostart } => serve(autostart).await?,
        Command::Autostart { action } => match action {
            AutostartAction::Enable if autostart::enable().await? => {
                eprintln!("Porch discovery now starts at login.")
            }
            AutostartAction::Enable => eprintln!(
                "Porch discovery now starts at login. It is not ready yet and is retried every 30s; see {}",
                crate::state::dir().join("discovery.log").display()
            ),
            AutostartAction::Disable => {
                autostart::disable().await?;
                eprintln!("Porch discovery no longer starts at login. Sharing is unchanged.");
            }
            AutostartAction::Status => println!("{}", autostart::status()),
        },
        Command::Disable => {
            disable().await?;
            eprintln!("Porch discovery disabled; apps and proxy remain running.");
        }
        Command::Status { json: true } => {
            println!("{}", serde_json::to_string_pretty(&status()?)?)
        }
        Command::Status { json: false } => {
            let status = status()?;
            let running = ["disabled / stopped", "running"][usize::from(status.running)];
            println!("Porch discovery: {running}");
            println!("Machine: {} ({})", status.machine.name, status.machine.id);
            if let Some(config) = status.config {
                println!(
                    "Catalog: https://{}:{} · app access: {} · mDNS: {}",
                    config.bind, config.port, config.share_apps, config.advertise
                );
            }
            if let Some(pin) = status.fingerprint {
                println!("Certificate SHA-256: {pin}");
            }
            let login = ["off (porch discovery autostart enable)", "on"];
            println!("Start at login: {}", login[usize::from(status.autostart)]);
        }
        Command::PairToken => println!("{}", server::create_pairing_token()?),
        Command::Fingerprint => println!("{}", server::fingerprint()?),
        Command::Revoke => {
            server::revoke_clients()?;
            eprintln!("All discovery client authorizations revoked.");
        }
        Command::Disconnect => disconnect().await?,
        Command::Relay { peer, app, port } => {
            #[cfg(unix)]
            {
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
                tokio::select! { r=client::relay(&peer,&app,port)=>r?, _=term.recv()=>{}, _=tokio::signal::ctrl_c()=>{} }
            }
            #[cfg(not(unix))]
            client::relay(&peer, &app, port).await?;
        }
    }
    Ok(())
}
pub async fn peers(command: Peers) -> Result<()> {
    let (refresh, json) = match command.command {
        Some(PeerCommand::Add {
            endpoint,
            fingerprint,
            token_file,
        }) => {
            let token = if let Some(path) = token_file {
                let metadata = fs::metadata(&path)?;
                if metadata.len() > 1024 {
                    bail!("pairing token file is too large")
                }
                fs::read_to_string(path)?
            } else {
                use std::io::{BufRead, IsTerminal, Read};
                if std::io::stdin().is_terminal() {
                    eprintln!("Enter the server's one-time pairing token:");
                }
                let mut token = String::new();
                std::io::stdin().lock().take(1025).read_line(&mut token)?;
                if token.len() > 1024 {
                    bail!("pairing token is too large")
                }
                token
            };
            let peer = client::pair(&endpoint, &fingerprint, token.trim()).await?;
            // Peer contains a bearer secret. Only this deliberate public projection may be printed.
            println!(
                "{}",
                serde_json::json!({"version":PROTOCOL_VERSION,"machine":peer.machine,"endpoint":peer.endpoint,"fingerprint":peer.fingerprint})
            );
            return Ok(());
        }
        Some(PeerCommand::Remove { id }) => {
            disconnect_peer(&id).await?;
            return client::remove_peer(&id);
        }
        Some(PeerCommand::Refresh { json }) => (true, json),
        Some(PeerCommand::List { json }) => (false, json),
        None => (false, false),
    };
    print_snapshot(client::list(refresh).await?, command.json || json)
}
fn health_label(h: &Health) -> String {
    use crate::style::{self, Stream::Stdout};
    match h {
        // Padded to the longest label, so the URLs after it line up.
        Health::Healthy => style::green(Stdout, "● ok           "),
        Health::Unreachable => style::yellow(Stdout, "● not listening"),
        Health::Stopped => style::red(Stdout, "● stopped      "),
        Health::Unknown => style::dim(Stdout, "● unknown      "),
    }
}
pub fn print_snapshot(snapshot: Snapshot, json: bool) -> Result<()> {
    use crate::style::{self, Stream::Stdout};
    if json {
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
        return Ok(());
    }
    let local = &snapshot.local;
    let catalogs = snapshot.peers.iter().filter_map(|p| p.catalog.as_ref());
    let all_apps = local.apps.iter().chain(catalogs.flat_map(|c| &c.apps));
    // One name column for every machine's apps.
    let width = all_apps.map(|a| a.name.chars().count()).max().unwrap_or(0);
    let row = |app: &App, target: &str| {
        println!(
            "  {:<width$}  {}  {target}",
            app.name,
            health_label(&app.health)
        )
    };
    let machine = style::bold(Stdout, &format!("{} (this machine)", local.machine.name));
    let proxy = if local.proxy_running {
        "running"
    } else {
        "stopped"
    };
    println!("{machine} · proxy {proxy}");
    if local.apps.is_empty() {
        println!("  No local apps registered");
    }
    for app in &local.apps {
        row(app, &app.local_url);
    }
    let settings = crate::state::proxy_settings().unwrap_or_default();
    for peer in &snapshot.peers {
        // The slug is what `--peer` and the app URLs use; the long machine
        // id stays in `--json`.
        let handle = if peer.slug.is_empty() {
            &peer.machine.id
        } else {
            &peer.slug
        };
        let via: Vec<_> = peer
            .sources
            .iter()
            .filter_map(|s| match s {
                Source::Lan => Some("LAN"),
                Source::Tailscale => Some("Tailscale"),
                _ => None,
            })
            .collect();
        let via = match via.is_empty() {
            true => String::new(),
            false => format!(" · via {}", via.join(" and ")),
        };
        let machine = style::bold(Stdout, &format!("{} ({handle})", peer.machine.name));
        println!("{machine}{via}");
        if let Some(catalog) = &peer.catalog {
            if catalog.apps.is_empty() {
                println!("  No apps registered");
            }
            for app in &catalog.apps {
                let url = (!peer.slug.is_empty())
                    .then(|| super::hostname_url(&settings, &peer.slug, &app.name))
                    .flatten();
                row(
                    app,
                    &if !app.remote_access {
                        app.unavailable_reason
                            .clone()
                            .unwrap_or_else(|| "local only".into())
                    } else if let Some(url) = url {
                        url
                    } else {
                        format!("porch open {} --peer {}", app.name, peer.machine.id)
                    },
                );
            }
        }
        if let Some(error) = &peer.error {
            println!("  Unavailable: {error}");
        }
    }
    if !snapshot.candidates.is_empty() {
        println!(
            "Discovered machines (pair with `porch pair` on them, then `porch pair CODE` here):"
        );
        for c in &snapshot.candidates {
            println!("  {}  {}  {:?}", c.name, c.endpoint, c.source);
        }
    }
    if snapshot.peers.is_empty() {
        println!("No paired machines. Run `porch pair` on one machine and `porch pair CODE` on the other.");
    }
    for warning in &snapshot.warnings {
        eprintln!("Porch discovery: {warning}");
    }
    Ok(())
}
pub fn launch_tray() -> Result<()> {
    let sibling = std::env::current_exe()?
        .with_file_name(format!("porch-tray{}", std::env::consts::EXE_SUFFIX));
    if !sibling.is_file() {
        bail!("porch-tray is not installed beside porch; install the desktop package or build with --features tray --bin porch-tray")
    }
    std::process::Command::new(sibling)
        .env("PORCH_STATE_DIR", crate::state::dir())
        .env("PORCH_BIN", std::env::current_exe()?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .context("launching Porch tray")?;
    Ok(())
}
