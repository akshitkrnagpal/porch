use super::super::{client, pake};
use super::*;
type TlsStream = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;
/// A state directory, removed when dropped.
struct Temp(PathBuf);
impl std::ops::Deref for Temp {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn temp() -> Temp {
    let path = std::env::temp_dir().join(format!("porch-discovery-server-{}", random().unwrap()));
    fs::create_dir_all(&path).unwrap();
    Temp(path)
}
/// The stored credentials, which must exist.
fn auth(dir: &Path) -> Auth {
    read(&dir.join(AUTH)).unwrap().unwrap()
}
fn paired(dir: &Path, token: &str) -> bool {
    token.len() == 64 && (load_auth(dir).unwrap().clients.iter()).any(|v| equal(v, &digest(token)))
}
fn pairing_open(dir: &Path) -> bool {
    open_window(dir).is_some()
}
fn route(name: &str, target: &str) -> Route {
    Route {
        name: name.into(),
        target: target.into(),
        pid: None,
    }
}
fn write_json(dir: &Path, name: &str, value: &impl Serialize) {
    write(dir, name, &serde_json::to_vec(value).unwrap()).unwrap();
}
fn write_routes(dir: &Path, routes: Vec<Route>) {
    let data = State {
        routes,
        ..Default::default()
    };
    write_json(dir, "state.json", &data);
}
/// Add a route to the stored state.
fn add_route(dir: &Path, route: Route) {
    let mut data: State = read(&dir.join("state.json")).unwrap().unwrap();
    data.routes.push(route);
    write_json(dir, "state.json", &data);
}
/// Store an invitation that expires in a minute and return its token.
fn invite(dir: &Path) -> String {
    let token = random().unwrap();
    let mut auth = load_auth(dir).unwrap();
    auth.invitation = Some(Invitation {
        hash: digest(&token),
        expires: now() + 60,
    });
    save_auth(dir, &auth).unwrap();
    token
}
fn wrong_code(code: &str) -> &'static str {
    if code == "000000" {
        "111111"
    } else {
        "000000"
    }
}
#[test]
fn explicit_private_bind_only() {
    for value in [
        "0.0.0.0",
        "::",
        "8.8.8.8",
        "224.0.0.1",
        "example.com",
        "2001:4860:4860::8888",
    ] {
        assert!(validate_bind(value).is_err(), "{value}");
    }
    for value in [
        "127.0.0.2",
        "192.168.1.3",
        "10.0.0.2",
        "100.64.0.1",
        "::1",
        "fd7a:115c:a1e0::1",
    ] {
        assert!(validate_bind(value).is_ok(), "{value}");
    }
}
#[test]
fn invitations_expire_and_are_consumed_and_bearers_can_be_revoked() {
    let dir = temp();
    let token = random().unwrap();
    let invited = |expires| Auth {
        invitation: Some(Invitation {
            hash: digest(&token),
            expires,
        }),
        ..Default::default()
    };
    save_auth(&dir, &invited(now() + 60)).unwrap();
    assert!(enroll(&dir, "bad", None).unwrap().is_none());
    let bearer = enroll(&dir, &token, None).unwrap().unwrap();
    assert!(enroll(&dir, &token, None).unwrap().is_none());
    assert!(paired(&dir, &bearer));
    assert!(!paired(&dir, &token));
    save_auth(&dir, &invited(now() - 1)).unwrap();
    assert!(!paired(&dir, &bearer));
    assert!(enroll(&dir, &token, None).unwrap().is_none());
}
#[test]
fn catalog_keeps_identity_stable_and_reports_local_only_routes_without_leaking_targets() {
    let dir = temp();
    let m = machine(&dir).unwrap();
    assert_eq!(m.id, machine(&dir).unwrap().id);
    write_routes(&dir, vec![route("web", "127.0.0.1:9000")]);
    let local = catalog(&dir, m.clone(), false, true).unwrap();
    assert!(!local.apps[0].remote_access);
    let reason = local.apps[0].unavailable_reason.as_ref().unwrap();
    assert!(reason.contains("Local only"));
    let remote = catalog(&dir, m, true, true).unwrap();
    assert!(remote.apps[0].remote_access);
    assert_eq!(local.apps[0].id, remote.apps[0].id);
    // Only the apps can carry a route's target. The whole catalog also holds
    // a timestamp and hashed ids, where the digits "9000" turn up by chance.
    let apps = serde_json::to_string(&remote.apps).unwrap();
    assert!(!apps.contains("127.0.0.1"), "{apps}");
    assert!(!apps.contains(":9000"), "{apps}");
}
#[test]
fn private_routes_and_remote_targets_are_never_offered_to_peers() {
    let dir = temp();
    let m = machine(&dir).unwrap();
    let data = State {
        routes: vec![
            route("web", "http://127.0.0.1:9000"),
            route("secret", "http://127.0.0.1:9001"),
            route("router", "http://192.168.1.1"),
            route("metadata", "http://169.254.169.254"),
        ],
        private: ["secret".to_owned()].into_iter().collect(),
        ..Default::default()
    };
    write_json(&dir, "state.json", &data);
    let apps = catalog(&dir, m.clone(), true, true).unwrap().apps;
    let names: Vec<_> = apps.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["web", "router", "metadata"]);
    // The local catalog (tray, `porch open`) still lists the private app, but
    // never as remotely reachable.
    let local = catalog(&dir, m, true, false).unwrap().apps;
    let secret = local.iter().find(|a| a.name == "secret").unwrap();
    assert!(!secret.remote_access);
    let reason = secret.unavailable_reason.as_ref().unwrap();
    assert!(reason.contains("Private"));
    assert!(apps[0].remote_access);
    for app in &apps[1..] {
        assert!(!app.remote_access, "{}", app.name);
        let reason = app.unavailable_reason.as_ref().unwrap();
        assert!(reason.contains("on this machine"));
    }
}
#[test]
fn catalog_health_matches_porch_list() {
    let dir = temp();
    let m = machine(&dir).unwrap();
    let up = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let up_port = up.local_addr().unwrap().port();
    // Held, never listening: the health probe is refused and cannot reach a
    // parallel test's listener on a reused ephemeral port.
    let (_down, down_port) = crate::test_support::refused_port();
    let at = |port: u16| format!("http://127.0.0.1:{port}");
    write_routes(
        &dir,
        vec![route("web", &at(up_port)), route("db", &at(down_port))],
    );
    let apps = catalog(&dir, m, true, true).unwrap().apps;
    // A listening app is healthy, not "status unknown" in the menu.
    assert_eq!(apps[0].health, Health::Healthy);
    assert_eq!(apps[1].health, Health::Unreachable);
    drop(up);
}
#[test]
fn certificate_and_pin_persist() {
    let dir = temp();
    ensure_certificate(&dir, "127.0.0.1").unwrap();
    let a = cert_der(&dir).unwrap();
    ensure_certificate(&dir, "127.0.0.2").unwrap();
    assert_eq!(a, cert_der(&dir).unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let key = fs::metadata(dir.join("discovery-key.pem")).unwrap();
        assert_eq!(key.permissions().mode() & 0o777, 0o600);
    }
}

