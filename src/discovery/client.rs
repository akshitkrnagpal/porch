//! Authenticated peer browsing, enrollment and loopback browser transports.
//!
//! Discovery records are untrusted hints. They never confer trust and are never
//! used to fetch an app URL. Only explicitly pinned peers can be queried or relayed.
mod assets;
use super::types::*;
use anyhow::{bail, Context, Result};
use axum::body::Body;
use futures_util::{stream, StreamExt};
use hyper::{body::Incoming, header, Request, Response, StatusCode};
use hyper_util::{
    client::legacy::Client,
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    convert::Infallible,
    fs,
    io::Write,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncReadExt;
use url::Url;

const PEERS_FILE: &str = "discovery-peers.json";
const CACHE_FILE: &str = "discovery-candidates.json";
const MAX_PEERS: usize = 128;
const MAX_CANDIDATES: usize = 256;
const CANDIDATE_TTL: u64 = 90;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(4);

type Tls = hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>;
type TlsStream = hyper_rustls::MaybeHttpsStream<TokioIo<tokio::net::TcpStream>>;
type PinnedClient = Client<Dialer, Body>;
const H2_LANES: usize = 6;
struct Lane {
    client: PinnedClient,
    active: AtomicUsize,
}
struct InFlight<'a>(&'a AtomicUsize);
impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Independent TCP congestion windows help bursts on high-latency links.
/// Each lane multiplexes requests over one lazily opened HTTP/2 connection.
/// WebSocket upgrades need HTTP/1.1 and use their own connections, as do all
/// requests to agents from before HTTP/2.
#[derive(Clone)]
pub(super) struct RelayClient {
    assets: assets::Store,
    h2: Arc<[Lane; H2_LANES]>,
    h1: PinnedClient,
    upgrades: PinnedClient,
    /// Learns which protocol the agent speaks, once, before the first request.
    probe: Dialer,
    probing: Arc<tokio::sync::Mutex<()>>,
    link: Arc<Mutex<Link>>,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Protocol {
    H2,
    H1,
}
/// An agent that answered over HTTP/1.1 is asked again after this long, in
/// case it was updated.
const H1_RECHECK: Duration = Duration::from_secs(300);
/// After a failed dial, further dials fail at once for this long, so a burst
/// against an unreachable machine does not wait out a timeout per request.
const DIAL_BACKOFF: Duration = Duration::from_secs(1);
/// TCP connect plus TLS handshake.
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
#[derive(Default)]
struct Link {
    protocol: Option<(Protocol, Instant)>,
    parked: VecDeque<(String, Protocol, Instant, TlsStream)>,
    generation: u64,
    warming: Option<(String, Instant)>,
    last_burst: Option<(String, Instant)>,
    pending: VecDeque<(usize, tokio::sync::oneshot::Receiver<TlsStream>)>,
    /// The last failed dial: when, to which address, and why.
    failed: Option<(Instant, String, String)>,
}
impl Link {
    fn protocol(&self) -> Option<Protocol> {
        match self.protocol {
            Some((Protocol::H1, at)) if at.elapsed() >= H1_RECHECK => None,
            Some((p, _)) => Some(p),
            None => None,
        }
    }
}
fn lock_link(link: &Mutex<Link>) -> std::sync::MutexGuard<'_, Link> {
    link.lock().unwrap_or_else(|e| e.into_inner())
}
/// The connector behind every relay client. HTTP/2 clients dial one
/// connection at a time (hyper-util's lock for `http2_only`), which only works
/// once the agent is known to speak HTTP/2; `RelayClient::client` learns that
/// with one dial whose connection the first request then uses.
#[derive(Clone)]
pub(super) struct Dialer {
    tls: Tls,
    /// The protocol this dialer's client speaks; `None` for the probe.
    speaks: Option<Protocol>,
    link: Arc<Mutex<Link>>,
}
type BoxError = Box<dyn std::error::Error + Send + Sync>;
impl tower_service::Service<hyper::Uri> for Dialer {
    type Response = TlsStream;
    type Error = BoxError;
    type Future = Pin<Box<dyn std::future::Future<Output = Result<TlsStream, BoxError>> + Send>>;
    fn poll_ready(&mut self, _: &mut task::Context<'_>) -> task::Poll<Result<(), BoxError>> {
        task::Poll::Ready(Ok(()))
    }
    fn call(&mut self, uri: hyper::Uri) -> Self::Future {
        use hyper_util::client::legacy::connect::Connection;
        let authority = uri.authority().map(|a| a.to_string()).unwrap_or_default();
        {
            let mut link = lock_link(&self.link);
            link.parked
                .retain(|(_, _, at, _)| at.elapsed() < DIAL_TIMEOUT);
            if let Some(i) = link
                .parked
                .iter()
                .position(|(a, p, _, _)| *a == authority && Some(*p) == self.speaks)
            {
                let (.., stream) = link.parked.remove(i).unwrap();
                return Box::pin(async move { Ok(stream) });
            }
            // A burst can race the background handshakes. Claim one instead
            // of opening another connection against the agent's slot limit.
            if self.speaks == Some(Protocol::H2)
                && link.warming.as_ref().is_some_and(|(a, _)| *a == authority)
            {
                if let Some((_, rx)) = link.pending.pop_front() {
                    let mut retry = self.clone();
                    return Box::pin(async move {
                        match rx.await {
                            Ok(s) => Ok(s),
                            Err(_) => retry.call(uri).await,
                        }
                    });
                }
            }
            if let Some((at, to, error)) = &link.failed {
                // Per address: a refresh still tries a machine's other ones.
                if at.elapsed() < DIAL_BACKOFF && *to == authority {
                    let error = error.clone();
                    return Box::pin(async move { Err(error.into()) });
                }
            }
        }
        let (mut tls, speaks, link) = (self.tls.clone(), self.speaks, self.link.clone());
        Box::pin(async move {
            let dialed = tokio::time::timeout(DIAL_TIMEOUT, tls.call(uri)).await;
            let dialed = dialed.unwrap_or_else(|_| Err("connection timed out".into()));
            let mut link = lock_link(&link);
            let stream = dialed.map_err(|e| {
                link.failed = Some((Instant::now(), authority.clone(), e.to_string()));
                e.to_string()
            })?;
            link.failed.take_if(|(_, to, _)| *to == authority);
            let got = if stream.connected().is_negotiated_h2() {
                Protocol::H2
            } else {
                Protocol::H1
            };
            // The probe publishes its result together with the parked stream.
            if speaks == Some(Protocol::H2) {
                link.protocol = Some((got, Instant::now()));
            }
            if speaks == Some(Protocol::H2) && got != Protocol::H2 {
                return Err("the paired machine's agent no longer offers HTTP/2".into());
            }
            Ok(stream)
        })
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Candidate URLs cannot trigger DNS lookups, redirects or access to public hosts.
/// Loopback permits explicit isolated two-node setups and SSH-forwarded agents.
pub fn validate_endpoint(value: &str) -> Result<Url> {
    let u = Url::parse(value).context("peer endpoint must be an HTTPS literal-IP URL")?;
    if u.scheme() != "https"
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || u.path() != "/"
        || u.port_or_known_default() == Some(0)
    {
        bail!("peer endpoint must be https://PRIVATE-IP:PORT with no path or credentials");
    }
    let ip = match u.host() {
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip),
        _ => bail!("peer endpoint must use a literal private LAN, tailnet or loopback address"),
    };
    if !allowed_ip(ip) {
        bail!("peer endpoint address is outside private LAN/tailnet/loopback ranges");
    }
    Ok(u)
}
pub(super) fn allowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_private() || ip.is_loopback() || ip.is_link_local() || is_tailnet_v4(ip)
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.octets()[0] & 0xfe == 0xfc,
    }
}
/// Tailscale's IPv4 range, 100.64.0.0/10.
fn is_tailnet_v4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}
pub(super) fn endpoint(ip: IpAddr, port: u16) -> Option<String> {
    if !allowed_ip(ip) || port == 0 {
        return None;
    }
    Some(format!("https://{}/", SocketAddr::new(ip, port)))
}
pub(super) fn normalize_pin(pin: &str) -> Result<[u8; 32]> {
    let p: String = pin.chars().filter(|c| *c != ':').collect();
    if p.len() != 64 || !p.bytes().all(|c| c.is_ascii_hexdigit()) {
        bail!("certificate fingerprint must contain 64 SHA-256 hex digits");
    }
    let mut bytes = [0; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&p[i * 2..i * 2 + 2], 16)?;
    }
    Ok(bytes)
}
pub(super) fn hex_pin(pin: &[u8; 32]) -> String {
    super::server::hex(pin)
}

/// Checks the server certificate against `pin`. Without a pin it accepts any
/// certificate but records it: only for the unauthenticated pairing probe,
/// after which the code is sent over a connection pinned to that record.
#[derive(Debug)]
pub(super) struct CertCheck {
    pin: Option<[u8; 32]>,
    pub(super) seen: Mutex<Option<[u8; 32]>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}
