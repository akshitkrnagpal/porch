//! `porch doctor [--fix] [--yes]`: find first-use problems and apply safe fixes.
//!
//! Each issue prints as `problem → fix applied` or `problem → command to run`.
//! Terminating processes (stopped or orphaned launches) always needs
//! confirmation or `--yes`.
use crate::style::{self, Stream::Stdout};
use crate::{cli, health::Health, ports, state};
use anyhow::Result;
use std::fmt::Display;

struct Report {
    fix: bool,
    count: usize,
    /// Issues still present after this run (fixed ones don't count).
    unresolved: usize,
}
impl Report {
    fn fixed(&mut self, problem: impl Display, outcome: impl Display) {
        self.issue(problem, outcome);
        self.unresolved -= 1;
    }
    fn issue(&mut self, problem: impl Display, outcome: impl Display) {
        if self.count == 0 {
            println!("{}", style::bold(Stdout, "Issues"));
        }
        self.count += 1;
        self.unresolved += 1;
        // The fix on its own line: one long line runs off a narrow terminal.
        println!("  {} {problem}", style::yellow(Stdout, "!"));
        println!("    {}", style::dim(Stdout, &format!("→ {outcome}")));
    }
    /// An issue `--fix` (or `--fix --yes`) would handle.
    fn unfixed(&mut self, problem: impl Display) {
        let hint = if self.fix {
            "run `porch doctor --fix --yes`"
        } else {
            "run `porch doctor --fix`"
        };
        self.issue(problem, hint);
    }
}

pub async fn run(fix: bool, yes: bool) -> Result<usize> {
    let mut report = Report {
        fix,
        count: 0,
        unresolved: 0,
    };
    let interactive = crate::setup::interactive(yes);
    let settings = state::proxy_settings()?;

    // Not a problem when chosen on purpose, so it doesn't fail doctor; but say
    // it plainly, since it exposes every app to the network.
    if let Some(warning) = cli::lan_warning(&settings) {
        println!("\n{}", style::warning(Stdout, &warning));
    }

    // Hosts sync on a high port is the legacy split-setting path that produced
    // hosts-sync 403s; high ports imply no-sudo mode.
    if !settings.unprivileged
        && settings.port >= ports::FIRST_UNPRIVILEGED_PORT
        && state::env_flag("SYNC_HOSTS").ok().flatten() != Some(true)
    {
        let problem = format!(
            "port {} is saved with hosts sync enabled (needs sudo for no benefit on .localhost)",
            settings.port
        );
        if fix {
            let s = state::ProxySettings {
                unprivileged: true,
                ..settings.clone()
            };
            state::save_proxy_settings(&s)?;
            report.fixed(problem, "switched to no-sudo mode (saved)");
        } else {
            report.unfixed(problem);
        }
    }

    // Proxy outdated or its port is taken by something else.
    if cli::proxy_outdated() {
        let problem = format!(
            "the running proxy is {} but this porch is {}",
            cli::running_proxy_version().unwrap_or_else(|| "an older version".into()),
            env!("CARGO_PKG_VERSION")
        );
        if !fix {
            report.unfixed(problem);
        } else if let Err(e) = cli::restart_outdated_proxy().await {
            report.issue(problem, format!("restart failed ({e:#})"));
        } else {
            report.fixed(problem, "restarted the proxy; routes kept");
        }
    } else if !cli::proxy_running() {
        let settings = state::proxy_settings()?;
        let port = settings.port;
        if ports::has_listener(port) {
            let problem = format!(
                "proxy port {port} is used by {}",
                ports::describe_owner(port)
            );
            if !fix {
                report.unfixed(problem);
            } else {
                match cli::move_off_busy_port(settings, false) {
                    Ok(s) => report.fixed(
                        problem,
                        format!(
                            "moved Porch to port {} (saved); it starts with your next `porch run`",
                            s.port
                        ),
                    ),
                    Err(e) => report.issue(problem, format!("{e:#}")),
                }
            }
        }
    }

    // Routes: dead ones are pruned automatically; stopped/orphaned need consent.
    // Without --fix, doctor only reports: it never edits state.
    let (removed, rows) = crate::health::reconcile_with(fix)?;
    for name in removed {
        let problem = format!("route {name}: its process exited");
        if fix {
            report.fixed(problem, "removed the stale route");
        } else {
            report.unfixed(problem);
        }
    }
    let mut stopped = Vec::new();
    let mut orphaned = Vec::new();
    for row in &rows {
        let name = &row.route.name;
        match row.health {
            Health::Ok | Health::Dead { orphaned: false } => {}
            Health::NotListening => report.issue(
                format!("route {name}: nothing is listening on {}", row.route.target),
                "make sure the app uses the PORT env var and check its logs; then run `porch list`",
            ),
            Health::Stopped => stopped.push((
                name.clone(),
                row.stopped_for.map(|d| d.as_secs()).unwrap_or(0),
            )),
            Health::Dead { orphaned: true } => orphaned.push(name.clone()),
        }
    }
    let consent =
        |question: &str| fix && (yes || crate::setup::confirm(question, false, interactive));
    for (name, secs) in stopped {
        let problem =
            format!("route {name}: its processes are stopped (frozen by job control) for {secs}s");
        if !consent(&format!(
            "Terminate the stopped launch {name} and remove its route?"
        )) {
            report.unfixed(problem);
        } else if let Err(e) = cli::terminate_routes(std::slice::from_ref(&name)).await {
            report.issue(
                problem,
                format!("could not terminate ({e:#}); run `porch doctor --fix --yes` again"),
            );
        } else {
            report.fixed(problem, "terminated the launch and removed its route");
        }
    }
    if !orphaned.is_empty() {
        let problem = format!(
            "{}: launcher exited but app processes remain",
            orphaned.join(", ")
        );
        if consent("Terminate those orphaned app processes and remove their routes?") {
            cli::prune(true).await?;
            report.fixed(problem, "terminated them and removed their routes");
        } else {
            report.unfixed(problem);
        }
    }

    let failures =
        crate::integrations::DOCTOR_FAILURES.swap(0, std::sync::atomic::Ordering::Relaxed);
    let total = report.unresolved + failures;
    if total == 0 {
        println!("No problems found.");
    } else if report.unresolved == 0 {
        let s = if total == 1 { "" } else { "s" };
        println!("{total} problem{s} marked ✗ above.");
    }
    Ok(total)
}