struct Fixture {
    dir: Temp,
    addr: SocketAddr,
    cert: rustls::pki_types::CertificateDer<'static>,
    task: tokio::task::JoinHandle<Result<()>>,
    app: tokio::task::JoinHandle<std::io::Result<()>>,
    machine: Machine,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
        self.app.abort();
    }
}
async fn fixture(label: &'static str) -> Fixture {
    use axum::{
        extract::ws::{Message, WebSocketUpgrade},
        response::IntoResponse,
        routing::{get, post},
    };
    let app_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app_listener.local_addr().unwrap();
    let hello = move |headers: axum::http::HeaderMap| async move {
        let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        let (host, auth) = (header("host").unwrap(), header("authorization"));
        format!("{label}|{host}|{}", auth.unwrap_or("none"))
    };
    let go = || async {
        let location = [("location", "http://api.internal:8080/login?next=1")];
        (axum::http::StatusCode::FOUND, location)
    };
    let upload = |body: axum::body::Body| async move {
        let bytes = axum::body::to_bytes(body, usize::MAX).await;
        bytes.map(|b| b.len().to_string()).unwrap_or_default()
    };
    let ws = |ws: WebSocketUpgrade| async move {
        ws.on_upgrade(|mut socket| async move {
            while let Some(Ok(Message::Text(text))) = socket.recv().await {
                let _ = socket.send(Message::Text(text)).await;
            }
        })
        .into_response()
    };
    let router = axum::Router::new()
        .route("/hello", get(hello))
        .route("/go", get(go))
        .route("/upload", post(upload))
        .route("/ws", get(ws));
    let app = tokio::spawn(async move { axum::serve(app_listener, router).await });
    let dir = temp();
    let machine = machine(&dir).unwrap();
    write_routes(&dir, vec![route("web", &format!("http://{app_addr}"))]);
    ensure_certificate(&dir, "127.0.0.1").unwrap();
    let cert = cert_der(&dir).unwrap().remove(0);
    let context = ContextState::new(&dir, machine.clone(), true, 64).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(connections(
        listener,
        acceptor(&dir).unwrap(),
        Arc::new(context),
        Arc::new(tokio::sync::Semaphore::new(64)),
        ConnectionLimits::default(),
    ));
    Fixture {
        dir,
        addr,
        cert,
        task,
        app,
        machine,
    }
}
async fn tls_connect(f: &Fixture, addr: SocketAddr, alpn: &[&[u8]]) -> std::io::Result<TlsStream> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(f.cert.clone()).unwrap();
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    let tcp = tokio::net::TcpStream::connect(addr).await?;
    let name = rustls::pki_types::ServerName::IpAddress(addr.ip().into());
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp);
    tokio::time::timeout(Duration::from_secs(3), tls)
        .await
        .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
}
async fn tls_to(f: &Fixture, addr: SocketAddr) -> std::io::Result<TlsStream> {
    tls_connect(f, addr, &[]).await
}
/// One HTTP/1.1 request on a new connection to the agent at `addr`.
async fn send_on(
    f: &Fixture,
    addr: SocketAddr,
    method: Method,
    path: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
    body: String,
) -> Response<Incoming> {
    let stream = tls_to(f, addr).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(connection);
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", addr.to_string());
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = request.body(Full::new(Bytes::from(body))).unwrap();
    sender.send_request(request).await.unwrap()
}
async fn collect(response: Response<Incoming>) -> (StatusCode, Bytes) {
    let status = response.status();
    (
        status,
        response.into_body().collect().await.unwrap().to_bytes(),
    )
}
async fn get_on(
    f: &Fixture,
    addr: SocketAddr,
    path: &str,
    token: Option<&str>,
    headers: &[(&str, &str)],
) -> (StatusCode, Bytes) {
    let response = send_on(f, addr, Method::GET, path, token, headers, String::new()).await;
    collect(response).await
}
async fn get(f: &Fixture, path: &str, token: Option<&str>) -> (StatusCode, Bytes) {
    get_on(f, f.addr, path, token, &[]).await
}
async fn post_on(f: &Fixture, addr: SocketAddr, path: &str, body: String) -> (StatusCode, Bytes) {
    collect(send_on(f, addr, Method::POST, path, None, &[], body).await).await
}
async fn post(f: &Fixture, path: &str, body: String) -> (StatusCode, Bytes) {
    post_on(f, f.addr, path, body).await
}
async fn peer_catalog(f: &Fixture, bearer: &str) -> Catalog {
    let (status, body) = get(f, "/v1/catalog", Some(bearer)).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_slice(&body).unwrap()
}
async fn pair(f: &Fixture) -> String {
    let invitation = invite(&f.dir);
    let body = serde_json::to_string(&PairRequest {
        token: invitation,
        machine: None,
    })
    .unwrap();
    let (status, response) = post(f, "/v1/pair", body.clone()).await;
    assert_eq!(status, StatusCode::OK);
    let pair: PairResponse = serde_json::from_slice(&response).unwrap();
    assert_eq!(pair.machine.id, f.machine.id);
    assert_eq!(post(f, "/v1/pair", body).await.0, StatusCode::UNAUTHORIZED);
    pair.token
}
#[tokio::test]
async fn real_tls_pair_auth_origin_limits_and_two_distinct_nodes_route_to_correct_app() {
    let a = fixture("machine-a").await;
    let b = fixture("machine-b").await;
    let (status, body) = get(&a, "/v1/catalog", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!String::from_utf8_lossy(&body).contains("web"));
    let origin = [("origin", "https://evil.example")];
    let response = send_on(
        &a,
        a.addr,
        Method::POST,
        "/v1/pair",
        None,
        &origin,
        "{}".into(),
    );
    assert_eq!(response.await.status(), StatusCode::FORBIDDEN);
    let (status, _) = post(&a, "/v1/pair", "X".repeat(2048)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let bearer_a = pair(&a).await;
    let bearer_b = pair(&b).await;
    let catalog_a = peer_catalog(&a, &bearer_a).await;
    let catalog_b = peer_catalog(&b, &bearer_b).await;
    assert_ne!(catalog_a.machine.id, catalog_b.machine.id);
    assert_ne!(catalog_a.apps[0].id, catalog_b.apps[0].id);
    for (fixture, catalog, bearer, label) in [
        (&a, &catalog_a, &bearer_a, "machine-a"),
        (&b, &catalog_b, &bearer_b, "machine-b"),
    ] {
        let path = format!("/v1/apps/{}/proxy/hello", catalog.apps[0].id);
        let (status, body) = get(fixture, &path, Some(bearer)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, format!("{label}|web.localhost:7462|none"));
    }
    let path = format!("/v1/apps/{}/proxy/hello", catalog_a.apps[0].id);
    assert_eq!(
        get(&b, &path, Some(&bearer_b)).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&a, "/v1/catalog", Some(&bearer_b)).await.0,
        StatusCode::UNAUTHORIZED
    );
}
/// Open a WebSocket to the fixture's `web` app through the agent at `addr`.
async fn websocket(
    f: &Fixture,
    addr: SocketAddr,
    bearer: &str,
) -> tokio_tungstenite::tungstenite::Result<tokio_tungstenite::WebSocketStream<TlsStream>> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let id = route_id(&f.machine, "web");
    let mut request = format!("wss://{addr}/v1/apps/{id}/proxy/ws")
        .into_client_request()
        .unwrap();
    let authorization = format!("Bearer {bearer}").parse().unwrap();
    request.headers_mut().insert("authorization", authorization);
    let stream = tls_to(f, addr).await.unwrap();
    Ok(tokio_tungstenite::client_async(request, stream).await?.0)
}
#[tokio::test]
async fn authenticated_remote_websocket_uses_registered_route() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let f = fixture("ws-machine").await;
    let bearer = pair(&f).await;
    let mut socket = websocket(&f, f.addr, &bearer).await.unwrap();
    let text = Message::Text("remote-echo".into());
    socket.send(text.clone()).await.unwrap();
    let message = tokio::time::timeout(Duration::from_secs(3), socket.next()).await;
    assert_eq!(message.unwrap().unwrap().unwrap(), text);
}