impl ServerCertVerifier for CertCheck {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let actual: [u8; 32] = Sha256::digest(cert.as_ref()).into();
        if self.pin.is_some_and(|pin| pin != actual) {
            return Err(rustls::Error::General("Porch peer certificate fingerprint changed; enroll explicitly after verifying the new fingerprint".into()));
        }
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(actual);
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        let algorithms = &self.provider.signature_verification_algorithms;
        algorithms.supported_schemes()
    }
}
/// A TLS client config whose certificates a `CertCheck` for `pin` verifies.
pub(super) fn tls_check(pin: Option<[u8; 32]>) -> Result<(rustls::ClientConfig, Arc<CertCheck>)> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let check = Arc::new(CertCheck {
        pin,
        seen: Default::default(),
        provider: provider.clone(),
    });
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(check.clone())
        .with_no_client_auth();
    Ok((config, check))
}
pub(super) fn tls_config(pin: &str) -> Result<rustls::ClientConfig> {
    Ok(tls_check(Some(normalize_pin(pin)?))?.0)
}
/// HTTPS only, no proxy, no redirects.
pub(super) fn https_client(
    tls: rustls::ClientConfig,
    timeout: Duration,
) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(timeout)
        .build()?)
}
pub(super) fn http_client(pin: &str) -> Result<reqwest::Client> {
    https_client(tls_config(pin)?, REQUEST_TIMEOUT)
}
fn rejected(status: StatusCode) -> Result<()> {
    if !status.is_success() {
        bail!(
            "peer rejected request (HTTP {}); check enrollment and token",
            status.as_u16()
        );
    }
    Ok(())
}
pub(super) async fn bounded_json<T: DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    rejected(response.status())?;
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BODY as u64)
    {
        bail!("peer response exceeds protocol size limit");
    }
    let mut data = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.context("reading peer response")?;
        if data.len() + chunk.len() > MAX_BODY {
            bail!("peer response exceeds protocol size limit");
        }
        data.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&data).context("invalid peer protocol response")
}
/// Machine and app IDs. They never start with `-`, so a tool passing one as a
/// command-line argument can't have it read as an option.
fn valid_id(id: &str) -> bool {
    id_chars(id, 1..=128) && !id.starts_with('-')
}
/// `text` is ASCII letters, digits, `-` and `_`, with a length in `len`.
fn id_chars(text: &str, len: std::ops::RangeInclusive<usize>) -> bool {
    len.contains(&text.len())
        && text
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}
/// An enrollment bearer token.
pub(super) fn valid_token(token: &str) -> bool {
    id_chars(token, 32..=512)
}
/// Invisible formatting characters: bidirectional overrides and isolates
/// (which can make a name read differently from what it is), zero-width
/// characters and other Unicode format controls.
pub(super) fn is_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}
/// Text a peer supplies that Porch prints: no control characters (terminal
/// escape sequences) and no invisible formatting characters.
pub(super) fn printable(text: &str, max: usize) -> bool {
    text.len() <= max && !text.chars().any(|c| c.is_control() || is_format_char(c))
}
/// The rules a stored peer was accepted under. Identities from paired machines
/// are checked more strictly as they arrive (`validate_machine`).
fn validate_stored_machine(machine: &Machine) -> Result<()> {
    if !id_chars(&machine.id, 1..=128)
        || machine.name.is_empty()
        || machine.name.len() > 256
        || machine.name.chars().any(char::is_control)
    {
        bail!("invalid peer machine identity");
    }
    Ok(())
}
pub(super) fn validate_machine(machine: &Machine) -> Result<()> {
    if !valid_id(&machine.id) || machine.name.is_empty() || !printable(&machine.name, 256) {
        bail!("invalid peer machine identity");
    }
    Ok(())
}
fn validate_catalog(catalog: &Catalog, expected_id: &str) -> Result<()> {
    validate_machine(&catalog.machine)?;
    if catalog.version != PROTOCOL_VERSION
        || catalog.machine.id != expected_id
        || catalog.apps.len() > 1024
    {
        bail!("peer catalog version or machine identity mismatch");
    }
    let mut ids = HashSet::new();
    for app in &catalog.apps {
        if !valid_id(&app.id)
            || !ids.insert(&app.id)
            || app.name.is_empty()
            || !printable(&app.name, 512)
        {
            bail!("invalid or duplicate peer app identity");
        }
        if app
            .unavailable_reason
            .as_deref()
            .is_some_and(|r| !printable(r, 512))
        {
            bail!("invalid app status in peer catalog");
        }
        let u = Url::parse(&app.local_url).context("invalid app URL in peer catalog")?;
        if !matches!(u.scheme(), "http" | "https")
            || u.host().is_none()
            || !u.username().is_empty()
            || u.password().is_some()
            || app.local_url.len() > 4096
        {
            bail!("invalid app URL in peer catalog");
        }
    }
    Ok(())
}
fn read_json<T: DeserializeOwned + Default>(file: &str) -> Result<T> {
    read_json_in(&crate::state::dir(), file)
}
fn read_json_in<T: DeserializeOwned + Default>(dir: &Path, file: &str) -> Result<T> {
    match fs::read(dir.join(file)) {
        Ok(bytes) if bytes.len() <= MAX_BODY => {
            serde_json::from_slice(&bytes).with_context(|| format!("invalid {file}"))
        }
        Ok(_) => bail!("{file} exceeds size limit"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}
/// A short hostname label for a machine name: `Akshits-Mac-mini.local` -> `akshits-mac-mini`.
pub fn slug(name: &str) -> String {
    let base = name.split('.').next().unwrap_or(name);
    let mut out = String::new();
    for c in base.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(40).collect();
    let out = out.trim_end_matches('-').to_owned();
    if out.is_empty() {
        "peer".into()
    } else {
        out
    }
}
/// Assign missing slugs in file (pairing) order. Existing slugs never change,
/// so URLs stay stable; a later machine with the same name becomes `name-2`.
fn assign_slugs(peers: &mut [Peer]) {
    for p in peers.iter_mut() {
        if p.slug.is_empty()
            || p.slug.len() > 63
            || !p
                .slug
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            p.slug.clear();
        }
    }
    let reserved: Vec<String> = peers
        .iter()
        .filter(|p| !p.slug.is_empty())
        .map(|p| p.slug.clone())
        .collect();
    let mut taken = HashSet::new();
    for p in peers.iter_mut() {
        if !p.slug.is_empty() && taken.insert(p.slug.clone()) {
            continue;
        }
        let base = slug(&p.machine.name);
        let mut candidate = base.clone();
        let mut n = 2;
        while taken.contains(&candidate) || reserved.contains(&candidate) {
            candidate = format!("{base}-{n}");
            n += 1;
        }
        taken.insert(candidate.clone());
        p.slug = candidate;
    }
}
pub fn peers() -> Result<Vec<Peer>> {
    peers_in(&crate::state::dir())
}
/// What identifies one version of a file: every write replaces the file
/// (a new inode), so a changed pairing never matches an older one.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct FileVersion {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    inode: (u64, u64),
}
pub(super) fn file_version(path: &Path) -> Option<FileVersion> {
    let m = fs::metadata(path).ok()?;
    Some(FileVersion {
        len: m.len(),
        modified: m.modified().ok(),
        #[cfg(unix)]
        inode: {
            use std::os::unix::fs::MetadataExt;
            (m.dev(), m.ino())
        },
    })
}
type PeersCache = (PathBuf, Option<FileVersion>, Arc<Vec<Peer>>);
/// Paired machines, read again only when the peers file changes. The proxy
/// asks for every request without a local route, and the gateway for every
/// relayed one; pairing, unpairing and re-pairing show up on the next request.
pub(super) fn shared_peers() -> Result<Arc<Vec<Peer>>> {
    shared_peers_in(crate::state::dir())
}
pub(super) fn shared_peers_in(dir: PathBuf) -> Result<Arc<Vec<Peer>>> {
    static CACHE: Mutex<Option<PeersCache>> = Mutex::new(None);
    let version = file_version(&dir.join(PEERS_FILE));
    if let Some((d, v, peers)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if *d == dir && *v == version {
            return Ok(peers.clone());
        }
    }
    let peers = Arc::new(peers_in(&dir)?);
    // Store under the version read before the file: a write in between makes
    // the next call read again rather than keep a stale copy.
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((dir, version, peers.clone()));
    Ok(peers)
}
/// The canonical spelling of a validated endpoint (`https://IP:PORT/`), which
/// request URLs are built from.
fn normalize_endpoint(endpoint: &str) -> Result<String> {
    Ok(validate_endpoint(endpoint)?.to_string())
}
pub(super) fn peers_in(dir: &Path) -> Result<Vec<Peer>> {
    let mut peers: Vec<Peer> = read_json_in(dir, PEERS_FILE)?;
    assign_slugs(&mut peers);
    if peers.len() > MAX_PEERS {
        bail!("too many enrolled peers");
    }
    for p in &mut peers {
        p.endpoint = normalize_endpoint(&p.endpoint)?;
        normalize_pin(&p.fingerprint)?;
        // Stored by an earlier version under its rules; refusing it now would
        // make every peer command fail.
        validate_stored_machine(&p.machine)?;
        if !valid_token(&p.token) {
            bail!("invalid enrolled peer token");
        }
    }
    Ok(peers)
}
fn update_peers(f: impl FnOnce(&mut Vec<Peer>) -> Result<()>) -> Result<()> {
    crate::state::load()?;
    update_peers_in(&crate::state::dir(), f)
}
fn update_peers_in(dir: &Path, f: impl FnOnce(&mut Vec<Peer>) -> Result<()>) -> Result<()> {
    use fs2::FileExt;
    fs::create_dir_all(dir)?;
    let lock = super::lock_file(&dir.join("discovery-peers.lock"))?;
    lock.lock_exclusive()?;
    let mut all = peers_in(dir)?;
    f(&mut all)?;
    if all.len() > MAX_PEERS {
        bail!("peer enrollment limit reached; remove an unused peer first");
    }
    assign_slugs(&mut all);
    super::server::write(dir, PEERS_FILE, &serde_json::to_vec_pretty(&all)?)
}
/// A machine claims the ID of a paired machine but presents another
/// certificate. Machine IDs are public (mDNS advertises them), so this is
/// either that machine reinstalled or another one impersonating it.
#[derive(Debug)]
pub struct IdentityConflict {
    pub existing: Machine,
}
impl std::fmt::Display for IdentityConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} ({}) is already paired with a different certificate. If it was reinstalled, run `porch unpair {}` first, then pair again; otherwise another machine is claiming its identity",
            self.existing.name, self.existing.id, self.existing.id
        )
    }
}
impl std::error::Error for IdentityConflict {}
/// The stored peer `id` is pinned to a certificate other than `fingerprint`.
pub(super) fn identity_conflict(
    all: &[Peer],
    id: &str,
    fingerprint: &str,
) -> Option<IdentityConflict> {
    let old = all.iter().find(|p| p.machine.id == id)?;
    let same = normalize_pin(&old.fingerprint)
        .ok()
        .zip(normalize_pin(fingerprint).ok())
        .is_some_and(|(a, b)| a == b);
    (!same).then(|| IdentityConflict {
        existing: old.machine.clone(),
    })
}
/// Insert or replace a peer by machine ID, keeping an existing slug. A stored
/// peer is only replaced by the same machine (the same pinned certificate);
/// anything else is an `IdentityConflict`, so it can't take over its URL.
pub(super) fn upsert_peer_in(dir: &Path, mut peer: Peer) -> Result<Peer> {
    peer.endpoint = normalize_endpoint(&peer.endpoint)?;
    update_peers_in(dir, |all| {
        if let Some(conflict) = identity_conflict(all, &peer.machine.id, &peer.fingerprint) {
            return Err(conflict.into());
        }
        if let Some(old) = all.iter_mut().find(|p| p.machine.id == peer.machine.id) {
            peer.slug = old.slug.clone();
            *old = peer.clone();
        } else {
            peer.slug = String::new();
            all.push(peer.clone());
        }
        Ok(())
    })?;
    peers_in(dir)?
        .into_iter()
        .rfind(|p| p.machine.id == peer.machine.id)
        .context("peer was not stored")
}
pub(super) fn remove_peer_in(dir: &Path, id: &str) -> Result<()> {
    update_peers_in(dir, |all| {
        all.retain(|p| p.machine.id != id);
        Ok(())
    })
}
/// Resolve a user-supplied machine reference: its ID, then its URL slug, then
/// its name. IDs and slugs never change once paired, so a paired machine that
/// renames itself can't take over another one's reference.
pub fn find_peer(reference: &str) -> Result<Peer> {
    find_peer_in(&peers()?, reference)
}
pub(super) fn find_peer_in(all: &[Peer], reference: &str) -> Result<Peer> {
    let wanted = reference.to_ascii_lowercase();
    let rules: [&dyn Fn(&Peer) -> bool; 3] = [
        &|p| p.machine.id == reference,
        &|p| p.slug == wanted,
        &|p| p.machine.name.eq_ignore_ascii_case(reference),
    ];
    for rule in rules {
        let matches: Vec<_> = all.iter().filter(|p| rule(p)).collect();
        match matches.as_slice() {
            [] => continue,
            [one] => return Ok((*one).clone()),
            _ => bail!(
                "{reference} matches several paired machines; use its ID from porch peers list"
            ),
        }
    }
    bail!("no paired machine named {reference}; see porch peers list")
}
pub fn remove_peer(id: &str) -> Result<()> {
    update_peers(|all| {
        let old = all.len();
        all.retain(|p| p.machine.id != id);
        if all.len() == old {
            bail!("peer is not enrolled");
        }
        Ok(())
    })
}
/// Both the fingerprint and the single-use pairing token must be transferred
/// through a channel the user already trusts. Discovery does not supply either.
pub async fn pair(endpoint: &str, fingerprint: &str, token: &str) -> Result<Peer> {
    let endpoint = validate_endpoint(endpoint)?.to_string();
    let pin = hex_pin(&normalize_pin(fingerprint)?);
    if !valid_token(token) {
        bail!("invalid pairing token");
    }
    let response = http_client(&pin)?
        .post(format!("{endpoint}v1/pair"))
        .json(&PairRequest {
            token: token.into(),
            machine: Some(super::server::identity()?),
        })
        .send()
        .await
        .context("pairing connection failed (verify address and certificate fingerprint)")?;
    let response: PairResponse = bounded_json(response).await?;
    if response.version != PROTOCOL_VERSION {
        bail!("unsupported peer protocol version");
    }
    validate_machine(&response.machine)?;
    if !valid_token(&response.token) {
        bail!("invalid enrollment response token");
    }
    if response.machine.id == super::server::identity()?.id {
        bail!("that machine claims to be this one; check the address and fingerprint");
    }
    let peer = Peer {
        machine: response.machine,
        endpoint,
        fingerprint: pin,
        token: response.token,
        sources: vec![Source::Explicit],
        last_seen: now(),
        slug: String::new(),
    };
    crate::state::load()?;
    let stored = upsert_peer_in(&crate::state::dir(), peer.clone());
    if stored.is_err() {
        // Not stored here: hand back the credential it just issued.
        let _ = tokio::time::timeout(Duration::from_secs(5), unpair_remote(&peer)).await;
    }
    stored
}
/// Ask a machine to revoke the credential `peer.token` and forget this one.
pub(super) async fn unpair_remote(peer: &Peer) -> Result<()> {
    http_client(&peer.fingerprint)?
        .post(format!("{}v1/unpair", peer.endpoint))
        .bearer_auth(&peer.token)
        .send()
        .await?
        .error_for_status()?;
    Ok(())
}
pub(super) async fn fetch_catalog(peer: &Peer, endpoint: &str) -> Result<Catalog> {
    if let Some(shared) = super::gateway::fetch_shared(peer, endpoint).await {
        return shared;
    }
    let endpoint = validate_endpoint(endpoint)?;
    let response = http_client(&peer.fingerprint)?
        .get(endpoint.join("v1/catalog")?)
        .bearer_auth(&peer.token)
        .send()
        .await
        .context("peer is unreachable or its pinned certificate does not match")?;
    let catalog: Catalog = bounded_json(response).await?;
    validate_catalog(&catalog, &peer.machine.id)?;
    Ok(catalog)
}

