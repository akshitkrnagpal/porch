//! Opt-in authenticated discovery agent. This is separate from the app proxy lifecycle.
mod compression;
mod graph;
use super::types::*;
use crate::state::{self, ProcessIdentity, ProxySettings, Route, State};
use anyhow::{bail, Context, Result};
use bytes::Bytes;
use fs2::FileExt;
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, Limited};
use hyper::{
    body::Incoming,
    header::{self, HeaderValue},
    Method, Request, Response, StatusCode, Version,
};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    convert::Infallible,
    fs::{self, OpenOptions},
    io::Write,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

type BoxError = Box<dyn std::error::Error + Send + Sync>;
type Body = UnsyncBoxBody<Bytes, BoxError>;
type Upstream = Client<hyper_rustls::HttpsConnector<HttpConnector>, Body>;
const MAX_CLIENTS: usize = 64;
const MAX_ROUTES: usize = 512;
const MAX_UPLOAD: usize = 16 * 1024 * 1024;
const PAIR_LIFETIME: u64 = 600;
/// Pairing attempts allowed per source address per minute (code and token).
const PAIR_RATE_LIMIT: usize = 10;
/// Source addresses the pairing rate limiter tracks at once.
const MAX_ATTEMPT_SOURCES: usize = 4096;
const AUTH: &str = "discovery-auth.json";
const CONFIG: &str = "discovery-config.json";
const RATE_LIMITED: &str = "too many pairing attempts; wait a minute";
const ELSEWHERE: &str = "Only apps on this machine can be shared; this route points elsewhere";

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|v| format!("{v:02x}")).collect()
}
pub(super) fn random() -> Result<String> {
    let mut value = [0u8; 32];
    getrandom::fill(&mut value).map_err(|e| anyhow::anyhow!("secure random generation: {e}"))?;
    Ok(hex(&value))
}
/// A lock that a panic elsewhere cannot poison for everyone until restart.
fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}
fn digest(value: &str) -> String {
    hex(&Sha256::digest(value.as_bytes()))
}
pub(super) fn equal(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |n, (x, y)| n | (x ^ y)) == 0
}
fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) if bytes.len() > MAX_BODY => bail!("discovery state exceeds size limit"),
        Ok(bytes) => Ok(Some(
            serde_json::from_slice(&bytes).context("invalid discovery state")?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn load_auth(dir: &Path) -> Result<Auth> {
    Ok(read(&dir.join(AUTH))?.unwrap_or_default())
}
fn save_auth(dir: &Path, auth: &Auth) -> Result<()> {
    write(dir, AUTH, &serde_json::to_vec(auth)?)
}
/// Open options for private files: owner-only and never through a symlink.
fn private_options() -> OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = OpenOptions::new();
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        options
    }
    #[cfg(not(unix))]
    OpenOptions::new()
}
type CachedFile = (
    super::client::FileVersion,
    Arc<dyn std::any::Any + Send + Sync>,
);
/// [`read`] for state files consulted on every request (credentials, sharing,
/// routes): parsed again only when the file changes. Every write replaces the
/// file, so a revocation or a change of sharing applies to the next request.
fn read_cached<T>(path: &Path) -> Result<Option<Arc<T>>>
where
    T: serde::de::DeserializeOwned + Send + Sync + 'static,
{
    static CACHE: Mutex<Option<HashMap<PathBuf, CachedFile>>> = Mutex::new(None);
    let Some(version) = super::client::file_version(path) else {
        return Ok(read::<T>(path)?.map(Arc::new));
    };
    if let Some((v, value)) = locked(&CACHE).as_ref().and_then(|c| c.get(path)) {
        if *v == version {
            if let Ok(value) = value.clone().downcast::<T>() {
                return Ok(Some(value));
            }
        }
    }
    // Keyed by the version seen before reading: a write in between makes the
    // next request read again.
    let Some(value) = read::<T>(path)?.map(Arc::new) else {
        return Ok(None);
    };
    let mut cache = locked(&CACHE);
    let cache = cache.get_or_insert_with(HashMap::new);
    if cache.len() > 64 {
        cache.clear();
    }
    cache.insert(path.to_owned(), (version, value.clone()));
    Ok(Some(value))
}
/// Private atomic files do not reuse proxy lifecycle state or modify trust stores.
pub(super) fn write(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    if fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("discovery state directory cannot be a symlink")
    }
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    let path = dir.join(format!("{name}.{}.{}.tmp", std::process::id(), random()?));
    let mut file = private_options().create_new(true).write(true).open(&path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(path, dir.join(name))?;
    // Windows cannot open a directory as a file, and its renames need no
    // directory sync to be durable.
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}
const FORMAT_MARKER: &[u8] = b"1\n";
pub(super) fn lock(dir: &Path) -> Result<fs::File> {
    // Preparing the directory through an atomic marker ensures private
    // permissions. Once the marker is in place that was done, so later locks
    // skip the rewrite (and its fsyncs).
    let prepared = fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
        && fs::read(dir.join("discovery-format")).is_ok_and(|v| v == FORMAT_MARKER);
    if !prepared {
        write(dir, "discovery-format", FORMAT_MARKER)?;
    }
    let file = private_options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("discovery-auth.lock"))?;
    file.lock_exclusive()?;
    Ok(file)
}
#[derive(Default, Serialize, Deserialize)]
struct Auth {
    invitation: Option<Invitation>,
    #[serde(default)]
    clients: Vec<String>,
    /// Bearer digest -> machine ID for clients enrolled through code pairing, so
    /// `porch unpair` can revoke exactly one machine.
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    pairing: Option<PairingWindow>,
    #[serde(default)]
    pairing_result: Option<PairingResult>,
}
impl Auth {
    fn check_room(&self) -> Result<()> {
        if self.clients.len() >= MAX_CLIENTS {
            bail!("client enrollment limit reached; revoke old clients locally")
        }
        Ok(())
    }
    /// Enroll a new bearer, labelled with its machine's ID when known.
    fn issue(&mut self, label: Option<&str>) -> Result<String> {
        let bearer = random()?;
        self.clients.push(digest(&bearer));
        if let Some(label) = label {
            self.labels.insert(digest(&bearer), label.into());
        }
        Ok(bearer)
    }
    /// Close the pairing window and record why, for whoever shows its code.
    fn close(&mut self, state: PairState, reason: Option<&str>) {
        if let Some(w) = self.pairing.take() {
            self.pairing_result = Some(PairingResult::closed(w.id, w.expires, state, reason));
        }
    }
}
/// `state` while a window is unexpired, otherwise expired.
fn unless_expired(expires: u64, state: PairState) -> PairState {
    if expires > now() {
        state
    } else {
        PairState::Expired
    }
}
#[derive(Serialize, Deserialize)]
struct PairingWindow {
    id: String,
    /// Public salt for the key exchange. Windows written by older versions lack
    /// it and are treated as closed.
    #[serde(default)]
    salt: String,
    /// SHA-256 of `salt \0 code` (the SPAKE2 password); the code itself is never
    /// written to disk.
    hash: String,
    expires: u64,
    failures: u32,
}
/// How the last pairing window ended. `paired`/`error` are what agents before
/// 0.4 wrote and read; `state` and the rest are absent in their records.
#[derive(Clone, Default, Serialize, Deserialize)]
struct PairingResult {
    id: String,
    /// Peer name once the code was accepted.
    paired: Option<String>,
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<PairState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    peer_id: Option<String>,
    /// Digest of the bearer issued on acceptance. Its first authenticated
    /// request moves the result from accepted to paired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bearer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires: Option<u64>,
}
impl PairingResult {
    fn closed(id: String, expires: u64, state: PairState, reason: Option<&str>) -> Self {
        Self {
            id,
            error: Some(closed_message(state, reason)),
            state: Some(state),
            reason: reason.map(str::to_owned),
            expires: Some(expires),
            ..Self::default()
        }
    }
    /// The state, deriving it for records written by older agents.
    fn state(&self) -> PairState {
        match (self.state, &self.paired, &self.error) {
            (Some(state), _, _) => state,
            (None, Some(_), _) => PairState::Paired,
            (None, None, Some(e)) if e.contains("too many") => PairState::Cancelled,
            (None, None, _) => PairState::Expired,
        }
    }
    fn reason(&self) -> Option<String> {
        match (&self.reason, self.state, &self.error) {
            (Some(r), _, _) => Some(r.clone()),
            (None, None, Some(e)) if e.contains("too many") => Some("too_many_failures".into()),
            _ => None,
        }
    }
}
/// Terminal-friendly explanation of a closed pairing code.
pub fn closed_message(state: PairState, reason: Option<&str>) -> String {
    match (state, reason) {
        (PairState::Expired, _) => "pairing code expired; run porch pair again".into(),
        (PairState::Cancelled, Some("too_many_failures")) => {
            "too many wrong pairing codes; the code was cancelled. Run porch pair again".into()
        }
        (PairState::Cancelled, Some("host_full")) => "this machine cannot store another paired machine; remove an unused one with porch unpair, then run porch pair again".into(),
        (PairState::Cancelled, Some("already_paired")) => "the machine that entered the code claims the ID of a machine already paired here, with a different certificate. If that machine was reinstalled, run porch unpair for it, then run porch pair again".into(),
        (PairState::Cancelled, _) => "pairing cancelled; the code no longer works".into(),
        (PairState::Replaced, _) => {
            "another pairing code was started; this one no longer works".into()
        }
        _ => "pairing window closed".into(),
    }
}
#[derive(Serialize, Deserialize)]
struct Invitation {
    hash: String,
    expires: u64,
}
#[cfg(unix)]
fn os_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } != 0 {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..end]).into_owned())
}
#[cfg(not(unix))]
fn os_hostname() -> Option<String> {
    None
}
fn machine(dir: &Path) -> Result<Machine> {
    // The identity is written once, atomically; reading it needs no lock.
    if let Some(value) = read(&dir.join("discovery-machine.json"))? {
        return Ok(value);
    }
    let _lock = lock(dir)?;
    if let Some(value) = read(&dir.join("discovery-machine.json"))? {
        return Ok(value);
    }
    // Windows has no HOSTNAME; COMPUTERNAME is always set there.
    let name = ["HOSTNAME", "COMPUTERNAME"]
        .into_iter()
        .find_map(|v| std::env::var(v).ok().filter(|s| !s.trim().is_empty()))
        .or_else(os_hostname)
        .unwrap_or_else(|| "Porch machine".into());
    let name: String = name
        .chars()
        .filter(|c| !c.is_control() && !super::client::is_format_char(*c))
        .take(128)
        .collect();
    let name = match name.trim() {
        "" => "Porch machine".into(),
        _ => name,
    };
    let value = Machine {
        id: random()?,
        name,
    };
    write(dir, "discovery-machine.json", &serde_json::to_vec(&value)?)?;
    Ok(value)
}
pub fn identity() -> Result<Machine> {
    machine(&state::dir())
}
/// A literal private, CGNAT, ULA, link-local or loopback address is mandatory.
pub fn validate_bind(bind: &str) -> Result<IpAddr> {
    let ip: IpAddr = bind
        .parse()
        .context("discovery --bind requires an IP address on the intended interface")?;
    let allowed = match ip {
        IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local() || tailnet_v4(v),
        IpAddr::V6(v) => v.is_loopback() || v.is_unique_local() || v.is_unicast_link_local(),
    };
    if !allowed || ip.is_unspecified() || ip.is_multicast() {
        bail!("discovery must bind one explicit private LAN, tailnet or loopback IP; wildcard/public binds are refused")
    }
    Ok(ip)
}
pub fn configure(value: ServerConfig) -> Result<()> {
    validate_bind(&value.bind)?;
    if value.port == 0 {
        bail!("discovery port must be 1-65535")
    }
    identity()?;
    ensure_certificate(&state::dir(), &value.bind)?;
    save_config(&value)
}
fn save_config(value: &ServerConfig) -> Result<()> {
    write(&state::dir(), CONFIG, &serde_json::to_vec_pretty(value)?)
}
pub fn config() -> Result<Option<ServerConfig>> {
    read(&state::dir().join(CONFIG))
}
/// Pairing is consent to share apps; the running agent reads this per request.
pub fn set_share_apps(share: bool) -> Result<()> {
    set_share_apps_in(&state::dir(), share)
}
fn set_share_apps_in(dir: &Path, share: bool) -> Result<()> {
    let mut value = read::<ServerConfig>(&dir.join(CONFIG))?.context("discovery is disabled")?;
    if value.share_apps != share {
        value.share_apps = share;
        write(dir, CONFIG, &serde_json::to_vec_pretty(&value)?)?;
    }
    Ok(())
}
fn private_v4(ip: std::net::Ipv4Addr) -> bool {
    ip.is_private() && !ip.is_loopback()
}
fn tailnet_v4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}
#[cfg(unix)]
fn interface_addresses() -> Vec<std::net::Ipv4Addr> {
    let mut out = Vec::new();
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates a list we walk read-only and free exactly once.
    unsafe {
        if libc::getifaddrs(&mut list) != 0 {
            return out;
        }
        let mut cursor = list;
        while !cursor.is_null() {
            let entry = &*cursor;
            if !entry.ifa_addr.is_null()
                && i32::from((*entry.ifa_addr).sa_family) == libc::AF_INET
                && entry.ifa_flags & (libc::IFF_UP as libc::c_uint) != 0
            {
                let addr = &*(entry.ifa_addr as *const libc::sockaddr_in);
                out.push(std::net::Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)));
            }
            cursor = entry.ifa_next;
        }
        libc::freeifaddrs(list);
    }
    out
}
#[cfg(windows)]
fn interface_addresses() -> Vec<std::net::Ipv4Addr> {
    crate::win_net::interface_addresses()
}
#[cfg(not(any(unix, windows)))]
fn interface_addresses() -> Vec<std::net::Ipv4Addr> {
    vec![]
}
/// The local source address the OS would use to reach `target`. A UDP connect
/// selects a route without sending any packet.
fn route_source(target: IpAddr) -> Option<IpAddr> {
    let any = if target.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = std::net::UdpSocket::bind(any).ok()?;
    socket.connect(SocketAddr::new(target, 9)).ok()?;
    Some(socket.local_addr().ok()?.ip())
}
/// Choose the private interface to share on: the one that reaches `peer` when
/// known, otherwise the Tailscale 100.x address, otherwise the primary private
/// LAN address. Public and wildcard addresses are never chosen.
pub fn auto_bind(peer: Option<IpAddr>) -> Result<IpAddr> {
    if let Some(peer) = peer {
        if peer.is_loopback() {
            return Ok(peer);
        }
        if let Some(ip) = route_source(peer).filter(|ip| validate_bind(&ip.to_string()).is_ok()) {
            return Ok(ip);
        }
    }
    let all = interface_addresses();
    let primary = || match route_source(IpAddr::from([1, 1, 1, 1])) {
        Some(IpAddr::V4(ip)) if private_v4(ip) => Some(ip),
        _ => None,
    };
    (all.iter().copied().find(|ip| tailnet_v4(*ip)))
        .or_else(primary)
        .or_else(|| all.iter().copied().find(|ip| private_v4(*ip)))
        .map(IpAddr::V4)
        .context(
            "no private LAN or Tailscale address found; connect to a network or pass --bind IP",
        )
}
pub fn disable() -> Result<()> {
    match fs::remove_file(state::dir().join(CONFIG)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}
fn ensure_certificate(dir: &Path, bind: &str) -> Result<()> {
    let _lock = lock(dir)?;
    let cert = dir.join("discovery-cert.pem");
    let key = dir.join("discovery-key.pem");
    if cert.exists() && key.exists() {
        return Ok(());
    }
    if cert.exists() || key.exists() {
        bail!("discovery certificate/key incomplete; restore both files or explicitly reset discovery identity")
    }
    let pair = rcgen::generate_simple_self_signed(vec![bind.into(), "porch-agent.local".into()])?;
    write(
        dir,
        "discovery-key.pem",
        pair.key_pair.serialize_pem().as_ref(),
    )?;
    write(dir, "discovery-cert.pem", pair.cert.pem().as_ref())
}
fn cert_der(dir: &Path) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
    let bytes = fs::read(dir.join("discovery-cert.pem"))?;
    Ok(crate::pem::certs(&mut bytes.as_slice()).collect::<std::io::Result<_>>()?)
}
pub fn fingerprint() -> Result<String> {
    let bind = config()?
        .context("discovery is disabled; enable it with an explicit bind first")?
        .bind;
    ensure_certificate(&state::dir(), &bind)?;
    fingerprint_in(&state::dir())
}
fn fingerprint_in(dir: &Path) -> Result<String> {
    let cert = cert_der(dir)?;
    let first = cert.first().context("missing discovery certificate")?;
    Ok(hex(&Sha256::digest(first)))
}
pub struct PairingCode {
    pub id: String,
    pub code: String,
    pub expires: u64,
}
fn six_digits() -> Result<String> {
    // Rejection sampling keeps every code equally likely.
    loop {
        let mut bytes = [0u8; 4];
        getrandom::fill(&mut bytes)
            .map_err(|e| anyhow::anyhow!("secure random generation: {e}"))?;
        let value = u32::from_le_bytes(bytes);
        if value < u32::MAX - (u32::MAX % 1_000_000) {
            return Ok(format!("{:06}", value % 1_000_000));
        }
    }
}
/// Open (or replace) the single pairing window and return its one-time code.
pub fn open_pairing() -> Result<PairingCode> {
    config()?.context("discovery is disabled")?;
    open_pairing_in(&state::dir(), PAIR_CODE_LIFETIME)
}
fn open_pairing_in(dir: &Path, lifetime: u64) -> Result<PairingCode> {
    let _lock = lock(dir)?;
    let id = random()?;
    let salt = random()?;
    let code = six_digits()?;
    let mut auth = load_auth(dir)?;
    if let Some(old) = auth.pairing.as_ref().map(|w| w.expires) {
        // Whoever was showing the old code learns why it stopped working.
        auth.close(unless_expired(old, PairState::Replaced), None);
    }
    let expires = now() + lifetime;
    auth.pairing = Some(PairingWindow {
        hash: super::pake::password(&salt, &code),
        salt,
        id: id.clone(),
        expires,
        failures: 0,
    });
    save_auth(dir, &auth)?;
    Ok(PairingCode { id, code, expires })
}
/// Where one pairing code stands, as `porch pair status` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingProgress {
    pub state: PairState,
    pub reason: Option<String>,
    pub expires: Option<u64>,
    pub peer: Option<Machine>,
}
impl PairingProgress {
    pub fn message(&self) -> String {
        closed_message(self.state, self.reason.as_deref())
    }
}
pub fn pairing_progress(id: &str) -> Result<PairingProgress> {
    pairing_progress_in(&state::dir(), id)
}
fn pairing_progress_in(dir: &Path, id: &str) -> Result<PairingProgress> {
    let auth = load_auth(dir)?;
    Ok(progress_of(&auth, id))
}
fn progress_of(auth: &Auth, id: &str) -> PairingProgress {
    if let Some(result) = auth.pairing_result.as_ref().filter(|r| r.id == id) {
        return PairingProgress {
            state: result.state(),
            reason: result.reason(),
            expires: result.expires,
            peer: result.paired.as_ref().map(|name| Machine {
                id: result.peer_id.clone().unwrap_or_default(),
                name: name.clone(),
            }),
        };
    }
    let progress = |state, reason: Option<&str>, expires| PairingProgress {
        state,
        reason: reason.map(str::to_owned),
        expires,
        peer: None,
    };
    match auth.pairing.as_ref().filter(|w| w.id == id) {
        Some(w) if w.failures >= PAIR_CODE_MAX_FAILURES => progress(
            PairState::Cancelled,
            Some("too_many_failures"),
            Some(w.expires),
        ),
        Some(w) => progress(
            unless_expired(w.expires, PairState::Waiting),
            None,
            Some(w.expires),
        ),
        // Replaced, revoked, or an ID this machine never issued.
        None => progress(PairState::Replaced, None, None),
    }
}
/// Cancel a code (Ctrl-C, `porch pair cancel`). Idempotent: a code that already
/// closed or paired keeps its outcome, which is returned.
pub fn close_pairing(id: &str) -> Result<PairingProgress> {
    close_pairing_in(&state::dir(), id)
}
fn close_pairing_in(dir: &Path, id: &str) -> Result<PairingProgress> {
    let _lock = lock(dir)?;
    let mut auth = load_auth(dir)?;
    if let Some(w) = auth.pairing.as_ref().filter(|w| w.id == id) {
        let state = unless_expired(w.expires, PairState::Cancelled);
        auth.close(state, (state == PairState::Cancelled).then_some("user"));
        save_auth(dir, &auth)?;
    }
    Ok(progress_of(&auth, id))
}
/// The open window's public salt and SPAKE2 password, if a code is showing.
fn open_window(dir: &Path) -> Option<(String, String)> {
    open_window_state(dir).map(|w| (w.salt, w.hash))
}
fn open_window_state(dir: &Path) -> Option<PairingWindow> {
    load_auth(dir)
        .ok()
        .and_then(|a| a.pairing)
        .filter(|w| w.expires > now() && w.failures < PAIR_CODE_MAX_FAILURES && !w.salt.is_empty())
}
enum CodeOutcome {
    Accepted(String),
    Closed,
    /// The code was right but this machine has no room for another client.
    Full,
}
/// Count a failed key confirmation (a wrong code) against the window `salt`.
/// Five close it, even for the right code.
fn code_failed(dir: &Path, salt: &str) -> Result<()> {
    let _lock = lock(dir)?;
    let mut auth = load_auth(dir)?;
    let Some(window) = auth.pairing.as_mut().filter(|w| equal(&w.salt, salt)) else {
        return Ok(());
    };
    window.failures += 1;
    if window.failures >= PAIR_CODE_MAX_FAILURES {
        auth.close(PairState::Cancelled, Some("too_many_failures"));
    }
    save_auth(dir, &auth)
}
/// The joiner proved the code but claims the identity of another paired
/// machine: close the window so whoever shows the code learns why.
fn code_conflict(dir: &Path, salt: &str) -> Result<()> {
    let _lock = lock(dir)?;
    let mut auth = load_auth(dir)?;
    if !auth.pairing.as_ref().is_some_and(|w| equal(&w.salt, salt)) {
        return Ok(());
    }
    auth.close(PairState::Cancelled, Some("already_paired"));
    save_auth(dir, &auth)
}
/// The joiner proved the code for window `salt`: consume the window and enroll
/// a new bearer labelled with the peer's machine ID. `replaces` is set when it
/// is a paired machine pairing again (the same certificate), whose previous
/// credentials it replaces; otherwise credentials labelled with its ID stay.
fn code_accepted(dir: &Path, salt: &str, peer: &Machine, replaces: bool) -> Result<CodeOutcome> {
    let _lock = lock(dir)?;
    let mut auth = load_auth(dir)?;
    let Some(window) = auth.pairing.as_ref().filter(|w| equal(&w.salt, salt)) else {
        return Ok(CodeOutcome::Closed);
    };
    let (id, expires) = (window.id.clone(), window.expires);
    if window.expires <= now() || window.failures >= PAIR_CODE_MAX_FAILURES {
        let (state, reason) = if window.failures >= PAIR_CODE_MAX_FAILURES {
            (PairState::Cancelled, Some("too_many_failures"))
        } else {
            (PairState::Expired, None)
        };
        auth.close(state, reason);
        save_auth(dir, &auth)?;
        return Ok(CodeOutcome::Closed);
    }
    // Re-pairing replaces this machine's previous credential.
    let stale: Vec<String> = auth
        .labels
        .iter()
        .filter(|(_, m)| replaces && **m == peer.id)
        .map(|(d, _)| d.clone())
        .collect();
    let mut clients = auth.clients.clone();
    clients.retain(|c| !stale.contains(c));
    if clients.len() >= MAX_CLIENTS {
        auth.close(PairState::Cancelled, Some("host_full"));
        save_auth(dir, &auth)?;
        return Ok(CodeOutcome::Full);
    }
    auth.pairing = None;
    auth.clients = clients;
    auth.labels.retain(|d, _| !stale.contains(d));
    let bearer = auth.issue(Some(&peer.id))?;
    auth.pairing_result = Some(PairingResult {
        id,
        paired: Some(peer.name.clone()),
        state: Some(PairState::Accepted),
        peer_id: Some(peer.id.clone()),
        bearer: Some(digest(&bearer)),
        expires: Some(expires),
        ..PairingResult::default()
    });
    save_auth(dir, &auth)?;
    Ok(CodeOutcome::Accepted(bearer))
}
/// The host could not store the joiner after accepting its code: take back the
/// credential and report the code as cancelled for lack of room.
fn reject_accepted(dir: &Path, bearer: &str, reason: &str) -> Result<()> {
    let _lock = lock(dir)?;
    let mut auth = load_auth(dir)?;
    let hash = digest(bearer);
    auth.clients.retain(|c| *c != hash);
    auth.labels.remove(&hash);
    if let Some(r) = auth
        .pairing_result
        .as_mut()
        .filter(|r| r.bearer.as_deref() == Some(hash.as_str()))
    {
        *r = PairingResult::closed(
            r.id.clone(),
            r.expires.unwrap_or_default(),
            PairState::Cancelled,
            Some(reason),
        );
    }
    save_auth(dir, &auth)
}
/// Joining side: issue a credential the host will use to reach this machine.
pub fn mint_client(label: &str) -> Result<String> {
    mint_client_in(&state::dir(), label)
}
fn mint_client_in(dir: &Path, label: &str) -> Result<String> {
    let _lock = lock(dir)?;
    let mut auth = load_auth(dir)?;
    auth.check_room()?;
    let bearer = auth.issue(Some(label))?;
    save_auth(dir, &auth)?;
    Ok(bearer)
}
/// Bind a minted credential to the machine that accepted it, replacing older ones.
pub fn label_client(bearer: &str, machine_id: &str) -> Result<()> {
    let dir = &state::dir();
    let _lock = lock(dir)?;
    let mut auth = load_auth(dir)?;
    let own = digest(bearer);
    let stale: Vec<String> = auth
        .labels
        .iter()
        .filter(|(d, m)| **m == machine_id && **d != own)
        .map(|(d, _)| d.clone())
        .collect();
    auth.clients.retain(|c| !stale.contains(c));
    auth.labels.retain(|d, _| !stale.contains(d));
    auth.labels.insert(own, machine_id.into());
    save_auth(dir, &auth)
}
pub fn revoke_bearer(bearer: &str) -> Result<()> {
    revoke_where(&state::dir(), |d, _| d == digest(bearer)).map(|_| ())
}
/// What revoking one machine's access did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Revoked {
    /// Credentials issued to that machine, now revoked.
    pub revoked: usize,
    /// Credentials whose machine isn't recorded (enrolled with `porch peers
    /// add` from Porch 0.5.2 or earlier, or left by an interrupted pairing).
    /// Any of them could be that machine's.
    pub unidentified: usize,
}
/// Revoke every credential this machine issued to `machine_id`.
pub fn revoke_machine(machine_id: &str) -> Result<Revoked> {
    revoke_machine_in(&state::dir(), machine_id)
}
fn revoke_machine_in(dir: &Path, machine_id: &str) -> Result<Revoked> {
    let revoked = revoke_where(dir, |_, m| m == Some(machine_id))?;
    let auth = load_auth(dir)?;
    let unidentified = auth
        .clients
        .iter()
        .filter(|d| auth.labels.get(*d).is_none_or(|m| m == PENDING_LABEL))
        .count();
    Ok(Revoked {
        revoked,
        unidentified,
    })
}
/// Label of a credential minted for a pairing that hasn't finished yet.
pub const PENDING_LABEL: &str = "pending";
/// Remove the credentials `f` selects; returns how many.
fn revoke_where(dir: &Path, f: impl Fn(&str, Option<&str>) -> bool) -> Result<usize> {
    let _lock = lock(dir)?;
    let mut auth = load_auth(dir)?;
    let labels = auth.labels.clone();
    let before = auth.clients.len();
    auth.clients
        .retain(|d| !f(d, labels.get(d).map(String::as_str)));
    auth.labels.retain(|d, m| !f(d, Some(m)));
    save_auth(dir, &auth)?;
    Ok(before - auth.clients.len())
}
pub fn create_pairing_token() -> Result<String> {
    config()?.context("discovery is disabled")?;
    let dir = &state::dir();
    let _lock = lock(dir)?;
    let token = random()?;
    let mut auth = load_auth(dir)?;
    auth.invitation = Some(Invitation {
        hash: digest(&token),
        expires: now() + PAIR_LIFETIME,
    });
    save_auth(dir, &auth)?;
    Ok(token)
}
pub fn revoke_clients() -> Result<()> {
    let dir = &state::dir();
    let _lock = lock(dir)?;
    save_auth(dir, &Auth::default())
}
/// Authenticate a bearer. The first request made with the credential a pairing
/// code just issued proves the joiner stored it, which completes that pairing.
fn authorize(dir: &Path, token: &str) -> Result<bool> {
    if token.len() != 64 {
        return Ok(false);
    }
    let hash = digest(token);
    let auth = read_cached::<Auth>(&dir.join(AUTH))?.unwrap_or_default();
    if !auth.clients.iter().any(|v| equal(v, &hash)) {
        return Ok(false);
    }
    let confirms = |auth: &Auth| {
        auth.pairing_result.as_ref().is_some_and(|r| {
            r.state == Some(PairState::Accepted) && r.bearer.as_deref() == Some(hash.as_str())
        })
    };
    if confirms(&auth) {
        let _lock = lock(dir)?;
        let mut auth = load_auth(dir)?;
        if confirms(&auth) {
            if let Some(r) = auth.pairing_result.as_mut() {
                r.state = Some(PairState::Paired);
                r.bearer = None;
            }
            save_auth(dir, &auth)?;
        }
    }
    Ok(true)
}
/// Explicit enrollment with a pair token. The credential is labelled with the
/// enrolling machine's ID when it sends one, so `porch unpair` can revoke it.
fn enroll(dir: &Path, token: &str, machine: Option<&str>) -> Result<Option<String>> {
    if token.len() != 64 {
        return Ok(None);
    }
    let _lock = lock(dir)?;
    let mut auth = load_auth(dir)?;
    if !auth
        .invitation
        .as_ref()
        .is_some_and(|v| v.expires > now() && equal(&v.hash, &digest(token)))
    {
        return Ok(None);
    }
    auth.check_room()?;
    let bearer = auth.issue(machine)?;
    auth.invitation = None;
    save_auth(dir, &auth)?;
    Ok(Some(bearer))
}
fn running(dir: &Path) -> bool {
    read::<ProcessIdentity>(&dir.join("proxy.identity"))
        .ok()
        .flatten()
        .is_some_and(|p| {
            state::matches(&p)
                && fs::read_to_string(dir.join("proxy.ready"))
                    .ok()
                    .is_some_and(|v| v.trim() == p.pid.to_string())
        })
}
fn route_id(machine: &Machine, name: &str) -> String {
    digest(&format!("{}\0{name}", machine.id))
}
fn route_url(settings: &ProxySettings, name: &str) -> String {
    match name.split_once('/') {
        Some((name, path)) if !path.is_empty() => format!("{}/{path}", settings.url(name)),
        Some((name, _)) => settings.url(name),
        None => settings.url(name),
    }
}
/// The app catalog. `for_peer` is the copy sent to paired machines, which
/// never mentions private apps; the local copy (tray, `porch open`) keeps them.
fn catalog(dir: &Path, machine: Machine, share: bool, for_peer: bool) -> Result<Catalog> {
    use crate::health::Health as H;
    let data: State = read(&dir.join("state.json"))?.unwrap_or_default();
    let settings: ProxySettings = read(&dir.join("proxy.json"))?.unwrap_or_default();
    let proxy_running = running(dir);
    let procs = crate::health::processes();
    let apps = data
        .routes
        .iter()
        .filter(|route| !(for_peer && data.private.contains(&route.name)))
        .take(MAX_ROUTES)
        .map(|route| {
            let alive = state::route_alive(&data, route);
            let supported = route_target(route).is_ok();
            let private = data.private.contains(&route.name);
            let remote_access = share && alive && supported && !private;
            App {
                id: route_id(&machine, &route.name),
                name: route.name.clone(),
                local_url: route_url(&settings, &route.name),
                // Same check as `porch list`, so the menu agrees with the CLI.
                health: match crate::health::evaluate(&data, route, &procs) {
                    H::Ok => Health::Healthy,
                    H::NotListening => Health::Unreachable,
                    H::Stopped | H::Dead { .. } => Health::Stopped,
                },
                remote_access,
                unavailable_reason: [
                    (private, "Private to this machine (--private)"),
                    (!alive, "App process is stopped"),
                    (
                        !share,
                        "Local only; remote app transport is disabled on this machine",
                    ),
                    (!supported, ELSEWHERE),
                ]
                .into_iter()
                .find_map(|(unavailable, why)| unavailable.then(|| why.into())),
            }
        })
        .collect();
    Ok(Catalog {
        version: PROTOCOL_VERSION,
        machine,
        apps,
        proxy_running,
        generated_at: now(),
    })
}
pub fn local_catalog() -> Result<Catalog> {
    let dir = state::dir();
    let machine = machine(&dir)?;
    catalog(
        &dir,
        machine,
        config()?.is_some_and(|c| c.share_apps),
        false,
    )
}
/// Return a plain-text response from a request handler.
macro_rules! reply {
    ($status:ident, $message:expr) => {
        return Ok(response(StatusCode::$status, $message))
    };
}
fn response(status: StatusCode, message: impl Into<Bytes>) -> Response<Body> {
    let mut r = Response::new(
        Full::new(message.into())
            .map_err(|e: Infallible| match e {})
            .boxed_unsync(),
    );
    *r.status_mut() = status;
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}
fn json_response(status: StatusCode, bytes: Vec<u8>) -> Response<Body> {
    let mut r = response(status, bytes);
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    r
}
fn json<T: Serialize>(value: &T) -> Response<Body> {
    match serde_json::to_vec(value) {
        Ok(bytes) if bytes.len() <= MAX_BODY => json_response(StatusCode::OK, bytes),
        _ => response(StatusCode::INTERNAL_SERVER_ERROR, "catalog unavailable"),
    }
}
fn route_target(route: &Route) -> Result<url::Url> {
    let target = if route.target.contains("://") {
        route.target.clone()
    } else {
        format!("http://{}", route.target)
    };
    let target = url::Url::parse(&target)?;
    if !matches!(target.scheme(), "http" | "https")
        || target.host().is_none()
        || !target.username().is_empty()
        || target.password().is_some()
    {
        bail!("unsupported route target")
    };
    // Paired machines may only reach apps on this machine. An alias to another
    // host (a LAN service, a cloud metadata address) must not become a relay.
    let local = match target.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if !local {
        bail!("route target is not on this machine")
    }
    Ok(target)
}
fn strip(headers: &mut header::HeaderMap) {
    const PROTECTED: &[&str] = &[
        "content-length",
        "host",
        "content-type",
        "authorization",
        "cookie",
        "set-cookie",
    ];
    let named: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|v| v.trim().to_owned())
        .filter(|s| !s.is_empty() && !PROTECTED.iter().any(|p| s.eq_ignore_ascii_case(p)))
        .collect();
    for name in named {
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
/// Headers through which a client could claim another address, host, scheme
/// or path to the app. A paired machine's request never carries them through.
fn strip_forwarding(headers: &mut header::HeaderMap) {
    remove_where(headers, |h| {
        h.starts_with("x-forwarded-")
            || h.starts_with("x-original-")
            || matches!(
                h,
                "forwarded"
                    | "x-real-ip"
                    | "x-client-ip"
                    | "true-client-ip"
                    | "x-rewrite-url"
                    | "x-host"
                    | "x-proxyuser-ip"
                    | "cf-connecting-ip"
                    | "fastly-client-ip"
                    | "x-cluster-client-ip"
            )
    });
}
fn remove_where(headers: &mut header::HeaderMap, f: impl Fn(&str) -> bool) {
    let names: Vec<_> = headers.keys().filter(|h| f(h.as_str())).cloned().collect();
    for name in names {
        headers.remove(name);
    }
}
#[derive(Clone)]
struct ContextState {
    dir: PathBuf,
    machine: Machine,
    /// Used when no config file exists (tests); the config file wins so that
    /// `porch pair` can turn sharing on without restarting the agent.
    share_apps: bool,
    client: Upstream,
    /// For `--upstream` aliases: verified, and `--insecure` (loopback only).
    loopback: crate::upstream::LoopbackClient<Body>,
    loopback_insecure: crate::upstream::LoopbackClient<Body>,
    tunnels: Arc<tokio::sync::Semaphore>,
    attempts: Arc<Mutex<HashMap<IpAddr, VecDeque<Instant>>>>,
    /// In-progress code-pairing key exchanges.
    sessions: Arc<Mutex<Sessions>>,
    catalog: Arc<tokio::sync::Mutex<Option<CatalogCopy>>>,
}
#[derive(Default)]
struct Sessions {
    /// By random session ID.
    live: HashMap<String, PairSession>,
    /// Key confirmations being checked right now. Each may become a wrong
    /// guess, so together with the window's recorded failures they never
    /// exceed the cap.
    checking: u32,
}
impl Sessions {
    fn expire(&mut self) {
        self.live
            .retain(|_, s| s.started.elapsed() < PAIR_SESSION_LIFETIME);
    }
    /// Drop the oldest exchange that hasn't proved the code yet, among those
    /// `f` selects. Proved ones are kept: they hold the right code.
    fn evict_oldest(&mut self, f: impl Fn(&PairSession) -> bool) -> bool {
        let oldest = self
            .live
            .iter()
            .filter(|(_, s)| !s.confirmed && f(s))
            .min_by_key(|(_, s)| s.started)
            .map(|(id, _)| id.clone());
        oldest.is_some_and(|id| self.live.remove(&id).is_some())
    }
}
type CatalogKey = (
    bool,
    Option<super::client::FileVersion>,
    Option<super::client::FileVersion>,
);
type CatalogCopy = (Instant, CatalogKey, Catalog);
const CATALOG_REUSE: Duration = Duration::from_secs(1);
/// How long an app may take to start its response after the last upload
/// data arrived. Long-polls and slow renders fit; a hung app still ends.
const RESPONSE_IDLE: Duration = Duration::from_secs(300);
struct PairSession {
    salt: String,
    key: super::pake::Key,
    confirmed: bool,
    started: Instant,
    source: IpAddr,
}
/// A key exchange must finish within this time (the joiner may start its agent).
const PAIR_SESSION_LIFETIME: Duration = Duration::from_secs(60);
const MAX_PAIR_SESSIONS: usize = 16;
/// Unproved exchanges one source address may hold; a new one replaces its oldest.
const MAX_PAIR_SESSIONS_PER_SOURCE: usize = 2;
/// Releases a counted key confirmation however its check ends.
struct Checking<'a>(&'a Mutex<Sessions>);
impl Drop for Checking<'_> {
    fn drop(&mut self) {
        let mut all = locked(self.0);
        all.checking = all.checking.saturating_sub(1);
    }
}
impl ContextState {
    fn new(dir: &Path, machine: Machine, share_apps: bool, tunnels: usize) -> Result<Self> {
        Ok(Self {
            dir: dir.to_owned(),
            machine,
            share_apps,
            client: upstream(dir)?,
            loopback: crate::upstream::client(tls_roots(dir)?),
            loopback_insecure: crate::upstream::client(crate::upstream::insecure_tls()?),
            tunnels: Arc::new(tokio::sync::Semaphore::new(tunnels)),
            attempts: Arc::default(),
            sessions: Arc::default(),
            catalog: Arc::default(),
        })
    }
    /// A joining machine's claimed identity is well formed and not ours.
    fn valid_peer(&self, m: &Machine) -> bool {
        super::client::validate_machine(m).is_ok()
            && m.id != self.machine.id
            && m.id != PENDING_LABEL
    }
    fn sessions(&self) -> std::sync::MutexGuard<'_, Sessions> {
        locked(&self.sessions)
    }
    fn take_session(&self, id: &str) -> Option<PairSession> {
        let mut all = self.sessions();
        all.expire();
        all.live.remove(id)
    }
    fn sharing(&self) -> bool {
        read_cached::<ServerConfig>(&self.dir.join(CONFIG))
            .ok()
            .flatten()
            .map_or(self.share_apps, |c| c.share_apps)
    }
    /// The catalog for paired machines. Building it runs `ps` and probes
    /// every app, so a copy is reused for a second while sharing and the
    /// route and proxy files are unchanged, and concurrent requests share one
    /// build. It never decides access: each relayed request is checked itself.
    async fn peer_catalog(&self, share: bool) -> Result<Catalog> {
        let key = (
            share,
            super::client::file_version(&self.dir.join("state.json")),
            super::client::file_version(&self.dir.join("proxy.json")),
        );
        let mut cached = self.catalog.lock().await;
        if let Some((at, k, catalog)) = cached.as_ref() {
            if *k == key && at.elapsed() < CATALOG_REUSE {
                return Ok(catalog.clone());
            }
        }
        let (dir, machine) = (self.dir.clone(), self.machine.clone());
        let catalog =
            tokio::task::spawn_blocking(move || catalog(&dir, machine, share, true)).await??;
        *cached = Some((Instant::now(), key, catalog.clone()));
        Ok(catalog)
    }
    /// Per-source pairing rate limit, independent of the per-window failure cap.
    fn allow_attempt(&self, source: IpAddr) -> bool {
        let mut all = locked(&self.attempts);
        // `Instant` can be younger than a minute (Windows counts from boot),
        // where subtracting would panic.
        if let Some(cutoff) = Instant::now().checked_sub(Duration::from_secs(60)) {
            all.retain(|_, v| {
                v.retain(|t| *t > cutoff);
                !v.is_empty()
            });
        }
        // Too many sources to track: forget the one seen longest ago rather
        // than refusing everyone. Each key exchange still allows one guess and
        // the code's own cap still holds.
        if all.len() >= MAX_ATTEMPT_SOURCES && !all.contains_key(&source) {
            let oldest = all
                .iter()
                .min_by_key(|(_, v)| v.back().copied())
                .map(|(ip, _)| *ip);
            if let Some(ip) = oldest {
                all.remove(&ip);
            }
        }
        let entry = all.entry(source).or_default();
        if entry.len() >= PAIR_RATE_LIMIT {
            return false;
        }
        entry.push_back(Instant::now());
        true
    }
}
async fn small_body<T: serde::de::DeserializeOwned>(
    req: Request<Incoming>,
    limit: usize,
) -> Option<T> {
    let body = tokio::time::timeout(
        Duration::from_secs(5),
        Limited::new(req.into_body(), limit).collect(),
    )
    .await
    .ok()?
    .ok()?
    .to_bytes();
    serde_json::from_slice(&body).ok()
}
fn valid_secret(token: &str) -> bool {
    (32..=512).contains(&token.len())
        && token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}