fn joiner(name: &str) -> Machine {
    Machine {
        id: format!("{name}-id"),
        name: name.into(),
    }
}
fn progress(dir: &Path, id: &str) -> String {
    let p = pairing_progress_in(dir, id).unwrap();
    match (p.state, p.peer) {
        (PairState::Waiting, _) => "waiting".into(),
        (PairState::Accepted, Some(peer)) => format!("accepted:{}", peer.name),
        (PairState::Paired, Some(peer)) => format!("paired:{}", peer.name),
        (state, _) => format!(
            "{}:{}",
            serde_json::to_value(state).unwrap().as_str().unwrap(),
            p.reason.unwrap_or_default()
        ),
    }
}
/// What the key exchange does with a joiner's `code`: a wrong one fails the
/// key confirmation (counted), a right one enrolls through `code_accepted`.
enum Tried {
    Accepted(String),
    Wrong,
    Closed,
    Full,
}
fn try_code(dir: &Path, code: &str, peer: &Machine) -> Tried {
    let Some(w) = load_auth(dir).unwrap().pairing else {
        return Tried::Closed;
    };
    if open_window(dir).is_some() && pake::password(&w.salt, code) != w.hash {
        code_failed(dir, &w.salt).unwrap();
        return Tried::Wrong;
    }
    match code_accepted(dir, &w.salt, peer, true).unwrap() {
        CodeOutcome::Accepted(b) => Tried::Accepted(b),
        CodeOutcome::Closed => Tried::Closed,
        CodeOutcome::Full => Tried::Full,
    }
}
fn try_laptop(dir: &Path, code: &str) -> Tried {
    try_code(dir, code, &joiner("laptop"))
}
fn accepted(dir: &Path, code: &str) -> String {
    let Tried::Accepted(bearer) = try_laptop(dir, code) else {
        panic!("correct code rejected")
    };
    bearer
}
fn open(dir: &Path) -> PairingCode {
    open_pairing_in(dir, PAIR_CODE_LIFETIME).unwrap()
}
#[test]
fn pairing_code_is_single_use_and_labels_the_new_credential() {
    let dir = temp();
    let opened = open(&dir);
    assert_eq!(opened.code.len(), 6);
    assert!(opened.code.bytes().all(|b| b.is_ascii_digit()));
    assert!(pairing_open(&dir));
    assert_eq!(progress(&dir, &opened.id), "waiting");
    let raw = fs::read_to_string(dir.join(AUTH)).unwrap();
    let quoted = format!("\"{}\"", opened.code);
    assert!(!raw.contains(&quoted), "code stored in clear");
    let bearer = accepted(&dir, &opened.code);
    assert!(paired(&dir, &bearer));
    // Accepted is not paired: the joiner has not proved it stored anything.
    assert_eq!(progress(&dir, &opened.id), "accepted:laptop");
    assert!(!pairing_open(&dir));
    assert!(!authorize(&dir, &"f".repeat(64)).unwrap());
    assert_eq!(progress(&dir, &opened.id), "accepted:laptop");
    assert!(authorize(&dir, &bearer).unwrap());
    assert_eq!(progress(&dir, &opened.id), "paired:laptop");
    assert!(matches!(try_laptop(&dir, &opened.code), Tried::Closed));
    // Re-pairing the same machine replaces its old credential.
    let again = open(&dir);
    let Tried::Accepted(second) = try_laptop(&dir, &again.code) else {
        panic!("re-pair rejected")
    };
    assert!(!paired(&dir, &bearer));
    assert!(paired(&dir, &second));
    revoke_where(&dir, |_, m| m == Some("laptop-id")).unwrap();
    assert!(!paired(&dir, &second));
}
#[test]
fn five_wrong_codes_close_the_window_even_for_the_right_code() {
    let dir = temp();
    let opened = open(&dir);
    let wrong = wrong_code(&opened.code);
    for attempt in 1..=PAIR_CODE_MAX_FAILURES {
        let tried = try_code(&dir, wrong, &joiner("attacker"));
        assert!(matches!(tried, Tried::Wrong), "attempt {attempt}");
        assert_eq!(pairing_open(&dir), attempt < PAIR_CODE_MAX_FAILURES);
    }
    assert!(matches!(try_laptop(&dir, &opened.code), Tried::Closed));
    assert_eq!(progress(&dir, &opened.id), "cancelled:too_many_failures");
    assert!(auth(&dir).clients.is_empty());
}
#[test]
fn expired_code_is_refused() {
    let dir = temp();
    let config = ServerConfig {
        bind: "127.0.0.1".into(),
        port: DEFAULT_PORT,
        advertise: false,
        share_apps: false,
    };
    write_json(&dir, CONFIG, &config);
    let opened = open_pairing_in(&dir, 0).unwrap();
    assert!(!pairing_open(&dir));
    assert!(matches!(try_laptop(&dir, &opened.code), Tried::Closed));
    assert_eq!(progress(&dir, &opened.id), "expired:");
    assert!(
        !read::<ServerConfig>(&dir.join(CONFIG))
            .unwrap()
            .unwrap()
            .share_apps
    );
}
#[test]
fn replacing_and_cancelling_codes_are_reported_and_idempotent() {
    let dir = temp();
    let first = open(&dir);
    let second = open(&dir);
    assert_eq!(progress(&dir, &first.id), "replaced:");
    assert_eq!(progress(&dir, &second.id), "waiting");
    let cancelled = close_pairing_in(&dir, &second.id).unwrap();
    assert_eq!(cancelled.state, PairState::Cancelled);
    assert_eq!(cancelled.reason.as_deref(), Some("user"));
    assert!(!pairing_open(&dir));
    // Cancelling again, or an unknown ID, changes nothing.
    assert_eq!(close_pairing_in(&dir, &second.id).unwrap(), cancelled);
    let unknown = close_pairing_in(&dir, "unknown").unwrap();
    assert_eq!(unknown.state, PairState::Replaced);
    // Cancelling a code that already paired keeps the pairing.
    let third = open(&dir);
    let bearer = accepted(&dir, &third.code);
    let closed = close_pairing_in(&dir, &third.id).unwrap();
    assert_eq!(closed.state, PairState::Accepted);
    assert!(paired(&dir, &bearer));
}
#[test]
fn results_written_by_older_agents_still_read() {
    let dir = temp();
    let legacy = |paired: Option<&str>, error: Option<&str>| {
        let auth = serde_json::json!({
            "clients": [], "pairing_result": {"id": "old", "paired": paired, "error": error}
        });
        fs::write(dir.join(AUTH), auth.to_string()).unwrap();
        progress(&dir, "old")
    };
    assert_eq!(legacy(Some("laptop"), None), "paired:laptop");
    assert_eq!(
        legacy(None, Some("too many wrong pairing codes; …")),
        "cancelled:too_many_failures"
    );
    assert_eq!(legacy(None, Some("pairing code expired")), "expired:");
}
#[test]
fn a_full_host_cancels_the_code_without_enrolling() {
    let dir = temp();
    let mut full = Auth::default();
    for i in 0..MAX_CLIENTS {
        full.clients.push(digest(&format!("client-{i}")));
    }
    fs::write(dir.join(AUTH), serde_json::to_vec(&full).unwrap()).unwrap();
    let opened = open(&dir);
    assert!(matches!(try_laptop(&dir, &opened.code), Tried::Full));
    assert_eq!(progress(&dir, &opened.id), "cancelled:host_full");
    assert_eq!(auth(&dir).clients.len(), MAX_CLIENTS);
    // Storing the joiner can also fail after acceptance; that takes it back.
    fs::write(dir.join(AUTH), b"{}").unwrap();
    let opened = open(&dir);
    let bearer = accepted(&dir, &opened.code);
    reject_accepted(&dir, &bearer, "host_full").unwrap();
    assert!(!paired(&dir, &bearer));
    assert_eq!(progress(&dir, &opened.id), "cancelled:host_full");
}
fn window(dir: &Path) -> PairingWindow {
    auth(dir).pairing.unwrap()
}
#[test]
fn a_proof_for_an_old_window_does_not_open_a_new_one() {
    let dir = temp();
    let first = open(&dir);
    let old = window(&dir);
    let message = "the public salt is not the private window id";
    assert_ne!(old.salt, first.id, "{message}");
    assert_eq!(old.hash, pake::password(&old.salt, &first.code));
    open(&dir);
    let outcome = code_accepted(&dir, &old.salt, &joiner("laptop"), true).unwrap();
    assert!(matches!(outcome, CodeOutcome::Closed));
    code_failed(&dir, &old.salt).unwrap();
    assert_eq!(window(&dir).failures, 0);
    assert!(pairing_open(&dir));
}
#[test]
fn windows_from_the_old_protocol_are_closed() {
    let dir = temp();
    open(&dir);
    let mut auth = auth(&dir);
    auth.pairing.as_mut().unwrap().salt = String::new();
    save_auth(&dir, &auth).unwrap();
    assert!(!pairing_open(&dir));
}