/// The catalog over the relay's pooled connection: no TLS handshake when the
/// relay is already connected, and the connection it opens serves the page next.
pub(super) async fn relay_catalog(peer: &Peer, client: &RelayClient) -> Result<Catalog> {
    use http_body_util::BodyExt;
    let uri: hyper::Uri = validate_endpoint(&peer.endpoint)?
        .join("v1/catalog")?
        .as_str()
        .parse()?;
    let request = Request::get(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", peer.token))
        .body(Body::empty())?;
    let fetch = async {
        let response = client
            .send(request)
            .await
            .context("peer is unreachable or its pinned certificate does not match")?;
        rejected(response.status())?;
        let body = http_body_util::Limited::new(response.into_body(), MAX_BODY)
            .collect()
            .await
            .map_err(|e| anyhow::anyhow!("reading peer response: {e}"))?
            .to_bytes();
        let catalog: Catalog =
            serde_json::from_slice(&body).context("invalid peer protocol response")?;
        validate_catalog(&catalog, &peer.machine.id)?;
        Ok(catalog)
    };
    tokio::time::timeout(REQUEST_TIMEOUT, fetch)
        .await
        .context("peer catalog request timed out")?
}

/// Discovery hints are unauthenticated, so one device can't fill the cache:
/// each advertised address and each claimed machine ID is limited to a few
/// entries, and a paired machine's hints displace others when it is full.
const MAX_ENTRIES_PER_ADDRESS: usize = 4;
const MAX_ENTRIES_PER_MACHINE: usize = 2;
#[derive(Default, Serialize, Deserialize)]
struct CandidateCache {
    entries: BTreeMap<String, Vec<Candidate>>,
    /// IDs of paired machines, whose hints are kept first.
    #[serde(skip)]
    preferred: HashSet<String>,
}
pub(super) fn endpoint_ip(endpoint: &str) -> Option<IpAddr> {
    match Url::parse(endpoint).ok()?.host()? {
        url::Host::Ipv4(ip) => Some(ip.into()),
        url::Host::Ipv6(ip) => Some(ip.into()),
        url::Host::Domain(_) => None,
    }
}
fn entry_seen(all: &[Candidate]) -> u64 {
    all.iter().map(|c| c.last_seen).max().unwrap_or_default()
}
impl CandidateCache {
    fn preferring(mut self, ids: impl IntoIterator<Item = String>) -> Self {
        self.preferred = ids.into_iter().collect();
        self
    }
    fn is_preferred(&self, all: &[Candidate]) -> bool {
        all.iter().any(|c| {
            c.machine_id
                .as_ref()
                .is_some_and(|id| self.preferred.contains(id))
        })
    }
    /// The least recently seen entry other than `key`, among those `eligible`.
    fn oldest(&self, key: &str, eligible: impl Fn(&[Candidate]) -> bool) -> Option<String> {
        self.entries
            .iter()
            .filter(|(k, all)| k.as_str() != key && eligible(all))
            .min_by_key(|(_, all)| entry_seen(all))
            .map(|(k, _)| k.clone())
    }
    fn expire(&mut self, timestamp: u64) {
        self.entries.retain(|_, all| {
            all.retain(|c| {
                timestamp.saturating_sub(c.last_seen) <= CANDIDATE_TTL
                    && validate_endpoint(&c.endpoint).is_ok()
            });
            !all.is_empty()
        });
    }
    fn insert(&mut self, key: String, mut candidates: Vec<Candidate>) {
        candidates.truncate(8);
        // An address already claimed by several other entries is not taken again.
        candidates.retain(|c| {
            let Some(ip) = endpoint_ip(&c.endpoint) else {
                return false;
            };
            let same = |o: &Candidate| endpoint_ip(&o.endpoint) == Some(ip);
            self.entries
                .iter()
                .filter(|(k, all)| **k != key && all.iter().any(same))
                .count()
                < MAX_ENTRIES_PER_ADDRESS
        });
        if candidates.is_empty() {
            return;
        }
        // One machine ID keeps only its most recently seen entries.
        if let Some(id) = candidates.iter().find_map(|c| c.machine_id.clone()) {
            let same = |all: &[Candidate]| all.iter().any(|c| c.machine_id.as_ref() == Some(&id));
            while self
                .entries
                .iter()
                .filter(|(k, all)| **k != key && same(all))
                .count()
                >= MAX_ENTRIES_PER_MACHINE
            {
                let Some(victim) = self.oldest(&key, same) else {
                    break;
                };
                self.entries.remove(&victim);
            }
        }
        if self.entries.len() >= MAX_CANDIDATES && !self.entries.contains_key(&key) {
            // Full: a paired machine's hint displaces the oldest other hint;
            // any other hint displaces only one seen before it.
            let victim = if self.is_preferred(&candidates) {
                self.oldest(&key, |all| !self.is_preferred(all))
            } else {
                let seen = entry_seen(&candidates);
                self.oldest(&key, |all| {
                    !self.is_preferred(all) && entry_seen(all) < seen
                })
            };
            match victim {
                Some(victim) => {
                    self.entries.remove(&victim);
                }
                None => return,
            }
        }
        self.entries.insert(key, candidates);
    }
    fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }
    fn all(&self) -> Vec<Candidate> {
        // Return Tailscale/explicit/preferred entries first so an unauthenticated
        // mDNS flood can never crowd out Tailscale or already-paired machines.
        let (first, rest): (Vec<_>, Vec<_>) = self
            .entries
            .iter()
            .partition(|(key, all)| key.starts_with("tailscale:") || self.is_preferred(all));
        let all = first.into_iter().chain(rest).flat_map(|(_, all)| all);
        all.take(MAX_CANDIDATES).cloned().collect()
    }
}
fn browse_lan(mut cache: CandidateCache) -> Result<CandidateCache> {
    use mdns_sd::{ServiceDaemon, ServiceEvent};
    let daemon = ServiceDaemon::new().context("mDNS browsing unavailable")?;
    let events = daemon.browse(SERVICE_TYPE)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let Ok(event) = events.recv_timeout(remaining) else {
            break;
        };
        match event {
            ServiceEvent::ServiceResolved(info) => {
                if info
                    .get_property_val_str("version")
                    .or_else(|| info.get_property_val_str("v"))
                    != Some("1")
                {
                    continue;
                }
                let Some(id) = info.get_property_val_str("id").filter(|id| valid_id(id)) else {
                    continue;
                };
                let candidates = info
                    .get_addresses()
                    .iter()
                    .filter_map(|ip| endpoint(ip.to_ip_addr(), info.get_port()))
                    .map(|endpoint| Candidate {
                        machine_id: Some(id.into()),
                        name: format!("Porch {}", &id[..id.len().min(12)]),
                        endpoint,
                        source: Source::Lan,
                        last_seen: now(),
                        node: None,
                    })
                    .collect();
                cache.insert(info.get_fullname().into(), candidates);
            }
            ServiceEvent::ServiceRemoved(_, name) => cache.remove(&name),
            _ => {}
        }
    }
    let _ = daemon.stop_browse(SERVICE_TYPE);
    let _ = daemon.shutdown();
    cache.expire(now());
    Ok(cache)
}
/// Parse only online, non-self Tailscale addresses. MagicDNS and mDNS are never
/// assumed to traverse the tailnet. An agent still needs explicit enrollment.
pub fn tailscale_candidates(bytes: &[u8], timestamp: u64) -> Result<Vec<Candidate>> {
    use serde_json::Value;
    if bytes.len() > MAX_BODY {
        bail!("Tailscale status exceeds size limit");
    }
    let root: Value = serde_json::from_slice(bytes).context("invalid Tailscale status JSON")?;
    let text = |v: &Value, key: &str| v.get(key).and_then(|v| v.as_str()).map(str::to_owned);
    if text(&root, "BackendState").is_some_and(|s| s != "Running") {
        return Ok(vec![]);
    }
    let own = root.get("Self").unwrap_or(&Value::Null);
    let (own_id, own_key) = (text(own, "ID"), text(own, "PublicKey"));
    let mut out = Vec::new();
    let peers = root.get("Peer").and_then(|v| v.as_object());
    for (key, p) in peers.into_iter().flatten().take(MAX_CANDIDATES) {
        let id = text(p, "ID");
        if p.get("Online").and_then(|v| v.as_bool()) != Some(true)
            || own_key.as_ref() == Some(key)
            || (own_id.is_some() && id == own_id)
        {
            continue;
        }
        let node = id.filter(|id| !id.is_empty() && id.len() <= 128);
        let node = node.unwrap_or_else(|| key.clone());
        let name = text(p, "HostName").unwrap_or_else(|| "Tailnet machine".into());
        if name.len() > 256 || name.chars().any(char::is_control) {
            continue;
        }
        let addresses = p.get("TailscaleIPs").and_then(|v| v.as_array());
        let ips = addresses.into_iter().flatten().take(8);
        let ips = ips.filter_map(|v| v.as_str()?.parse::<IpAddr>().ok());
        // Status data is untrusted input. Only Tailscale's assigned ranges.
        let tailnet = ips.filter(|ip| match ip {
            IpAddr::V4(v) => is_tailnet_v4(*v),
            IpAddr::V6(v) => v.octets()[..6] == [0xfd, 0x7a, 0x11, 0x5c, 0xa1, 0xe0],
        });
        out.extend(
            tailnet
                .filter_map(|ip| endpoint(ip, DEFAULT_PORT))
                .map(|endpoint| Candidate {
                    machine_id: None,
                    name: name.clone(),
                    endpoint,
                    source: Source::Tailscale,
                    last_seen: timestamp,
                    node: Some(node.clone()),
                }),
        );
    }
    out.truncate(MAX_CANDIDATES);
    Ok(out)
}
async fn tailscale_status() -> Result<Vec<Candidate>> {
    let mut command = tokio::process::Command::new("tailscale");
    command
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .context("Tailscale is unavailable; LAN and explicit peers still work")?;
    let mut stdout = child
        .stdout
        .take()
        .context("Tailscale stdout unavailable")?;
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        let mut bytes = Vec::new();
        (&mut stdout)
            .take(MAX_BODY as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > MAX_BODY {
            let _ = child.kill().await;
            bail!("Tailscale status output too large; LAN and explicit peers still work");
        }
        let status = child.wait().await?;
        if !status.success() {
            bail!("Tailscale status is unavailable; LAN and explicit peers still work");
        }
        tailscale_candidates(&bytes, now())
    })
    .await;
    result.context("Tailscale status timed out; LAN and explicit peers still work")?
}
pub(super) async fn collect_candidates(refresh: bool) -> Result<(Vec<Candidate>, Vec<String>)> {
    let paired = peers()
        .map(|all| all.into_iter().map(|p| p.machine.id).collect::<Vec<_>>())
        .unwrap_or_default();
    let mut cache = read_json::<CandidateCache>(CACHE_FILE)?.preferring(paired.clone());
    cache.expire(now());
    let mut warnings = Vec::new();
    if refresh {
        let (lan, tailnet) = tokio::join!(
            tokio::task::spawn_blocking(move || browse_lan(cache)),
            tailscale_status()
        );
        let lan = lan.map_err(|e| anyhow::anyhow!("mDNS browsing failed: {e}"));
        cache = lan.and_then(|lan| lan).unwrap_or_else(|e| {
            warnings.push(e.to_string());
            CandidateCache::default().preferring(paired)
        });
        cache
            .entries
            .retain(|key, _| !key.starts_with("tailscale:"));
        match tailnet {
            Ok(all) => {
                for c in all {
                    cache.insert(format!("tailscale:{}", c.endpoint), vec![c]);
                }
            }
            Err(e) => warnings.push(e.to_string()),
        }
        cache.expire(now());
        crate::state::atomic_write(CACHE_FILE, &serde_json::to_vec(&cache)?)?;
    }
    Ok((cache.all(), warnings))
}

