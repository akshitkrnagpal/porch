//! The pairing window owns a separate channel. A late scan or status
//! reply from a closed window can never update the next one.
use super::{Event, Events};
use crate::discovery::{
    pairing::{normalize_code, CONFIRM_GRACE},
    types::{JoinCandidate, JoinFailure, Machine, PairShown, PairState, PairStatusReport},
};
use crate::tray::{invoke, invoke_with, strings, Action};
use anyhow::{bail, Context, Result};
use std::{
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

pub fn code(text: &str) -> Result<String> {
    let text = text.trim();
    normalize_code(text.strip_prefix("porch pair ").unwrap_or(text))
}

/// Accept a host name, a literal address or an endpoint copied from Porch.
pub fn address(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix("https://")
        .unwrap_or(text)
        .trim_end_matches('/')
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
pub enum Join {
    Paired { machine: Machine },
    Failed { error: JoinFailure },
}

async fn join(cli: &Path, code: String, host: String) -> Result<Join> {
    let mut args = strings(&["pair", &code, "--json"]);
    if !host.is_empty() {
        args.push(format!("--host={host}"));
    }
    // A refused join exits 1, with a structured explanation on stdout.
    let bytes = invoke_with(cli, &args, Duration::from_secs(35), &[0, 1]).await?;
    serde_json::from_slice(&bytes)
        .context("Porch couldn't confirm the pairing. Check both devices.")
}

pub enum Job {
    Nearby,
    Join(String, String),
    Host(oneshot::Receiver<()>),
}

impl Job {
    async fn run(self, cli: &Path, events: &Events) -> Result<Event> {
        match self {
            Job::Nearby => {
                let bytes = invoke(cli, &strings(&["pair", "nearby", "--json"])).await?;
                Ok(Event::Nearby(serde_json::from_slice::<Vec<JoinCandidate>>(
                    &bytes,
                )?))
            }
            Job::Join(code, host) => Ok(Event::Joined(join(cli, code, host).await?)),
            Job::Host(stop) => host(cli, events, stop).await,
        }
    }

    pub fn start(self, cli: PathBuf, events: Events) -> thread::JoinHandle<()> {
        let scan = matches!(self, Job::Nearby);
        thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(anyhow::Error::from)
                .and_then(|runtime| runtime.block_on(self.run(&cli, &events)));
            // Discovery is a hint. A scan failure cannot invalidate an
            // invitation that started while the scan was in progress.
            events.send(result.unwrap_or_else(|e| {
                if scan {
                    Event::Nearby(vec![])
                } else {
                    Event::Error(format!("{e:#}"))
                }
            }));
        })
    }
}

async fn report(cli: &Path, command: &str, id: &str) -> Result<PairStatusReport> {
    let out = invoke_with(
        cli,
        &strings(&["pair", command, id, "--json"]),
        Duration::from_secs(4),
        &[0],
    )
    .await?;
    let status: PairStatusReport = serde_json::from_slice(&out)?;
    if status.id != id {
        bail!("Porch returned the status of a different code.")
    }
    Ok(status)
}