/// A joiner (honest or not) driving the three-step exchange over real TLS.
struct Exchange {
    session: String,
    key: pake::Key,
    host_msg: String,
}
fn start_body(salt: String, msg: String) -> String {
    let pairing = PAIRING_VERSION;
    serde_json::to_string(&PairStart { pairing, salt, msg }).unwrap()
}
async fn start(f: &Fixture, code: &str) -> (StatusCode, Option<Exchange>) {
    let salt = load_auth(&f.dir).unwrap().pairing.map(|w| w.salt);
    let salt = salt.unwrap_or_default();
    let (state, msg) = pake::joiner_start(&pake::password(&salt, code));
    let (status, body) = post(f, "/v1/pair-code/start", start_body(salt, msg)).await;
    if status != StatusCode::OK {
        return (status, None);
    }
    let started: PairStarted = serde_json::from_slice(&body).unwrap();
    let exchange = Exchange {
        session: started.session,
        key: pake::joiner_finish(state, &started.msg).unwrap(),
        host_msg: started.msg,
    };
    (status, Some(exchange))
}
/// Start an exchange with the right code, which must be answered.
async fn started(f: &Fixture, code: &str) -> Exchange {
    start(f, code).await.1.unwrap()
}
async fn confirm(f: &Fixture, x: &Exchange, pin: &[u8; 32]) -> (StatusCode, Bytes) {
    let body = serde_json::to_string(&PairConfirm {
        session: x.session.clone(),
        confirm: x.key.joiner_confirm(pin),
    });
    post(f, "/v1/pair-code/confirm", body.unwrap()).await
}
const JOINER_ENDPOINT: &str = "https://127.0.0.1:7463/";
fn finish_body(x: &Exchange, token: &str, mac: Option<String>) -> String {
    let machine = joiner("laptop");
    let fingerprint = "ab".repeat(32);
    serde_json::to_string(&PairFinish {
        session: x.session.clone(),
        mac: mac.unwrap_or_else(|| {
            x.key
                .joiner_payload(&machine, JOINER_ENDPOINT, &fingerprint, token)
        }),
        machine,
        endpoint: JOINER_ENDPOINT.into(),
        fingerprint,
        token: token.into(),
    })
    .unwrap()
}
async fn finish(f: &Fixture, x: &Exchange, mac: Option<String>) -> (StatusCode, Bytes) {
    let body = finish_body(x, &"c".repeat(64), mac);
    post(f, "/v1/pair-code/finish", body).await
}
fn host_pin(f: &Fixture) -> [u8; 32] {
    client::normalize_pin(&fingerprint_in(&f.dir).unwrap()).unwrap()
}
fn error_code(body: &Bytes) -> String {
    let error: PairCodeError = serde_json::from_slice(body).unwrap();
    error.error.code
}
fn no_clients(f: &Fixture) -> bool {
    load_auth(&f.dir).unwrap().clients.is_empty()
}