/// `/v1/pair-code` errors: JSON with a stable code. Status codes match the
/// plain-text bodies of older agents.
fn pair_error(status: StatusCode, code: &str, message: &str) -> Response<Body> {
    let error = PairCodeErrorBody {
        code: code.into(),
        message: message.into(),
    };
    json_response(
        status,
        serde_json::to_vec(&PairCodeError { error }).unwrap_or_default(),
    )
}
fn host_full() -> Response<Body> {
    let message = "cannot store the pairing machine; remove an unused peer and retry";
    pair_error(StatusCode::CONFLICT, "host_full", message)
}
fn bad_pairing_request() -> Response<Body> {
    pair_error(StatusCode::BAD_REQUEST, "protocol", BAD_PAIRING)
}
fn not_waiting(message: &str) -> Response<Body> {
    pair_error(StatusCode::GONE, "not_waiting", message)
}
const BAD_PAIRING: &str = "invalid pairing request";
const SESSION_EXPIRED: &str = "pairing session expired; run porch pair CODE again";
const NOT_WAITING: &str = "this machine is not waiting to pair; run porch pair on it";
fn rate_limited() -> Response<Body> {
    pair_error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", RATE_LIMITED)
}
/// Step 1: answer the joiner's SPAKE2 message. Nothing here reveals the code
/// or lets a caller test a guess; only a key confirmation (step 2) does.
async fn pair_start(
    req: Request<Incoming>,
    context: &ContextState,
    source: IpAddr,
) -> Result<Response<Body>> {
    let Some(input) = small_body::<PairStart>(req, 1024).await else {
        return Ok(bad_pairing_request());
    };
    if input.pairing != PAIRING_VERSION {
        return Ok(pair_error(
            StatusCode::BAD_REQUEST,
            "protocol",
            "unsupported pairing protocol; update Porch on both machines",
        ));
    }
    let Some((salt, password)) = open_window(&context.dir) else {
        return Ok(not_waiting(NOT_WAITING));
    };
    if !equal(&salt, &input.salt) {
        return Ok(not_waiting(
            "the pairing code on this machine changed; enter the new code",
        ));
    }
    let Ok((msg, key)) = super::pake::host_respond(&password, &input.msg) else {
        return Ok(bad_pairing_request());
    };
    let session = random()?;
    let mut all = context.sessions();
    all.expire();
    // Abandoned exchanges must not fill the table: one source keeps only its
    // newest few, and a full table drops the oldest unproved one.
    let ours = |s: &PairSession| s.source == source;
    while all
        .live
        .values()
        .filter(|s| ours(s) && !s.confirmed)
        .count()
        >= MAX_PAIR_SESSIONS_PER_SOURCE
        && all.evict_oldest(ours)
    {}
    if all.live.len() >= MAX_PAIR_SESSIONS && !all.evict_oldest(|_| true) {
        return Ok(rate_limited());
    }
    all.live.insert(
        session.clone(),
        PairSession {
            salt,
            key,
            confirmed: false,
            started: Instant::now(),
            source,
        },
    );
    Ok(json(&PairStarted { session, msg }))
}
/// Step 2: the joiner proves the key, bound to the certificate it pinned. A
/// wrong proof is a wrong code (counted); a relaying interceptor presenting
/// another certificate fails the same way. Only then does the host prove itself.
async fn pair_confirm(req: Request<Incoming>, context: &ContextState) -> Result<Response<Body>> {
    let Some(input) = small_body::<PairConfirm>(req, 1024).await else {
        return Ok(bad_pairing_request());
    };
    let pin = super::client::normalize_pin(&fingerprint_in(&context.dir)?)?;
    // Count the guess before testing it, atomically with reading the window's
    // failures: concurrent confirmations can't test more codes than the cap,
    // and none is tested once the code is closed.
    let (mut session, checking) = {
        let mut all = context.sessions();
        all.expire();
        let Some(session) = all.live.remove(&input.session).filter(|s| !s.confirmed) else {
            return Ok(not_waiting(SESSION_EXPIRED));
        };
        let Some(window) =
            open_window_state(&context.dir).filter(|w| equal(&w.salt, &session.salt))
        else {
            return Ok(not_waiting(NOT_WAITING));
        };
        if window.failures + all.checking >= PAIR_CODE_MAX_FAILURES {
            return Ok(rate_limited());
        }
        all.checking += 1;
        (session, Checking(&context.sessions))
    };
    let right = session.key.check_joiner_confirm(&pin, &input.confirm);
    if !right {
        code_failed(&context.dir, &session.salt)?;
    }
    drop(checking);
    if !right {
        let status = StatusCode::UNAUTHORIZED;
        return Ok(pair_error(status, "wrong_code", "wrong pairing code"));
    }
    if open_window(&context.dir).is_none_or(|(salt, _)| !equal(&salt, &session.salt)) {
        return Ok(not_waiting(NOT_WAITING));
    }
    let confirm = session.key.host_confirm(&pin);
    session.confirmed = true;
    context.sessions().live.insert(input.session, session);
    Ok(json(&PairConfirmed { confirm }))
}
/// Step 3: both sides proved the code. Store the joiner, enroll its credential.
async fn pair_finish(req: Request<Incoming>, context: &ContextState) -> Result<Response<Body>> {
    let Some(input) = small_body::<PairFinish>(req, 4096).await else {
        return Ok(bad_pairing_request());
    };
    let Some(session) = context.take_session(&input.session).filter(|s| s.confirmed) else {
        return Ok(not_waiting(SESSION_EXPIRED));
    };
    let peer_ok = context.valid_peer(&input.machine)
        && super::client::validate_endpoint(&input.endpoint).is_ok()
        && super::client::normalize_pin(&input.fingerprint).is_ok()
        && valid_secret(&input.token)
        && session.key.check_joiner_payload(
            &input.machine,
            &input.endpoint,
            &input.fingerprint,
            &input.token,
            &input.mac,
        );
    if !peer_ok {
        return Ok(bad_pairing_request());
    }
    // Machine IDs are public. A paired machine is replaced only by itself
    // (its pinned certificate), never by whoever claims its ID.
    let paired = super::client::peers_in(&context.dir)?;
    if let Some(conflict) =
        super::client::identity_conflict(&paired, &input.machine.id, &input.fingerprint)
    {
        code_conflict(&context.dir, &session.salt)?;
        return Ok(pair_error(
            StatusCode::CONFLICT,
            "already_paired",
            &format!(
                "a different machine is already paired here as {}; if this machine was reinstalled, run porch unpair for it on that machine, then pair again",
                conflict.existing.name
            ),
        ));
    }
    let replaces = paired.iter().any(|p| p.machine.id == input.machine.id);
    match code_accepted(&context.dir, &session.salt, &input.machine, replaces)? {
        CodeOutcome::Closed => Ok(not_waiting(NOT_WAITING)),
        CodeOutcome::Full => Ok(host_full()),
        CodeOutcome::Accepted(token) => {
            let pin = super::client::normalize_pin(&input.fingerprint)?;
            let peer = Peer {
                machine: input.machine,
                endpoint: input.endpoint,
                fingerprint: super::client::hex_pin(&pin),
                token: input.token,
                sources: vec![Source::Explicit],
                last_seen: now(),
                slug: String::new(),
            };
            if let Err(e) = super::client::upsert_peer_in(&context.dir, peer) {
                let conflict = e.is::<super::client::IdentityConflict>();
                let reason = if conflict {
                    "already_paired"
                } else {
                    "host_full"
                };
                reject_accepted(&context.dir, &token, reason)?;
                if conflict {
                    return Ok(pair_error(
                        StatusCode::CONFLICT,
                        "already_paired",
                        "a different machine is already paired here with this machine's ID",
                    ));
                }
                return Ok(host_full());
            }
            // Until a code is consumed and the peer stored, even existing
            // catalog-only peers must keep their previous access.
            if !context.sharing() {
                set_share_apps_in(&context.dir, true)?;
            }
            let mac = session.key.host_payload(&context.machine, &token);
            Ok(json(&PairFinished {
                version: PROTOCOL_VERSION,
                machine: context.machine.clone(),
                token,
                mac,
            }))
        }
    }
}
async fn request(
    mut req: Request<Incoming>,
    context: Arc<ContextState>,
    source: IpAddr,
    connection: &Connection,
) -> Result<Response<Body>> {
    if req.headers().contains_key(header::ORIGIN) {
        reply!(
            FORBIDDEN,
            "browser origins are not allowed on the agent API"
        );
    }
    if req.uri().path() == "/v1/pairing" && req.method() == Method::GET {
        let salt = open_window(&context.dir).map(|(salt, _)| salt);
        return Ok(json(&PairingStatus {
            version: PROTOCOL_VERSION,
            open: salt.is_some(),
            pairing: PAIRING_VERSION,
            salt,
        }));
    }
    // Each key exchange allows one guess, so limiting starts limits guesses;
    // confirm and finish need a session that a start created.
    let pairing = matches!(
        req.uri().path(),
        "/v1/pair" | "/v1/pair-code" | "/v1/pair-code/start"
    );
    if pairing && req.method() == Method::POST && !context.allow_attempt(source) {
        return Ok(if req.uri().path().starts_with("/v1/pair-code") {
            rate_limited()
        } else {
            response(StatusCode::TOO_MANY_REQUESTS, RATE_LIMITED)
        });
    }
    if req.method() == Method::POST {
        match req.uri().path() {
            // Version 1 sent the code and a live credential to whoever answered.
            // Refuse it without reading the body or touching the window.
            "/v1/pair-code" => {
                return Ok(pair_error(
                    StatusCode::UPGRADE_REQUIRED,
                    "protocol",
                    "this machine uses a newer, authenticated pairing protocol; update Porch on the joining machine",
                ))
            }
            "/v1/pair-code/start" => return pair_start(req, &context, source).await,
            "/v1/pair-code/confirm" => return pair_confirm(req, &context).await,
            "/v1/pair-code/finish" => return pair_finish(req, &context).await,
            _ => {}
        }
    }
    if req.uri().path() == "/v1/pair" && req.method() == Method::POST {
        let Some(input) = small_body::<PairRequest>(req, 1024).await else {
            reply!(BAD_REQUEST, BAD_PAIRING);
        };
        // Older clients send no machine; an invalid one is refused before the
        // single-use token is spent.
        if input
            .machine
            .as_ref()
            .is_some_and(|m| !context.valid_peer(m))
        {
            reply!(BAD_REQUEST, BAD_PAIRING);
        }
        let machine = input.machine.as_ref().map(|m| m.id.as_str());
        return Ok(match enroll(&context.dir, &input.token, machine) {
            Ok(Some(token)) => json(&PairResponse {
                version: PROTOCOL_VERSION,
                machine: context.machine.clone(),
                token,
            }),
            Ok(None) => response(StatusCode::UNAUTHORIZED, "invalid or expired pairing token"),
            Err(_) => response(
                StatusCode::CONFLICT,
                "enrollment unavailable; check local agent state",
            ),
        });
    }
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    if !token.is_some_and(|t| authorize(&context.dir, t).unwrap_or(false)) {
        reply!(
            UNAUTHORIZED,
            "pair this machine before requesting its catalog"
        );
    }
    connection.authenticated(source);
    if req.uri().path() == "/v1/catalog" && req.method() == Method::GET {
        return Ok(json(&context.peer_catalog(context.sharing()).await?));
    }
    if req.uri().path() == "/v1/unpair" && req.method() == Method::POST {
        // The caller forgets us; forget it too and revoke its credential.
        let bearer = token.unwrap_or_default().to_owned();
        let auth = load_auth(&context.dir)?;
        let machine = auth.labels.get(&digest(&bearer)).cloned();
        revoke_where(&context.dir, |d, _| d == digest(&bearer))?;
        if let Some(machine) = machine {
            let _ = super::client::remove_peer_in(&context.dir, &machine);
        }
        reply!(OK, "unpaired");
    }
    let Some((app_id, app_path)) = req
        .uri()
        .path()
        .strip_prefix("/v1/apps/")
        .and_then(|v| v.split_once("/proxy"))
    else {
        reply!(NOT_FOUND, "unknown agent endpoint");
    };
    if !app_path.is_empty() && !app_path.starts_with('/') {
        reply!(NOT_FOUND, "unknown app endpoint");
    }
    if !context.sharing() {
        reply!(FORBIDDEN, "remote app transport is disabled");
    }
    if app_id.len() != 64 {
        reply!(NOT_FOUND, "unknown app");
    }
    let data = read_cached::<State>(&context.dir.join("state.json"))?.unwrap_or_default();
    let Some(route) = data.routes.iter().find(|r| {
        route_id(&context.machine, &r.name) == app_id
            && !data.private.contains(&r.name)
            && state::route_alive(&data, r)
    }) else {
        reply!(NOT_FOUND, "app is no longer registered");
    };
    let settings =
        read_cached::<ProxySettings>(&context.dir.join("proxy.json"))?.unwrap_or_default();
    // The catalog never offers such a route; refuse it as sharing would.
    let Ok(target) = route_target(route) else {
        reply!(FORBIDDEN, ELSEWHERE);
    };
    let base = target.path().trim_end_matches('/');
    let app_path = if app_path.is_empty() { "/" } else { app_path };
    let query = req
        .uri()
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let path_and_query = format!("{base}{app_path}{query}");
    // `--upstream` aliases: the same scheme, Host and certificate policy as
    // the local proxy uses, still dialing only this computer.
    let upstream_spec = data.upstreams.get(&route.name).cloned();
    let uri = match &upstream_spec {
        Some(up) => {
            let port = target.port_or_known_default().unwrap_or(80);
            crate::upstream::request(up, port, &path_and_query).0
        }
        // Url::set_path would escape existing percent encodings: use the
        // validated target authority plus the raw app path.
        None => format!(
            "{}://{}{path_and_query}",
            target.scheme(),
            &target[url::Position::BeforeHost..url::Position::AfterPort],
        ),
    };
    let uri: hyper::Uri = uri.parse().context("invalid route URI")?;
    let websocket = req
        .headers()
        .get(header::UPGRADE)
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let tunnel_permit = match websocket.then(|| context.tunnels.clone().try_acquire_owned()) {
        Some(Err(_)) => {
            reply!(SERVICE_UNAVAILABLE, "app tunnel limit reached");
        }
        permit => permit.and_then(Result::ok),
    };
    let gzip =
        !websocket && req.method() != Method::HEAD && compression::accepts_gzip(req.headers());
    let downstream = websocket.then(|| hyper::upgrade::on(&mut req));
    let headers = req.headers_mut();
    let opted_in = headers.get("x-porch-prefetch").is_some_and(|v| v == "1");
    super::prefetch::strip(headers);
    let origin = headers.remove("x-porch-app-origin");
    let auth = headers.remove("x-porch-app-authorization");
    let original_host = headers.remove("x-porch-app-host");
    let original_proto = headers
        .remove("x-porch-app-proto")
        .filter(|v| v == "https" || v == "http");
    strip(headers);
    headers.remove(header::AUTHORIZATION);
    // Never let a bearer or arbitrary internal control header reach a development
    // app. The paired machine cannot speak for the client address, host or
    // scheme the app sees either; those are set below from what this agent knows.
    remove_where(headers, |h| h.starts_with("x-porch-app-"));
    strip_forwarding(headers);
    if let Some(v) = origin {
        headers.insert(header::ORIGIN, v);
    }
    if let Some(v) = auth {
        headers.insert(header::AUTHORIZATION, v);
    }
    let public = route_url(&settings, &route.name);
    let public = url::Url::parse(&public)?;
    let host = match upstream_spec.as_ref().and_then(|u| u.authority.clone()) {
        Some(authority) => authority,
        None => public[url::Position::BeforeHost..url::Position::AfterPort].to_owned(),
    };
    req.headers_mut().insert(header::HOST, host.parse()?);
    // The scheme and host the browser used on the paired machine, so apps
    // build correct redirects and secure cookies, and the paired machine's
    // address as the client.
    let proto = original_proto.unwrap_or(HeaderValue::from_static("http"));
    let forwarded_host = original_host
        .filter(|v| {
            v.to_str()
                .is_ok_and(|h| h.parse::<hyper::http::uri::Authority>().is_ok())
        })
        .unwrap_or(host.parse()?);
    let forwarded_port = forwarded_host
        .to_str()
        .ok()
        .and_then(|h| h.parse::<hyper::http::uri::Authority>().ok())
        .and_then(|a| a.port_u16())
        .unwrap_or(if proto == "https" { 443 } else { 80 });
    let headers = req.headers_mut();
    headers.insert("x-forwarded-for", source.to_string().parse()?);
    headers.insert("x-forwarded-host", forwarded_host);
    headers.insert("x-forwarded-proto", proto);
    headers.insert("x-forwarded-port", forwarded_port.to_string().parse()?);
    if websocket {
        let static_value = HeaderValue::from_static;
        headers.insert(header::UPGRADE, static_value("websocket"));
        headers.insert(header::CONNECTION, static_value("upgrade"));
    }
    *req.uri_mut() = uri;
    *req.version_mut() = Version::HTTP_11;
    let declared = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > MAX_UPLOAD as u64) {
        return Ok(too_large());
    }
    let scan = (opted_in
        && !websocket
        && req.method() == Method::GET
        && matches!(req.uri().host(), Some("127.0.0.1" | "localhost"))
        && req.uri().scheme_str() == Some("http"))
    .then(|| {
        let port = req.uri().port_u16().unwrap_or(80);
        (
            format!("http://127.0.0.1:{port}{base}"),
            req.headers().clone(),
        )
    });
    let (parts, body) = req.into_parts();
    let (body, last) = super::client::Watched::new(body);
    let over_limit = Arc::new(AtomicBool::new(false));
    let flag = over_limit.clone();
    let req = Request::from_parts(
        parts,
        Limited::new(body, MAX_UPLOAD)
            .map_err(move |e| -> BoxError {
                if e.is::<http_body_util::LengthLimitError>() {
                    flag.store(true, Ordering::Relaxed);
                }
                e
            })
            .boxed_unsync(),
    );
    // Connecting to the app is bounded by the clients' connect timeouts; the
    // response may then take as long as it needs, counted from the end of
    // the upload.
    let sent = async {
        match &upstream_spec {
            Some(up) if up.insecure => context.loopback_insecure.request(req).await,
            Some(_) => context.loopback.request(req).await,
            None if req.uri().host() == Some("127.0.0.1")
                && req.uri().scheme_str() == Some("http") =>
            {
                context.loopback.request(req).await
            }
            None => context.client.request(req).await,
        }
    };
    let mut upstream = match super::client::within_idle(sent, &last, RESPONSE_IDLE).await {
        Some(Ok(v)) => v,
        Some(Err(_)) if over_limit.load(Ordering::Relaxed) => return Ok(too_large()),
        Some(Err(_)) => {
            reply!(BAD_GATEWAY, "registered app is unavailable");
        }
        None => {
            reply!(GATEWAY_TIMEOUT, "registered app did not answer in time");
        }
    };
    if upstream.status() == StatusCode::SWITCHING_PROTOCOLS {
        if let Some(downstream) = downstream {
            let remote = hyper::upgrade::on(&mut upstream);
            tokio::spawn(async move {
                let _permit = tunnel_permit;
                if let Ok((a, b)) = tokio::try_join!(downstream, remote) {
                    let mut a = TokioIo::new(a);
                    let mut b = TokioIo::new(b);
                    let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                }
            });
        } else {
            reply!(BAD_GATEWAY, "unexpected app upgrade");
        }
    } else {
        strip(upstream.headers_mut());
        // An `--upstream` backend's redirects to itself become redirects to
        // the app's Porch URL, which the paired machine's relay maps onward.
        if let Some(up) = &upstream_spec {
            let public_origin = public.origin().ascii_serialization();
            let rewritten = upstream
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|l| {
                    crate::upstream::rewrite_location(
                        l,
                        &crate::upstream::origins(up),
                        &public_origin,
                    )
                })
                .and_then(|l| HeaderValue::from_str(&l).ok());
            if let Some(v) = rewritten {
                upstream.headers_mut().insert(header::LOCATION, v);
            }
        }
    }
    let mut response = upstream.map(|body| body.map_err(BoxError::from).boxed_unsync());
    super::prefetch::strip(response.headers_mut());
    if let Some((base, h)) = scan {
        graph::discover(&mut response, &context.loopback, &base, &h).await;
    }
    Ok(if gzip {
        compression::encode(response)
    } else {
        response
    })
}
fn too_large() -> Response<Body> {
    response(
        StatusCode::PAYLOAD_TOO_LARGE,
        format!(
            "Uploads to an app on a paired machine are limited to {} MB",
            MAX_UPLOAD / (1024 * 1024)
        ),
    )
}
fn upstream(dir: &Path) -> Result<Upstream> {
    let tls = tls_roots(dir)?;
    let mut http = HttpConnector::new();
    http.enforce_http(false);
    http.set_nodelay(true);
    http.set_connect_timeout(Some(Duration::from_secs(5)));
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    Ok(Client::builder(TokioExecutor::new()).build(connector))
}
/// TLS for reaching apps: the system roots plus Porch's own CA.
fn tls_roots(dir: &Path) -> Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    if let Ok(bytes) = fs::read(dir.join("ca.pem")) {
        for cert in crate::pem::certs(&mut bytes.as_slice()).flatten() {
            let _ = roots.add(cert);
        }
    }
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(tls)
}
struct Advertisement {
    daemon: mdns_sd::ServiceDaemon,
    fullname: String,
}
impl Drop for Advertisement {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}
fn advertise(machine: &Machine, ip: IpAddr, port: u16) -> Result<Advertisement> {
    let daemon = mdns_sd::ServiceDaemon::new()?;
    daemon.disable_interface(mdns_sd::IfKind::All)?;
    daemon.enable_interface(mdns_sd::IfKind::Addr(ip))?;
    let properties = [("id", machine.id.as_str()), ("version", "1")];
    let short_id: String = machine.id.chars().take(12).collect();
    let info = mdns_sd::ServiceInfo::new(
        SERVICE_TYPE,
        &format!("Porch-{short_id}"),
        &format!("porch-{short_id}.local."),
        ip,
        port,
        &properties[..],
    )?;
    let fullname = info.get_fullname().to_owned();
    daemon.register(info)?;
    Ok(Advertisement { daemon, fullname })
}
pub async fn serve() -> Result<()> {
    let config =
        config()?.context("discovery is disabled; run porch discovery enable --bind IP")?;
    let ip = validate_bind(&config.bind)?;
    let dir = state::dir();
    let machine = machine(&dir)?;
    ensure_certificate(&dir, &config.bind)?;
    let acceptor = acceptor(&dir)?;
    let listener = tokio::net::TcpListener::bind(SocketAddr::new(ip, config.port))
        .await
        .context("binding discovery interface")?;
    let _advertisement = config
        .advertise
        .then(|| advertise(&machine, ip, config.port))
        .and_then(|r| {
            r.inspect_err(|e| eprintln!("Porch discovery advertisement unavailable: {e}"))
                .ok()
        });
    let context = ContextState::new(&dir, machine, config.share_apps, MAX_TUNNELS)?;
    raise_open_file_limit();
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    state::atomic_write("discovery.ready", std::process::id().to_string().as_bytes())?;
    let limits = ConnectionLimits::default();
    connections(listener, acceptor, Arc::new(context), slots, limits).await
}
/// The agent's TLS identity from its stored certificate and key.
fn acceptor(dir: &Path) -> Result<tokio_rustls::TlsAcceptor> {
    let bytes = fs::read(dir.join("discovery-key.pem"))?;
    let key = crate::pem::private_key(&mut bytes.as_slice())?.context("missing discovery key")?;
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(cert_der(dir)?, key)?;
    // HTTP/2 lets a paired machine's relay multiplex a page's requests on one
    // connection; HTTP/1.1 stays for older Porch versions and WebSockets.
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(tls)))
}
/// HTTP/2 for paired machines' relays. Upload data counts against the
/// connection's window until the app reads it, so the connection window is
/// far above the per-request one: an app that leaves one upload unread must
/// not stall every other request from that machine.
pub(super) fn http2_settings<E>(mut builder: hyper_util::server::conn::auto::Http2Builder<'_, E>) {
    builder
        .timer(TokioTimer::new())
        .max_frame_size(super::client::MAX_FRAME_SIZE)
        .initial_stream_window_size(super::client::STREAM_WINDOW)
        .initial_connection_window_size(super::client::CONNECTION_WINDOW)
        .max_concurrent_streams(256)
        .max_header_list_size(32 * 1024)
        .keep_alive_interval(Some(Duration::from_secs(20)))
        .keep_alive_timeout(Duration::from_secs(10));
}
/// Connections plus the app connections and tunnels they relay need more
/// descriptors than macOS's default soft limit of 256.
#[cfg(unix)]
fn raise_open_file_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit/setrlimit read and write the struct passed by pointer.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < 4096 {
            limit.rlim_cur = limit.rlim_max.min(4096);
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}
#[cfg(not(unix))]
fn raise_open_file_limit() {}
/// Connections the agent serves at once.
const MAX_CONNECTIONS: usize = 256;
/// Upgraded connections (WebSockets) relayed at once. They release their
/// connection slot when they upgrade, so they don't crowd out catalog
/// requests or pairing.
const MAX_TUNNELS: usize = 128;
/// How many connections sources get. A source that has authenticated
/// (or is a paired machine's address) is trusted; any other device on the
/// network shares a smaller pool, a few connections each, so it can't take
/// the slots paired machines need.
#[derive(Clone, Copy, Debug)]
struct ConnectionLimits {
    per_source: usize,
    untrusted: usize,
    per_untrusted_source: usize,
    /// A connection that has never authenticated is closed after this long
    /// without a request in progress...
    idle: Duration,
    /// ...and after this long in any case. Pairing needs less than a minute.
    lifetime: Duration,
}
impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            per_source: 128,
            untrusted: 64,
            per_untrusted_source: 8,
            idle: Duration::from_secs(15),
            lifetime: Duration::from_secs(90),
        }
    }
}
/// How long an address stays trusted after its last authenticated request.
const TRUSTED_SOURCE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_TRUSTED_SOURCES: usize = 1024;
#[derive(Default)]
struct Admission {
    open: HashMap<IpAddr, usize>,
    untrusted: usize,
    trusted: HashMap<IpAddr, Instant>,
}
/// Group IPv6 addresses by `/64` prefix and canonicalize IPv4-mapped IPv6 so
/// one host cannot bypass per-source limits by rotating interface IDs.
fn normalize_source(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) if v6.is_loopback() => IpAddr::V6(v6),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}
impl Admission {
    fn is_trusted(&self, ip: IpAddr) -> bool {
        let ip = normalize_source(ip);
        self.trusted
            .get(&ip)
            .is_some_and(|t| t.elapsed() < TRUSTED_SOURCE_TTL)
    }
    fn trust(&mut self, ip: IpAddr) {
        let ip = normalize_source(ip);
        if self.trusted.len() >= MAX_TRUSTED_SOURCES && !self.trusted.contains_key(&ip) {
            self.trusted.retain(|_, t| t.elapsed() < TRUSTED_SOURCE_TTL);
            if self.trusted.len() >= MAX_TRUSTED_SOURCES {
                let oldest = self
                    .trusted
                    .iter()
                    .min_by_key(|(_, t)| **t)
                    .map(|(ip, _)| *ip);
                if let Some(oldest) = oldest {
                    self.trusted.remove(&oldest);
                }
            }
        }
        self.trusted.insert(ip, Instant::now());
    }
}
/// Admit a connection from `source`, or refuse it when its pool is full.
fn admit(
    admission: &Arc<Mutex<Admission>>,
    source: IpAddr,
    limits: &ConnectionLimits,
) -> Option<Connection> {
    let source = normalize_source(source);
    let mut a = locked(admission);
    let trusted = a.is_trusted(source);
    let open = a.open.get(&source).copied().unwrap_or_default();
    let allowed = if trusted {
        open < limits.per_source
    } else {
        open < limits.per_untrusted_source && a.untrusted < limits.untrusted
    };
    if !allowed {
        return None;
    }
    *a.open.entry(source).or_default() += 1;
    if !trusted {
        a.untrusted += 1;
    }
    Some(Connection {
        admission: admission.clone(),
        source,
        untrusted: AtomicBool::new(!trusted),
        authenticated: Default::default(),
        active: Default::default(),
        last_active: Mutex::new(Instant::now()),
    })
}
/// One admitted connection and what it has done, for closing ones that never
/// authenticate. Gives its place back when dropped.
struct Connection {
    admission: Arc<Mutex<Admission>>,
    source: IpAddr,
    /// Counted in the untrusted pool.
    untrusted: AtomicBool,
    authenticated: AtomicBool,
    active: AtomicUsize,
    last_active: Mutex<Instant>,
}
impl Drop for Connection {
    fn drop(&mut self) {
        let mut a = locked(&self.admission);
        if let Some(n) = a.open.get_mut(&self.source) {
            *n -= 1;
            if *n == 0 {
                a.open.remove(&self.source);
            }
        }
        if *self.untrusted.get_mut() {
            a.untrusted -= 1;
        }
    }
}
impl Connection {
    /// A request on this connection authenticated: its source is trusted from
    /// now on, and the connection leaves the untrusted pool.
    fn authenticated(&self, source: IpAddr) {
        if !self.authenticated.swap(true, Ordering::Relaxed) {
            let mut a = locked(&self.admission);
            a.trust(source);
            if self.untrusted.swap(false, Ordering::Relaxed) {
                a.untrusted -= 1;
            }
        }
    }
    fn touch(&self, delta: isize) {
        if delta > 0 {
            self.active.fetch_add(1, Ordering::Relaxed);
        } else {
            self.active.fetch_sub(1, Ordering::Relaxed);
        }
        *locked(&self.last_active) = Instant::now();
    }
    /// Resolves once this connection should be closed for never authenticating.
    async fn expired(&self, opened: Instant, limits: ConnectionLimits) {
        let tick = limits.idle.min(Duration::from_secs(1)) / 2;
        loop {
            tokio::time::sleep(tick).await;
            if self.authenticated.load(Ordering::Relaxed) {
                return std::future::pending().await;
            }
            let idle = self.active.load(Ordering::Relaxed) == 0
                && locked(&self.last_active).elapsed() >= limits.idle;
            if idle || opened.elapsed() >= limits.lifetime {
                return;
            }
        }
    }
}
/// Ends a request's activity on the connection however the request ends.
struct Active<'a>(&'a Connection);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.touch(-1);
    }
}
async fn connections(
    listener: tokio::net::TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    context: Arc<ContextState>,
    slots: Arc<tokio::sync::Semaphore>,
    limits: ConnectionLimits,
) -> Result<()> {
    let admission = Arc::new(Mutex::new(Admission::default()));
    // Paired machines' addresses are trusted from the start, so they keep
    // their headroom across agent restarts.
    if let Ok(peers) = super::client::peers_in(&context.dir) {
        let mut a = locked(&admission);
        for ip in peers.iter().filter_map(|p| endpoint_ip(&p.endpoint)) {
            a.trust(ip);
        }
    }
    loop {
        // A failed accept (out of file descriptors, a connection reset before
        // it was accepted) must not stop the agent.
        let (stream, remote) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                eprintln!("Porch discovery: accepting a connection failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let Some(connection) = admit(&admission, remote.ip(), &limits) else {
            drop(stream);
            continue;
        };
        let connection = Arc::new(connection);
        let acceptor = acceptor.clone();
        let context = context.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let opened = Instant::now();
            let Ok(Ok(stream)) =
                tokio::time::timeout(Duration::from_secs(5), acceptor.accept(stream)).await
            else {
                return;
            };
            let service = {
                let connection = connection.clone();
                hyper::service::service_fn(move |req| {
                    let context = context.clone();
                    let connection = connection.clone();
                    async move {
                        connection.touch(1);
                        let _active = Active(&connection);
                        let result = request(req, context, remote.ip(), &connection).await;
                        Ok::<_, Infallible>(result.unwrap_or_else(|_| {
                            response(StatusCode::INTERNAL_SERVER_ERROR, "agent request failed")
                        }))
                    }
                })
            };
            let mut builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
            builder
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10))
                .max_headers(64)
                .max_buf_size(32 * 1024);
            http2_settings(builder.http2());
            let conn = builder.serve_connection_with_upgrades(TokioIo::new(stream), service);
            tokio::pin!(conn);
            tokio::select! {
                _ = conn.as_mut() => {}
                _ = connection.expired(opened, limits) => {
                    // Never authenticated: let a request in progress finish, then close.
                    conn.as_mut().graceful_shutdown();
                    let _ = tokio::time::timeout(Duration::from_secs(5), conn).await;
                }
            }
        });
    }
}
fn endpoint_ip(endpoint: &str) -> Option<IpAddr> {
    match url::Url::parse(endpoint).ok()?.host()? {
        url::Host::Ipv4(ip) => Some(ip.into()),
        url::Host::Ipv6(ip) => Some(ip.into()),
        url::Host::Domain(_) => None,
    }
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