pub async fn candidates() -> Result<Vec<Candidate>> {
    Ok(collect_candidates(true).await?.0)
}

/// Where to look for a paired machine: its stored address, then hints that
/// claim its ID (most recently seen first), then tailnet addresses.
fn peer_endpoints(peer: &Peer, candidates: &[Candidate]) -> Vec<(String, Source)> {
    let mut hints: Vec<&Candidate> = candidates
        .iter()
        // mDNS's claimed identity does not confer trust: TLS and catalog identity
        // must still match. Tailnet candidates are tried with the same pinned key.
        .filter(|c| {
            c.machine_id.as_ref() == Some(&peer.machine.id) || c.source == Source::Tailscale
        })
        .collect();
    hints.sort_by_key(|c| {
        (
            c.machine_id.as_ref() != Some(&peer.machine.id),
            std::cmp::Reverse(c.last_seen),
        )
    });
    let mut endpoints = vec![(peer.endpoint.clone(), Source::Explicit)];
    for c in hints {
        if endpoints.len() >= 8 {
            break;
        }
        if !endpoints.iter().any(|(u, _)| u == &c.endpoint) {
            endpoints.push((c.endpoint.clone(), c.source.clone()));
        }
    }
    endpoints
}
async fn query_peer_inner(mut peer: Peer, candidates: &[Candidate]) -> PeerCatalog {
    let endpoints = peer_endpoints(&peer, candidates);
    // The stored address gets a head start; the others are then tried
    // together, so hints for dead addresses can't use up the refresh budget.
    let (found, error) = {
        let peer = &peer;
        let mut pending: stream::FuturesUnordered<_> = endpoints
            .into_iter()
            .enumerate()
            .map(|(i, (endpoint, source))| async move {
                if i > 0 {
                    tokio::time::sleep(Duration::from_millis(750)).await;
                }
                (i, fetch_catalog(peer, &endpoint).await, endpoint, source)
            })
            .collect();
        let mut found = None;
        // Report why the stored address failed; hints are only guesses.
        let mut error: Option<(usize, String)> = None;
        while let Some((i, result, endpoint, source)) = pending.next().await {
            match result {
                Ok(catalog) => {
                    found = Some((catalog, endpoint, source));
                    break;
                }
                Err(e) if error.as_ref().is_none_or(|(j, _)| i < *j) => {
                    error = Some((i, e.to_string()))
                }
                Err(_) => {}
            }
        }
        (found, error.map(|(_, e)| e))
    };
    let Some((catalog, endpoint, source)) = found else {
        let error = error.unwrap_or_else(|| "peer is unreachable".into());
        return peer_catalog(peer, Err(error));
    };
    peer.machine = catalog.machine.clone();
    peer.endpoint = endpoint;
    peer.last_seen = now();
    // An authenticated identity at one address deduplicates LAN+tailnet
    // records for that machine, without trusting unauthenticated hints.
    let same = candidates
        .iter()
        .filter(|c| c.machine_id.as_ref() == Some(&peer.machine.id) || c.endpoint == peer.endpoint);
    for source in std::iter::once(source).chain(same.map(|c| c.source.clone())) {
        if !peer.sources.contains(&source) {
            peer.sources.push(source);
        }
    }
    peer_catalog(peer, Ok(catalog))
}
fn peer_catalog(peer: Peer, catalog: std::result::Result<Catalog, String>) -> PeerCatalog {
    PeerCatalog {
        slug: peer.slug,
        machine: peer.machine,
        endpoint: peer.endpoint,
        sources: peer.sources,
        last_seen: peer.last_seen,
        error: catalog.as_ref().err().cloned(),
        catalog: catalog.ok(),
    }
}
fn unavailable_peer(peer: Peer, message: &str) -> PeerCatalog {
    peer_catalog(peer, Err(message.into()))
}
async fn query_peer(peer: Peer, candidates: &[Candidate]) -> PeerCatalog {
    let query = query_peer_inner(peer.clone(), candidates);
    tokio::time::timeout(Duration::from_secs(6), query)
        .await
        .unwrap_or_else(|_| {
            unavailable_peer(peer, "peer refresh timed out; retry or reconnect discovery")
        })
}
pub async fn snapshot(refresh: bool) -> Result<Snapshot> {
    let local = super::server::local_catalog()?;
    let (mut candidates, mut warnings) = collect_candidates(refresh).await?;
    candidates.retain(|c| c.machine_id.as_ref() != Some(&local.machine.id));
    let enrolled: Vec<_> = peers()?
        .into_iter()
        .filter(|p| p.machine.id != local.machine.id)
        .collect();
    // One bad peer cannot turn a menu refresh into minutes of sequential timeouts.
    // Keep every enrolled machine visible with an explicit error if the overall
    // refresh budget expires; never retain its stale app catalog.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let mut pending = stream::iter(enrolled.iter().cloned().map(|p| query_peer(p, &candidates)))
        .buffer_unordered(16);
    let mut completed = BTreeMap::new();
    let all = async {
        while let Some(peer) = pending.next().await {
            completed.insert(peer.machine.id.clone(), peer);
        }
    };
    if tokio::time::timeout_at(deadline, all).await.is_err() {
        warnings.push("Peer refresh reached its 12-second budget; unresolved machines remain visible without stale apps".into());
    }
    drop(pending);
    let results: Vec<_> = enrolled
        .into_iter()
        .map(|p| {
            completed
                .remove(&p.machine.id)
                .unwrap_or_else(|| unavailable_peer(p, "peer refresh budget exceeded; retry"))
        })
        .collect();
    let successful: Vec<_> = results.iter().filter(|p| p.catalog.is_some()).collect();
    if !successful.is_empty() {
        update_peers(|all| {
            record_refreshed(all, &successful);
            Ok(())
        })?;
    }
    let candidates = unpaired_candidates(candidates, &results);
    Ok(Snapshot {
        version: PROTOCOL_VERSION,
        local,
        peers: results,
        candidates,
        warnings,
    })
}
/// Asks the running proxy, which fetches over the connections its relay keeps
/// for browsers, so listing or opening a machine's apps warms the connection
/// and catalog the page then uses. `None` when no proxy answers (stopped, an
/// older version, or bound away from loopback): callers then fetch themselves.
async fn from_proxy<T: DeserializeOwned>(query: &str, timeout: Duration) -> Option<T> {
    use crate::proxy::{PEERS_PATH, PEERS_TOKEN_HEADER};
    if !crate::cli::proxy_running() {
        return None;
    }
    let settings = crate::state::proxy_settings().ok()?;
    let token = fs::read_to_string(crate::state::dir().join("proxy.hosts-sync-token")).ok()?;
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .timeout(timeout)
        .resolve(
            "localhost",
            SocketAddr::from(([127, 0, 0, 1], settings.port)),
        );
    if settings.tls {
        let pem = fs::read(crate::state::dir().join("ca.pem")).ok()?;
        builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&pem).ok()?);
    }
    let url = format!(
        "{}://localhost:{}{PEERS_PATH}?{query}",
        if settings.tls { "https" } else { "http" },
        settings.port
    );
    let response = builder
        .build()
        .ok()?
        .get(url)
        .header(PEERS_TOKEN_HEADER, token.trim())
        .send()
        .await
        .ok()?;
    if !response.status().is_success() || response.content_length().unwrap_or(0) > 16 * 1024 * 1024
    {
        return None;
    }
    serde_json::from_slice(&response.bytes().await.ok()?).ok()
}
/// Paired machines and their apps, as `snapshot`, preferably through the proxy.
pub async fn list(refresh: bool) -> Result<Snapshot> {
    let (query, timeout) = if refresh {
        ("refresh=1", Duration::from_secs(30))
    } else {
        ("", Duration::from_secs(20))
    };
    match from_proxy(query, timeout).await {
        Some(snapshot) => Ok(snapshot),
        None => snapshot(refresh).await,
    }
}
/// One paired machine's apps, as `refresh_peer`, preferably through the proxy.
pub async fn open_peer(local_id: &str, peer_id: &str) -> Result<PeerCatalog> {
    if valid_id(peer_id) {
        let query = format!("peer={peer_id}");
        if let Some(peer) = from_proxy(&query, Duration::from_secs(10)).await {
            return Ok(peer);
        }
    }
    refresh_peer(local_id, peer_id).await
}
/// Persist the address, sources and identity a successful refresh authenticated.
/// A new name that another paired machine already answers to (as its ID, slug
/// or name) is not taken, so references to that machine stay unambiguous.
pub(super) fn record_refreshed(all: &mut [Peer], successful: &[&PeerCatalog]) {
    for i in 0..all.len() {
        let Some(good) = successful
            .iter()
            .find(|g| g.machine.id == all[i].machine.id)
        else {
            continue;
        };
        let name = &good.machine.name;
        let collides = all.iter().enumerate().any(|(j, other)| {
            j != i
                && (other.machine.id.eq_ignore_ascii_case(name)
                    || other.slug.eq_ignore_ascii_case(name)
                    || other.machine.name.eq_ignore_ascii_case(name))
        });
        let p = &mut all[i];
        p.endpoint = good.endpoint.clone();
        p.sources = good.sources.clone();
        if !collides {
            p.machine.name = name.clone();
        }
        p.last_seen = good.last_seen;
    }
}
/// Refresh one enrolled peer, as `snapshot` would, without querying any other.
/// Opening an app on a reachable machine must not wait out the connect timeout
/// of an unrelated peer that is offline.
pub async fn refresh_peer(local_id: &str, peer_id: &str) -> Result<PeerCatalog> {
    crate::state::load()?;
    refresh_peer_in(&crate::state::dir(), local_id, peer_id).await
}
pub(super) async fn refresh_peer_in(
    dir: &Path,
    local_id: &str,
    peer_id: &str,
) -> Result<PeerCatalog> {
    let peer = peers_in(dir)?
        .into_iter()
        .find(|p| p.machine.id == peer_id && p.machine.id != local_id)
        .context("paired peer unavailable")?;
    // The cached hints `snapshot(false)` uses; never browse the network here.
    let mut cache: CandidateCache = read_json_in(dir, CACHE_FILE)?;
    cache.expire(now());
    let mut candidates = cache.all();
    candidates.retain(|c| c.machine_id.as_deref() != Some(local_id));
    let result = query_peer(peer, &candidates).await;
    if result.catalog.is_some() {
        update_peers_in(dir, |all| {
            record_refreshed(all, &[&result]);
            Ok(())
        })?;
    }
    Ok(result)
}
/// "Discovered machines" lists only machines that still need pairing. A paired
/// machine is recognised by its authenticated id (mDNS) or by its address. A
/// Tailscale hint guesses the default port, so match on the IP alone: a peer
/// paired on another port must not reappear as a second, unpaired machine.
/// Every address of a matched Tailscale node is hidden with it.
pub(super) fn unpaired_candidates(
    candidates: Vec<Candidate>,
    peers: &[PeerCatalog],
) -> Vec<Candidate> {
    let paired = |c: &Candidate| {
        let ip = endpoint_ip(&c.endpoint);
        peers.iter().any(|p| {
            c.machine_id.as_ref() == Some(&p.machine.id)
                || (ip.is_some() && endpoint_ip(&p.endpoint) == ip)
        })
    };
    let paired_nodes: Vec<String> = candidates
        .iter()
        .filter(|c| paired(c))
        .filter_map(|c| c.node.clone())
        .collect();
    candidates
        .into_iter()
        .filter(|c| !paired(c) && !c.node.as_ref().is_some_and(|n| paired_nodes.contains(n)))
        .collect()
}