/// Cancellation is scoped to this ID. Even closing during startup waits
/// for the ID, so it can't leave an unseen invitation on the network.
async fn host(cli: &Path, events: &Events, mut stop: oneshot::Receiver<()>) -> Result<Event> {
    let out = invoke(cli, &Action::Pair.cli_args().unwrap()).await?;
    let shown: PairShown =
        serde_json::from_slice(&out).context("Porch didn't return a pairing code")?;
    let id = shown.id.clone();
    if code(&shown.code).as_deref().ok() != Some(shown.code.as_str()) {
        report(cli, "cancel", &id).await?;
        bail!("Porch returned an invalid code.")
    }
    events.send(Event::Shown(shown));
    let mut accepted = None;
    loop {
        let cancel = tokio::select! {
            _ = &mut stop => true,
            _ = tokio::time::sleep(Duration::from_secs(1)) => false,
        };
        let status = if cancel {
            report(cli, "cancel", &id)
                .await
                .context("Couldn't cancel the code. It may work until it expires.")?
        } else {
            match report(cli, "status", &id).await {
                Ok(status) => status,
                Err(e) => {
                    let closed = report(cli, "cancel", &id).await.context(
                        "Couldn't check or cancel the code. It may work until it expires.",
                    )?;
                    // If the code was already consumed, cancellation is a
                    // no-op and its reply tells us the actual outcome.
                    if closed.reason.as_deref() != Some("user") {
                        return Ok(Event::Ended(closed));
                    }
                    return Err(
                        e.context("Couldn't check the pairing status. The code was cancelled.")
                    );
                }
            }
        };
        if cancel || status.state.is_final() {
            return Ok(Event::Ended(status));
        }
        if status.state == PairState::Accepted
            && accepted.get_or_insert_with(Instant::now).elapsed() >= CONFIRM_GRACE
        {
            return Ok(Event::Ended(status));
        }
        events.send(Event::Progress(status));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{temp_dir, write_executable};
    use std::sync::{mpsc, Arc};

    #[test]
    fn paste_accepts_codes_and_only_the_exact_pair_command() {
        for input in [" 012345 ", "012 345", "012-345", "porch pair 012345\n"] {
            assert_eq!(code(input).unwrap(), "012345");
        }
        for input in [
            "",
            "12345",
            "porch pair 123456 --host other",
            "123456; echo hi",
            "1234567",
        ] {
            assert!(code(input).is_err(), "{input}");
        }
        assert_eq!(address(" https://[fd00::1]:7463/ "), "[fd00::1]:7463");
        assert_eq!(address("mac-mini"), "mac-mini");
    }

    #[test]
    fn close_during_startup_still_cancels_just_that_id() {
        let dir = temp_dir("close-code");
        let cli = dir.join("porch");
        write_executable(
            &cli,
            r#"#!/bin/sh
case "$*" in
    "pair --no-wait --json") echo '{"version":1,"code":"012345","id":"first","expires":1000,"expires_in":300,"machine":{"id":"local","name":"Mac"},"endpoint":"https://127.0.0.1:7463/"}';;
    "pair cancel first --json") echo '{"version":1,"id":"first","state":"cancelled","reason":"user"}';;
    *) exit 2;;
esac
"#,
        );
        let (tx, rx) = mpsc::channel();
        let (stop, cancel) = oneshot::channel();
        stop.send(()).unwrap();
        Job::Host(cancel)
            .start(
                cli,
                Events {
                    tx,
                    wake: Arc::new(|| {}),
                },
            )
            .join()
            .unwrap();
        assert!(matches!(rx.recv().unwrap(), Event::Shown(p) if p.code == "012345"));
        assert!(matches!(rx.recv().unwrap(), Event::Ended(p) if p.state == PairState::Cancelled));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn join_reads_failures_on_exit_one_and_targets_one_endpoint() {
        let dir = temp_dir("join-code");
        let cli = dir.join("porch");
        write_executable(
            &cli,
            r#"#!/bin/sh
case "$*" in
    "pair 012345 --json") echo '{"error":{"code":"multiple_hosts","message":"Pick one","retry":true,"candidates":[{"name":"mini","source":"lan","endpoint":"https://192.168.1.10:7463/"}]}}'; exit 1;;
    "pair 012345 --json --host=192.168.1.10:7463") echo '{"machine":{"id":"peer","name":"mini"}}';;
    "pair status first --json") echo '{"version":1,"state":"paired","id":"another"}';;
    *) exit 2;;
esac
"#,
        );
        let Join::Failed { error } = join(&cli, "012345".into(), String::new()).await.unwrap()
        else {
            panic!("expected a structured join failure");
        };
        let host = address(&error.candidates[0].endpoint);
        let joined = join(&cli, "012345".into(), host.into()).await.unwrap();
        assert!(matches!(joined, Join::Paired{machine} if machine.name == "mini"));
        assert!(report(&cli, "status", "first").await.is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unpair_flags_partial_success() {
        use super::super::unpair_warning;
        let warning = |reached, revoked| {
            unpair_warning(
                "mini",
                Ok(serde_json::to_vec(
                    &serde_json::json!({"reached":reached, "access_revoked":revoked}),
                )
                .unwrap()),
            )
        };
        assert!(warning(true, true).is_none());
        assert!(warning(false, true).unwrap().1.contains("unreachable"));
        assert!(warning(true, false).unwrap().1.contains("revoke"));
    }
}
