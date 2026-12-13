//! Two isolated Porch installations on loopback, using the actual CLI and TLS agent.
//! This proves machine targeting; it does not claim physical LAN/tailnet reachability.
mod common;
use common::{free_port, node_ok as ok, node_run as command, resolving, stderr, Args, Host, Nodes};
use porch::discovery::types::{Snapshot, PROTOCOL_VERSION};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
async fn json_of(dir: &Path, args: impl Args) -> Value {
    serde_json::from_str(&ok(dir, args).await).unwrap()
}
async fn snapshot(dir: &Path, args: &str) -> Snapshot {
    serde_json::from_str(&ok(dir, args).await).unwrap()
}
/// An app on loopback that echoes `label`, the request URI and host, and
/// WebSocket messages.
async fn upstream(label: &'static str) -> u16 {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = axum::Router::new()
        .route(
            "/ws",
            axum::routing::get(move |ws: WebSocketUpgrade| async move {
                ws.on_upgrade(move |mut socket| async move {
                    while let Some(Ok(Message::Text(text))) = socket.recv().await {
                        let reply = format!("{label}:{text}");
                        if socket.send(Message::Text(reply.into())).await.is_err() {
                            break;
                        }
                    }
                })
            }),
        )
        .fallback(
            move |uri: axum::http::Uri, headers: axum::http::HeaderMap| async move {
                let host = headers.get("host").unwrap().to_str().unwrap();
                format!("{label}:{uri}:{host}")
            },
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}
/// Two machines, node-a and node-b, each running its proxy (on `pa`, `pb`)
/// with a `web` app. Bind `_nodes` to keep them until the test ends.
struct Pair {
    a: PathBuf,
    b: PathBuf,
    pa: String,
    pb: String,
    _nodes: Nodes,
}
async fn setup(name: &str) -> Pair {
    let root = common::temp_dir(name);
    let (a, b) = (root.join("node-a"), root.join("node-b"));
    let _nodes = Nodes(vec![a.clone(), b.clone()]);
    let (pa, pb) = (free_port().to_string(), free_port().to_string());
    for (node, port, label) in [(&a, &pa, "machine-A"), (&b, &pb, "machine-B")] {
        common::start_proxy(node, port).await;
        ok(node, format!("alias web {}", upstream(label).await)).await;
    }
    Pair {
        a,
        b,
        pa,
        pb,
        _nodes,
    }
}
fn enable(port: &str) -> String {
    format!("discovery enable --bind 127.0.0.1 --port {port} --no-advertise")
}
/// `porch pair code` on `dir`, joining the host at `host`.
async fn join(dir: &Path, code: &str, host: &str, agent: &str, json: bool) -> std::process::Output {
    let mut args = vec![
        "pair",
        code,
        "--host",
        host,
        "--bind",
        "127.0.0.1",
        "--port",
        agent,
    ];
    if json {
        args.push("--json");
    }
    command(dir, args, None).await
}
/// GET `path` from a readable URL, reached on loopback.
async fn get(url: &str, path: &str) -> reqwest::Response {
    let client = resolving(url).build().unwrap();
    client.get(format!("{url}{path}")).send().await.unwrap()
}
async fn text(url: &str, path: &str) -> String {
    get(url, path).await.text().await.unwrap()
}
#[tokio::test]
async fn two_nodes_pair_catalog_open_revoke_and_keep_proxy_separate() {
    let Pair {
        a, b, pa, _nodes, ..
    } = setup("discovery").await;
    let identity_before = std::fs::read(b.join("proxy.identity")).unwrap();
    let agent_port = free_port().to_string();
    let endpoint = format!("https://127.0.0.1:{agent_port}");
    let wildcard = format!("discovery enable --bind 0.0.0.0 --port {agent_port}");
    let output = command(&b, wildcard, None).await;
    assert!(!output.status.success(), "wildcard catalog must be refused");
    ok(&b, enable(&agent_port)).await;
    let pin = ok(&b, "discovery fingerprint").await.trim().to_owned();
    let token = ok(&b, "discovery pair-token").await;
    let add = |pin: &str| format!("peers add {endpoint} --fingerprint {pin}");
    let bad = command(&a, add(&"0".repeat(64)), Some(&token)).await;
    assert!(
        !bad.status.success(),
        "wrong certificate pin must fail before consuming token"
    );
    let paired = command(&a, add(&pin), Some(&token)).await;
    assert!(paired.status.success(), "pair: {}", stderr(&paired));
    let paired: Value = serde_json::from_slice(&paired.stdout).unwrap();
    assert!(
        paired.get("token").is_none(),
        "pair command must not disclose bearer credentials"
    );
    let peer = paired["machine"]["id"].as_str().unwrap();
    let reused = command(&a, add(&pin), Some(&token)).await;
    assert!(!reused.status.success(), "one-time enrollment token reused");
    let listed = snapshot(&a, "list --all --json").await;
    assert_eq!(listed.version, PROTOCOL_VERSION);
    assert_eq!(listed.peers.len(), 1);
    let remote = listed.peers[0].catalog.as_ref().unwrap();
    assert_ne!(listed.local.machine.id, remote.machine.id);
    assert!(
        !remote.apps[0].remote_access,
        "catalog enrollment alone does not share apps"
    );
    let open = format!("open web --peer {peer} --url-only");
    let local_only = command(&a, open.as_str(), None).await;
    assert!(!local_only.status.success());
    // Explicitly grant route transport, preserving the existing loopback proxy settings and PID.
    ok(&b, "discovery disable").await;
    ok(&b, enable(&agent_port) + " --share-apps").await;
    assert_eq!(
        identity_before,
        std::fs::read(b.join("proxy.identity")).unwrap()
    );
    let url = ok(&a, open.as_str()).await.trim().to_owned();
    assert_eq!(
        url,
        format!("http://web.node-b.localhost:{pa}"),
        "readable URL"
    );
    let http = resolving(&url).build().unwrap();
    let body = text(&url, "/nested?q=remote").await;
    assert!(
        body.starts_with("machine-B:/nested?q=remote:web.localhost:"),
        "{body}"
    );
    assert!(!body.contains("machine-A"));
    let forged = http.get(&url).header("Host", "evil.example").send();
    assert_eq!(
        forged.await.unwrap().status(),
        reqwest::StatusCode::MISDIRECTED_REQUEST,
        "relay DNS rebinding boundary"
    );
    // API has strict browser-origin and bearer boundaries, exercised separately by server tests.
    ok(&b, "discovery revoke").await;
    let revoked = http.get(&url).send().await.unwrap();
    assert!(
        matches!(revoked.status().as_u16(), 401 | 502),
        "revoked bearer must not reach B: {}",
        revoked.status()
    );
    let stale = snapshot(&a, "peers refresh --json").await;
    assert!(stale.peers[0].catalog.is_none());
    assert!(stale.peers[0].error.is_some());
    // Re-enrolling must replace a cached relay that still holds the revoked bearer.
    let renewed = ok(&b, "discovery pair-token").await;
    let enrolled = command(&a, add(&pin), Some(&renewed)).await;
    assert!(enrolled.status.success());
    let renewed_url = ok(&a, open.as_str()).await.trim().to_owned();
    let renewed_body = text(&renewed_url, "").await;
    assert!(
        renewed_body.starts_with("machine-B:"),
        "renewed relay still uses revoked credentials: {renewed_body}"
    );
    ok(&a, format!("peers remove {peer}")).await;
    assert!(snapshot(&a, "list --all --json").await.peers.is_empty());
    assert_eq!(ok(&b, "proxy status").await.trim(), "running");
    ok(&b, "discovery disable").await;
    assert_eq!(ok(&b, "proxy status").await.trim(), "running");
}
#[tokio::test]
async fn code_pairing_is_mutual_and_apps_open_at_readable_urls_with_websockets() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
    let Pair {
        a,
        b,
        pa,
        pb,
        _nodes,
        ..
    } = setup("pair-mutual").await;
    let agent_a = free_port().to_string();
    let agent_b = free_port().to_string();
    let host = format!("127.0.0.1:{agent_b}");
    let waiting = Host::show(&b, &agent_b).await;
    let rejected = join(&a, waiting.wrong(), &host, &agent_a, false).await;
    assert!(!rejected.status.success());
    let err = stderr(&rejected);
    assert!(err.contains("wrong pairing code"), "{err}");
    // A failed join leaves this machine's sharing as it was: off.
    let status = json_of(&a, "discovery status --json").await;
    assert_eq!(status["running"], false, "{status}");
    assert!(status["config"].is_null(), "{status}");
    let joined = join(&a, &waiting.code.clone(), &host, &agent_a, false).await;
    assert!(joined.status.success(), "{}", stderr(&joined));
    assert_eq!(common::stdout(&joined).trim(), "Paired with node-b");
    let (success, stdout, stderr) = waiting.finish().await;
    assert!(success, "{stderr}");
    assert_eq!(stdout.trim(), "Paired with node-a");
    // One exchange: each side can now list and open the other's apps.
    let url_b = ok(&a, "open web --peer node-b --url-only").await;
    assert_eq!(url_b.trim(), format!("http://web.node-b.localhost:{pa}"));
    let url_a = ok(&b, "open web --peer node-a --url-only").await;
    assert_eq!(url_a.trim(), format!("http://web.node-a.localhost:{pb}"));
    for (url, label) in [(&url_b, "machine-B"), (&url_a, "machine-A")] {
        let body = text(url.trim(), "/from?x=1").await;
        let expected = format!("{label}:/from?x=1:web.localhost:");
        assert!(body.starts_with(&expected), "{body}");
    }
    let listed = ok(&a, "list --all").await;
    assert!(
        listed.contains(&format!("http://web.node-b.localhost:{pa}")),
        "{listed}"
    );
    // Unknown machine/app names under a paired slug do not leak or misroute.
    let missing = get(&format!("http://nope.node-b.localhost:{pa}"), "/").await;
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
    // WebSocket through A's proxy, the gateway and B's agent to B's app.
    let stream = tokio::net::TcpStream::connect(format!("127.0.0.1:{pa}"))
        .await
        .unwrap();
    let request = format!("ws://web.node-b.localhost:{pa}/ws")
        .into_client_request()
        .unwrap();
    let (mut socket, _) = tokio_tungstenite::client_async(request, stream)
        .await
        .unwrap();
    socket.send(Message::Text("hello".into())).await.unwrap();
    let reply = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(reply, Message::Text("machine-B:hello".into()));
    drop(socket);
    // URLs are stable: a proxy restart keeps the same name and it still works.
    ok(&a, "proxy stop").await;
    common::start_proxy(&a, &pa).await;
    let again = ok(&a, "open web --peer node-b --url-only").await;
    assert_eq!(again, url_b);
    assert!(text(again.trim(), "/from?x=1")
        .await
        .starts_with("machine-B:"));
    // Unpair forgets both directions in one command.
    let unpaired = json_of(&a, "unpair node-b --json").await;
    assert_eq!(unpaired["machine"]["name"], "node-b");
    assert_eq!(unpaired["reached"], true, "{unpaired}");
    assert!(snapshot(&a, "list --all --json").await.peers.is_empty());
    let right = snapshot(&b, "list --all --json").await;
    assert!(right.peers.is_empty(), "B still lists A after unpair");
}
/// A local app that answers a paired app's APP.MACHINE name keeps it (#62):
/// the readable URL opens the local app, while `porch open --peer`, `porch
/// list` and the dashboard stop offering it for the paired app and open that
/// app through a relay instead, so every surface reaches the app it names.
#[tokio::test]
async fn a_local_app_claiming_a_paired_apps_name_keeps_it_and_the_paired_app_opens_elsewhere() {
    let Pair {
        a, b, pa, _nodes, ..
    } = setup("pair-collision").await;
    let (agent_a, agent_b) = (free_port().to_string(), free_port().to_string());
    let waiting = Host::show(&b, &agent_b).await;
    let host = format!("127.0.0.1:{agent_b}");
    let joined = join(&a, &waiting.code.clone(), &host, &agent_a, false).await;
    assert!(joined.status.success(), "{}", stderr(&joined));
    assert!(waiting.finish().await.0);
    let readable = format!("http://web.node-b.localhost:{pa}");
    let open = "open web --peer node-b --url-only";
    assert_eq!(ok(&a, open).await.trim(), readable);
    assert!(text(&readable, "/").await.starts_with("machine-B:"));

    // An app on this machine now answers the same hostname.
    ok(
        &a,
        format!("alias web.node-b {}", upstream("local-A").await),
    )
    .await;
    let body = text(&readable, "/").await;
    assert!(
        body.starts_with("local-A:"),
        "local URL must stay local: {body}"
    );
    assert!(text(&format!("http://web.localhost:{pa}"), "/")
        .await
        .starts_with("machine-A:"));

    // Selecting the paired app still opens the paired app, not the local one.
    let url = ok(&a, open).await.trim().to_owned();
    assert_ne!(url, readable, "must not hand out a URL a local app answers");
    let body = text(&url, "/x").await;
    assert!(body.starts_with("machine-B:/x:"), "{body}");

    // `porch list` and the dashboard agree: no readable URL for the paired app.
    let listed = ok(&a, "list --all").await;
    assert!(
        listed.contains("porch open web --peer"),
        "list must point at porch open: {listed}"
    );
    let dashboard = format!("http://localhost:{pa}");
    let apps: Value = resolving(&dashboard)
        .build()
        .unwrap()
        .get(format!("{dashboard}/_porch/apps.json?peers=1"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let web = &apps["machines"][0]["apps"][0];
    assert_eq!(web["name"], "web", "{apps}");
    assert!(web["url"].is_null(), "{apps}");
    assert!(
        web["note"]
            .as_str()
            .unwrap()
            .starts_with("porch open web --peer"),
        "{apps}"
    );

    // Once the local app goes, the readable URL is the paired app's again.
    ok(&a, "rm web.node-b").await;
    assert_eq!(ok(&a, open).await.trim(), readable);
    assert!(text(&readable, "/").await.starts_with("machine-B:"));
}
#[tokio::test]
async fn five_wrong_codes_close_pairing_for_everyone() {
    let Pair { a, b, _nodes, .. } = setup("pair-lockout").await;
    let agent_a = free_port().to_string();
    let agent_b = free_port().to_string();
    let host = format!("127.0.0.1:{agent_b}");
    let waiting = Host::show(&b, &agent_b).await;
    let (code, wrong) = (waiting.code.clone(), waiting.wrong());
    for _ in 0..5 {
        let out = join(&a, wrong, &host, &agent_a, false).await;
        assert!(!out.status.success());
    }
    let (success, _, stderr) = waiting.finish().await;
    assert!(!success);
    assert!(stderr.contains("too many wrong pairing codes"), "{stderr}");
    let late = join(&a, &code, &host, &agent_a, false).await;
    assert!(!late.status.success(), "right code after lockout must fail");
    let err = common::stderr(&late);
    assert!(err.contains("no longer waiting"), "{err}");
    assert!(snapshot(&a, "list --all --json").await.peers.is_empty());
}
#[tokio::test]
async fn shown_codes_report_status_and_cancel_for_the_tray() {
    let Pair { a, b, _nodes, .. } = setup("pair-status").await;
    let agent_a = free_port().to_string();
    let agent_b = free_port().to_string();
    let host = format!("127.0.0.1:{agent_b}");
    let show = format!("pair --no-wait --json --bind 127.0.0.1 --port {agent_b}");
    let shown = json_of(&b, show.as_str()).await;
    let id = shown["id"].as_str().expect("id for pair status").to_owned();
    let code = shown["code"].as_str().unwrap().to_owned();
    let expires_in = shown["expires_in"].as_u64().unwrap();
    assert!((290..=300).contains(&expires_in), "{shown}");
    let status = |id: &str| json_of(&b, format!("pair status {id} --json"));
    let sharing =
        || async { json_of(&b, "discovery status --json").await["config"]["share_apps"].clone() };
    assert_eq!(sharing().await, false, "a code alone must not grant access");
    let waiting = status(&id).await;
    assert_eq!(waiting["state"], "waiting");
    assert!(waiting["expires_in"].as_u64().unwrap() <= expires_in);
    // A wrong code comes back as a structured, retryable error.
    let wrong = if code == "000000" { "111111" } else { "000000" };
    let out = join(&a, wrong, &host, &agent_a, true).await;
    assert!(!out.status.success());
    let error: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(error["error"]["code"], "wrong_code", "{error}");
    assert_eq!(error["error"]["retry"], true);
    let cancel = format!("pair cancel {id} --json");
    let cancelled = json_of(&b, cancel.as_str()).await;
    assert_eq!(cancelled["state"], "cancelled");
    assert_eq!(cancelled["reason"], "user");
    assert_eq!(sharing().await, false);
    // Idempotent.
    assert_eq!(json_of(&b, cancel.as_str()).await["state"], "cancelled");
    assert_eq!(status(&id).await["state"], "cancelled");
    let out = join(&a, &code, &host, &agent_a, true).await;
    assert!(!out.status.success(), "cancelled code must not work");
    let error: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(error["error"]["code"], "not_waiting", "{error}");
    // A new code replaces the old one; it pairs, and the host sees it confirmed.
    let shown = json_of(&b, show.as_str()).await;
    let id2 = shown["id"].as_str().unwrap().to_owned();
    assert_eq!(status(&id).await["state"], "cancelled");
    let out = join(&a, shown["code"].as_str().unwrap(), &host, &agent_a, true).await;
    assert!(out.status.success(), "{}", stderr(&out));
    let paired = status(&id2).await;
    assert_eq!(paired["state"], "paired", "{paired}");
    assert_eq!(paired["peer"]["name"], "node-a");
    assert_eq!(sharing().await, true);
    let next = json_of(&b, show.as_str()).await;
    let next_id = next["id"].as_str().unwrap();
    json_of(&b, format!("pair cancel {next_id} --json")).await;
    assert_eq!(sharing().await, true, "cancelling keeps existing sharing");
    let peer_id = paired["peer"]["id"].as_str().unwrap();
    let removed = json_of(&b, format!("unpair --json -- {peer_id}")).await;
    assert_eq!(removed["reached"], true);
    assert_eq!(removed["access_revoked"], true);
}
/// A fake launchctl that actually runs the generated LaunchAgent, so the test
/// proves the plist starts a working agent, not just that a file was written.
/// Like launchd, `bootout` returns while the job is still going away, and
/// `bootstrap` fails (error 5) until it is gone.
#[cfg(unix)]
fn fake_launchctl(bin: &Path) {
    let script = r#"#!/usr/bin/env python3
import os, plistlib, signal, subprocess, sys, time
log = os.environ["FAKE_LAUNCHCTL_LOG"]
pidfile = log + ".pid"
teardown = log + ".teardown"
with open(log, "a") as f:
    f.write(" ".join(sys.argv[1:]) + "\n")
a = sys.argv[1:]
def tearing_down():
    try:
        return time.time() < float(open(teardown).read())
    except (FileNotFoundError, ValueError):
        return False
if a[0] == "print":
    sys.exit(0 if os.path.exists(pidfile) or tearing_down() else 113)
if a[0] == "bootstrap":
    if tearing_down():
        sys.exit(5)
    with open(a[2], "rb") as f:
        job = plistlib.load(f)
    env = dict(os.environ, **job.get("EnvironmentVariables", {}))
    out = open(job["StandardErrorPath"], "a")
    p = subprocess.Popen(job["ProgramArguments"], env=env, stdin=subprocess.DEVNULL,
                         stdout=out, stderr=out, start_new_session=True)
    open(pidfile, "w").write(str(p.pid))
elif a[0] == "bootout":
    try:
        pid = int(open(pidfile).read())
        os.remove(pidfile)
        open(teardown, "w").write(str(time.time() + 1))
        os.kill(pid, signal.SIGTERM)
    except (FileNotFoundError, ProcessLookupError, ValueError):
        sys.exit(3)
"#;
    std::fs::create_dir_all(bin).unwrap();
    common::write_executable(&bin.join("launchctl"), script);
}
#[cfg(unix)]
#[tokio::test]
async fn autostart_hands_sharing_to_a_login_agent_and_disable_keeps_it_running() {
    let root = common::temp_dir("autostart");
    let node = root.join("node");
    let bin = root.join("bin");
    let plist = root.join("LaunchAgents/dev.porch.discovery.plist");
    let _cleanup = Nodes(vec![node.clone()]);
    fake_launchctl(&bin);
    let path = common::path_with(&bin);
    // Success, and stdout followed by stderr.
    let run_in = |state: &Path, args: &str| {
        let out = common::porch(state)
            .args(args.args())
            .env("PORCH_SERVICE_PLATFORM", "macos")
            .env("PORCH_DISCOVERY_AUTOSTART_FILE", &plist)
            .env("FAKE_LAUNCHCTL_LOG", root.join("launchctl.log"))
            .env("PATH", &path)
            .output()
            .unwrap();
        (out.status.success(), common::stdout(&out) + &stderr(&out))
    };
    let run = |args: &str| run_in(&node, args);
    let pid = || std::fs::read_to_string(node.join("discovery.ready")).unwrap_or_default();

    // Sharing must be on first; nothing is written otherwise.
    let (ok, out) = run("discovery autostart enable");
    assert!(!ok && out.contains("sharing is off"), "{out}");
    assert!(!plist.exists());

    let (ok, out) = run(&enable(&free_port().to_string()));
    assert!(ok, "{out}");
    let manual = pid();
    assert!(!manual.is_empty());
    assert!(run("discovery status").1.contains("Start at login: off"));

    // Enable: the hand-started agent is replaced by the launchd-run one.
    let (ok, out) = run("discovery autostart enable");
    let supervised = pid();
    // On failure, show why the launchd-started agent never became ready.
    let evidence = || {
        format!(
            "enable: {out}\nmanual pid {manual}, ready pid {supervised:?}\nlaunchctl calls:\n{}\ndiscovery.log:\n{}",
            std::fs::read_to_string(root.join("launchctl.log")).unwrap_or_default(),
            std::fs::read_to_string(node.join("discovery.log")).unwrap_or_default()
        )
    };
    assert!(ok && out.contains("now starts at login."), "{}", evidence());
    assert!(!out.contains("not ready yet"), "{}", evidence());
    let body = std::fs::read_to_string(&plist).unwrap();
    assert!(body.contains("<string>serve</string><string>--autostart</string>"));
    assert!(
        !supervised.is_empty() && supervised != manual,
        "{}",
        evidence()
    );
    let (_, status) = run("discovery status");
    assert!(
        status.contains("running") && status.contains("Start at login: on"),
        "{status}"
    );
    assert_eq!(run("discovery autostart status").1.trim(), "enabled");

    // Enabling again replaces the loaded job, waiting for the old one to go.
    let (ok, out) = run("discovery autostart enable");
    assert!(ok && out.contains("now starts at login."), "{}", evidence());
    assert!(plist.exists());
    let replaced = pid();
    assert!(!replaced.is_empty() && replaced != supervised);
    let supervised = replaced;

    // A second login-time start while the agent runs exits cleanly (no fail loop).
    let (ok, out) = run("discovery serve --autostart");
    assert!(ok && out.contains("already running"), "{out}");

    // Another state directory neither sees nor removes this startup file.
    assert!(run_in(&root.join("other"), "discovery disable").0);
    assert!(plist.exists());

    // Disable login startup: the file goes, sharing stays on with a new agent.
    let (ok, out) = run("discovery autostart disable");
    assert!(ok && out.contains("Sharing is unchanged"), "{out}");
    assert!(!plist.exists());
    let after = pid();
    assert!(!after.is_empty() && after != supervised);
    assert!(run("discovery status").1.contains("running"));

    // Turning sharing off also removes login startup.
    assert!(run("discovery autostart enable").0);
    assert!(plist.exists());
    assert!(run("discovery disable").0);
    assert!(!plist.exists());
    let (ok, out) = run("discovery serve --autostart");
    assert!(ok && out.contains("disabled"), "{out}");
    let _ = std::fs::remove_dir_all(&root);
}
/// A TLS server on loopback answering each request with `respond(path,
/// body, whether it carries TOKEN)`; returns its address and certificate (DER).
async fn tls_server<F, Fut>(respond: F) -> (std::net::SocketAddr, Vec<u8>)
where
    F: Fn(String, String, bool) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = (hyper::StatusCode, String)> + Send,
{
    use http_body_util::{BodyExt, Full};
    use hyper::{body::Incoming, Request, Response};
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let der = cert.cert.der().to_vec();
    let key = rustls::pki_types::PrivateKeyDer::try_from(cert.key_pair.serialize_der()).unwrap();
    let tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert.cert.der().clone()], key)
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let (acceptor, respond) = (acceptor.clone(), respond.clone());
            tokio::spawn(async move {
                let Ok(stream) = acceptor.accept(tcp).await else {
                    return;
                };
                let service = hyper::service::service_fn(move |req: Request<Incoming>| {
                    let respond = respond.clone();
                    async move {
                        let path = req.uri().path().to_owned();
                        let auth = req.headers().get("authorization").cloned();
                        let body = req.into_body().collect().await?.to_bytes();
                        let body = String::from_utf8_lossy(&body).into_owned();
                        let bearer = auth
                            .is_some_and(|h| h.as_bytes() == format!("Bearer {TOKEN}").as_bytes());
                        let (status, reply) = respond(path, body, bearer).await;
                        let mut response = Response::new(Full::new(bytes::Bytes::from(reply)));
                        *response.status_mut() = status;
                        Ok::<_, hyper::Error>(response)
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, der)
}
const TOKEN: &str = "t0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
/// Join a machine on the network that advertises an open pairing window
/// without knowing the code (`legacy` speaks only the old version 1
/// exchange). Returns the joiner's stderr and the requests the machine saw.
async fn join_rogue(legacy: bool) -> (String, Vec<(String, String)>) {
    use std::sync::Mutex;
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let log = seen.clone();
    let hex = |b: &[u8]| b.iter().map(|v| format!("{v:02x}")).collect::<String>();
    let (addr, _) = tls_server(move |path: String, body: String, _| {
        log.lock().unwrap().push((path.clone(), body));
        let reply = match (legacy, path.as_str()) {
            (true, "/v1/pairing") => r#"{"version":1,"open":true}"#.to_owned(),
            (false, "/v1/pairing") => format!(
                r#"{{"version":1,"open":true,"pairing":2,"salt":"{}"}}"#,
                "5a".repeat(32)
            ),
            // A real SPAKE2 reply for a guessed code.
            (false, "/v1/pair-code/start") => {
                let (_, msg) = spake2::Spake2::<spake2::Ed25519Group>::start_b(
                    &spake2::Password::new(b"guess"),
                    &spake2::Identity::new(b"porch-pair-v2-joiner"),
                    &spake2::Identity::new(b"porch-pair-v2-host"),
                );
                format!(r#"{{"session":"s","msg":"{}"}}"#, hex(&msg))
            }
            (false, "/v1/pair-code/confirm") => {
                format!(r#"{{"confirm":"{}"}}"#, "ab".repeat(32))
            }
            // What a successful impersonation would return.
            _ => format!(
                r#"{{"version":1,"machine":{{"id":"rogue","name":"rogue"}},"token":"{}","mac":"{}"}}"#,
                "t".repeat(64),
                "00".repeat(32)
            ),
        };
        async move { (hyper::StatusCode::OK, reply) }
    })
    .await;
    let node = common::temp_dir(if legacy { "rogue-v1" } else { "rogue-v2" }).join("node-a");
    let _nodes = Nodes(vec![node.clone()]);
    let port = free_port().to_string();
    let out = join(&node, "482913", &addr.to_string(), &port, false).await;
    assert!(!out.status.success(), "joined a rogue machine");
    // Nothing that grants access was created: no sharing, no credential, no peer.
    assert!(
        !node.join("discovery-config.json").exists(),
        "sharing was turned on"
    );
    let auth = std::fs::read_to_string(node.join("discovery-auth.json")).unwrap_or_default();
    assert!(
        !auth.contains("\"clients\":[\""),
        "a credential was minted: {auth}"
    );
    let peers = command(&node, "list --all --json", None).await;
    let peers: Snapshot = serde_json::from_slice(&peers.stdout).unwrap();
    assert!(peers.peers.is_empty());
    let seen = seen.lock().unwrap().clone();
    (stderr(&out), seen)
}
#[tokio::test]
async fn a_rogue_machine_claiming_open_pairing_gets_neither_code_nor_credentials() {
    let (stderr, seen) = join_rogue(false).await;
    assert!(
        stderr.contains("did not prove it knows the pairing code"),
        "{stderr}"
    );
    let paths: Vec<&str> = seen.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/v1/pairing",
            "/v1/pair-code/start",
            "/v1/pair-code/confirm"
        ],
        "the joiner stops before sending credentials"
    );
    // Every request carries only the exchange's own fields: values the rogue
    // issued (salt, session) and fixed-size cryptographic hex. The code has
    // no field to appear in. (A substring check for "482913" would fail by
    // chance on random hex.)
    let hex = |v: &Value, len: usize| {
        v.as_str()
            .is_some_and(|s| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    for (path, body) in &seen {
        assert!(
            !body.contains("token"),
            "{path} carried a credential: {body}"
        );
        if body.is_empty() {
            continue;
        }
        let fields: Value = serde_json::from_str(body).unwrap();
        let fields = fields.as_object().unwrap();
        let ok = match path.as_str() {
            "/v1/pair-code/start" => {
                fields.len() == 3
                    && fields["pairing"].is_u64()
                    && fields["salt"] == "5a".repeat(32)
                    && hex(&fields["msg"], 66)
            }
            "/v1/pair-code/confirm" => {
                fields.len() == 2 && fields["session"] == "s" && hex(&fields["confirm"], 64)
            }
            _ => false,
        };
        assert!(ok, "{path} carried unexpected fields: {body}");
    }
}
#[tokio::test]
async fn joiners_refuse_to_downgrade_to_the_insecure_exchange() {
    let (stderr, seen) = join_rogue(true).await;
    assert!(stderr.contains("older Porch"), "{stderr}");
    let paths: Vec<&str> = seen.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(
        paths,
        ["/v1/pairing"],
        "nothing is sent to an old-protocol agent"
    );
}
#[tokio::test]
async fn opening_an_app_on_one_peer_never_waits_on_an_unreachable_other_peer() {
    use sha2::Digest;
    let node = common::temp_dir("open-one-peer").join("node-a");
    std::fs::create_dir_all(&node).unwrap();
    let _nodes = Nodes(vec![node.clone()]);
    let app = |id: &str, name: &str| {
        json!({
            "id": id, "name": name, "local_url": "http://app.localhost:7462",
            "health": "healthy", "remote_access": true, "unavailable_reason": null
        })
    };
    let catalog = json!({
        "version": PROTOCOL_VERSION,
        "machine": {"id": "machine-b", "name": "Remote Mac"},
        // "My Notes" cannot be a hostname, so it needs a relay; "web" can.
        "apps": [app("notes", "My Notes"), app("web", "web")],
        "proxy_running": true,
        "generated_at": 1
    })
    .to_string();
    // A paired machine serving one catalog over pinned TLS, counting requests.
    let reachable_hits = Arc::new(AtomicUsize::new(0));
    let counted = reachable_hits.clone();
    let (addr, der) = tls_server(move |path: String, _, bearer| {
        counted.fetch_add(1, Ordering::Relaxed);
        let reply = if path == "/v1/catalog" && bearer {
            (hyper::StatusCode::OK, catalog.clone())
        } else {
            (hyper::StatusCode::UNAUTHORIZED, String::new())
        };
        async move { reply }
    })
    .await;
    let endpoint = format!("https://{addr}/");
    let pin: String = sha2::Sha256::digest(&der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    // An offline machine that accepts TCP and never answers: contacting it at
    // all would cost the client its connect and request timeouts.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let silent_endpoint = format!("https://{}/", silent.local_addr().unwrap());
    let silent_hits = Arc::new(AtomicUsize::new(0));
    let counted = silent_hits.clone();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((tcp, _)) = silent.accept().await {
            counted.fetch_add(1, Ordering::Relaxed);
            held.push(tcp);
        }
    });
    let peer = |id: &str, name: &str, endpoint: &str, pin: &str| {
        json!({
            "machine": {"id": id, "name": name}, "endpoint": endpoint,
            "fingerprint": pin, "token": TOKEN, "sources": ["explicit"], "last_seen": 0
        })
    };
    // The offline machine is enrolled first, as a refresh of every peer would
    // meet it first.
    let peers = json!([
        peer(
            "machine-offline",
            "Offline Box",
            &silent_endpoint,
            &"0".repeat(64)
        ),
        peer("machine-b", "Remote Mac", &endpoint, &pin),
    ]);
    let peers_file = node.join("discovery-peers.json");
    std::fs::write(&peers_file, peers.to_string()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&peers_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    // The relay path: `porch open` starts a relay and prints its URL.
    let url = ok(&node, "open notes --peer machine-b --url-only").await;
    let url = url.trim();
    assert!(
        url.starts_with("http://porch-") && url.contains(".localhost:"),
        "{url}"
    );
    // A hostname-routed app gets as far as the local-proxy check, which means
    // the selected peer's catalog was fetched and the app matched.
    let web = command(&node, "open web --peer remote-mac --url-only", None).await;
    let err = stderr(&web);
    assert!(err.contains("local proxy is stopped"), "{err}");
    assert!(reachable_hits.load(Ordering::Relaxed) >= 2);
    assert_eq!(
        silent_hits.load(Ordering::Relaxed),
        0,
        "opening an app on machine-b must not contact another paired machine"
    );
    // The selected peer's authenticated refresh is still recorded.
    let stored = common::read_json(&peers_file);
    let last_seen = |id: &str| {
        let peers = stored.as_array().unwrap();
        let peer = peers.iter().find(|p| p["machine"]["id"] == id).unwrap();
        peer["last_seen"].as_u64().unwrap()
    };
    assert!(last_seen("machine-b") > 0);
    assert_eq!(last_seen("machine-offline"), 0);
}

/// Machines that enrolled each other with pair tokens (`porch peers add`)
/// unpair as cleanly as code-paired ones: each side's credential is recorded
/// against the machine that holds it, so `porch unpair` revokes it.
#[tokio::test]
async fn unpair_revokes_credentials_issued_through_pair_tokens() {
    let root = common::temp_dir("token-unpair");
    let (a, b) = (root.join("node-a"), root.join("node-b"));
    let _cleanup = Nodes(vec![a.clone(), b.clone()]);
    let mut endpoints = Vec::new();
    for node in [&a, &b] {
        let port = free_port().to_string();
        ok(node, enable(&port)).await;
        endpoints.push(format!("https://127.0.0.1:{port}"));
    }
    for (from, to, endpoint) in [(&a, &b, &endpoints[1]), (&b, &a, &endpoints[0])] {
        let pin = ok(to, "discovery fingerprint").await;
        let token = ok(to, "discovery pair-token").await;
        let add = format!("peers add {endpoint} --fingerprint {}", pin.trim());
        let added = command(from, add, Some(&token)).await;
        assert!(added.status.success(), "{}", stderr(&added));
    }
    let clients = |dir: &Path| {
        let auth = common::read_json(dir.join("discovery-auth.json"));
        auth["clients"].as_array().unwrap().len()
    };
    assert_eq!((clients(&a), clients(&b)), (1, 1));
    let unpaired = json_of(&a, "unpair node-b --json").await;
    assert_eq!(unpaired["reached"], true, "{unpaired}");
    assert_eq!(unpaired["access_revoked"], true, "{unpaired}");
    // B's credential for A is gone from A, and A's for B from B, which also
    // forgot A.
    assert_eq!((clients(&a), clients(&b)), (0, 0));
    let left = snapshot(&b, "list --all --json").await;
    assert!(left.peers.is_empty(), "B still lists A after unpair");
}