#[derive(Clone)]
pub(super) struct RelayContext {
    pub(super) peer: Peer,
    pub(super) app_id: String,
    pub(super) client: RelayClient,
    /// Browser-visible origin; the request Host must match its authority.
    pub(super) relay_url: Url,
    pub(super) local_app: Url,
    /// Another app on the same paired machine whose page may call this one:
    /// its browser-visible origin and its origin on that machine.
    pub(super) sibling: Option<(String, String)>,
}
pub(super) fn relay_client(pin: &str) -> Result<RelayClient> {
    let link = Arc::new(Mutex::new(Link::default()));
    let dialer = |speaks: Option<Protocol>| -> Result<Dialer> {
        // Small TLS records (response heads, short modules) must not wait on
        // Nagle's algorithm for the previous segment's ACK.
        let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
        http.enforce_http(false);
        http.set_nodelay(true);
        // As for catalog requests: a refresh tries several addresses in turn.
        http.set_connect_timeout(Some(Duration::from_secs(2)));
        let builder = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls_config(pin)?)
            .https_only();
        // Offering both lets agents from before HTTP/2 answer over HTTP/1.1.
        let tls = if speaks == Some(Protocol::H1) {
            builder.enable_http1().wrap_connector(http)
        } else {
            builder.enable_all_versions().wrap_connector(http)
        };
        Ok(Dialer {
            tls,
            speaks,
            link: link.clone(),
        })
    };
    let pooled = |idle: u64| {
        let mut builder = Client::builder(TokioExecutor::new());
        builder
            .timer(TokioTimer::new())
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(Duration::from_secs(idle));
        builder
    };
    // Keep the warm connection between page loads.
    let connector = dialer(Some(Protocol::H2))?;
    let h2 = Arc::new(std::array::from_fn(|_| Lane {
        client: pooled(300)
            // One connection, dialed once however many requests start together.
            .http2_only(true)
            // A link that dies silently (sleep, a network change) fails every
            // request on the shared connection; pings notice within seconds.
            .http2_keep_alive_interval(Duration::from_secs(10))
            .http2_keep_alive_timeout(Duration::from_secs(5))
            .http2_keep_alive_while_idle(true)
            // Response data counts against the connection's window until the
            // browser reads it. A connection window far above the per-response one
            // keeps a few unread responses (a paused video or download) from
            // stalling every other request to that machine. Fixed windows: an
            // adaptive one would start at 64 KiB and throttle a cold page load.
            .http2_max_frame_size(MAX_FRAME_SIZE)
            .http2_initial_stream_window_size(STREAM_WINDOW)
            .http2_initial_connection_window_size(CONNECTION_WINDOW)
            .build(connector.clone()),
        active: AtomicUsize::new(0),
    }));
    Ok(RelayClient {
        assets: Default::default(),
        h2,
        h1: pooled(90).build(dialer(Some(Protocol::H1))?),
        // A connection left over from a refused upgrade would otherwise hold one
        // of the agent's connection slots until the next WebSocket.
        upgrades: pooled(30).build(dialer(Some(Protocol::H1))?),
        probe: dialer(None)?,
        probing: Arc::default(),
        link,
    })
}
pub(super) const MAX_FRAME_SIZE: u32 = 64 * 1024;
/// Per-response and per-connection HTTP/2 receive windows (both directions).
/// Sized per lane so six pooled lanes stay within a 72 MiB peer budget.
pub(super) const STREAM_WINDOW: u32 = 2 * 1024 * 1024;
pub(super) const CONNECTION_WINDOW: u32 = 12 * 1024 * 1024;
impl RelayClient {
    /// The client for ordinary requests to `uri`: HTTP/2 once the agent is
    /// known to speak it. The first request (or burst) asks with one dial.
    async fn client(&self, uri: &hyper::Uri) -> Result<(&PinnedClient, Option<InFlight<'_>>)> {
        use hyper_util::client::legacy::connect::Connection;
        // Select and reserve under the link lock. Ties favor the first lane
        // so sequential requests reuse the warm connection.
        let known = |link: &mut Link| match link.protocol() {
            Some(Protocol::H2) => {
                let lane = self
                    .h2
                    .iter()
                    .min_by_key(|lane| lane.active.load(Ordering::Relaxed))
                    .unwrap();
                if !std::ptr::eq(lane, &self.h2[0]) {
                    link.last_burst = uri.authority().map(|a| (a.to_string(), Instant::now()));
                }
                lane.active.fetch_add(1, Ordering::Relaxed);
                Some((&lane.client, Some(InFlight(&lane.active))))
            }
            Some(Protocol::H1) => Some((&self.h1, None)),
            None => None,
        };
        if let Some(client) = known(&mut lock_link(&self.link)) {
            return Ok(client);
        }
        let _probing = self.probing.lock().await;
        if let Some(client) = known(&mut lock_link(&self.link)) {
            return Ok(client);
        }
        let mut probe = self.probe.clone();
        let stream = tower_service::Service::call(&mut probe, uri.clone())
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut link = lock_link(&self.link);
        let protocol = if stream.connected().is_negotiated_h2() {
            Protocol::H2
        } else {
            Protocol::H1
        };
        link.protocol = Some((protocol, Instant::now()));
        let authority = uri.authority().map(|a| a.to_string()).unwrap_or_default();
        link.parked.clear();
        link.parked
            .push_back((authority, protocol, Instant::now(), stream));
        Ok(known(&mut link).expect("just set protocol"))
    }
    fn warm(&self, uri: &hyper::Uri) {
        use hyper_util::client::legacy::connect::Connection;
        use tower_service::Service;
        let Some(authority) = uri.authority().map(ToString::to_string) else {
            return;
        };
        let mut link = lock_link(&self.link);
        if link.protocol() != Some(Protocol::H2) {
            return;
        }
        let recent = |slot: &Option<(String, Instant)>, ttl| {
            (slot.as_ref()).is_some_and(|(a, at)| *a == authority && at.elapsed() < ttl)
        };
        // Existing multiplexed lanes stay pooled for five minutes. Unused
        // speculative sockets have a much shorter lifetime.
        if link.parked.iter().any(|(a, p, at, _)| {
            *a == authority && *p == Protocol::H2 && at.elapsed() < DIAL_TIMEOUT
        }) || recent(&link.last_burst, Duration::from_secs(300))
            || recent(&link.warming, DIAL_TIMEOUT)
        {
            return;
        }
        link.generation = link.generation.wrapping_add(1);
        let generation = link.generation;
        link.warming = Some((authority.clone(), Instant::now()));
        link.pending.clear();
        for id in 1..H2_LANES {
            let (tx, rx) = tokio::sync::oneshot::channel();
            link.pending.push_back((id, rx));
            let (mut tls, uri, state, a) = (
                self.probe.tls.clone(),
                uri.clone(),
                self.link.clone(),
                authority.clone(),
            );
            tokio::spawn(async move {
                let Ok(Ok(stream)) = tokio::time::timeout(DIAL_TIMEOUT, tls.call(uri)).await else {
                    return;
                };
                if !stream.connected().is_negotiated_h2() {
                    return;
                }
                {
                    let mut link = lock_link(&state);
                    // A newer warm-up (the only writer of `warming`) owns the link now.
                    if link.generation != generation {
                        return;
                    }
                    // If a lane claimed the receiver, deliver directly. Otherwise
                    // park the socket for the next connector and expire it eagerly.
                    if let Some(i) = link.pending.iter().position(|(n, _)| *n == id) {
                        link.pending.remove(i);
                        if link.parked.len() < H2_LANES {
                            link.parked
                                .push_back((a, Protocol::H2, Instant::now(), stream));
                        }
                    } else {
                        let _ = tx.send(stream);
                        return;
                    }
                }
                let weak = Arc::downgrade(&state);
                drop(state);
                tokio::time::sleep(DIAL_TIMEOUT).await;
                if let Some(state) = weak.upgrade() {
                    lock_link(&state)
                        .parked
                        .retain(|(_, _, at, _)| at.elapsed() < DIAL_TIMEOUT);
                }
            });
        }
    }
    /// Send an ordinary (non-upgrade) request to the agent.
    pub(super) async fn send(&self, req: Request<Body>) -> Result<Response<Incoming>> {
        let (client, _until_headers) = self.client(req.uri()).await?;
        let navigation = (req.headers().contains_key("x-porch-prefetch")
            && req.headers().contains_key(header::AUTHORIZATION)
            && assets::navigation(req.headers()))
        .then(|| req.uri().clone());
        let response = client.request(req).await?;
        if let Some(uri) = navigation {
            if response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED {
                self.warm(&uri);
            }
        }
        Ok(response)
    }
}
fn plain_error(status: StatusCode, message: &str) -> Response<Body> {
    let mut r = Response::new(Body::from(message.to_owned()));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    r
}
fn strip_hop_headers(headers: &mut header::HeaderMap) {
    const PROTECTED: &[&str] = &[
        "content-length",
        "host",
        "content-type",
        "authorization",
        "cookie",
        "set-cookie",
    ];
    let names: Vec<String> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && !PROTECTED.iter().any(|p| s.eq_ignore_ascii_case(p)))
        .collect();
    for name in names {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}