#[tokio::test]
async fn real_tls_code_exchange_is_mutual_single_use_and_stores_joiner() {
    let f = fixture("host").await;
    let status = |body: Bytes| serde_json::from_slice::<PairingStatus>(&body).unwrap();
    let (code, body) = get(&f, "/v1/pairing", None).await;
    assert_eq!(code, StatusCode::OK);
    let closed = status(body);
    assert!(!closed.open && closed.salt.is_none());
    assert_eq!(closed.pairing, PAIRING_VERSION);
    let opened = open(&f.dir);
    let shown = status(get(&f, "/v1/pairing", None).await.1);
    assert!(shown.open);
    assert_eq!(shown.salt.as_deref(), Some(window(&f.dir).salt.as_str()));
    let pin = host_pin(&f);

    let (code, x) = start(&f, &opened.code).await;
    assert_eq!(code, StatusCode::OK);
    let x = x.unwrap();
    // Only a hex group element crosses the wire (a substring check for the
    // code would fail by chance on random hex).
    assert_eq!(x.host_msg.len(), 66, "{}", x.host_msg);
    assert!(x.host_msg.bytes().all(|b| b.is_ascii_hexdigit()));
    // Credentials cannot skip the joiner's proof.
    let (code, _) = finish(&f, &x, None).await;
    assert_eq!(code, StatusCode::GONE, "finish before confirm");
    let (code, x) = start(&f, &opened.code).await;
    assert_eq!(code, StatusCode::OK);
    let x = x.unwrap();
    let (code, body) = confirm(&f, &x, &pin).await;
    assert_eq!(code, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(progress(&f.dir, &opened.id), "waiting");
    let confirmed: PairConfirmed = serde_json::from_slice(&body).unwrap();
    let proved = x.key.check_host_confirm(&pin, &confirmed.confirm);
    assert!(proved, "host proves the code");
    let message = "nothing enrolled before the joiner's credentials arrive";
    assert!(no_clients(&f), "{message}");
    let (code, body) = finish(&f, &x, None).await;
    assert_eq!(code, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let response: PairFinished = serde_json::from_slice(&body).unwrap();
    assert_eq!(response.machine.id, f.machine.id);
    // Accepted is not paired until the joiner's first authenticated request.
    assert_eq!(progress(&f.dir, &opened.id), "accepted:laptop");
    let (machine, token) = (&response.machine, &response.token);
    assert!(x.key.check_host_payload(machine, token, &response.mac));
    assert_eq!(get(&f, "/v1/catalog", Some(token)).await.0, StatusCode::OK);
    // Mutual: the host stored the joiner with the credentials it supplied.
    let stored = client::peers_in(&f.dir).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].machine.name, "laptop");
    assert_eq!(stored[0].token, "c".repeat(64));
    assert_eq!(stored[0].slug, "laptop");
    assert_eq!(progress(&f.dir, &opened.id), "paired:laptop");
    // Single use: the session and the window are gone.
    let (code, _) = finish(&f, &x, None).await;
    assert_eq!(code, StatusCode::GONE, "session replay");
    let (code, _) = start(&f, &opened.code).await;
    assert_eq!(code, StatusCode::GONE, "code is single-use");
    let body = start_body("x".repeat(64), "00".repeat(33));
    let (code, body) = post(&f, "/v1/pair-code/start", body).await;
    assert_eq!(code, StatusCode::GONE);
    assert_eq!(error_code(&body), "not_waiting");
}

#[tokio::test]
async fn real_tls_wrong_code_interceptor_and_tampering_never_release_credentials() {
    let f = fixture("host").await;
    let opened = open(&f.dir);
    let wrong = wrong_code(&opened.code);
    let pin = host_pin(&f);
    // The version 1 endpoint is refused without reading the code or the window.
    let body = format!(
        r#"{{"version":1,"code":"{}","host_fingerprint":"{}","machine":{{"id":"x","name":"x"}},"endpoint":"https://127.0.0.1:1/","fingerprint":"{}","token":"{}"}}"#,
        opened.code,
        hex(&pin),
        "ab".repeat(32),
        "c".repeat(64)
    );
    let (code, body) = post(&f, "/v1/pair-code", body).await;
    assert_eq!(code, StatusCode::UPGRADE_REQUIRED);
    assert_eq!(error_code(&body), "protocol");
    assert_eq!(window(&f.dir).failures, 0);

    // Wrong code: the host answers the exchange but never proves anything and
    // counts the failure.
    let x = started(&f, wrong).await;
    let (code, body) = confirm(&f, &x, &pin).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);
    assert_eq!(error_code(&body), "wrong_code");
    assert_eq!(window(&f.dir).failures, 1);
    assert_eq!(finish(&f, &x, None).await.0, StatusCode::GONE);

    // Right code, but bound to another certificate (a relaying TLS interceptor).
    let x = started(&f, &opened.code).await;
    let (code, _) = confirm(&f, &x, &[0u8; 32]).await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);
    assert_eq!(window(&f.dir).failures, 2);

    // A replayed confirmation ends the session.
    let x = started(&f, &opened.code).await;
    assert_eq!(confirm(&f, &x, &pin).await.0, StatusCode::OK);
    assert_eq!(confirm(&f, &x, &pin).await.0, StatusCode::GONE);
    assert_eq!(finish(&f, &x, None).await.0, StatusCode::GONE);
    // A tampered payload (here: a MAC from another key) is refused without
    // enrolling anyone.
    let x = started(&f, &opened.code).await;
    assert_eq!(confirm(&f, &x, &pin).await.0, StatusCode::OK);
    let other = started(&f, &opened.code).await;
    let forged = other.key.joiner_payload(
        &joiner("laptop"),
        JOINER_ENDPOINT,
        &"ab".repeat(32),
        &"c".repeat(64),
    );
    let (code, _) = finish(&f, &x, Some(forged)).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert!(no_clients(&f));
    assert!(client::peers_in(&f.dir).unwrap().is_empty());
    assert!(pairing_open(&f.dir));

    // Three more failures close the window for everyone (5 in total).
    for _ in 0..3 {
        let x = started(&f, wrong).await;
        assert_eq!(confirm(&f, &x, &pin).await.0, StatusCode::UNAUTHORIZED);
    }
    assert!(!pairing_open(&f.dir));
    assert_eq!(progress(&f.dir, &opened.id), "cancelled:too_many_failures");
    let body = start_body(String::new(), "00".repeat(33));
    let (code, _) = post(&f, "/v1/pair-code/start", body).await;
    assert!(
        code == StatusCode::GONE || code == StatusCode::TOO_MANY_REQUESTS,
        "{code}"
    );
    assert!(no_clients(&f));
}

#[tokio::test]
async fn real_tls_pairing_is_rate_limited_per_source() {
    let f = fixture("host").await;
    open(&f.dir);
    let mut limited = false;
    for _ in 0..12 {
        let body = start_body(window(&f.dir).salt, "00".repeat(33));
        let (code, body) = post(&f, "/v1/pair-code/start", body).await;
        if code == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(error_code(&body), "rate_limited");
            limited = true;
        }
    }
    assert!(limited);
}

#[tokio::test]
async fn real_tls_window_changes_mid_exchange_and_racing_finishes_enroll_at_most_once() {
    let f = fixture("host").await;
    let pin = host_pin(&f);
    // Replaced between start and confirm: the old code's proof opens nothing.
    let first = open(&f.dir);
    let x = started(&f, &first.code).await;
    let second = open(&f.dir);
    assert_eq!(confirm(&f, &x, &pin).await.0, StatusCode::GONE);
    let failures = window(&f.dir).failures;
    assert_eq!(failures, 0, "a stale proof is not a wrong guess");
    // Expired between confirm and finish: no credential is issued.
    let x = started(&f, &second.code).await;
    assert_eq!(confirm(&f, &x, &pin).await.0, StatusCode::OK);
    let mut expired = auth(&f.dir);
    expired.pairing.as_mut().unwrap().expires = now() - 1;
    save_auth(&f.dir, &expired).unwrap();
    assert_eq!(finish(&f, &x, None).await.0, StatusCode::GONE);
    assert!(no_clients(&f));
    assert!(progress(&f.dir, &second.id).contains("expired"));
    // Two confirmed exchanges racing to finish: exactly one enrolls.
    let third = open(&f.dir);
    let a = started(&f, &third.code).await;
    let b = started(&f, &third.code).await;
    assert_eq!(confirm(&f, &a, &pin).await.0, StatusCode::OK);
    assert_eq!(confirm(&f, &b, &pin).await.0, StatusCode::OK);
    let (ra, rb) = tokio::join!(finish(&f, &a, None), finish(&f, &b, None));
    let mut codes = [ra.0, rb.0];
    codes.sort();
    assert_eq!(codes, [StatusCode::OK, StatusCode::GONE]);
    assert_eq!(auth(&f.dir).clients.len(), 1);
}

#[tokio::test]
async fn paired_access_honors_an_aliases_upstream_settings() {
    let a = fixture("machine-a").await;
    let mut data: State = read(&a.dir.join("state.json")).unwrap().unwrap();
    data.upstreams.insert(
        "web".into(),
        crate::state::Upstream {
            tls: false,
            authority: Some("api.internal:8080".into()),
            insecure: false,
        },
    );
    write_json(&a.dir, "state.json", &data);
    let bearer = pair(&a).await;
    let id = peer_catalog(&a, &bearer).await.apps[0].id.clone();
    // The backend sees the alias's own Host, as it does through the local proxy.
    let (status, body) = get(&a, &format!("/v1/apps/{id}/proxy/hello"), Some(&bearer)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "machine-a|api.internal:8080|none");
    // Its redirects to itself come back as the app's Porch URL.
    let path = format!("/v1/apps/{id}/proxy/go");
    let response = send_on(
        &a,
        a.addr,
        Method::GET,
        &path,
        Some(&bearer),
        &[],
        String::new(),
    );
    let response = response.await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers()["location"],
        "http://web.localhost:7462/login?next=1"
    );
}

/// Per-request checks read state files through a cache keyed on each file's
/// version, so revoking a credential, turning sharing off and registering an
/// app all apply to the very next request.
#[tokio::test]
async fn cached_state_still_applies_revocation_sharing_and_new_apps_at_once() {
    let f = fixture("machine-cache").await;
    let bearer = pair(&f).await;
    let first = peer_catalog(&f, &bearer).await;
    assert_eq!(first.apps.len(), 1);
    // A newly registered app is listed at once, not after the reuse window.
    add_route(&f.dir, route("api", "127.0.0.1:9"));
    assert_eq!(peer_catalog(&f, &bearer).await.apps.len(), 2);
    let path = format!("/v1/apps/{}/proxy/hello", first.apps[0].id);
    let relayed = || async { get(&f, &path, Some(&bearer)).await.0 };
    assert_eq!(relayed().await, StatusCode::OK);
    // Sharing off: refused on the next request.
    let config = ServerConfig {
        bind: "127.0.0.1".into(),
        port: 7463,
        advertise: false,
        share_apps: false,
    };
    write_json(&f.dir, CONFIG, &config);
    assert_eq!(relayed().await, StatusCode::FORBIDDEN);
    fs::remove_file(f.dir.join(CONFIG)).unwrap();
    assert_eq!(relayed().await, StatusCode::OK);
    // Revocation: refused on the next request.
    revoke_where(&f.dir, |_, _| true).unwrap();
    assert_eq!(
        get(&f, "/v1/catalog", Some(&bearer)).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(relayed().await, StatusCode::UNAUTHORIZED);
}

/// Oversized uploads get a clear 413, and a route that points off this
/// machine is refused as unshared rather than failing as a server error.
#[tokio::test]
async fn relay_limits_answer_with_clear_statuses() {
    let f = fixture("machine-limits").await;
    add_route(&f.dir, route("lan", "http://10.0.0.5:8080"));
    let bearer = pair(&f).await;
    let web = route_id(&f.machine, "web");
    let lan = route_id(&f.machine, "lan");
    let path = format!("/v1/apps/{web}/proxy/upload");
    let upload = send_on(
        &f,
        f.addr,
        Method::POST,
        &path,
        Some(&bearer),
        &[],
        "x".repeat(1024 * 1024),
    );
    let (status, body) = collect(upload.await).await;
    assert_eq!((status, &body[..]), (StatusCode::OK, &b"1048576"[..]));
    // Oversized uploads, declared and streamed, over HTTP/2 as the relay
    // sends them: the agent answers before reading the rest, and HTTP/2
    // delivers that answer however the platform treats the unread data.
    let stream = tls_connect(&f, f.addr, &[b"h2"]).await.unwrap();
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
            .await
            .unwrap();
    tokio::spawn(connection);
    let chunk = Bytes::from(vec![b'x'; 1024 * 1024]);
    for declared in [true, false] {
        let chunk = chunk.clone();
        let chunks = futures_util::stream::iter(
            (0..17).map(move |_| Ok::<_, Infallible>(hyper::body::Frame::data(chunk.clone()))),
        );
        let mut request = Request::post(format!("https://{}{path}", f.addr))
            .header("authorization", format!("Bearer {bearer}"));
        if declared {
            request = request.header("content-length", (17 * 1024 * 1024).to_string());
        }
        sender.ready().await.unwrap();
        let request = request.body(http_body_util::StreamBody::new(chunks));
        let response = sender.send_request(request.unwrap()).await.unwrap();
        let status = response.status();
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{declared}");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("16 MB"));
    }
    let (status, _) = get(&f, &format!("/v1/apps/{lan}/proxy/"), Some(&bearer)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[test]
fn token_enrollment_records_the_machine_so_unpair_can_revoke_it() {
    let dir = temp();
    let enroll_as = |machine| enroll(&dir, &invite(&dir), machine).unwrap().unwrap();
    let laptop = enroll_as(Some("laptop-id"));
    let mini = enroll_as(Some("mini-id"));
    let revoked = |revoked, unidentified| Revoked {
        revoked,
        unidentified,
    };
    assert_eq!(revoke_machine_in(&dir, "laptop-id").unwrap(), revoked(1, 0));
    assert!(!paired(&dir, &laptop));
    assert!(paired(&dir, &mini));
    // An older client sent no machine: unpair can't tell whose it is and says so.
    let legacy = enroll_as(None);
    let pending = mint_client_in(&dir, PENDING_LABEL).unwrap();
    assert_eq!(revoke_machine_in(&dir, "laptop-id").unwrap(), revoked(0, 2));
    assert!(paired(&dir, &legacy) && paired(&dir, &pending));
}

#[tokio::test]
async fn token_enrollment_over_tls_labels_and_validates_the_machine() {
    let f = fixture("host").await;
    let enroll_as = |machine: Option<Machine>| {
        let token = invite(&f.dir);
        serde_json::to_string(&PairRequest { token, machine }).unwrap()
    };
    let evil = Machine {
        id: "ok-id".into(),
        name: "evil\u{202E}".into(),
    };
    for bad in [f.machine.clone(), joiner("-x"), evil] {
        let (status, _) = post(&f, "/v1/pair", enroll_as(Some(bad))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(no_clients(&f), "invalid machine spent the token");
    }
    let (status, body) = post(&f, "/v1/pair", enroll_as(Some(joiner("laptop")))).await;
    assert_eq!(status, StatusCode::OK);
    let bearer = serde_json::from_slice::<PairResponse>(&body).unwrap().token;
    let label = auth(&f.dir).labels.get(&digest(&bearer)).cloned();
    assert_eq!(label.unwrap(), "laptop-id");
    // A 0.5.x client's request (no machine) still enrolls, unlabelled.
    let body = enroll_as(None);
    assert!(!body.contains("machine"));
    assert_eq!(post(&f, "/v1/pair", body).await.0, StatusCode::OK);
}

fn context_for(f: &Fixture) -> Arc<ContextState> {
    Arc::new(ContextState::new(&f.dir, f.machine.clone(), true, MAX_TUNNELS).unwrap())
}
/// A second agent on the fixture's state, with its own limits and context.
async fn serve_with(
    f: &Fixture,
    context: Arc<ContextState>,
    slots: usize,
    limits: ConnectionLimits,
) -> (SocketAddr, tokio::task::JoinHandle<Result<()>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(connections(
        listener,
        acceptor(&f.dir).unwrap(),
        context,
        Arc::new(tokio::sync::Semaphore::new(slots)),
        limits,
    ));
    (addr, task)
}
async fn closed_by_server(stream: &mut TlsStream) -> bool {
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 64];
    matches!(
        tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf)).await,
        Ok(Ok(0) | Err(_))
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unauthenticated_devices_cannot_take_every_connection() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let f = fixture("host").await;
    let bearer = pair(&f).await;
    let limits = ConnectionLimits {
        per_source: 16,
        untrusted: 3,
        per_untrusted_source: 2,
        idle: Duration::from_millis(300),
        lifetime: Duration::from_secs(30),
    };
    let (addr, task) = serve_with(&f, context_for(&f), 4, limits).await;
    // An unknown source gets a few connections, not every slot.
    let mut idle = vec![
        tls_to(&f, addr).await.unwrap(),
        tls_to(&f, addr).await.unwrap(),
    ];
    let third = tls_to(&f, addr).await;
    assert!(third.is_err(), "third untrusted connection");
    // Connections that never authenticate are closed once idle.
    for stream in &mut idle {
        assert!(closed_by_server(stream).await, "idle connection kept open");
    }
    drop(idle);
    tokio::time::sleep(Duration::from_millis(100)).await;
    // An authenticated request trusts its source from then on.
    let (status, _) = get_on(&f, addr, "/v1/catalog", Some(&bearer), &[]).await;
    assert_eq!(status, StatusCode::OK);
    let held: Vec<_> = futures_util::future::join_all((0..3).map(|_| tls_to(&f, addr))).await;
    let headroom = held.iter().all(|s| s.is_ok());
    assert!(headroom, "a trusted source has headroom");
    drop(held);
    tokio::time::sleep(Duration::from_millis(100)).await;
    // WebSockets give their connection slot back when they upgrade, so more
    // of them than there are slots leave room for catalog requests.
    let mut sockets = Vec::new();
    for i in 0..6 {
        let socket = websocket(&f, addr, &bearer).await;
        let mut socket = socket.unwrap_or_else(|e| panic!("websocket {i}: {e}"));
        socket.send(Message::Text("hi".into())).await.unwrap();
        assert!(socket.next().await.unwrap().is_ok());
        sockets.push(socket);
    }
    let (status, _) = get_on(&f, addr, "/v1/catalog", Some(&bearer), &[]).await;
    assert_eq!(status, StatusCode::OK);
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_machine_cannot_take_over_a_paired_machines_identity() {
    let f = fixture("host").await;
    let pin = host_pin(&f);
    // laptop-id is paired with certificate 11…, and holds a credential here.
    let original = Peer {
        machine: joiner("laptop"),
        endpoint: "https://127.0.0.1:7464/".into(),
        fingerprint: "11".repeat(32),
        token: "d".repeat(64),
        sources: vec![Source::Explicit],
        last_seen: 0,
        slug: String::new(),
    };
    client::upsert_peer_in(&f.dir, original.clone()).unwrap();
    let laptop_bearer = mint_client_in(&f.dir, "laptop-id").unwrap();
    // Someone who knows the code claims laptop-id with another certificate.
    let opened = open(&f.dir);
    let x = started(&f, &opened.code).await;
    assert_eq!(confirm(&f, &x, &pin).await.0, StatusCode::OK);
    let (code, body) = finish(&f, &x, None).await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(error_code(&body), "already_paired");
    assert_eq!(progress(&f.dir, &opened.id), "cancelled:already_paired");
    let stored = client::peers_in(&f.dir).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].fingerprint, original.fingerprint);
    assert_eq!(stored[0].endpoint, original.endpoint);
    assert!(paired(&f.dir, &laptop_bearer), "laptop lost access");
    // The real laptop (same certificate) pairs again and replaces its credential.
    let mut cleared = auth(&f.dir);
    cleared.pairing_result = None;
    save_auth(&f.dir, &cleared).unwrap();
    let mut same = original.clone();
    same.fingerprint = "ab".repeat(32);
    client::remove_peer_in(&f.dir, "laptop-id").unwrap();
    client::upsert_peer_in(&f.dir, same).unwrap();
    let opened = open(&f.dir);
    let x = started(&f, &opened.code).await;
    assert_eq!(confirm(&f, &x, &pin).await.0, StatusCode::OK);
    assert_eq!(finish(&f, &x, None).await.0, StatusCode::OK);
    let replaced = !paired(&f.dir, &laptop_bearer);
    assert!(replaced, "old credential replaced");
}

/// A key exchange the host holds for window `w`, started with `code`.
fn session(
    w: &PairingWindow,
    code: &str,
    source: IpAddr,
    started: Instant,
) -> (PairSession, pake::Key) {
    let (state, msg) = pake::joiner_start(&pake::password(&w.salt, code));
    let (host_msg, key) = pake::host_respond(&w.hash, &msg).unwrap();
    let joiner_key = pake::joiner_finish(state, &host_msg).unwrap();
    let session = PairSession {
        salt: w.salt.clone(),
        key,
        confirmed: false,
        started,
        source,
    };
    (session, joiner_key)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_confirmations_test_no_more_than_five_codes() {
    let f = fixture("host").await;
    let context = context_for(&f);
    // Every connection here comes from 127.0.0.1; let them all in.
    let limits = ConnectionLimits {
        per_untrusted_source: 64,
        ..ConnectionLimits::default()
    };
    let (addr, task) = serve_with(&f, context.clone(), 64, limits).await;
    let opened = open(&f.dir);
    let w = window(&f.dir);
    let pin = host_pin(&f);
    // Sixteen exchanges, as if from sixteen addresses, all with wrong codes.
    let mut confirms = Vec::new();
    for i in 0..MAX_PAIR_SESSIONS {
        let wrong = (opened.code.parse::<u32>().unwrap() + 1 + i as u32) % 1_000_000;
        let source = IpAddr::from([10, 0, 0, i as u8]);
        let (session, joiner_key) = session(&w, &format!("{wrong:06}"), source, Instant::now());
        let id = random().unwrap();
        context.sessions().live.insert(id.clone(), session);
        let confirm = PairConfirm {
            session: id,
            confirm: joiner_key.joiner_confirm(&pin),
        };
        confirms.push(serde_json::to_string(&confirm).unwrap());
    }
    let post = |body| async { post_on(&f, addr, "/v1/pair-code/confirm", body).await.0 };
    let statuses = futures_util::future::join_all(confirms.into_iter().map(post)).await;
    let tested = statuses
        .iter()
        .filter(|s| **s == StatusCode::UNAUTHORIZED)
        .count();
    assert_eq!(tested, PAIR_CODE_MAX_FAILURES as usize, "{statuses:?}");
    assert_eq!(progress(&f.dir, &opened.id), "cancelled:too_many_failures");
    assert_eq!(context.sessions().checking, 0);
    task.abort();
}

#[tokio::test]
async fn abandoned_exchanges_cannot_fill_the_session_table() {
    let f = fixture("host").await;
    let context = context_for(&f);
    let (addr, task) = serve_with(&f, context.clone(), 64, ConnectionLimits::default()).await;
    let opened = open(&f.dir);
    let w = window(&f.dir);
    let begin = || async {
        let (_, msg) = pake::joiner_start(&pake::password(&w.salt, &opened.code));
        let body = start_body(w.salt.clone(), msg);
        let (status, body) = post_on(&f, addr, "/v1/pair-code/start", body).await;
        assert_eq!(status, StatusCode::OK);
        serde_json::from_slice::<PairStarted>(&body)
            .unwrap()
            .session
    };
    // One address keeps only its newest exchanges.
    let first = begin().await;
    let second = begin().await;
    let third = begin().await;
    {
        let all = context.sessions();
        assert!(!all.live.contains_key(&first));
        assert!(all.live.contains_key(&second) && all.live.contains_key(&third));
    }
    // A table full of other addresses' abandoned exchanges gives way to the oldest.
    {
        let mut all = context.sessions();
        all.live.clear();
        for i in 0..MAX_PAIR_SESSIONS {
            let started = Instant::now() - Duration::from_secs(1) + Duration::from_millis(i as u64);
            let source = IpAddr::from([10, 0, 1, i as u8]);
            all.live
                .insert(format!("old{i}"), session(&w, "x", source, started).0);
        }
    }
    let fresh = begin().await;
    let all = context.sessions();
    assert!(all.live.contains_key(&fresh));
    assert!(!all.live.contains_key("old0"));
    assert_eq!(all.live.len(), MAX_PAIR_SESSIONS);
    drop(all);
    task.abort();
}

#[tokio::test]
async fn the_rate_limiter_survives_many_sources_and_a_poisoned_lock() {
    let f = fixture("host").await;
    let context = context_for(&f);
    {
        let mut all = context.attempts.lock().unwrap();
        for i in 0..MAX_ATTEMPT_SOURCES as u32 {
            all.insert(
                IpAddr::from((0x0a00_0000 + i).to_be_bytes()),
                VecDeque::from([Instant::now()]),
            );
        }
    }
    // Every slot taken by other addresses doesn't lock out a new one.
    assert!(context.allow_attempt(IpAddr::from([192, 168, 1, 20])));
    assert!(context.attempts.lock().unwrap().len() <= MAX_ATTEMPT_SOURCES);
    // Nor does a panic while the limiter was held.
    let attempts = context.attempts.clone();
    let _ = std::thread::spawn(move || {
        let _held = attempts.lock().unwrap();
        panic!("poison the limiter");
    })
    .join();
    assert!(context.attempts.is_poisoned());
    assert!(context.allow_attempt(IpAddr::from([192, 168, 1, 21])));
}

#[tokio::test]
async fn relayed_requests_carry_only_forwarding_headers_the_agent_set() {
    let app = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = app.local_addr().unwrap();
    let router = axum::Router::new().fallback(|headers: axum::http::HeaderMap| async move {
        let mut seen: Vec<String> = headers
            .iter()
            .filter(|(k, _)| k.as_str() != "host" && k.as_str() != "user-agent")
            .map(|(k, v)| format!("{k}={}", v.to_str().unwrap()))
            .collect();
        seen.sort();
        seen.join("\n")
    });
    let app_task = tokio::spawn(async move { axum::serve(app, router).await });
    let f = fixture("host").await;
    write_routes(&f.dir, vec![route("echo", &format!("http://{app_addr}"))]);
    let bearer = pair(&f).await;
    let path = format!("/v1/apps/{}/proxy/", route_id(&f.machine, "echo"));
    let seen = |headers: Vec<(&'static str, &'static str)>| {
        let (f, path, bearer) = (&f, &path, &bearer);
        async move {
            let (status, body) = get_on(f, f.addr, path, Some(bearer), &headers).await;
            assert_eq!(status, StatusCode::OK);
            String::from_utf8(body.to_vec()).unwrap()
        }
    };
    let spoofed = [
        ("x-forwarded-for", "203.0.113.9"),
        ("x-forwarded-host", "admin.example"),
        ("x-forwarded-port", "8443"),
        ("x-forwarded-prefix", "/admin"),
        ("forwarded", "for=203.0.113.9;proto=https"),
        ("x-real-ip", "203.0.113.9"),
        ("x-client-ip", "203.0.113.9"),
        ("true-client-ip", "203.0.113.9"),
        ("x-original-url", "/admin"),
        ("x-rewrite-url", "/admin"),
        ("x-custom", "kept"),
    ];
    assert_eq!(
        seen(spoofed.to_vec()).await,
        [
            "x-custom=kept",
            "x-forwarded-for=127.0.0.1",
            "x-forwarded-host=echo.localhost:7462",
            "x-forwarded-port=7462",
            "x-forwarded-proto=http",
        ]
        .join("\n")
    );
    // What the paired machine's own proxy saw comes through its internal headers.
    let seen = seen(vec![
        ("x-porch-app-host", "echo.mini.localhost"),
        ("x-porch-app-proto", "https"),
        ("x-forwarded-host", "admin.example"),
    ])
    .await;
    let host = seen.contains("x-forwarded-host=echo.mini.localhost\n");
    assert!(host, "{seen}");
    assert!(seen.contains("x-forwarded-port=443\n"), "{seen}");
    assert!(seen.contains("x-forwarded-proto=https"), "{seen}");
    app_task.abort();
}

#[cfg(unix)]
#[test]
fn locking_writes_the_format_marker_only_once() {
    use std::os::unix::fs::MetadataExt;
    let dir = temp();
    drop(lock(&dir).unwrap());
    let marker = dir.join("discovery-format");
    let before = fs::metadata(&marker).unwrap().ino();
    let id = machine(&dir).unwrap();
    drop(lock(&dir).unwrap());
    let after = fs::metadata(&marker).unwrap().ino();
    assert_eq!(after, before, "marker rewritten");
    assert_eq!(machine(&dir).unwrap(), id);
    fs::write(&marker, b"0\n").unwrap();
    drop(lock(&dir).unwrap());
    assert_eq!(fs::read(&marker).unwrap(), FORMAT_MARKER);
}