/// True when a redirect host would send the browser to a service on its own
/// machine. Matches on the typed host so bracketed IPv6 literals (`[::1]`),
/// IPv4-mapped/compatible IPv6, numeric IPv4 forms the URL parser normalizes
/// (`0x7f.1`, `2130706433`), unspecified addresses, FQDN `localhost.`, and
/// configured Porch TLDs are all caught.
fn is_local_redirect_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => {
            let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
            if host == "localhost" || host.ends_with(".localhost") {
                return true;
            }
            crate::state::proxy_settings().ok().is_some_and(|s| {
                s.tlds.iter().any(|tld| {
                    let tld = tld.trim_start_matches('.').to_ascii_lowercase();
                    !tld.is_empty() && (host == tld || host.ends_with(&format!(".{tld}")))
                })
            })
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(url::Host::Ipv6(ip)) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip
                    .to_ipv4()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
        None => false,
    }
}
fn rewrite_location(value: &str, local_app: &Url, relay_url: &Url) -> Result<String> {
    // Resolve the reference the way the browser will: against the relay page.
    // WHATWG parsing treats backslashes, mixed slashes and leading whitespace in
    // `\\host`, `/\host` or ` //host` as authority references, so a plain
    // `Url::parse` or a `starts_with("//")` check is not enough to classify them.
    let Ok(browser_target) = relay_url.join(value) else {
        bail!("remote app sent an invalid redirect");
    };
    if browser_target.origin() == relay_url.origin() {
        // Relative references (and links back to this relay) stay as sent so the
        // browser resolves them against the real request path.
        return Ok(value.into());
    }
    // The same reference as the remote app sees it, to recognise its own origin.
    let Ok(target) = local_app.join(value) else {
        bail!("remote app sent an invalid redirect");
    };
    // Only rewrite when the reference names the app's authority itself, not when
    // it merely inherits the app's origin (`http:path` is relative to an http
    // base but an authority reference to the browser on an https relay).
    let mut probe = local_app.clone();
    probe.set_host(Some("porch-redirect-probe.invalid"))?;
    let names_authority = probe
        .join(value)
        .is_ok_and(|probed| probed.host() == target.host());
    // Rewrite whenever the browser would land on the app's origin, or the
    // reference explicitly names the app's authority (e.g. `//app:port` on an
    // https relay for an http app).
    let same_app = if browser_target.origin() == local_app.origin() {
        Some(browser_target.clone())
    } else if names_authority && target.origin() == local_app.origin() {
        Some(target)
    } else {
        None
    };
    if let Some(mut target) = same_app {
        target
            .set_scheme(relay_url.scheme())
            .map_err(|_| anyhow::anyhow!("invalid redirect"))?;
        target.set_host(relay_url.host_str())?;
        target
            .set_port(relay_url.port())
            .map_err(|_| anyhow::anyhow!("invalid redirect"))?;
        return Ok(target.into());
    }
    if is_local_redirect_host(&browser_target) {
        bail!("remote app redirected to a different loopback service; use a relative URL or the app's Porch URL");
    }
    Ok(value.into())
}
/// How long a response may take to start after the last request data was
/// sent. Long-polls and slow renders fit; a dead link is noticed sooner by the
/// HTTP/2 keep-alive pings. The agent's own limit is a little shorter, so its
/// message reaches the browser.
const RESPONSE_IDLE: Duration = Duration::from_secs(315);
/// A request body that records when it last produced data, so a timeout can
/// count from the end of an upload rather than from the start of the request.
pub(super) struct Watched<B> {
    inner: B,
    last: Arc<Mutex<tokio::time::Instant>>,
}
impl<B> Watched<B> {
    pub(super) fn new(inner: B) -> (Self, Arc<Mutex<tokio::time::Instant>>) {
        let last = Arc::new(Mutex::new(tokio::time::Instant::now()));
        (
            Watched {
                inner,
                last: last.clone(),
            },
            last,
        )
    }
}
impl<B: hyper::body::Body + Unpin> hyper::body::Body for Watched<B> {
    type Data = B::Data;
    type Error = B::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
    ) -> task::Poll<Option<Result<hyper::body::Frame<B::Data>, B::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if polled.is_ready() {
            *self.last.lock().unwrap_or_else(|e| e.into_inner()) = tokio::time::Instant::now();
        }
        polled
    }
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}
/// Wait for `response` unless `idle` passes with no request data sent.
pub(super) async fn within_idle<T>(
    response: impl std::future::Future<Output = T>,
    last: &Mutex<tokio::time::Instant>,
    idle: Duration,
) -> Option<T> {
    tokio::pin!(response);
    loop {
        let deadline = *last.lock().unwrap_or_else(|e| e.into_inner()) + idle;
        if deadline <= tokio::time::Instant::now() {
            return None;
        }
        tokio::select! {
            v = &mut response => return Some(v),
            _ = tokio::time::sleep_until(deadline) => {}
        }
    }
}
/// A `Location` value as text. Bytes beyond ASCII are percent-encoded, as the
/// browser would, so the redirect checks always run.
fn location_text(bytes: &[u8]) -> String {
    let encode = |b: &u8| match b.is_ascii() {
        true => (*b as char).to_string(),
        false => format!("%{b:02X}"),
    };
    bytes.iter().map(encode).collect()
}
/// `Set-Cookie` without its `Domain` attribute, on raw bytes so UTF-8 values
/// pass through unchanged. Always preserves segment 0 (`name=value`) and strips
/// `Domain` even with RFC 6265 whitespace before `=`.
fn host_only_cookie(cookie: &header::HeaderValue) -> Option<header::HeaderValue> {
    let kept: Vec<&[u8]> = cookie
        .as_bytes()
        .split(|b| *b == b';')
        .enumerate()
        .filter(|&(i, part)| {
            if i == 0 {
                return true;
            }
            let Some(eq) = part.iter().position(|&b| b == b'=') else {
                return true;
            };
            !part[..eq].trim_ascii().eq_ignore_ascii_case(b"domain")
        })
        .map(|(_, part)| part)
        .collect();
    header::HeaderValue::from_bytes(&kept.join(&b';')).ok()
}
fn relay_host_matches(raw_host: &str, relay_url: &Url) -> bool {
    let auth = raw_host.parse::<hyper::http::uri::Authority>();
    let (Ok(auth), Some(expected)) = (auth, relay_url.host_str()) else {
        return false;
    };
    let https = relay_url.scheme() == "https";
    let default_port = if https { 443 } else { 80 };
    !raw_host.contains('@')
        && (auth.host().trim_end_matches('.')).eq_ignore_ascii_case(expected.trim_end_matches('.'))
        && auth.port_u16().unwrap_or(default_port) == relay_url.port().unwrap_or(default_port)
}
pub(super) async fn relay_request(
    mut req: Request<Incoming>,
    context: RelayContext,
) -> std::result::Result<Response<Body>, Infallible> {
    let expected =
        context.relay_url[url::Position::BeforeHost..url::Position::AfterPort].to_owned();
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|h| relay_host_matches(h, &context.relay_url));
    if !host_ok || req.uri().authority().is_some() || req.method() == hyper::Method::CONNECT {
        return Ok(plain_error(
            StatusCode::MISDIRECTED_REQUEST,
            "Use this relay's exact app.localhost URL",
        ));
    }
    // A browser origin is this app itself or, when the caller vouches for it,
    // another app on the same paired machine. Anything else is refused.
    let mut app_origin = context.local_app.origin().ascii_serialization();
    if let Some(origin) = req.headers().get(header::ORIGIN) {
        let origin = origin.to_str().unwrap_or_default();
        if origin == format!("{}://{expected}", context.relay_url.scheme()) {
        } else if let Some((_, theirs)) = context.sibling.as_ref().filter(|(o, _)| o == origin) {
            app_origin = theirs.clone();
        } else {
            return Ok(plain_error(
                StatusCode::FORBIDDEN,
                "Cross-origin browser access to a Porch relay is rejected",
            ));
        }
    }
    let upgrade = req
        .headers()
        .get(header::UPGRADE)
        .cloned()
        .filter(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let downstream = upgrade.as_ref().map(|_| hyper::upgrade::on(&mut req));
    let suffix = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    // From the parsed endpoint, which always ends in `/`.
    let Ok(base) = validate_endpoint(&context.peer.endpoint) else {
        return Ok(plain_error(
            StatusCode::BAD_GATEWAY,
            "The paired machine's stored address is invalid; pair again",
        ));
    };
    let uri = format!("{base}v1/apps/{}/proxy{suffix}", context.app_id);
    let Ok(uri) = uri.parse::<hyper::Uri>() else {
        return Ok(plain_error(
            StatusCode::BAD_REQUEST,
            "Invalid relay request path",
        ));
    };
    let ordinary = upgrade.is_none() && req.method() == hyper::Method::GET;
    let key = if ordinary && assets::navigation(req.headers()) {
        let key = assets::Key::module(&context.app_id, req.headers());
        context.client.assets.clear(&key);
        (!req.headers().contains_key(header::ORIGIN)).then_some(key)
    } else {
        if ordinary && assets::eligible(req.headers()) {
            let key = assets::Key::new(&context.app_id, suffix, req.headers());
            if let Some(hit) = context.client.assets.take(&key).await {
                return Ok(hit);
            }
        }
        None
    };
    super::prefetch::strip(req.headers_mut());
    // Untrusted browser headers cannot inject the agent's internal forwarding metadata.
    let internal: Vec<_> = req
        .headers()
        .keys()
        .filter(|k| k.as_str().starts_with("x-porch-app-"))
        .cloned()
        .collect();
    for name in internal {
        req.headers_mut().remove(name);
    }
    let browser_auth = req.headers_mut().remove(header::AUTHORIZATION);
    let browser_origin = req.headers_mut().remove(header::ORIGIN);
    let browser_host = req.headers_mut().remove(header::HOST);
    // Set by the local proxy (this relay only listens on loopback).
    let browser_proto = req
        .headers()
        .get("x-forwarded-proto")
        .filter(|v| *v == "https" || *v == "http")
        .cloned();
    strip_hop_headers(req.headers_mut());
    for (name, value) in [
        ("x-porch-app-authorization", browser_auth),
        (
            "x-porch-app-origin",
            browser_origin.and(app_origin.parse().ok()),
        ),
        ("x-porch-app-host", browser_host),
        ("x-porch-app-proto", browser_proto),
    ] {
        if let Some(value) = value {
            req.headers_mut().insert(name, value);
        }
    }
    req.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {}", context.peer.token)
            .parse()
            .expect("validated enrollment token"),
    );
    req.headers_mut().insert(
        header::HOST,
        uri.authority()
            .expect("validated endpoint")
            .as_str()
            .parse()
            .expect("literal authority"),
    );
    if let Some(upgrade) = &upgrade {
        req.headers_mut().insert(header::UPGRADE, upgrade.clone());
        req.headers_mut().insert(
            header::CONNECTION,
            header::HeaderValue::from_static("upgrade"),
        );
    }
    let prefetch = key.map(|k| {
        req.headers_mut()
            .insert("x-porch-prefetch", header::HeaderValue::from_static("1"));
        (k, req.headers().clone())
    });
    *req.uri_mut() = uri;
    let (req, last) = {
        let (parts, body) = req.into_parts();
        let (body, last) = Watched::new(body);
        (Request::from_parts(parts, Body::new(body)), last)
    };
    let sent = async {
        if upgrade.is_some() {
            Ok(context.client.upgrades.request(req).await?)
        } else {
            context.client.send(req).await
        }
    };
    let mut response = match within_idle(sent, &last, RESPONSE_IDLE).await {
        Some(Ok(r)) => r,
        Some(Err(_)) => {
            return Ok(plain_error(
                StatusCode::BAD_GATEWAY,
                "Remote Porch app is unavailable or its certificate changed",
            ))
        }
        None => {
            return Ok(plain_error(
                StatusCode::GATEWAY_TIMEOUT,
                "The remote app did not answer in time",
            ))
        }
    };
    if let Some((key, h)) = prefetch {
        if response.status() == StatusCode::OK
            && super::prefetch::mime(response.headers()) == "text/html"
            && !response.headers().contains_key(header::SET_COOKIE)
        {
            context.client.assets.schedule(
                &context.client,
                &format!("{base}v1/apps/{}/proxy", context.app_id),
                key,
                &h,
                response.headers(),
            );
        }
    }
    super::prefetch::strip(response.headers_mut());
    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        if let Some(downstream) = downstream {
            let upstream = hyper::upgrade::on(&mut response);
            tokio::spawn(async move {
                if let Ok((a, b)) = tokio::try_join!(downstream, upstream) {
                    let mut a = TokioIo::new(a);
                    let mut b = TokioIo::new(b);
                    let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                }
            });
        } else {
            return Ok(plain_error(
                StatusCode::BAD_GATEWAY,
                "Unexpected remote protocol upgrade",
            ));
        }
    } else {
        strip_hop_headers(response.headers_mut());
    }
    if let Some(location) = response.headers().get(header::LOCATION) {
        let location = location_text(location.as_bytes());
        let translated = match rewrite_location(&location, &context.local_app, &context.relay_url) {
            Ok(v) => v,
            Err(e) => return Ok(plain_error(StatusCode::BAD_GATEWAY, &e.to_string())),
        };
        let Ok(value) = header::HeaderValue::from_str(&translated) else {
            return Ok(plain_error(
                StatusCode::BAD_GATEWAY,
                "remote app sent an invalid redirect",
            ));
        };
        response.headers_mut().insert(header::LOCATION, value);
    }
    // Host-only cookies stay on this app's unique .localhost hostname; ports alone
    // do not isolate cookies. Keep Secure/HttpOnly/SameSite attributes unchanged.
    let cookies: Vec<_> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(host_only_cookie)
        .collect();
    response.headers_mut().remove(header::SET_COOKIE);
    for cookie in cookies {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    // Agent bearer credentials must never appear in browser-visible metadata.
    response.headers_mut().remove(header::AUTHORIZATION);
    Ok(response.map(Body::new))
}
/// Foreground relay; emits a unique app-specific .localhost URL after binding 127.0.0.1.
/// The relay owns no app process and exit never stops the remote application.
pub async fn relay(peer_id: &str, app_id: &str, bind_port: u16) -> Result<()> {
    let peer = peers()?
        .into_iter()
        .find(|p| p.machine.id == peer_id)
        .context("peer is not enrolled")?;
    let catalog = fetch_catalog(&peer, &peer.endpoint).await?;
    let app = catalog
        .apps
        .iter()
        .find(|a| a.id == app_id)
        .context("app is absent from peer catalog")?;
    if !app.remote_access {
        bail!(
            "{}",
            app.unavailable_reason
                .as_deref()
                .unwrap_or("peer has not explicitly enabled app sharing")
        );
    }
    let listener = crate::sockets::bind(SocketAddr::from(([127, 0, 0, 1], bind_port)), true)?;
    listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let address = listener.local_addr()?;
    let client = relay_client(&peer.fingerprint)?;
    let scope = super::server::hex(&Sha256::digest(
        format!("{}\0{app_id}", peer.machine.id).as_bytes(),
    ));
    let relay_url = Url::parse(&format!(
        "http://porch-{}.localhost:{}",
        &scope[..32],
        address.port()
    ))?;
    let context = RelayContext {
        peer,
        app_id: app_id.into(),
        client,
        relay_url: relay_url.clone(),
        local_app: Url::parse(&app.local_url)?,
        sibling: None,
    };
    println!(
        "{}",
        serde_json::json!({"url":relay_url.as_str().trim_end_matches('/')})
    );
    std::io::stdout().flush()?;
    let permits = Arc::new(tokio::sync::Semaphore::new(128));
    loop {
        // A transient failure (out of file descriptors, an aborted
        // handshake) must not end the relay: wait briefly and keep serving.
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("Porch relay: accepting a connection failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if !peer.ip().is_loopback() {
            continue;
        }
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            continue;
        };
        let context = context.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let service =
                hyper::service::service_fn(move |req| relay_request(req, context.clone()));
            let mut builder = hyper::server::conn::http1::Builder::new();
            builder
                .header_read_timeout(Duration::from_secs(10))
                .timer(hyper_util::rt::TokioTimer::new())
                .max_buf_size(32768);
            let _ = builder
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades()
                .await;
        });
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
