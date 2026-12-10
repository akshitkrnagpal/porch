//! Operating-system and external-program integrations. Tests use explicit fixture paths.
use anyhow::{bail, Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::{Read, Write},
    net::{IpAddr, UdpSocket},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio::io::{AsyncBufReadExt, BufReader};

fn env(name: &str) -> Option<String> {
    std::env::var(format!("PORCH_{name}"))
        .ok()
        .or_else(|| std::env::var(format!("PORTLESS_{name}")).ok())
}
fn disabled(name: &str) -> bool {
    env(name).is_some_and(|v| matches!(v.as_str(), "0" | "false"))
}
fn env_ms(name: &str, default: u64) -> Duration {
    Duration::from_millis(env(name).and_then(|s| s.parse().ok()).unwrap_or(default))
}
fn state_file(name: &str) -> PathBuf {
    crate::state::dir().join(name)
}
/// Options that never follow a final symlink; `mode` applies when creating.
fn nofollow(mode: u32) -> OpenOptions {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode).custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    let _ = mode;
    options
}
/// Replace `path` atomically (a `.{name}.<pid>.<n>.tmp` file beside it, then a
/// rename), so a crash or full disk never leaves it empty or half written. A
/// private state file (`state`) takes the state directory's owner; anything
/// else gets exactly `mode`, as the umask may have narrowed it.
fn write_atomic(path: &Path, name: &str, bytes: &[u8], mode: u32, state: bool) -> Result<()> {
    let temporary = path.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        crate::state::next_tmp_id()
    ));
    let _ = fs::remove_file(&temporary);
    let result = (|| -> Result<()> {
        let mut file = nofollow(mode)
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        #[cfg(unix)]
        if !state {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if state {
            crate::state::inherit_owner(&temporary)?;
        }
        Ok(fs::rename(&temporary, path)?)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
/// Write a private state file atomically.
fn write_state(path: &Path, bytes: impl AsRef<[u8]>) -> Result<()> {
    let name = path.file_name().context("state file has no name")?;
    write_atomic(path, &name.to_string_lossy(), bytes.as_ref(), 0o600, true)
}
/// Signal a process group this process started.
#[cfg(unix)]
fn kill_group(pid: Option<u32>, signal: i32) {
    if let Some(pid) = pid {
        // SAFETY: kill(2) takes plain integers and touches no memory.
        unsafe { libc::kill(-(pid as i32), signal) };
    }
}
fn random_hex() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("secure random: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
/// Helper stdout beyond this is an error, never silently truncated (stderr is
/// diagnostic only and may be capped): callers such as NSS cleanup infer
/// absence from a complete listing.
const COMMAND_OUTPUT_LIMIT: u64 = 32 * 1024 * 1024;
/// Run a helper for at most `PORCH_COMMAND_TIMEOUT_MS`, 30 seconds by default.
fn command<S: AsRef<OsStr>>(program: &str, args: &[S]) -> Result<String> {
    command_within(program, args, env_ms("COMMAND_TIMEOUT_MS", 30_000))
}
fn command_within<S: AsRef<OsStr>>(program: &str, args: &[S], timeout: Duration) -> Result<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().with_context(|| {
        format!("could not start {program}; install it and ensure it is on PATH")
    })?;
    let read = |reader: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut data = Vec::new();
            reader
                .take(COMMAND_OUTPUT_LIMIT + 1)
                .read_to_end(&mut data)
                .map(|_| data)
        })
    };
    let stdout = read(Box::new(
        child.stdout.take().context("missing command stdout")?,
    ));
    let stderr = read(Box::new(
        child.stderr.take().context("missing command stderr")?,
    ));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            #[cfg(unix)]
            kill_group(Some(child.id()), libc::SIGKILL);
            let _ = child.kill();
            let _ = child.wait();
            bail!("{program} timed out after {}ms", timeout.as_millis());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let out = stdout
        .join()
        .map_err(|_| anyhow::anyhow!("command stdout reader failed"))??;
    let err = stderr
        .join()
        .map_err(|_| anyhow::anyhow!("command stderr reader failed"))??;
    // Before the exit status: a helper writing past the limit may be killed by
    // SIGPIPE once the reader stops, and must still be reported as oversized.
    if out.len() as u64 > COMMAND_OUTPUT_LIMIT {
        bail!("{program} produced more than {COMMAND_OUTPUT_LIMIT} bytes of output");
    }
    require_status(status)
        .with_context(|| format!("{program} failed: {}", String::from_utf8_lossy(&err)))?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}
pub(crate) fn exec(program: &str, args: &[&str]) -> Result<String> {
    command(program, args)
}
/// Run a helper that may wait on the user (a password, Touch ID or confirmation
/// dialog): `PORCH_PROMPT_TIMEOUT_MS`, 10 minutes by default.
fn exec_prompt(program: &str, args: &[&str]) -> Result<String> {
    command_within(program, args, env_ms("PROMPT_TIMEOUT_MS", 600_000))
}
fn valid_hostname(host: &str) -> Result<String> {
    if host.len() > 253
        || host.split('.').any(|s| {
            s.is_empty()
                || s.len() > 63
                || s.starts_with('-')
                || s.ends_with('-')
                || !s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
    {
        bail!("invalid hostname: {host}");
    }
    Ok(host.to_ascii_lowercase())
}
fn route_hosts(name: &str, settings: &crate::state::ProxySettings) -> Result<Vec<String>> {
    let name = name.trim_end_matches('.');
    if settings.lan {
        let name = format!("{}.local", name.trim_end_matches(".local"));
        return Ok(vec![valid_hostname(&name)?]);
    }
    if settings
        .tlds
        .iter()
        .any(|t| name.ends_with(&format!(".{t}")))
    {
        return Ok(vec![valid_hostname(name)?]);
    }
    let hosts = settings
        .tlds
        .iter()
        .map(|t| valid_hostname(&format!("{name}.{t}")));
    hosts.collect()
}
fn hosts_content(original: &str, names: &[String]) -> Result<String> {
    let mut result = String::new();
    let mut inside = false;
    for line in original.split_inclusive('\n') {
        match line.trim() {
            "# porch-start" if inside => bail!("nested porch hosts block"),
            "# porch-end" if !inside => bail!("unmatched porch hosts marker"),
            "# porch-start" | "# porch-end" => inside = !inside,
            _ if !inside => result.push_str(line),
            _ => {}
        }
    }
    anyhow::ensure!(!inside, "unterminated porch hosts block");
    if !names.is_empty() {
        if !result.ends_with('\n') {
            result.push('\n');
        }
        result.push_str("# porch-start\n");
        for n in names {
            valid_hostname(n)?;
            result.push_str(&format!("127.0.0.1 {n}\n::1 {n}\n"));
        }
        result.push_str("# porch-end\n");
    }
    Ok(result)
}
/// Test-only path/platform overrides are ignored when running as root so a
/// privileged process can never be redirected by inherited environment variables.
fn test_override_env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|_| !is_root())
}
fn hosts_path() -> PathBuf {
    test_override_env("PORCH_HOSTS_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            if cfg!(windows) {
                PathBuf::from(
                    std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()),
                )
                .join("System32/drivers/etc/hosts")
            } else {
                PathBuf::from("/etc/hosts")
            }
        })
}
fn hosts(action: &str) -> Result<()> {
    if !matches!(action, "sync" | "clean") {
        bail!("usage: hosts sync|clean");
    }
    let settings = crate::state::proxy_settings()?;
    let state = crate::state::load()?;
    let mut names = BTreeSet::new();
    if action == "sync" {
        for r in state
            .routes
            .iter()
            .filter(|r| crate::state::route_alive(&state, r))
        {
            names.extend(route_hosts(&r.name, &settings)?);
        }
    }
    let names: Vec<String> = names.into_iter().collect();
    let path = hosts_path();
    if fs::symlink_metadata(&path)?.file_type().is_symlink() {
        bail!("refusing symlink hosts file");
    }
    let mut file = nofollow(0o644).read(true).write(true).open(&path).context("writing hosts file requires administrator privileges; run porch hosts sync once with elevation")?;
    file.lock_exclusive()?;
    rewrite_locked(&mut file, |original| hosts_content(original, &names))
}
/// Rewrite a locked file in place through the locking handle. Windows locks are
/// mandatory and per handle, so a second handle couldn't read it. The new text
/// is written from the start, padded with blank lines over any old tail, and
/// synced before the file is cut to length: an interruption leaves a complete
/// file with trailing blank lines, never an empty or partial one. (A rename
/// isn't used: /etc/hosts is often a bind mount, as in containers.)
fn rewrite_locked(file: &mut fs::File, update: impl FnOnce(&str) -> Result<String>) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut original = String::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_string(&mut original)?;
    let updated = update(&original)?;
    if original == updated {
        return Ok(());
    }
    file.seek(SeekFrom::Start(0))?;
    file.write_all(updated.as_bytes())?;
    let tail = original.len().saturating_sub(updated.len());
    if tail > 0 {
        file.write_all(&vec![b'\n'; tail])?;
    }
    file.flush()?;
    file.sync_all()?;
    file.set_len(updated.len() as u64)?;
    file.sync_all()?;
    Ok(())
}
/// Capability probe only: open for writing without modifying the hosts file.
pub fn hosts_sync_capable() -> bool {
    let path = hosts_path();
    !fs::symlink_metadata(&path).map_or(true, |m| m.file_type().is_symlink())
        && nofollow(0o644).write(true).open(path).is_ok()
}
#[derive(Debug)]
pub struct InvalidHostsToken;
impl std::fmt::Display for InvalidHostsToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid hosts sync token")
    }
}
impl std::error::Error for InvalidHostsToken {}
fn localhost_hosts_hint(settings: &crate::state::ProxySettings) -> Result<bool> {
    let localhost = |t: &String| t == "localhost" || t.ends_with(".localhost");
    if settings.lan || !settings.tlds.iter().all(localhost) {
        return Ok(false);
    }
    let path = state_file("hosts-localhost-hint");
    match nofollow(0o600).write(true).create_new(true).open(&path) {
        Ok(_) => {
            crate::state::inherit_owner(&path)?;
            eprintln!("Browsers resolve .localhost without hosts entries; for other clients run `sudo porch hosts sync` if needed.");
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    Ok(true)
}
async fn hosts_response(response: reqwest::Response) -> Result<reqwest::Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let diagnostic = response.text().await?;
    bail!("hosts synchronization returned {status}: {diagnostic}")
}
fn hosts_sync_header(response: &reqwest::Response) -> &str {
    let proof = response.headers().get("x-porch-hosts-sync-proof");
    proof.and_then(|v| v.to_str().ok()).unwrap_or("")
}
pub fn auto_hosts_sync() -> Result<()> {
    if disabled("SYNC_HOSTS") || crate::state::proxy_settings()?.unprivileged {
        return Ok(());
    }
    hosts("sync")
}
fn valid_token(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
pub(crate) fn constant_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |v, (a, b)| v | (a ^ b)) == 0
}
pub fn hosts_sync_token() -> Result<String> {
    crate::state::load()?;
    let p = state_file("proxy.hosts-sync-token");
    if let Ok(token) = fs::read_to_string(&p) {
        if valid_token(token.trim()) {
            return Ok(token.trim().to_owned());
        }
    }
    let token = random_hex()?;
    match nofollow(0o600).write(true).create_new(true).open(&p) {
        Ok(mut f) => {
            f.write_all(token.as_bytes())?;
            f.sync_all()?;
            crate::state::inherit_owner(&p)?;
            Ok(token)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let t = fs::read_to_string(p)?;
            anyhow::ensure!(valid_token(t.trim()), "invalid hosts sync token file");
            Ok(t.trim().into())
        }
        Err(e) => Err(e.into()),
    }
}
/// HMAC-SHA256 of the challenge, keyed by the token.
pub fn hosts_sync_proof(token: &str, challenge: &str) -> Option<String> {
    use hmac::{Hmac, Mac};
    if !valid_token(token) || !valid_token(challenge) {
        return None;
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).ok()?;
    mac.update(challenge.as_bytes());
    Some(format!("{:x}", mac.finalize().into_bytes()))
}
pub fn verify_hosts_sync(token: &str, challenge: &str, proof: &str) -> bool {
    hosts_sync_proof(token, challenge).is_some_and(|p| constant_eq(&p, proof))
}
pub fn authenticated_hosts_sync(token: &str) -> Result<()> {
    if !constant_eq(&hosts_sync_token()?, token) {
        return Err(InvalidHostsToken.into());
    }
    auto_hosts_sync()
}
pub async fn request_hosts_sync() -> Result<()> {
    if disabled("SYNC_HOSTS") || crate::state::proxy_settings()?.unprivileged {
        return Ok(());
    }
    let Err(direct_error) = auto_hosts_sync() else {
        return Ok(());
    };
    let settings = crate::state::proxy_settings()?;
    if localhost_hosts_hint(&settings)? {
        return Ok(());
    }
    // Written by this daemon before readiness. Avoid sending a doomed request
    // to a user-owned proxy with no hosts-file write capability.
    let capability = fs::read(state_file("proxy.hosts-capability")).ok();
    if let Some(capability) = capability.and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        let ready = fs::read_to_string(state_file("proxy.ready")).unwrap_or_default();
        if capability["pid"].as_u64() == ready.trim().parse::<u64>().ok()
            && capability["writable"] == false
        {
            return Err(direct_error).context(format!("the running proxy cannot write the hosts file; for custom domains run `sudo porch hosts sync`, or use the no-sudo default: `porch proxy start --port {}`", crate::ports::DEFAULT_PROXY_PORT));
        }
    }
    let token = fs::read_to_string(state_file("proxy.hosts-sync-token"))?;
    let token = token.trim();
    let challenge = random_hex()?;
    // HTTP/1.1 as before: reqwest's rustls backend would otherwise offer h2.
    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .http1_only()
        .timeout(Duration::from_secs(3));
    if settings.tls {
        let pem = fs::read(state_file("ca.pem"))?;
        builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
    }
    let client = builder.build()?;
    let scheme = if settings.tls { "https" } else { "http" };
    let url = format!("{scheme}://localhost:{}/_porch/hosts-sync", settings.port);
    let challenge_request = client
        .head(&url)
        .header("x-porch-hosts-sync-challenge", &challenge);
    let response = hosts_response(challenge_request.send().await?).await?;
    if !verify_hosts_sync(token, &challenge, hosts_sync_header(&response)) {
        bail!("proxy failed hosts sync identity challenge");
    }
    let sync = client.post(url).header("x-porch-hosts-sync-token", token);
    hosts_response(sync.send().await?).await?;
    Ok(())
}

pub(crate) fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
pub(crate) fn systemd_quote(s: &str) -> Result<String> {
    if s.contains(['\n', '\r', '\0']) {
        bail!("invalid service argument");
    }
    Ok(format!(
        "\"{}\"",
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$")
    ))
}
pub(crate) fn windows_quote(s: &str) -> String {
    let mut out = String::from("\"");
    let mut slashes = 0;
    for c in s.chars() {
        if c == '\\' {
            slashes += 1;
        } else {
            if c == '\"' {
                out.push_str(&"\\".repeat(slashes * 2 + 1));
            } else {
                out.push_str(&"\\".repeat(slashes));
            }
            slashes = 0;
            out.push(c);
        }
    }
    out.push_str(&"\\".repeat(slashes * 2));
    out.push('\"');
    out
}
fn settings_args(s: &crate::state::ProxySettings) -> Vec<String> {
    // Startup services cannot prompt; the interactive app/trust command
    // performs CA installation before a browser needs it.
    let mut a: Vec<String> = ["proxy", "start", "--foreground", "--skip-trust", "--port"]
        .map(String::from)
        .into();
    a.push(s.port.to_string());
    a.push(if s.tls { "--https" } else { "--no-tls" }.into());
    for t in &s.tlds {
        a.extend(["--tld".into(), t.clone()]);
    }
    for (flag, on) in [
        ("--lan", s.lan),
        ("--wildcard", s.wildcard),
        ("--unprivileged", s.unprivileged),
    ] {
        if on {
            a.push(flag.into());
        }
    }
    let path = |p: &Option<PathBuf>| p.as_ref().map(|p| p.to_string_lossy().into_owned());
    for (flag, value) in [
        ("--ip", s.lan_ip.clone()),
        ("--bind", s.bind.clone()),
        ("--cert", path(&s.cert)),
        ("--key", path(&s.key)),
        ("--redirect-port", s.redirect_port.map(|p| p.to_string())),
    ] {
        if let Some(v) = value {
            a.extend([flag.into(), v]);
        }
    }
    a
}
/// The `porch service install` arguments for a startup service that runs the
/// proxy with `s`.
pub fn service_install_args(s: &crate::state::ProxySettings) -> Vec<String> {
    let mut s = s.clone();
    // LAN mode an app launch turned on lasts only while this proxy runs.
    if let Some(tlds) = s.lan_temporary.take() {
        s.lan = false;
        s.lan_ip = None;
        s.tlds = tlds;
    }
    // settings_args starts with `proxy start --foreground --skip-trust`.
    std::iter::once("install".to_owned())
        .chain(settings_args(&s).into_iter().skip(4))
        .collect()
}
/// Is a startup service installed for this state directory that already runs
/// what `porch service ARGS` (an install) would set up? A matching service
/// needn't be reinstalled, which would restart it.
pub fn service_matches(args: &[String]) -> bool {
    let Some(record) = service_record() else {
        return false;
    };
    let Ok(mut wanted) = service_settings(args.get(1..).unwrap_or_default()) else {
        return false;
    };
    // A login item always runs the proxy without sudo (see service_install).
    wanted.unprivileged |= record.scope.as_deref() == Some("user");
    record.platform == service_platform()
        && record.state_dir == crate::state::dir()
        && record.path.exists()
        && settings_args(&record.settings) == settings_args(&wanted)
}
fn service_settings(args: &[String]) -> Result<crate::state::ProxySettings> {
    let mut s = crate::state::ProxySettings::default();
    let mut explicit_port = false;
    let mut explicit_tls = false;
    if let Some(v) = env("HTTPS") {
        s.tls = !matches!(v.as_str(), "0" | "false");
        explicit_tls = true;
    }
    if let Some(v) = env("PORT") {
        s.port = v.parse()?;
        explicit_port = true;
    }
    if let Some(v) = env("TLD") {
        s.tlds = v.split(',').map(str::to_owned).collect();
    }
    let on = |name: &str, default: bool| {
        env(name).map_or(default, |v| matches!(v.as_str(), "1" | "true"))
    };
    s.lan = on("LAN", s.lan);
    s.lan_ip = env("LAN_IP");
    s.wildcard = on("WILDCARD", s.wildcard);
    s.unprivileged = on("UNPRIVILEGED", s.unprivileged);
    let mut tlds = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let (flag, inline) = args[i]
            .split_once('=')
            .map_or((args[i].as_str(), None), |(a, b)| (a, Some(b.to_owned())));
        let mut value = || -> Result<String> {
            if let Some(v) = inline.clone() {
                return Ok(v);
            }
            i += 1;
            Ok(args
                .get(i)
                .context(format!("{flag} needs a value"))?
                .clone())
        };
        match flag {
            "--port" | "-p" => {
                s.port = value()?.parse()?;
                explicit_port = true;
            }
            "--https" | "--no-tls" => {
                s.tls = flag == "--https";
                explicit_tls = true;
            }
            "--lan" => s.lan = true,
            "--wildcard" => s.wildcard = true,
            "--unprivileged" => s.unprivileged = true,
            "--tld" => tlds.extend(value()?.split(',').map(str::to_owned)),
            "--ip" => {
                s.lan_ip = Some(value()?);
                s.lan = true;
            }
            "--bind" => s.bind = Some(value()?),
            "--cert" => s.cert = Some(value()?.into()),
            "--key" => s.key = Some(value()?.into()),
            "--redirect-port" => s.redirect_port = Some(value()?.parse()?),
            "--state-dir" => std::env::set_var("PORCH_STATE_DIR", value()?),
            _ => bail!("unknown service option {flag}"),
        };
        i += 1;
    }
    if !tlds.is_empty() {
        s.tlds = tlds;
    }
    let explicit_unprivileged = s.unprivileged;
    if s.unprivileged && !explicit_tls {
        s.tls = false;
    }
    if !explicit_port {
        // HTTPS and HTTP share the no-sudo default port; 443 takes an explicit `--port 443`.
        s.port = crate::ports::DEFAULT_PROXY_PORT;
    }
    // High ports never need hosts-file edits or elevation.
    if !explicit_unprivileged && s.port >= crate::ports::FIRST_UNPRIVILEGED_PORT {
        s.unprivileged = true;
    }
    anyhow::ensure!(s.port != 0, "proxy port must be nonzero");
    for t in &s.tlds {
        valid_hostname(t)?;
    }
    anyhow::ensure!(
        s.cert.is_some() == s.key.is_some(),
        "--cert and --key must be used together"
    );
    Ok(s)
}
/// launchd label, systemd unit and Windows task of the proxy's startup service.
const SERVICE_LABEL: &str = "dev.porch.proxy";
const SERVICE_UNIT: &str = "porch.service";
/// The SYSTEM scheduled task Porch 0.5.2 and earlier installed on Windows.
const LEGACY_TASK: &str = "PorchProxy";
#[derive(Serialize, Deserialize)]
struct ServiceRecord {
    platform: String,
    path: PathBuf,
    state_dir: PathBuf,
    settings: crate::state::ProxySettings,
    /// `user` (a login item that runs as you) or `system` (a Linux system unit
    /// that runs as you with only the right to bind low ports). Records from
    /// Porch 0.5.2 and earlier have none: their service ran as root.
    scope: Option<String>,
    /// The Windows task name.
    task: Option<String>,
    /// The root-owned copy of porch a Linux system unit runs.
    binary: Option<PathBuf>,
}
fn service_record() -> Option<ServiceRecord> {
    serde_json::from_slice(&fs::read(state_file("service.json")).ok()?).ok()
}
/// The Windows record of the SYSTEM task Porch 0.5.2 and earlier installed.
fn legacy_windows_file(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|body| body.contains("S-1-5-18"))
}
fn os_override(name: &str) -> String {
    test_override_env(name)
        .and_then(|v| v.into_string().ok())
        .unwrap_or_else(|| std::env::consts::OS.into())
}
fn service_platform() -> String {
    os_override("PORCH_SERVICE_PLATFORM")
}
#[cfg(unix)]
fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}
#[cfg(not(unix))]
fn is_root() -> bool {
    false
}
/// The account the service is for: the sudo caller when elevated, else this
/// user. `(uid, gid, home)`.
#[cfg(unix)]
fn service_owner() -> Result<(u32, u32, PathBuf)> {
    use std::os::unix::ffi::OsStrExt;
    let uid = std::env::var("SUDO_UID")
        .ok()
        .filter(|_| is_root())
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| unsafe { libc::getuid() });
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut buf = vec![0u8; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let found = loop {
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < 1024 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        break rc == 0 && !result.is_null();
    };
    if !found {
        return Ok((uid, unsafe { libc::getgid() }, user_home()?));
    }
    let pw = unsafe { &*result };
    let gid = pw.pw_gid;
    let home = if pw.pw_dir.is_null() {
        user_home()?
    } else {
        let bytes = unsafe { std::ffi::CStr::from_ptr(pw.pw_dir) }.to_bytes();
        let db_home = PathBuf::from(std::ffi::OsStr::from_bytes(bytes));
        // Tests and isolated setups point HOME elsewhere; honour it for the user itself.
        if is_root() {
            db_home
        } else {
            user_home().unwrap_or(db_home)
        }
    };
    Ok((uid, gid, home))
}
#[cfg(not(unix))]
fn service_owner() -> Result<(u32, u32, PathBuf)> {
    Ok((0, 0, PathBuf::new()))
}
/// The per-user startup file (`PORCH_SERVICE_FILE` overrides it in tests).
fn user_service_path(platform: &str) -> Result<PathBuf> {
    if let Some(p) = test_override_env("PORCH_SERVICE_FILE") {
        return Ok(p.into());
    }
    if platform == "windows" {
        // Task Scheduler keeps its own copy; this one records what was installed.
        return Ok(crate::state::dir().join("porch-service.xml"));
    }
    let home = service_owner()?.2;
    Ok(match platform {
        "macos" => home
            .join("Library/LaunchAgents")
            .join(format!("{SERVICE_LABEL}.plist")),
        "linux" => std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty() && !is_root())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("systemd/user")
            .join(SERVICE_UNIT),
        _ => bail!("startup service supports macOS, Linux and Windows"),
    })
}
/// The system-level unit: the root LaunchDaemon of Porch 0.5.2 and earlier on
/// macOS, the system unit on Linux (`PORCH_SYSTEM_SERVICE_FILE` overrides it).
fn system_service_path(platform: &str) -> Option<PathBuf> {
    if let Some(p) = test_override_env("PORCH_SYSTEM_SERVICE_FILE") {
        return Some(p.into());
    }
    match platform {
        "macos" => Some(format!("/Library/LaunchDaemons/{SERVICE_LABEL}.plist").into()),
        "linux" => Some(format!("/etc/systemd/system/{SERVICE_UNIT}").into()),
        _ => None,
    }
}
/// Where a Linux system unit's root-owned copy of porch lives.
fn system_binary_path() -> PathBuf {
    match test_override_env("PORCH_SYSTEM_SERVICE_FILE") {
        Some(p) => PathBuf::from(p).with_file_name("porch-service-bin"),
        None => "/usr/local/lib/porch/porch".into(),
    }
}
fn system_paths_overridden() -> bool {
    test_override_env("PORCH_SYSTEM_SERVICE_FILE").is_some()
}
fn windows_task() -> String {
    let user: String = std::env::var("USERNAME")
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("{LEGACY_TASK}-{user}")
}
/// Is a system-level startup unit installed (a root LaunchDaemon from Porch
/// 0.5.2 or earlier, or a Linux system unit)? Removing it needs sudo.
pub fn system_service_installed() -> bool {
    let platform = service_platform();
    system_service_path(&platform).is_some_and(|p| p.exists())
}
/// Whether `porch service ARGS` must run with sudo: only installing or
/// removing the Linux system unit (`--system`) does.
pub fn service_needs_elevation(args: &[String]) -> bool {
    !system_paths_overridden()
        && args
            .first()
            .is_some_and(|a| a == "install" || a == "uninstall")
        && args.iter().any(|a| a == "--system")
}
/// A problem with the installed startup service worth telling the user about,
/// for `porch service status` and `porch doctor`.
pub fn service_warning() -> Option<String> {
    let platform = service_platform();
    let record = service_record();
    let root_unit = match (platform.as_str(), system_service_path(&platform)) {
        ("macos", Some(p)) => p.exists(),
        ("linux", Some(p)) => fs::read_to_string(p)
            .is_ok_and(|body| !body.contains("AmbientCapabilities=CAP_NET_BIND_SERVICE")),
        _ => false,
    };
    if root_unit
        || legacy_windows_file(&state_file("porch-service.xml"))
        || record.as_ref().is_some_and(|r| r.scope.is_none())
    {
        return Some("the startup service runs Porch as root (installed by Porch 0.5.2 or earlier); run `porch service install` to replace it with one that runs as you".into());
    }
    if let Some(binary) = record.and_then(|r| r.binary) {
        let current = std::env::current_exe().ok()?;
        let digest = |p: &Path| fs::read(p).ok().map(Sha256::digest);
        if digest(&binary) != digest(&current) {
            return Some(format!(
                "the startup service runs a copy of an older porch ({}); run `porch service install --system` again to update it",
                binary.display()
            ));
        }
    }
    None
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceScope {
    User,
    System,
}
/// Where the startup service runs. Wherever this user can bind the proxy's
/// ports (always on Windows, port 80/443 on macOS, every port from 1024), it is
/// a login item that runs as you. Only Linux without a lowered
/// `ip_unprivileged_port_start` needs a system unit for ports below 1024, and
/// that unit still runs as you, with just the right to bind them.
fn service_scope(
    platform: &str,
    settings: &crate::state::ProxySettings,
    root: bool,
    system: bool,
    bindable: impl Fn(u16) -> bool,
) -> Result<ServiceScope> {
    let low: Vec<u16> = std::iter::once(settings.port)
        .chain(settings.redirect_port.filter(|_| settings.tls))
        .filter(|p| *p < crate::ports::FIRST_UNPRIVILEGED_PORT)
        .collect();
    if platform == "linux"
        && (system || (!low.is_empty() && (root || !low.iter().all(|p| bindable(*p)))))
    {
        if low.is_empty() {
            bail!("the proxy's ports need no privileges; run `porch service install` without --system")
        }
        return Ok(ServiceScope::System);
    }
    if system {
        bail!("--system is only for Linux ports below 1024");
    }
    if root {
        bail!("run `porch service install` without sudo: the startup service runs as you");
    }
    // macOS lets any user bind low ports only on the wildcard address.
    let wildcard = settings
        .bind
        .as_deref()
        .is_none_or(|b| b == "0.0.0.0" || b == "::");
    if platform == "macos" && !low.is_empty() && !(wildcard && low.iter().all(|p| bindable(*p))) {
        bail!(
            "macOS doesn't let you serve port {} {}without sudo; install with the default port: `porch service install --port {}`",
            low[0],
            if wildcard { "" } else { "on that address " },
            crate::ports::DEFAULT_PROXY_PORT
        );
    }
    Ok(ServiceScope::User)
}
/// May this user bind `port` at all? A port that is merely in use (by the
/// proxy `porch setup` just started, say) still counts.
fn user_may_bind(port: u16) -> bool {
    !matches!(crate::sockets::reserve(port), Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
}
fn render_service(
    platform: &str,
    scope: ServiceScope,
    exe: &Path,
    state: &Path,
    argv: &[String],
    owner: (u32, u32),
    windows_user: &str,
) -> Result<String> {
    let exe = exe.to_string_lossy();
    let log = state.join("proxy.log");
    Ok(match (platform, scope) {
        // KeepAlive only after a failure: `porch proxy stop` (a clean exit)
        // stays stopped, as does a proxy an upgrade replaced.
        ("macos", ServiceScope::User) => format!(
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                "<plist version=\"1.0\"><dict>",
                "<key>Label</key><string>{label}</string>",
                "<key>ProgramArguments</key><array><string>{exe}</string>{args}</array>",
                "<key>EnvironmentVariables</key><dict><key>PORCH_STATE_DIR</key><string>{state}</string></dict>",
                "<key>StandardOutPath</key><string>{log}</string>",
                "<key>StandardErrorPath</key><string>{log}</string>",
                "<key>RunAtLoad</key><true/>",
                "<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>",
                "<key>ThrottleInterval</key><integer>10</integer>",
                "</dict></plist>\n"
            ),
            label = SERVICE_LABEL,
            exe = xml(&exe),
            args = argv
                .iter()
                .map(|a| format!("<string>{}</string>", xml(a)))
                .collect::<String>(),
            state = xml(&state.to_string_lossy()),
            log = xml(&log.to_string_lossy()),
        ),
        ("linux", _) => {
            let exec = std::iter::once(systemd_quote(&exe))
                .chain(argv.iter().map(|a| systemd_quote(a)))
                .collect::<Result<Vec<_>>>()?
                .join(" ");
            // systemd does not expand `$` in `Environment=`, so only escape `\` and `"`.
            let raw_env = format!("PORCH_STATE_DIR={}", state.display());
            if raw_env.chars().any(|c| c.is_control()) {
                bail!("invalid character in state directory path for systemd Environment=");
            }
            let env = format!(
                "\"{}\"",
                raw_env.replace('\\', "\\\\").replace('"', "\\\"")
            );
            match scope {
                ServiceScope::User => format!(
                    "# {SERVICE_LABEL}: managed by `porch service install`\n[Unit]\nDescription=Porch proxy\nAfter=network.target\n[Service]\nExecStart={exec}\nEnvironment={env}\nRestart=on-failure\nRestartSec=5\n[Install]\nWantedBy=default.target\n"
                ),
                // Never root: the process runs as you and holds only the right
                // to bind ports below 1024, which it can't pass on.
                ServiceScope::System => {
                    if owner.0 == 0 {
                        bail!("refusing to install a system service running as root (User=0); run with sudo from a normal user account");
                    }
                    format!(
                        "# {SERVICE_LABEL}: managed by `porch service install --system`\n[Unit]\nDescription=Porch proxy\nAfter=network.target\n[Service]\nUser={uid}\nGroup={gid}\nExecStart={exec}\nEnvironment={env}\nAmbientCapabilities=CAP_NET_BIND_SERVICE\nCapabilityBoundingSet=CAP_NET_BIND_SERVICE\nNoNewPrivileges=yes\nRestart=on-failure\nRestartSec=5\n[Install]\nWantedBy=multi-user.target\n",
                        uid = owner.0,
                        gid = owner.1,
                    )
                }
            }
        }
        ("windows", _) => {
            // A logon task runs in the user's session, so start the detached
            // proxy and let this console close, as the discovery agent does.
            let line = argv
                .iter()
                .filter(|a| *a != "--foreground")
                .map(|a| windows_quote(a))
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                concat!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                    "<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">",
                    "<RegistrationInfo><Description>{label}: Porch proxy, managed by `porch service install`</Description></RegistrationInfo>",
                    "<Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>",
                    "<Principals><Principal id=\"Author\"><UserId>{user}</UserId>",
                    "<LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>",
                    "<Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>",
                    "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>",
                    "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
                    "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit></Settings>",
                    "<Actions Context=\"Author\"><Exec><Command>{exe}</Command>",
                    "<Arguments>{args}</Arguments></Exec></Actions></Task>\n"
                ),
                label = SERVICE_LABEL,
                user = xml(windows_user),
                exe = xml(&exe),
                args = xml(&format!(
                    "{line} --state-dir {}",
                    windows_quote(&state.to_string_lossy())
                )),
            )
        }
        _ => bail!("unsupported startup service platform"),
    })
}
/// `DOMAIN\user` of the current account, which a logon task is bound to.
fn windows_account() -> String {
    let user = std::env::var("USERNAME").unwrap_or_default();
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    }
}
/// Homebrew upgrades delete the versioned Cellar path, so point a startup file
/// at the stable `<prefix>/bin/porch` link when one exists.
fn stable_exe(exe: &Path) -> PathBuf {
    let parts: Vec<_> = exe.components().collect();
    if let Some(i) = parts
        .windows(2)
        .position(|w| w[0].as_os_str() == "Cellar" && w[1].as_os_str() == "porch")
    {
        let link = parts[..i].iter().collect::<PathBuf>().join("bin/porch");
        if link.exists() {
            return link;
        }
    }
    exe.to_path_buf()
}
/// Write a startup file atomically with exactly `mode`.
fn write_unit(path: &Path, body: impl AsRef<[u8]>, mode: u32) -> Result<()> {
    fs::create_dir_all(path.parent().context("startup file has no parent")?)?;
    write_atomic(path, SERVICE_LABEL, body.as_ref(), mode, false)
        .with_context(|| format!("writing {}", path.display()))
}
fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(anyhow::Error::from(e).context(format!("removing {}", path.display())))
        }
        _ => Ok(()),
    }
}
fn launchd_loaded(target: &str) -> bool {
    exec("launchctl", &["print", target]).is_ok()
}
/// Unload a launchd job and wait until launchd has let go of it: a bootstrap
/// straight after a bootout fails while the old job is still being torn down.
fn launchd_unload(target: &str) {
    let _ = exec("launchctl", &["bootout", target]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while launchd_loaded(target) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}
fn launchd_load(domain: &str, path: &Path) -> Result<()> {
    let target = format!("{domain}/{SERVICE_LABEL}");
    launchd_unload(&target);
    let path = path.to_string_lossy();
    for attempt in 0.. {
        match exec("launchctl", &["bootstrap", domain, &path]) {
            Ok(_) => break,
            Err(_) if launchd_loaded(&target) => break,
            Err(e) if attempt >= 3 => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
    Ok(())
}
fn systemctl(user: bool, args: &[&str]) -> Result<String> {
    let user = user.then_some("--user");
    exec(
        "systemctl",
        &user
            .into_iter()
            .chain(args.iter().copied())
            .collect::<Vec<_>>(),
    )
}
fn systemd_active(user: bool) -> bool {
    systemctl(user, &["is-active", "--quiet", SERVICE_UNIT]).is_ok()
}
fn task_exists(task: &str) -> bool {
    exec("schtasks", &["/Query", "/TN", task]).is_ok()
}
/// End and delete a scheduled task; whether it is gone afterwards.
fn remove_task(task: &str) -> bool {
    let _ = exec("schtasks", &["/End", "/TN", task]);
    let _ = exec("schtasks", &["/Delete", "/TN", task, "/F"]);
    !task_exists(task)
}
/// Remove the per-user startup service. Not being loaded counts as removed;
/// its file is always deleted, and only a service that is still running
/// afterwards is an error.
fn uninstall_user_scope(platform: &str) -> Result<()> {
    let path = user_service_path(platform)?;
    let still = match platform {
        "macos" => {
            let target = format!("gui/{}/{SERVICE_LABEL}", service_owner()?.0);
            // Only ever touch the job Porch's own startup file describes.
            let loaded = path.exists() && {
                launchd_unload(&target);
                launchd_loaded(&target)
            };
            loaded.then_some(target)
        }
        "linux" if path.exists() && is_root() => {
            // Elevated cleanup: reach the user's manager if it can.
            let machine = format!("--machine={}@", service_owner()?.0);
            let args = ["--user", &machine, "disable", "--now", SERVICE_UNIT];
            let _ = exec("systemctl", &args);
            None
        }
        "linux" if path.exists() => {
            let _ = systemctl(true, &["disable", "--now", SERVICE_UNIT]);
            systemd_active(true).then(|| format!("user unit {SERVICE_UNIT}"))
        }
        "linux" => None,
        "windows" => {
            let task = service_record().and_then(|r| r.task);
            let present = path.exists() || task.is_some();
            let task = task.unwrap_or_else(windows_task);
            (present && !remove_task(&task)).then(|| format!("task {task}"))
        }
        _ => bail!("unsupported startup service platform"),
    };
    // A record-only Windows file of the legacy task is the system scope's.
    if !(platform == "windows" && legacy_windows_file(&path)) {
        remove_if_present(&path)?;
    }
    if platform == "linux" && !is_root() {
        let _ = systemctl(true, &["daemon-reload"]);
    }
    if let Some(what) = still {
        bail!("the startup service ({what}) is still loaded after removing it");
    }
    Ok(())
}
/// Remove the system-level startup service: the root LaunchDaemon or SYSTEM
/// task of Porch 0.5.2 and earlier, or a Linux system unit. Needs root (or
/// an administrator on Windows).
fn uninstall_system_scope(platform: &str) -> Result<()> {
    match (
        platform,
        system_service_path(platform).filter(|p| p.exists()),
    ) {
        ("macos", Some(path)) => {
            let target = format!("system/{SERVICE_LABEL}");
            launchd_unload(&target);
            remove_if_present(&path).context(
                "removing the old root startup service needs sudo: run `porch service uninstall`",
            )?;
            if launchd_loaded(&target) {
                bail!("the old root startup service is still loaded after removing it");
            }
        }
        ("linux", Some(path)) => {
            let _ = systemctl(false, &["disable", "--now", SERVICE_UNIT]);
            remove_if_present(&path).context(
                "removing the system startup service needs sudo: run `porch service uninstall`",
            )?;
            let _ = systemctl(false, &["daemon-reload"]);
            let binary = service_record().and_then(|r| r.binary);
            if let Some(binary) = binary.filter(|b| *b == system_binary_path()) {
                remove_if_present(&binary)?;
            }
            if systemd_active(false) {
                bail!("the system startup service is still running after removing it");
            }
        }
        ("windows", _) => {
            if task_exists(LEGACY_TASK) && !remove_task(LEGACY_TASK) {
                bail!("removing the old SYSTEM startup task needs an administrator: run `porch service uninstall` from an elevated prompt");
            }
            let legacy = state_file("porch-service.xml");
            if legacy_windows_file(&legacy) {
                remove_if_present(&legacy)?;
            }
        }
        _ => {}
    }
    Ok(())
}
fn system_scope_present(platform: &str) -> bool {
    match platform {
        "windows" => {
            service_record().is_some_and(|r| r.scope.is_none())
                || legacy_windows_file(&state_file("porch-service.xml"))
        }
        _ => system_service_path(platform).is_some_and(|p| p.exists()),
    }
}
fn user_scope_present(platform: &str) -> bool {
    user_service_path(platform)
        .is_ok_and(|p| fs::read_to_string(p).is_ok_and(|body| !body.contains("S-1-5-18")))
}
/// Delete service.json once nothing it describes is installed any more.
fn forget_service_record(platform: &str) -> Result<()> {
    if !user_scope_present(platform) && !system_scope_present(platform) {
        remove_if_present(&state_file("service.json"))?;
    }
    Ok(())
}
/// The `PORCH_STATE_DIR` entry a macOS or Linux startup file has for this
/// state directory, exactly as [`render_service`] writes it. Every Porch
/// release wrote it this way, into the per-user file and into the system unit
/// or root LaunchDaemon of Porch 0.5.2 and earlier alike.
fn state_dir_entry(platform: &str) -> Option<String> {
    let state = crate::state::dir();
    Some(match platform {
        "macos" => format!(
            "<key>PORCH_STATE_DIR</key><string>{}</string>",
            xml(&state.to_string_lossy())
        ),
        _ => format!(
            "Environment={}",
            systemd_quote(&format!("PORCH_STATE_DIR={}", state.display())).ok()?
        ),
    })
}
/// The per-user startup file, if there is one, starts the proxy for another
/// state directory. On macOS and Linux that file is shared by every state
/// directory of this user, so an isolated `PORCH_STATE_DIR` must never remove
/// the real one; like discovery's `installed_here`, only a file that names
/// this state directory counts as ours. Windows keeps the file in the state
/// directory itself, so it is always this install's.
fn user_service_elsewhere(platform: &str) -> Option<PathBuf> {
    if platform == "windows" {
        return None;
    }
    let path = user_service_path(platform).ok()?;
    let body = fs::read_to_string(&path).ok()?;
    let ours = body.contains(SERVICE_LABEL) && body.contains(&state_dir_entry(platform)?);
    (!ours).then_some(path)
}
/// The system unit or root LaunchDaemon, if there is one and it isn't
/// provably this state directory's. It is shared by the whole machine, so
/// `porch clean` removes it only when it can read it and it names this state
/// directory, as [`user_service_elsewhere`] decides for the per-user file. The
/// label isn't required: Linux system units of Porch 0.5.2 and earlier have
/// none. Windows keeps the legacy task's record in the state directory, so
/// it is always this install's.
fn system_service_elsewhere(platform: &str) -> Option<PathBuf> {
    if platform == "windows" {
        return None;
    }
    let path = system_service_path(platform).filter(|p| p.exists())?;
    let ours = fs::read_to_string(&path)
        .is_ok_and(|body| state_dir_entry(platform).is_some_and(|entry| body.contains(&entry)));
    (!ours).then_some(path)
}
/// Remove the per-user startup service, as the user, unless it belongs to
/// another state directory. `porch clean` runs this before it elevates, like
/// per-user trust.
pub fn uninstall_user_service() -> Result<()> {
    let platform = service_platform();
    if !matches!(platform.as_str(), "macos" | "linux" | "windows") {
        return Ok(());
    }
    if let Some(path) = user_service_elsewhere(&platform) {
        eprintln!(
            "Left the startup service in place: {} starts Porch for another state directory, not {}.",
            path.display(),
            crate::state::dir().display()
        );
        return Ok(());
    }
    uninstall_user_scope(&platform)?;
    forget_service_record(&platform)
}
/// Both startup scopes, as far as this process's privileges go; every step runs
/// even when an earlier one fails. Only with `any_file` is a startup file that
/// isn't this state directory's removed too (see [`user_service_elsewhere`]
/// and [`system_service_elsewhere`]); `porch clean` leaves it alone.
fn uninstall_scopes(platform: &str, any_file: bool) -> Result<()> {
    let mut result = Ok(());
    if any_file || user_service_elsewhere(platform).is_none() {
        result = uninstall_user_scope(platform);
    }
    if system_scope_present(platform) {
        match (!any_file).then(|| system_service_elsewhere(platform)).flatten() {
            Some(path) => eprintln!(
                "Left the system startup service in place: {} doesn't start Porch for {} (it names another state directory, or none). If it is this install's, `porch service uninstall` removes it.",
                path.display(),
                crate::state::dir().display()
            ),
            None => result = result.and(uninstall_system_scope(platform)),
        }
    }
    forget_service_record(platform)?;
    result
}
/// Remove the system scope through an elevated `porch service uninstall --system`.
async fn uninstall_system_elevated() -> Result<()> {
    let args = vec!["uninstall".into(), "--system".into()];
    Box::pin(crate::cli::integration("service", args)).await
}
/// Copy this porch to a root-owned path for a system unit, so the user can't
/// replace what it runs.
#[cfg(unix)]
fn install_system_binary(target: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let exe = std::env::current_exe()?;
    let exe = stable_exe(&exe.canonicalize().unwrap_or(exe));
    let parent = target.parent().context("service binary has no parent")?;
    fs::create_dir_all(parent)?;
    if !system_paths_overridden() {
        let meta = fs::symlink_metadata(parent)?;
        if meta.file_type().is_symlink() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            bail!(
                "{} must be a directory only root can write to",
                parent.display()
            );
        }
    }
    write_unit(target, fs::read(&exe)?, 0o755)
        .with_context(|| format!("copying porch to {}", target.display()))?;
    Ok(target.to_path_buf())
}
#[cfg(not(unix))]
fn install_system_binary(_: &Path) -> Result<PathBuf> {
    bail!("system startup units are only for Linux")
}
async fn service_install(args: &[String]) -> Result<()> {
    let system = args.iter().any(|a| a == "--system");
    let args: Vec<String> = args.iter().filter(|a| *a != "--system").cloned().collect();
    let platform = service_platform();
    let mut settings = service_settings(&args)?;
    let root = is_root() && !system_paths_overridden();
    let scope = service_scope(&platform, &settings, root, system, user_may_bind)?;
    let user = scope == ServiceScope::User;
    if !user && !system {
        // The user part (removing a login item) runs as the user; only the
        // system unit is installed with sudo.
        uninstall_user_scope(&platform)?;
        let mut elevated = vec!["install".to_owned(), "--system".to_owned()];
        elevated.extend(args);
        return Box::pin(crate::cli::integration("service", elevated)).await;
    }
    // The proxy runs as you, so it can't edit the hosts file: no sudo mode.
    settings.unprivileged |= user;
    // Replace an old root service (it also holds the proxy's port).
    if user && system_scope_present(&platform) {
        if platform == "windows" || system_paths_overridden() || is_root() {
            uninstall_system_scope(&platform)?;
        } else {
            uninstall_system_elevated()
                .await
                .context("removing the old startup service that ran as root")?;
        }
    }
    crate::state::save_proxy_settings(&settings)?;
    let state = crate::state::dir();
    let owner = service_owner()?;
    let task = windows_task();
    let (path, exe, binary) = if user {
        let exe = std::env::current_exe()?;
        let exe = stable_exe(&exe.canonicalize().unwrap_or(exe));
        (user_service_path(&platform)?, exe, None)
    } else {
        let path = system_service_path(&platform).context("no system unit on this platform")?;
        let binary = install_system_binary(&system_binary_path())?;
        (path, binary.clone(), Some(binary))
    };
    let argv = settings_args(&settings);
    let account = windows_account();
    let body = render_service(
        &platform,
        scope,
        &exe,
        &state,
        &argv,
        (owner.0, owner.1),
        &account,
    )?;
    // The service starts its own proxy: stop one started by hand (or an older
    // service's) so the two don't fight over the port.
    let stopped = crate::cli::proxy_running();
    if stopped {
        crate::cli::stop_proxy().await?;
    }
    write_unit(&path, &body, if user { 0o600 } else { 0o644 })?;
    // Reinstalling restarts the service, so new options apply now.
    let loaded = match platform.as_str() {
        "macos" => launchd_load(&format!("gui/{}", owner.0), &path),
        "linux" => systemctl(user, &["daemon-reload"])
            .and_then(|_| systemctl(user, &["enable", SERVICE_UNIT]))
            .and_then(|_| systemctl(user, &["restart", SERVICE_UNIT]))
            .map(|_| ()),
        "windows" => {
            let _ = exec("schtasks", &["/End", "/TN", &task]);
            let p = path.to_string_lossy();
            exec("schtasks", &["/Create", "/TN", &task, "/XML", &p, "/F"])
                .and_then(|_| exec("schtasks", &["/Run", "/TN", &task]))
                .map(|_| ())
        }
        _ => unreachable!("render_service rejects other platforms"),
    };
    // The next app starts the proxy again.
    let _ = fs::remove_file(state.join("proxy.stopped"));
    if let Err(e) = loaded {
        // Nothing half installed: no startup file and no record.
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(state.join("service.json"));
        let e = e.context("loading the startup service");
        // The proxy this stopped for the service must not stay down because
        // the service manager refused it: start it again as before.
        // A system unit is installed through sudo, and the proxy must never
        // be started as root: that case only says how to start it.
        if stopped && !crate::cli::proxy_running() {
            let why = if user {
                match Box::pin(crate::cli::start_proxy(settings, true, true)).await {
                    Ok(()) => {
                        eprintln!(
                            "The startup service was not installed; the proxy was started again."
                        );
                        return Err(e);
                    }
                    Err(restart) => format!(", and it could not be started again ({restart:#})"),
                }
            } else {
                String::new()
            };
            bail!(
                "{e:#}\nThe running proxy was stopped to hand it to the startup service{why}. Start it with `porch proxy start`."
            );
        }
        return Err(e);
    }
    let record = ServiceRecord {
        platform: platform.clone(),
        path,
        state_dir: state.clone(),
        settings,
        scope: Some(if user { "user" } else { "system" }.into()),
        task: (platform == "windows").then_some(task),
        binary: binary.clone(),
    };
    write_state(
        &state.join("service.json"),
        serde_json::to_vec_pretty(&record)?,
    )?;
    if binary.is_some() {
        println!("The startup service runs as you, from a root-owned copy of porch; after upgrading Porch, run `porch service install` again.");
    }
    Ok(())
}
fn service_status() -> Result<()> {
    match fs::read_to_string(state_file("service.json")) {
        Ok(raw) => {
            let record: ServiceRecord = serde_json::from_str(&raw)?;
            println!(
                "installed: {}\nruns as: {}\nstate: {}\nHTTPS: {}\nport: {}\nTLDs: {}\nLAN: {}\nwildcard: {}",
                record.path.display(),
                match record.scope.as_deref() {
                    Some("user") => "you (login item)",
                    Some(_) => "you (system unit, may bind ports below 1024)",
                    None => "root",
                },
                record.state_dir.display(),
                record.settings.tls,
                record.settings.port,
                record.settings.tlds.join(","),
                record.settings.lan,
                record.settings.wildcard
            );
        }
        Err(_) if system_service_installed() => println!("installed (system-level, no record)"),
        Err(_) => println!("not installed"),
    }
    if let Some(warning) = service_warning() {
        println!("warning: {warning}");
    }
    Ok(())
}
async fn service_command(action: &str, args: &[String]) -> Result<()> {
    let platform = service_platform();
    let system = args.iter().any(|a| a == "--system");
    match action {
        "install" => service_install(args).await,
        "status" => service_status(),
        "uninstall" if system => {
            uninstall_system_scope(&platform)?;
            forget_service_record(&platform)
        }
        // The user part as this user; the system part (if any) with sudo.
        "uninstall"
            if cfg!(unix)
                && !is_root()
                && !system_paths_overridden()
                && system_service_installed() =>
        {
            let user = uninstall_user_scope(&platform);
            let system = uninstall_system_elevated().await;
            forget_service_record(&platform)?;
            user.and(system)
        }
        "uninstall" => uninstall_scopes(&platform, true),
        _ => bail!("usage: service install|status|uninstall"),
    }
}

#[derive(Serialize, Deserialize)]
struct TrustRecord {
    platform: String,
    fingerprint: String,
    installed: Option<PathBuf>,
    update: Option<String>,
    windows: bool,
    /// `user` (no sudo: login keychain or NSS databases) or `system`. Records
    /// written before per-user trust existed are system-wide.
    #[serde(default = "system_scope")]
    scope: String,
    /// macOS login keychain holding a per-user CA.
    keychain: Option<PathBuf>,
    /// Linux NSS databases (Chrome/Chromium, Firefox profiles) holding a per-user CA.
    #[serde(default)]
    nss_dbs: Vec<PathBuf>,
    /// macOS trust limited to TLS (`-p ssl -p basic`). Trust installed before
    /// Porch 0.5.3 applies to every purpose until `porch trust` runs again.
    #[serde(default)]
    tls_only: bool,
}
fn system_scope() -> String {
    "system".into()
}
fn trust_record() -> Result<Option<TrustRecord>> {
    match fs::read(state_file("trust.json")) {
        Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
/// What the trust stores actually say about the current local CA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaTrust {
    /// No CA has been created yet.
    NoCa,
    /// Trusted, in this scope (`user` or `system`), checked in the store itself.
    Trusted(String),
    /// Porch never installed trust for this CA.
    NotInstalled,
    /// The recorded trust is for a different (older) CA.
    Stale,
    /// The record says installed, but the store no longer has it.
    Removed,
    /// The store couldn't be checked (tool missing); the record says `scope`.
    Unverified(String),
}
/// Whether `program` ran and succeeded, with no input or output; `None` when
/// it couldn't run at all.
fn quiet_status(program: &str, args: &[&str]) -> Option<bool> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.status().ok().map(|s| s.success())
}
/// Check the current CA against both Porch's record and the real trust store.
pub fn ca_trust() -> CaTrust {
    let ca = state_file("ca.pem");
    let Ok(fingerprint) = ca_fingerprint(&ca) else {
        return CaTrust::NoCa;
    };
    let Ok(Some(record)) = trust_record() else {
        return CaTrust::NotInstalled;
    };
    if record.fingerprint != fingerprint {
        return CaTrust::Stale;
    }
    let ca_arg = ca.to_string_lossy();
    let present = match (
        record.platform.as_str(),
        record.scope.as_str(),
        &record.installed,
    ) {
        // Evaluates the CA against the user's and system trust settings.
        ("macos", _, _) => quiet_status(
            "security",
            &["verify-cert", "-c", &ca_arg, "-p", "basic", "-L", "-q"],
        ),
        ("linux", "user", _) => {
            let name = nss_name(&fingerprint);
            let mut all = Some(true);
            for db in &record.nss_dbs {
                match exec("certutil", &["-L", "-d", &format!("sql:{}", db.display())]) {
                    Ok(listing) if !nss_listing_has(&listing, &name) => all = Some(false),
                    Ok(_) => {}
                    Err(_) => all = None,
                }
            }
            all
        }
        (_, "system", Some(installed)) => Some(
            fs::read(installed)
                .ok()
                .zip(fs::read(&ca).ok())
                .is_some_and(|(a, b)| a == b),
        ),
        ("windows", _, _) => exec("certutil", &["-user", "-verifystore", "Root", &fingerprint])
            .ok()
            .map(|_| true),
        _ => None,
    };
    match present {
        Some(true) => CaTrust::Trusted(record.scope),
        Some(false) => CaTrust::Removed,
        None => CaTrust::Unverified(record.scope),
    }
}
/// Scope of the recorded CA trust (`user` or `system`), if any.
pub fn trust_scope() -> Option<String> {
    trust_record().ok().flatten().map(|r| r.scope)
}
fn user_home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .context("HOME is not set; cannot locate per-user trust stores")
}
fn nss_name(fingerprint: &str) -> String {
    format!("Porch Local CA {}", &fingerprint[..12])
}
/// Per-user NSS databases: Chrome/Chromium's shared one plus every Firefox profile.
fn nss_databases(home: &Path) -> Vec<PathBuf> {
    let mut dbs = vec![home.join(".pki/nssdb")];
    for base in [
        ".mozilla/firefox",
        "snap/firefox/common/.mozilla/firefox",
        ".var/app/org.mozilla.firefox/.mozilla/firefox",
    ] {
        let Ok(entries) = fs::read_dir(home.join(base)) else {
            continue;
        };
        let mut profiles: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.join("cert9.db").is_file())
            .collect();
        profiles.sort();
        dbs.extend(profiles);
    }
    dbs
}
fn macos_login_keychain(home: &Path) -> PathBuf {
    let dir = home.join("Library/Keychains");
    let legacy = dir.join("login.keychain");
    if !dir.join("login.keychain-db").exists() && legacy.exists() {
        legacy
    } else {
        dir.join("login.keychain-db")
    }
}
fn find_program(name: &str) -> bool {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .any(|p| p.join(name).is_file())
}
fn read_no_follow(path: &Path) -> Result<Vec<u8>> {
    let mut file = nofollow(0o600)
        .read(true)
        .open(path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}
fn encode_cert_pem(der: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = Vec::with_capacity(der.len().div_ceil(3) * 4);
    for chunk in der.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | ((*b as u32) << (16 - 8 * i)));
        for i in 0..4 {
            let sextet = ((n >> (18 - 6 * i)) & 0x3f) as usize;
            b64.push(if i <= chunk.len() {
                TABLE[sextet]
            } else {
                b'='
            });
        }
    }
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in b64.chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap_or_default());
        pem.push('\n');
    }
    pem + "-----END CERTIFICATE-----\n"
}
/// DER of the single certificate in a PEM file. Rejects multi-certificate files
/// so an extra CA can never be smuggled alongside Porch's local CA.
fn ca_der(ca: &Path) -> Result<Vec<u8>> {
    let pem = read_no_follow(ca)?;
    let mut certs = crate::pem::certs(&mut std::io::BufReader::new(pem.as_slice()));
    let der = certs
        .next()
        .with_context(|| format!("no PEM certificate in {}", ca.display()))?
        .with_context(|| format!("invalid PEM certificate in {}", ca.display()))?;
    if certs.next().is_some() {
        bail!(
            "refusing CA file {} containing multiple certificates",
            ca.display()
        );
    }
    Ok(der.to_vec())
}
/// Uppercase hex SHA-1 of the certificate DER, without separators. This is the
/// format `openssl x509 -fingerprint -sha1` produced (minus colons) in Porch 0.3.x,
/// so existing trust records keep matching.
fn der_fingerprint(der: &[u8]) -> String {
    use sha1::Sha1;
    Sha1::digest(der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}
fn ca_fingerprint(ca: &Path) -> Result<String> {
    Ok(der_fingerprint(&ca_der(ca)?))
}
fn verify_porch_ca_der(der: &[u8], path: &Path) -> Result<()> {
    let (_, cert) = x509_parser::parse_x509_certificate(der)
        .map_err(|e| anyhow::anyhow!("invalid CA certificate {}: {e}", path.display()))?;
    let mut names = cert.subject().iter_common_name();
    if !cert.is_ca() || !names.any(|cn| cn.as_str() == Ok("Porch Local CA")) {
        bail!("refusing to alter trust for a certificate not issued as Porch Local CA");
    }
    Ok(())
}
fn verify_porch_ca(path: &Path) -> Result<()> {
    verify_porch_ca_der(&ca_der(path)?, path)
}
/// Whether a successful `certutil -L -d <db>` listing contains `nickname`. Absence is
/// only ever concluded from a full listing, never from a failed lookup's error text.
fn nss_listing_has(listing: &str, nickname: &str) -> bool {
    listing.lines().any(|line| {
        line.strip_prefix(nickname)
            .is_some_and(|rest| rest.starts_with(char::is_whitespace) && rest.trim().contains(','))
    })
}
/// Every Linux CA anchor directory Porch may install into.
const LINUX_ANCHOR_DIRS: [&str; 4] = [
    "/usr/local/share/ca-certificates",
    "/etc/pki/ca-trust/source/anchors",
    "/etc/ca-certificates/trust-source/anchors",
    "/etc/pki/trust/anchors",
];
fn linux_ca_layout(os_release: &str) -> (&'static str, &'static str) {
    let [debian, fedora, arch, suse] = LINUX_ANCHOR_DIRS;
    let os = os_release.to_lowercase();
    let has = |names: &[&str]| names.iter().any(|s| os.contains(s));
    if has(&["arch"]) {
        (arch, "update-ca-trust")
    } else if has(&["fedora", "rhel", "centos"]) {
        (fedora, "update-ca-trust")
    } else if has(&["suse"]) {
        (suse, "update-ca-certificates")
    } else if has(&["debian", "ubuntu"]) || find_program("update-ca-certificates") {
        (debian, "update-ca-certificates")
    } else if Path::new("/etc/ca-certificates/trust-source").is_dir() {
        (arch, "update-ca-trust")
    } else {
        (fedora, "update-ca-trust")
    }
}
fn trust(system: bool) -> Result<()> {
    let ca = state_file("ca.pem");
    if !ca.is_file() {
        bail!("local CA missing; start the HTTPS proxy first");
    }
    // Read and verify once (no symlink follow, single certificate only) so a
    // second cert or a TOCTOU swap in user-writable state cannot be smuggled
    // into the system trust store.
    let der = ca_der(&ca)?;
    verify_porch_ca_der(&der, &ca)?;
    let fingerprint = der_fingerprint(&der);
    // A new CA replaced the trusted one (the domains changed): remove the old
    // CA's trust first, so no retired root stays trusted.
    if trust_record()?.is_some_and(|r| r.fingerprint != fingerprint) {
        untrust().context("couldn't remove trust for the previous Porch CA; trust record kept, run `porch trust` again")?;
    }
    if let Some(existing) = trust_record()? {
        if existing.scope == "system" && !system && existing.fingerprint == fingerprint {
            println!("Porch local CA is already trusted system-wide");
            return Ok(());
        }
        if existing.scope == "user" && system {
            bail!("the Porch CA is trusted for this user; its per-user trust must be removed first, so run `porch trust --system` from a normal (non-root) shell");
        }
    }
    let platform = os_override("PORCH_TRUST_PLATFORM");
    // Windows trust always goes to the current user's Root store.
    let scope = if system && platform != "windows" {
        "system"
    } else {
        "user"
    };
    let mut record = TrustRecord {
        platform: platform.clone(),
        fingerprint,
        installed: None,
        update: None,
        windows: false,
        scope: scope.into(),
        keychain: None,
        nss_dbs: Vec::new(),
        tls_only: true,
    };
    let save = |record: &TrustRecord| {
        write_state(
            &state_file("trust.json"),
            serde_json::to_vec_pretty(record)?,
        )
    };
    let ca_arg = ca.to_string_lossy();
    match platform.as_str() {
        "macos" => {
            // The login keychain needs no sudo; macOS confirms with a password
            // or Touch ID dialog.
            let keychain = if system {
                PathBuf::from("/Library/Keychains/System.keychain")
            } else {
                macos_login_keychain(&user_home()?)
            };
            let keychain_arg = keychain.to_string_lossy();
            let mut args = vec!["add-trusted-cert"];
            if system {
                args.push("-d");
            }
            // Trusted for TLS (and basic path checks) only, never for S/MIME
            // or code signing.
            let trust = ["-r", "trustRoot", "-p", "ssl", "-p", "basic", "-k"];
            args.extend(trust.into_iter().chain([&*keychain_arg, &*ca_arg]));
            exec_prompt("security", &args)?;
            record.keychain = (!system).then_some(keychain);
        }
        "linux" if !system => {
            if !find_program("certutil") {
                bail!("per-user trust needs NSS certutil: install libnss3-tools (Debian/Ubuntu) or nss-tools (Fedora/Arch), or trust system-wide with `porch trust --system` (asks for sudo)");
            }
            let name = nss_name(&record.fingerprint);
            for db in nss_databases(&user_home()?) {
                if !db.exists() {
                    fs::create_dir_all(&db)?;
                }
                let sql = format!("sql:{}", db.display());
                if !db.join("cert9.db").exists() {
                    exec("certutil", &["-N", "-d", &sql, "--empty-password"])?;
                }
                let add = ["-A", "-d", &sql, "-t", "C,,", "-n", &name, "-i", &ca_arg];
                exec("certutil", &add)?;
                record.nss_dbs.push(db);
                // Record as we go so a partial failure can still be cleaned up.
                save(&record)?;
            }
            trust_wsl_windows(&ca_arg, &mut record)?;
        }
        "windows" => {
            // Windows asks for confirmation before adding a root.
            exec_prompt("certutil", &["-user", "-addstore", "Root", &ca_arg])?;
            record.windows = true;
        }
        "linux" => {
            let release_path = test_override_env("PORCH_OS_RELEASE")
                .map(PathBuf::from)
                .unwrap_or_else(|| "/etc/os-release".into());
            let (root, update) =
                linux_ca_layout(&fs::read_to_string(release_path).unwrap_or_default());
            if !find_program(update) {
                bail!("no supported CA update tool {update} found; install ca-certificates");
            }
            let root = test_override_env("PORCH_TRUST_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| root.into());
            fs::create_dir_all(&root)?;
            let name = format!("porch-{}.crt", &record.fingerprint[..12]);
            let target = root.join(&name);
            // A public trust anchor, world-readable like every other: tools
            // reading the hashed certificate directory as a normal user must be
            // able to open it.
            write_atomic(
                &target,
                &name,
                encode_cert_pem(&der).as_bytes(),
                0o644,
                false,
            )?;
            record.installed = Some(target);
            record.update = Some(update.into());
            // Record before updating so a failed update can be retried/cleaned safely.
            save(&record)?;
            exec(update, &[])?;
            trust_wsl_windows(&ca_arg, &mut record)?;
        }
        _ => bail!("unsupported trust store platform"),
    }
    save(&record)?;
    let scope = if scope == "system" {
        "system-wide"
    } else {
        "for this user"
    };
    println!("Porch local CA trusted {scope}");
    Ok(())
}
/// Whether `keychain` holds a certificate with this SHA-1 fingerprint, from a
/// complete listing. `None` when the keychain couldn't be listed.
fn keychain_has(keychain: &str, fingerprint: &str) -> Option<bool> {
    let listing = exec("security", &["find-certificate", "-a", "-Z", keychain]).ok()?;
    Some(listing_has_sha1(&listing, fingerprint))
}
fn listing_has_sha1(listing: &str, fingerprint: &str) -> bool {
    listing.lines().any(|line| {
        line.trim()
            .strip_prefix("SHA-1 hash:")
            .is_some_and(|h| h.trim().eq_ignore_ascii_case(fingerprint))
    })
}
/// The PEM of the certificate with this fingerprint in `keychain`, for removing
/// its trust setting when Porch's own copy of the CA is gone.
fn keychain_pem(keychain: &str, fingerprint: &str) -> Option<String> {
    let args = ["find-certificate", "-a", "-Z", "-p", keychain];
    pem_with_sha1(&exec("security", &args).ok()?, fingerprint)
}
/// The PEM block following `SHA-1 hash: <fingerprint>` in a `find-certificate -Z -p` listing.
fn pem_with_sha1(listing: &str, fingerprint: &str) -> Option<String> {
    let mut current = false;
    let mut pem = String::new();
    for line in listing.lines() {
        if let Some(h) = line.trim().strip_prefix("SHA-1 hash:") {
            current = h.trim().eq_ignore_ascii_case(fingerprint);
            pem.clear();
        } else if current {
            pem.push_str(line);
            pem.push('\n');
            if line.starts_with("-----END CERTIFICATE-----") {
                return Some(pem);
            }
        }
    }
    None
}
/// Remove a macOS trust setting (`-d`: the admin one) for the certificate with
/// this fingerprint, from Porch's copy of it or the keychain's. A setting that
/// is already gone is fine.
fn macos_remove_trust(ca: Option<&Path>, keychain: &str, fingerprint: &str, admin: bool) {
    let exported = state_file(&format!(".untrust-{}.pem", std::process::id()));
    let path = match ca {
        Some(path) => path,
        None => {
            let Some(pem) = keychain_pem(keychain, fingerprint) else {
                return;
            };
            if write_state(&exported, pem).is_err() {
                return;
            }
            &exported
        }
    };
    let path_arg = path.to_string_lossy();
    let mut args = vec!["remove-trusted-cert"];
    if admin {
        args.push("-d");
    }
    args.push(&path_arg);
    // macOS confirms a trust change with a password or Touch ID dialog.
    let _ = exec_prompt("security", &args);
    if ca.is_none() {
        let _ = fs::remove_file(path);
    }
}
/// Delete the certificate with this fingerprint from `keychain`, unless a
/// complete listing shows it is already gone (deleted in Keychain Access).
fn macos_delete_certificate(keychain: &str, fingerprint: &str) -> Result<()> {
    if keychain_has(keychain, fingerprint) == Some(false) {
        return Ok(());
    }
    match exec(
        "security",
        &["delete-certificate", "-Z", fingerprint, keychain],
    ) {
        // Gone between the listing and the delete counts as removed.
        Err(_) if keychain_has(keychain, fingerprint) == Some(false) => Ok(()),
        result => result.map(|_| ()),
    }
}
/// WSL: browsers run on Windows, so also trust the CA in the Windows user store.
fn trust_wsl_windows(ca_arg: &str, record: &mut TrustRecord) -> Result<()> {
    let wsl = std::env::var_os("WSL_DISTRO_NAME").is_some()
        || fs::read_to_string("/proc/version")
            .is_ok_and(|s| s.to_lowercase().contains("microsoft"));
    if wsl && find_program("certutil.exe") {
        let windows_path = exec("wslpath", &["-w", ca_arg])?;
        let args = ["-user", "-addstore", "Root", windows_path.trim()];
        exec_prompt("certutil.exe", &args)?;
        record.windows = true;
    }
    Ok(())
}
/// Remove per-user trust; a system-wide record is left for the elevated `clean`.
/// Runs as the invoking user so per-user stores keep their ownership.
pub fn untrust_user_scope() -> Result<()> {
    if trust_record()?.is_some_and(|r| r.scope == "user") {
        untrust()?;
    }
    Ok(())
}
fn untrust() -> Result<()> {
    let Some(r) = trust_record()? else {
        return Ok(());
    };
    if r.fingerprint.len() != 40 || !r.fingerprint.bytes().all(|c| c.is_ascii_hexdigit()) {
        bail!("invalid recorded trust fingerprint; certificate retained");
    }
    // The trusted CA may be the current one or one retired when the domains
    // changed (`ca.pem.retired-*`): find the file with the recorded fingerprint.
    // Porch's own copy may be gone (deleted by hand). Every removal below is
    // keyed by the recorded fingerprint (or a nickname or path derived from it),
    // so it can still only remove the certificate Porch installed.
    let dir = crate::state::dir();
    let retired = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("ca.pem.retired-")
        })
        .map(|e| e.path());
    let ca = std::iter::once(dir.join("ca.pem"))
        .chain(retired)
        .find(|c| ca_fingerprint(c).is_ok_and(|f| f == r.fingerprint));
    if let Some(ca) = &ca {
        verify_porch_ca(ca)?;
    }
    if r.update
        .as_ref()
        .is_some_and(|s| !matches!(s.as_str(), "update-ca-certificates" | "update-ca-trust"))
    {
        bail!("invalid recorded trust update command");
    }
    if let Some(path) = &r.installed {
        let expected = format!("porch-{}.crt", &r.fingerprint[..12]);
        let allowed = match test_override_env("PORCH_TRUST_DIR") {
            Some(dir) => vec![PathBuf::from(dir)],
            None => LINUX_ANCHOR_DIRS.map(PathBuf::from).to_vec(),
        };
        if path.file_name().and_then(|s| s.to_str()) != Some(expected.as_str())
            || !allowed
                .iter()
                .any(|dir| path.parent() == Some(dir.as_path()))
        {
            bail!("invalid installed CA path; refusing removal");
        }
    }
    let climbs = |p: &Path| {
        p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    };
    match r.platform.as_str() {
        "macos" if r.scope == "user" => {
            let home = user_home()?;
            let keychain = r.keychain.unwrap_or_else(|| macos_login_keychain(&home));
            if keychain.parent() != Some(home.join("Library/Keychains").as_path())
                || climbs(&keychain)
            {
                bail!("invalid recorded keychain path; refusing removal");
            }
            let keychain = keychain.to_string_lossy();
            // Drop the user trust setting first; a missing setting is not an error.
            macos_remove_trust(ca.as_deref(), &keychain, &r.fingerprint, false);
            macos_delete_certificate(&keychain, &r.fingerprint)?;
        }
        "linux" if r.scope == "user" => {
            let home = user_home()?;
            let name = nss_name(&r.fingerprint);
            for db in &r.nss_dbs {
                if !db.is_absolute() || !db.starts_with(&home) || climbs(db) {
                    bail!("invalid recorded NSS database path; refusing removal");
                }
                match fs::metadata(db) {
                    Ok(meta) if meta.is_dir() => {}
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(anyhow::Error::from(e).context(format!(
                            "could not access NSS database {}; trust record kept for retry",
                            db.display()
                        )))
                    }
                }
                let sql = format!("sql:{}", db.display());
                // Only delete the nickname this fingerprint installed, and only where a full
                // listing shows it. Any certutil failure keeps the trust record for retry.
                let listing = exec("certutil", &["-L", "-d", &sql]).with_context(|| {
                    format!(
                        "could not list {} to check for the Porch CA; trust record kept for retry",
                        db.display()
                    )
                })?;
                if nss_listing_has(&listing, &name) {
                    exec("certutil", &["-D", "-d", &sql, "-n", &name]).with_context(|| {
                        format!("could not remove Porch CA from {}", db.display())
                    })?;
                }
            }
        }
        "macos" => {
            let keychain = "/Library/Keychains/System.keychain";
            // The admin trust setting outlives the certificate: remove it too.
            macos_remove_trust(ca.as_deref(), keychain, &r.fingerprint, true);
            macos_delete_certificate(keychain, &r.fingerprint)?;
        }
        "linux" => {
            if let Some(p) = r.installed.filter(|p| p.exists()) {
                // Only remove the certificate installed by this state directory.
                if ca_fingerprint(&p)? != r.fingerprint {
                    bail!("installed CA changed; refusing to delete unrelated certificate");
                }
                fs::remove_file(p)?;
            }
            if let Some(update) = r.update {
                exec(&update, &[])?;
            }
        }
        "windows" => {}
        _ => bail!("invalid recorded trust platform"),
    }
    if r.windows {
        let certutil = if r.platform == "linux" {
            "certutil.exe"
        } else {
            "certutil"
        };
        // Windows asks for confirmation before deleting a root.
        if let Err(e) = exec_prompt(certutil, &["-user", "-delstore", "Root", &r.fingerprint]) {
            // Already gone (removed in the certificate manager) counts as
            // removed, but only when certutil itself runs and can't find it.
            let runs = quiet_status(certutil, &["-?"]).is_some();
            let found = exec(certutil, &["-user", "-verifystore", "Root", &r.fingerprint]).is_ok();
            if !runs || found {
                return Err(e);
            }
        }
    }
    fs::remove_file(dir.join("trust.json"))?;
    Ok(())
}
pub fn has_managed_hosts() -> bool {
    fs::read_to_string(hosts_path()).is_ok_and(|s| s.contains("# porch-start"))
}
pub fn clean() -> Result<()> {
    // Trust removal must succeed before the coordinator deletes the CA and state.
    prune_shares(true)?;
    untrust()?;
    if crate::state::dir().join("service.json").exists() {
        // As `porch service uninstall`, but never another install's login
        // item, system unit or root LaunchDaemon.
        uninstall_scopes(&service_platform(), false)?;
    }
    if has_managed_hosts() {
        hosts("clean")?;
    }
    Ok(())
}

#[derive(Default)]
pub struct ShareSession {
    pub urls: BTreeMap<String, String>,
    children: Vec<tokio::process::Child>,
    tailscale: Vec<(String, u16)>,
    files: Vec<PathBuf>,
    registry: Option<PathBuf>,
    tree_guards: Vec<crate::process::TreeGuard>,
}
impl ShareSession {
    /// Resolve as soon as an owned tunnel exits; the launcher should stop its app.
    pub async fn wait_failure(&mut self) -> Result<()> {
        if self.children.is_empty() {
            return std::future::pending().await;
        }
        let waits = self.children.iter_mut().map(|child| Box::pin(child.wait()));
        let (status, _, _) = futures_util::future::select_all(waits).await;
        bail!("sharing tunnel exited unexpectedly: {}", status?);
    }
    /// End the tunnels (SIGTERM, then SIGKILL after a short grace period),
    /// turn Tailscale sharing off and remove the session's files. Blocking.
    fn cleanup(&mut self) {
        #[cfg(unix)]
        for child in &self.children {
            kill_group(child.id(), libc::SIGTERM);
        }
        // Let tunnels close their connections cleanly (cloudflared is started
        // with a 1 s grace period).
        let deadline = Instant::now() + Duration::from_millis(1500);
        let running = |c: &mut tokio::process::Child| matches!(c.try_wait(), Ok(None));
        while self.children.iter_mut().any(running) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        for child in &mut self.children {
            if running(child) {
                #[cfg(unix)]
                kill_group(child.id(), libc::SIGKILL);
                let _ = child.start_kill();
            }
        }
        for (mode, port) in self.tailscale.drain(..) {
            let https = format!("--https={port}");
            let _ = exec("tailscale", &[&mode, "--yes", &https, "off"]);
        }
        for path in self.registry.take().into_iter().chain(self.files.drain(..)) {
            let _ = fs::remove_file(path);
        }
        self.children.clear();
    }
}
impl Drop for ShareSession {
    fn drop(&mut self) {
        // The cleanup waits on processes and runs `tailscale`: on a
        // multi-threaded runtime, move this worker's other tasks elsewhere
        // while it does.
        match tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()) {
            Ok(tokio::runtime::RuntimeFlavor::MultiThread) => {
                tokio::task::block_in_place(|| self.cleanup())
            }
            _ => self.cleanup(),
        }
    }
}
fn used_tailscale_ports(value: &Value, set: &mut BTreeSet<u16>) {
    let keys = |key: &str| value[key].as_object().into_iter().flat_map(|o| o.keys());
    set.extend(keys("Web").filter_map(|host| host.rsplit(':').next()?.parse::<u16>().ok()));
    set.extend(keys("TCP").filter_map(|p| p.parse::<u16>().ok()));
    for child in value["Foreground"]
        .as_object()
        .into_iter()
        .flat_map(|o| o.values())
    {
        used_tailscale_ports(child, set);
    }
}
fn capability(value: &Value, name: &str) -> bool {
    let me = &value["Self"];
    let listed = me["Capabilities"].as_array().into_iter().flatten();
    let mapped = me["CapMap"].as_object().into_iter().flat_map(|o| o.keys());
    listed
        .filter_map(Value::as_str)
        .chain(mapped.map(String::as_str))
        .any(|s| s == name || s.ends_with(&format!("/{name}")))
}
fn extract_tunnel_url(provider: &str, output: &str) -> Option<String> {
    let cloudflare = provider == "cloudflare";
    if cloudflare
        && !output.contains("Registered tunnel connection")
        && !output.contains(" registered")
    {
        return None;
    }
    for (index, _) in output.match_indices("https://") {
        let candidate = output[index..]
            .split(|c: char| c.is_whitespace() || ['"', '\'', '<', '>'].contains(&c))
            .next()?
            .trim_end_matches([')', ',', '.']);
        let Ok(url) = url::Url::parse(candidate) else {
            continue;
        };
        let host = url.host_str()?;
        let before = output[..index].to_lowercase();
        let ours = if cloudflare {
            host.ends_with(".trycloudflare.com") && !host.starts_with("api.")
        } else {
            ["forwarding", "url=", "\"url\"", "started tunnel"]
                .iter()
                .any(|s| before.contains(s))
                && host != "ngrok.com"
                && !host.ends_with(".ngrok.com")
        };
        if ours {
            return Some(candidate.trim_end_matches('/').into());
        }
    }
    None
}
async fn start_tunnel(provider: &str, port: u16, session: &mut ShareSession) -> Result<String> {
    let ngrok = provider == "ngrok";
    let binary = if ngrok { "ngrok" } else { "cloudflared" };
    exec(binary, &[if ngrok { "version" } else { "--version" }])?;
    let target = format!("http://127.0.0.1:{port}");
    let args = if ngrok {
        let args = [
            "http",
            "--log=stdout",
            "--log-format=logfmt",
            "--host-header=rewrite",
        ];
        args.iter()
            .copied()
            .chain([target.as_str()])
            .map(String::from)
            .collect()
    } else {
        let config = state_file(&format!("cloudflare-{}-{port}.json", std::process::id()));
        write_state(&config, "{}")?;
        session.files.push(config.clone());
        let config = config.to_string_lossy().into_owned();
        let args = [
            "tunnel",
            "--no-autoupdate",
            "--grace-period",
            "1s",
            "--config",
        ];
        let mut args: Vec<String> = args.map(String::from).into();
        args.extend([config, "--url".into(), target]);
        args
    };
    let mut command = tokio::process::Command::new(binary);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::process::configure(&mut command);
    let mut child = command.spawn()?;
    let tree_guard = crate::process::TreeGuard::new(&child)?;
    let stdout = child.stdout.take().context("missing tunnel stdout")?;
    let stderr = child.stderr.take().context("missing tunnel stderr")?;
    let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(32);
    for reader in [
        Box::pin(stdout) as std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
        Box::pin(stderr),
    ] {
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);
    let deadline = tokio::time::Instant::now() + env_ms("TUNNEL_TIMEOUT_MS", 30_000);
    let mut output = String::new();
    let result = loop {
        tokio::select! {
            line=rx.recv()=>{match line{Some(line)=>{output.push_str(&line);output.push('\n');if output.len()>32768{let mut cut=output.len()-16384;while !output.is_char_boundary(cut){cut+=1;}output.drain(..cut);}
            if let Some(url)=extract_tunnel_url(provider,&output){break Ok(url);}},None=>break Err(anyhow::anyhow!("{binary} exited before connecting: {}",output.trim()))}},
            _=tokio::time::sleep_until(deadline)=>break Err(anyhow::anyhow!("timed out waiting for {binary} to connect")),
            status=child.wait()=>break Err(anyhow::anyhow!("{binary} exited before connecting ({:?}): {}",status?,output.trim())),
        }
    };
    if result.is_ok() {
        session.children.push(child);
        session.tree_guards.push(tree_guard);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
    } else {
        #[cfg(unix)]
        kill_group(child.id(), libc::SIGTERM);
        let _ = child.kill().await;
    }
    result
}
/// Serializes Tailscale port allocation between this user's Porch launchers,
/// whatever their state directory (`tailscale serve` is machine-wide). It
/// lives in a directory only this user can write: `$XDG_RUNTIME_DIR` when set,
/// else the temporary directory (per user on macOS and Windows). If another
/// user got there first (a shared /tmp), the 0700 state directory is used, so
/// they can't stop `--tailscale` from working.
fn tailscale_lock() -> Result<fs::File> {
    #[cfg(unix)]
    let user = unsafe { libc::geteuid() }.to_string();
    #[cfg(not(unix))]
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
    let key = format!("{:x}", Sha256::digest(user.as_bytes()));
    let name = format!("porch-tailscale-{}.lock", &key[..16]);
    let open = |path: PathBuf| -> Result<fs::File> {
        let mut options = nofollow(0o600);
        let file = options
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if file.metadata()?.uid() != unsafe { libc::geteuid() } {
                bail!("Tailscale lock belongs to another user");
            }
        }
        Ok(file)
    };
    let shared = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty() && Path::new(d).is_dir())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let file = open(shared.join(&name)).or_else(|_| open(state_file("tailscale.lock")))?;
    file.lock_exclusive()?;
    Ok(file)
}
pub async fn start_shares(port: u16, providers: &[String]) -> Result<ShareSession> {
    if port == 0 {
        bail!("share target port must be nonzero");
    }
    crate::state::load()?;
    let mut session = ShareSession::default();
    let funnel = providers.iter().any(|p| p == "funnel");
    if funnel || providers.iter().any(|p| p == "tailscale" || p == "serve") {
        // Serialize status+registration across Porch launchers to reserve independent HTTPS ports.
        let _lock = tailscale_lock()?;
        exec("tailscale", &["version"])?;
        let status: Value = serde_json::from_str(&exec("tailscale", &["status", "--json"])?)?;
        if !capability(&status, "https") {
            bail!("Tailscale HTTPS certificates are not enabled; enable HTTPS in tailnet DNS settings");
        }
        if funnel && !capability(&status, "funnel") {
            bail!("Tailscale Funnel is not enabled for this node");
        }
        let dns = status["Self"]["DNSName"]
            .as_str()
            .map(|s| s.trim_end_matches('.').to_owned())
            .or_else(|| {
                Some(format!(
                    "{}.{}",
                    status["Self"]["HostName"].as_str()?,
                    status["CurrentTailnet"]["MagicDNSSuffix"]
                        .as_str()?
                        .trim_end_matches('.')
                ))
            })
            .context("Tailscale is not connected or has no DNS name")?;
        valid_hostname(&dns)?;
        let used: Value = serde_json::from_str(&exec("tailscale", &["serve", "status", "--json"])?)
            .context("invalid Tailscale serve status")?;
        let mut ports = BTreeSet::new();
        used_tailscale_ports(&used, &mut ports);
        let available = if funnel {
            [443, 8443, 10000].into_iter().find(|p| !ports.contains(p))
        } else {
            std::iter::once(443)
                .chain(8443..=65535)
                .find(|p| !ports.contains(p))
        }
        .context("all Tailscale sharing ports are occupied")?;
        let mode = if funnel { "funnel" } else { "serve" };
        let (https, target) = (
            format!("--https={available}"),
            format!("http://127.0.0.1:{port}"),
        );
        exec("tailscale", &[mode, "--bg", "--yes", &https, &target])?;
        session.tailscale.push((mode.into(), available));
        let suffix = if available == 443 {
            String::new()
        } else {
            format!(":{available}")
        };
        let url = format!("https://{dns}{suffix}");
        session.urls.insert("PORTLESS_TAILSCALE_URL".into(), url);
    }
    for provider in ["ngrok", "cloudflare"] {
        if providers
            .iter()
            .any(|p| p == provider || (provider == "cloudflare" && p == "cloudflared"))
        {
            let url = start_tunnel(provider, port, &mut session).await?;
            let key = format!("PORTLESS_{}_URL", provider.to_uppercase());
            session.urls.insert(key, url);
        }
    }
    let known = [
        "tailscale",
        "serve",
        "funnel",
        "ngrok",
        "cloudflare",
        "cloudflared",
    ];
    if let Some(p) = providers.iter().find(|p| !known.contains(&p.as_str())) {
        bail!("unknown sharing provider {p}");
    }
    if !providers.is_empty() {
        let path = state_file(&format!("sharing-{}-{port}.json", std::process::id()));
        let owner =
            crate::state::identity(std::process::id()).context("cannot identify sharing owner")?;
        let tunnels = session.children.iter();
        let record = SharingRecord {
            owner,
            local_port: port,
            tailscale: session.tailscale.clone(),
            tunnels: tunnels
                .filter_map(|c| c.id().and_then(crate::state::identity))
                .collect(),
        };
        write_state(&path, serde_json::to_vec(&record)?)?;
        session.registry = Some(path);
    }
    let porch_urls: Vec<_> = session
        .urls
        .iter()
        .filter_map(|(key, value)| {
            let suffix = key.strip_prefix("PORTLESS_")?;
            Some((format!("PORCH_{suffix}"), value.clone()))
        })
        .collect();
    session.urls.extend(porch_urls);
    Ok(session)
}
#[derive(Serialize, Deserialize)]
struct SharingRecord {
    owner: crate::state::ProcessIdentity,
    local_port: u16,
    tailscale: Vec<(String, u16)>,
    tunnels: Vec<crate::state::ProcessIdentity>,
}
fn contains_target(value: &Value, target: &str) -> bool {
    match value {
        Value::String(s) => s.trim_end_matches('/') == target,
        Value::Object(o) => o.values().any(|v| contains_target(v, target)),
        Value::Array(a) => a.iter().any(|v| contains_target(v, target)),
        _ => false,
    }
}
fn owned_by_state_user(pid: u32) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(state) = fs::metadata(crate::state::dir()) else {
            return false;
        };
        let Ok(uid) = exec("ps", &["-p", &pid.to_string(), "-o", "uid="]) else {
            return false;
        };
        uid.trim().parse::<u32>().ok() == Some(state.uid())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}
/// Turn off a dead launcher's Tailscale sharing, if `tailscale serve status`
/// still shows its port pointing at its local port.
fn tailscale_off(mode: &str, port: u16, local_port: u16) -> Result<()> {
    let value: Value = serde_json::from_str(&exec("tailscale", &["serve", "status", "--json"])?)?;
    let host_target = format!("http://127.0.0.1:{local_port}");
    let ours = value["Web"].as_object().is_some_and(|o| {
        o.iter().any(|(host, v)| {
            host.ends_with(&format!(":{port}")) && contains_target(v, &host_target)
        })
    });
    if ours {
        exec(
            "tailscale",
            &[mode, "--yes", &format!("--https={port}"), "off"],
        )?;
    }
    Ok(())
}
/// End sharing left behind by launchers that are gone. One bad record never
/// stops the others: an unreadable one is removed, and a Tailscale failure is
/// reported and (outside `--force`) kept for the next prune.
pub fn prune_shares(force: bool) -> Result<()> {
    for entry in fs::read_dir(crate::state::dir())? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("sharing-")
            || !name.ends_with(".json")
            || !entry.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        let record = fs::read(entry.path())
            .map_err(anyhow::Error::from)
            .and_then(|b| Ok(serde_json::from_slice::<SharingRecord>(&b)?));
        let record = match record {
            Ok(record) => record,
            Err(e) => {
                eprintln!("Removing unreadable sharing record {name}: {e}");
                let _ = fs::remove_file(entry.path());
                continue;
            }
        };
        if crate::state::matches(&record.owner) {
            continue;
        }
        for tunnel in record.tunnels {
            if tunnel.pid > 1 && crate::state::matches(&tunnel) && owned_by_state_user(tunnel.pid) {
                #[cfg(unix)]
                if crate::process::session(tunnel.pid) == Some(tunnel.pid) {
                    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
                    kill_group(Some(tunnel.pid), signal);
                }
                // The tunnel's launcher is gone, so nothing shares its console
                // to interrupt it: end it outright.
                #[cfg(windows)]
                {
                    let _ = force;
                    crate::shutdown::kill_tree(tunnel.pid);
                }
            }
        }
        let mut tailscale_failed = false;
        for (mode, port) in &record.tailscale {
            if !matches!(mode.as_str(), "serve" | "funnel") {
                eprintln!("Ignoring invalid Tailscale sharing mode {mode:?}");
            } else if let Err(e) = tailscale_off(mode, *port, record.local_port) {
                eprintln!("Couldn't turn off Tailscale sharing on port {port}: {e:#}");
                tailscale_failed = true;
            }
        }
        if !tailscale_failed || force {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

fn lan_ip(settings: &crate::state::ProxySettings) -> Result<IpAddr> {
    if let Some(ip) = settings.lan_ip.as_ref().or(env("LAN_IP").as_ref()) {
        return Ok(ip.parse()?);
    }
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect("1.1.1.1:53")?;
    Ok(socket.local_addr()?.ip())
}
struct Announcements {
    daemon: mdns_sd::ServiceDaemon,
    names: Vec<String>,
}
impl Drop for Announcements {
    fn drop(&mut self) {
        for name in &self.names {
            let _ = self.daemon.unregister(name);
        }
        let _ = self.daemon.shutdown();
    }
}
/// Announce every live route over mDNS, following route and address changes.
/// It never gives up: a route that can't be announced is logged and skipped,
/// and state or mDNS daemon errors are retried.
pub async fn lan_watch(settings: crate::state::ProxySettings) -> Result<()> {
    let mut guard: Option<Announcements> = None;
    let mut previous = Vec::new();
    let mut previous_ip = None;
    // Report each distinct problem once, not every two seconds.
    let mut reported = BTreeSet::new();
    let mut report = |message: String| {
        if reported.len() > 256 {
            reported.clear();
        }
        if reported.insert(message.clone()) {
            eprintln!("LAN announcements: {message}");
        }
    };
    loop {
        tokio::time::sleep(Duration::from_secs(if guard.is_some() { 2 } else { 0 })).await;
        let found = lan_ip(&settings)
            .map_err(|e| format!("address detection: {e}"))
            .and_then(|ip| {
                Ok((
                    ip,
                    crate::state::load().map_err(|e| format!("reading routes: {e:#}"))?,
                ))
            });
        let (ip, state) = match found {
            Ok(found) => found,
            Err(message) => {
                report(message);
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        let mut names = Vec::new();
        for r in state
            .routes
            .iter()
            .filter(|r| crate::state::route_alive(&state, r))
        {
            match route_hosts(&r.name, &settings) {
                Ok(hosts) => names.extend(hosts),
                Err(e) => report(format!("skipping {}: {e}", r.name)),
            }
        }
        names.sort();
        names.dedup();
        if guard.is_some() && previous_ip == Some(ip) && names == previous {
            continue;
        }
        if guard.is_none() {
            match mdns_sd::ServiceDaemon::new() {
                Ok(daemon) => {
                    guard = Some(Announcements {
                        daemon,
                        names: Vec::new(),
                    })
                }
                Err(e) => {
                    report(format!("starting mDNS: {e}"));
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            }
        }
        let announcements = guard.as_mut().expect("daemon started above");
        for name in announcements.names.drain(..) {
            let _ = announcements.daemon.unregister(&name);
        }
        let kind = if settings.tls {
            "_https._tcp.local."
        } else {
            "_http._tcp.local."
        };
        let mut daemon_failed = false;
        for host in &names {
            let instance = host.trim_end_matches(".local");
            let hostname = format!("{host}.");
            let info =
                match mdns_sd::ServiceInfo::new(kind, instance, &hostname, ip, settings.port, None)
                {
                    Ok(info) => info,
                    Err(e) => {
                        report(format!("skipping {host}: {e}"));
                        continue;
                    }
                };
            let fullname = info.get_fullname().to_owned();
            match announcements.daemon.register(info) {
                Ok(()) => announcements.names.push(fullname),
                Err(e) => {
                    report(format!("announcing {host}: {e}"));
                    daemon_failed = true;
                }
            }
        }
        if daemon_failed {
            // Start a fresh daemon and announce everything again.
            guard = None;
            previous.clear();
            previous_ip = None;
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        }
        previous = names;
        previous_ip = Some(ip);
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct ComposeRoute {
    name: String,
    service: String,
    target: u16,
}
#[derive(Debug)]
struct ComposeArgs {
    globals: Vec<String>,
    subcommand: String,
    rest: Vec<String>,
}
const COMPOSE_VALUES: &[&str] = &[
    "-f",
    "--file",
    "-p",
    "--project-name",
    "--profile",
    "--env-file",
    "--project-directory",
    "--ansi",
    "--progress",
    "--parallel",
];
fn compose_args(args: &[String]) -> Result<ComposeArgs> {
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') {
        let flag = args[i].split('=').next().unwrap();
        if COMPOSE_VALUES.contains(&flag) && !args[i].contains('=') {
            i += 1;
            if i >= args.len() {
                bail!("{flag} needs a value");
            }
        }
        i += 1;
    }
    Ok(ComposeArgs {
        globals: args[..i].to_vec(),
        subcommand: args
            .get(i)
            .context("usage: compose [global flags] up|down [arguments]")?
            .clone(),
        rest: args[i + 1..].to_vec(),
    })
}
fn global_value(globals: &[String], flags: &[&str]) -> Option<String> {
    let mut out = None;
    let mut i = 0;
    while i < globals.len() {
        if let Some((f, v)) = globals[i].split_once('=') {
            if flags.contains(&f) {
                out = Some(v.into());
            }
        } else if flags.contains(&globals[i].as_str()) {
            i += 1;
            out = globals.get(i).cloned();
        }
        i += 1;
    }
    out
}
fn compose_command(globals: &[String], rest: &[&str]) -> Vec<String> {
    let mut a = vec!["compose".into()];
    a.extend_from_slice(globals);
    a.extend(rest.iter().map(|s| s.to_string()));
    a
}
fn compose_containers(globals: &[String]) -> Result<(BTreeSet<String>, BTreeMap<String, u16>)> {
    let output = command(
        "docker",
        &compose_command(globals, &["ps", "--format", "json"]),
    )?;
    let rows: Vec<Value> = if output.trim().is_empty() {
        Vec::new()
    } else if output.trim_start().starts_with('[') {
        serde_json::from_str(&output)?
    } else {
        output
            .lines()
            .filter(|s| !s.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?
    };
    let mut projects = BTreeSet::new();
    let mut ports = BTreeMap::new();
    for r in rows {
        if let Some(p) = r["Project"].as_str() {
            projects.insert(p.into());
        }
        let Some(service) = r["Service"].as_str() else {
            continue;
        };
        if r["State"].as_str().is_some_and(|s| s != "running") {
            continue;
        }
        for p in r["Publishers"].as_array().into_iter().flatten() {
            let valid = |key: &str| p[key].as_u64().filter(|p| (1..=65535).contains(p));
            if p["Protocol"].as_str().is_some_and(|s| s != "tcp") {
                continue;
            }
            if let (Some(target), Some(published)) = (valid("TargetPort"), valid("PublishedPort")) {
                let key = format!("{service}:{target}");
                ports.entry(key).or_insert(published as u16);
            }
        }
    }
    Ok((projects, ports))
}
fn non_http(port: u16) -> bool {
    [
        1433, 1521, 2181, 3306, 4222, 5432, 5672, 6379, 9042, 9092, 11211, 26257, 27017,
    ]
    .contains(&port)
}
fn compose_plan(
    mut model: Value,
    settings: &crate::state::ProxySettings,
) -> Result<(Value, Vec<ComposeRoute>)> {
    let project = crate::config::sanitize_for_hostname(
        model["name"]
            .as_str()
            .context("Compose resolved model has no project name")?,
    );
    if project.is_empty() {
        bail!("invalid Compose project name");
    }
    let mut routes = Vec::new();
    let mut seen = BTreeSet::new();
    let services = model["services"]
        .as_object_mut()
        .context("Compose model has no services")?;
    for (service, svc) in services {
        if svc["network_mode"] == "host" {
            continue;
        }
        let mut labels = svc.get("labels").cloned().unwrap_or(json!({}));
        // `porch.*` labels win over the Portless names they mirror.
        for key in ["enable", "name", "ports"] {
            if let Some(v) = labels.get(format!("porch.{key}")).cloned() {
                labels[format!("portless.{key}")] = v;
            }
        }
        if labels["portless.enable"]
            .as_str()
            .is_some_and(|s| matches!(s.trim(), "0" | "false"))
        {
            continue;
        }
        let label = crate::config::sanitize_for_hostname(
            labels["portless.name"].as_str().unwrap_or(service),
        );
        if label.is_empty() {
            bail!("{service} has invalid portless.name");
        }
        let selected = labels["portless.ports"]
            .as_str()
            .map(|s| {
                s.split(',')
                    .map(|p| {
                        p.trim()
                            .parse::<u16>()
                            .context("invalid portless.ports label")
                    })
                    .collect::<Result<BTreeSet<_>>>()
            })
            .transpose()?;
        if selected.as_ref().is_some_and(|p| p.contains(&0)) {
            bail!("portless.ports cannot contain zero");
        }
        let ports = svc["ports"].as_array().cloned().unwrap_or_default();
        for target in selected.iter().flatten() {
            if !ports
                .iter()
                .any(|p| p["target"].as_u64() == Some(*target as u64))
            {
                bail!("{service}: portless.ports lists unpublished port {target}");
            }
        }
        let mut next = Vec::new();
        let mut targets = Vec::new();
        for mut p in ports {
            let target = p["target"]
                .as_u64()
                .filter(|p| (1..=65535).contains(p))
                .context("Compose published target is invalid")? as u16;
            if p["protocol"].as_str().is_some_and(|p| p != "tcp")
                || selected
                    .as_ref()
                    .map_or(non_http(target), |s| !s.contains(&target))
            {
                next.push(p);
                continue;
            }
            if targets.contains(&target) {
                continue;
            }
            targets.push(target);
            p.as_object_mut()
                .context("invalid Compose port entry")?
                .remove("published");
            p["host_ip"] = json!("127.0.0.1");
            next.push(p);
        }
        for (i, target) in targets.iter().enumerate() {
            let first = (i == 0).then(|| format!("{label}.{project}"));
            let numbered = (targets.len() > 1).then(|| format!("{target}.{label}.{project}"));
            for name in first.into_iter().chain(numbered) {
                valid_hostname(&name)?;
                if !seen.insert(name.clone()) {
                    bail!("Compose services collide on {name}");
                }
                let service = service.clone();
                routes.push(ComposeRoute {
                    name,
                    service,
                    target: *target,
                });
            }
        }
        svc["ports"] = json!(next);
        if !targets.is_empty() {
            if !svc["environment"].is_object() {
                svc["environment"] = json!({});
            }
            let env = &mut svc["environment"];
            if env.get("__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS").is_none() {
                let tld = settings.tlds.first().map_or("localhost", String::as_str);
                let tld = if settings.lan { "local" } else { tld };
                env["__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS"] = json!(format!(".{tld}"));
            }
        }
    }
    Ok((model, routes))
}
fn compose_paths(project: &str) -> (PathBuf, PathBuf) {
    let key = format!("{:x}", Sha256::digest(project.as_bytes()));
    let key = &key[..16];
    (
        state_file(&format!("compose-{key}.json")),
        state_file(&format!("compose-{key}.routes.json")),
    )
}
fn route_pairs<'a>(
    routes: impl Iterator<Item = &'a crate::state::Route>,
) -> Vec<(&'a str, &'a str)> {
    let mut pairs: Vec<_> = routes
        .map(|r| (r.name.as_str(), r.target.as_str()))
        .collect();
    pairs.sort();
    pairs
}
fn compose_conflict(
    state: &crate::state::State,
    project: &str,
    names: &[String],
    settings: &crate::state::ProxySettings,
) -> Option<String> {
    let old = state
        .compose_projects
        .get(project)
        .cloned()
        .unwrap_or_default();
    let incoming = names
        .iter()
        .flat_map(|name| route_hosts(name, settings).unwrap_or_default())
        .collect::<BTreeSet<_>>();
    state
        .routes
        .iter()
        .find(|existing| {
            let overlap = route_hosts(&existing.name, settings)
                .unwrap_or_default()
                .iter()
                .any(|h| incoming.contains(h));
            overlap
                && (!old.contains(&existing.name)
                    || existing.pid.is_some()
                    || state.owners.contains_key(&existing.name))
        })
        .map(|r| r.name.clone())
}
fn reconcile_compose(project: &str, globals: &[String], plan: &[ComposeRoute]) -> Result<()> {
    let (_, ports) = compose_containers(globals)?;
    let routes: Vec<crate::state::Route> = plan
        .iter()
        .filter_map(|r| {
            let port = ports.get(&format!("{}:{}", r.service, r.target))?;
            Some(crate::state::Route {
                name: r.name.clone(),
                target: format!("http://127.0.0.1:{port}"),
                pid: None,
            })
        })
        .collect();
    let names: Vec<String> = routes.iter().map(|r| r.name.clone()).collect();
    // Polling mostly finds nothing new: don't rewrite (and fsync) the state.
    let current = crate::state::load()?;
    let old = current
        .compose_projects
        .get(project)
        .cloned()
        .unwrap_or_default();
    let existing = route_pairs(current.routes.iter().filter(|r| old.contains(&r.name)));
    if old == names && existing == route_pairs(routes.iter()) {
        return Ok(());
    }
    let settings = crate::state::proxy_settings()?;
    crate::state::transaction(|s| {
        if let Some(name) = compose_conflict(s, project, &names, &settings) {
            bail!("Compose route {name} is owned by another app or project");
        }
        let old = s.compose_projects.get(project).cloned().unwrap_or_default();
        s.routes.retain(|r| !old.contains(&r.name));
        s.compose_projects.insert(project.into(), names);
        s.routes.extend(routes);
        Ok(())
    })?;
    Ok(())
}
struct StdinSource(PathBuf);
impl Drop for StdinSource {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
fn compose_stdin(globals: &mut Vec<String>) -> Result<Option<StdinSource>> {
    let mut positions = Vec::new();
    let mut inline = Vec::new();
    let mut i = 0;
    while i < globals.len() {
        if matches!(globals[i].as_str(), "-f" | "--file") {
            if globals.get(i + 1).is_some_and(|s| s == "-") {
                positions.push(i + 1);
            }
            i += 1;
        } else if matches!(globals[i].as_str(), "--file=-" | "-f=-") {
            inline.push(i);
        }
        i += 1;
    }
    if positions.is_empty() && inline.is_empty() {
        return Ok(None);
    }
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    if input.trim().is_empty() {
        bail!("Compose stdin is empty");
    }
    let path = state_file(&format!("compose-stdin-{}.yaml", std::process::id()));
    write_state(&path, input)?;
    for i in positions {
        globals[i] = path.to_string_lossy().into_owned();
    }
    for i in inline {
        globals[i] = format!("--file={}", path.display());
    }
    if global_value(globals, &["--project-directory"]).is_none() {
        let cwd = std::env::current_dir()?.to_string_lossy().into_owned();
        globals.extend(["--project-directory".into(), cwd]);
    }
    Ok(Some(StdinSource(path)))
}
/// Ctrl-C or a termination request: the signal to pass on and the exit code.
async fn interrupted() -> (i32, i32) {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => (2, 130),
        _ = terminate_signal() => (15, 143),
    }
}
async fn passthrough_compose(args: &[String]) -> Result<()> {
    let mut command = tokio::process::Command::new("docker");
    command.arg("compose").args(args);
    crate::process::configure(&mut command);
    let mut child = command.spawn().context("starting docker compose")?;
    let _tree = crate::process::TreeGuard::new(&child)?;
    tokio::select! {
        status = child.wait() => require_status(status?),
        (signal, code) = interrupted() => {
            stop_compose(&mut child, signal).await;
            Err(ExternalExit(code).into())
        }
    }
}
async fn compose(args: &[String]) -> Result<()> {
    let mut parsed = compose_args(args)?;
    if !matches!(parsed.subcommand.as_str(), "up" | "down") {
        return passthrough_compose(args).await;
    }
    let _stdin_source = compose_stdin(&mut parsed.globals)?;
    let source: Value = serde_json::from_str(&command(
        "docker",
        &compose_command(&parsed.globals, &["config", "--format", "json"]),
    )?)?;
    let project = source["name"]
        .as_str()
        .context("Compose project missing")?
        .to_owned();
    let settings = crate::state::proxy_settings()?;
    let (mut model, plan) = compose_plan(source, &settings)?;
    let (model_path, plan_path) = compose_paths(&project);
    let globals = vec!["-p".into(), project.clone()];
    if parsed.subcommand == "down" {
        let mut a = compose_command(&parsed.globals, &[parsed.subcommand.as_str()]);
        a.extend_from_slice(&parsed.rest);
        require_status(Command::new("docker").args(a).status()?)?;
        let plan = fs::read(&plan_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<ComposeRoute>>(&b).ok())
            .unwrap_or(plan);
        reconcile_compose(&project, &globals, &plan)?;
        // The project is down: release its ports and delete the resolved
        // model, which can hold secrets from .env files.
        forget_compose_project(&project)?;
        let _ = request_hosts_sync().await;
        return Ok(());
    }
    if let Some(name) = compose_conflict(
        &crate::state::load()?,
        &project,
        &plan.iter().map(|r| r.name.clone()).collect::<Vec<_>>(),
        &settings,
    ) {
        bail!("Compose route {name} is owned by another app or project");
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(state_file("compose.lock"))?;
    lock.lock_exclusive()?;
    prune_compose_projects();
    let ports_path = state_file("compose-ports.json");
    let mut stored: BTreeMap<String, BTreeMap<String, u16>> = read_json_map(&ports_path);
    let previous = stored.get(&project).cloned().unwrap_or_default();
    let reserved = stored
        .iter()
        .filter(|(p, _)| *p != &project)
        .flat_map(|(_, m)| m.values().copied())
        .collect::<BTreeSet<_>>();
    let ours = compose_containers(&globals)?
        .1
        .into_values()
        .collect::<BTreeSet<_>>();
    let mut assigned = BTreeMap::new();
    let mut reservations = Vec::new();
    for r in &plan {
        let key = format!("{}:{}", r.service, r.target);
        if assigned.contains_key(&key) {
            continue;
        }
        let old = previous
            .get(&key)
            .copied()
            .filter(|p| !reserved.contains(p));
        let mut selected = None;
        for p in old.into_iter().chain(5000..=5999) {
            if reserved.contains(&p) || assigned.values().any(|a| *a == p) {
                continue;
            }
            if ours.contains(&p) && old == Some(p) {
                selected = Some(p);
                break;
            }
            if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", p)) {
                selected = Some(p);
                reservations.push(listener);
                break;
            }
        }
        let selected = selected.context("no free Compose host port in 5000-5999")?;
        assigned.insert(key, selected);
    }
    for (service, svc) in model["services"].as_object_mut().unwrap() {
        for p in svc["ports"].as_array_mut().into_iter().flatten() {
            let target = p["target"].as_u64();
            if let Some(port) = target.and_then(|t| assigned.get(&format!("{service}:{t}"))) {
                p["published"] = json!(port.to_string());
            }
        }
    }
    stored.insert(project.clone(), assigned);
    write_state(&ports_path, serde_json::to_vec_pretty(&stored)?)?;
    write_state(&model_path, serde_json::to_vec_pretty(&model)?)?;
    write_state(&plan_path, serde_json::to_vec_pretty(&plan)?)?;
    let cwd = std::env::current_dir()?;
    let dir = global_value(&parsed.globals, &["--project-directory"])
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            global_value(&parsed.globals, &["-f", "--file"])
                .or_else(|| {
                    let files = std::env::var("COMPOSE_FILE").ok()?;
                    let separator = if cfg!(windows) { ';' } else { ':' };
                    files.split(separator).next().map(str::to_owned)
                })
                .map(|f| cwd.join(f).parent().unwrap_or(&cwd).to_owned())
                .unwrap_or(cwd)
        });
    let mut argv = vec![
        "compose".into(),
        "-p".into(),
        project.clone(),
        "--project-directory".into(),
        dir.to_string_lossy().into_owned(),
        "-f".into(),
        model_path.to_string_lossy().into_owned(),
    ];
    let replaced = [
        "-p",
        "--project-name",
        "-f",
        "--file",
        "--project-directory",
    ];
    let mut i = 0;
    while i < parsed.globals.len() {
        let flag = parsed.globals[i].split('=').next().unwrap();
        if !replaced.contains(&flag) {
            argv.push(parsed.globals[i].clone());
        } else if !parsed.globals[i].contains('=') {
            i += 1;
        }
        i += 1;
    }
    argv.push("up".into());
    argv.extend_from_slice(&parsed.rest);
    remember_compose_dir(&project, &dir);
    drop(reservations);
    drop(lock);
    let mut cmd = tokio::process::Command::new("docker");
    cmd.args(argv).kill_on_drop(true);
    crate::process::configure(&mut cmd);
    let mut child = cmd.spawn()?;
    let _tree_guard = crate::process::TreeGuard::new(&child)?;
    let detached = parsed
        .rest
        .iter()
        .any(|a| matches!(a.as_str(), "-d" | "--detach" | "--wait" | "--wait=true"));
    if detached {
        let status = child.wait().await?;
        let _ = fs::remove_file(&model_path);
        require_status(status)?;
        reconcile_compose(&project, &globals, &plan)?;
        let _ = request_hosts_sync().await;
        for r in &plan {
            println!("{}", settings.url(&r.name));
        }
        return Ok(());
    }

    // Follow containers as they start and stop. `docker compose ps` runs on
    // a blocking thread, so a slow Docker never delays Ctrl-C.
    let reconcile = || {
        let (project, globals, plan) = (project.clone(), globals.clone(), plan.clone());
        tokio::task::spawn_blocking(move || reconcile_compose(&project, &globals, &plan))
    };
    let finish = |reconcile: tokio::task::JoinHandle<Result<()>>| async move {
        reconcile.await.map_err(anyhow::Error::from).and_then(|r| r)
    };
    let mut poll = tokio::time::interval(Duration::from_secs(2));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pending: Option<tokio::task::JoinHandle<Result<()>>> = None;
    loop {
        tokio::select! {
            status = child.wait() => {
                let status = status?;
                let _ = fs::remove_file(&model_path);
                if let Some(p) = pending.take() {
                    let _ = p.await;
                }
                finish(reconcile()).await?;
                let _ = request_hosts_sync().await;
                return require_status(status);
            },
            _ = poll.tick(), if pending.is_none() => pending = Some(reconcile()),
            result = async { pending.as_mut().expect("guarded by is_some").await }, if pending.is_some() => {
                pending = None;
                if let Err(e) = result.map_err(anyhow::Error::from).and_then(|r| r) {
                    eprintln!("Compose route update: {e}");
                }
            },
            (signal, code) = interrupted() => {
                stop_compose(&mut child, signal).await;
                let _ = fs::remove_file(&model_path);
                if let Some(p) = pending.take() {
                    p.abort();
                }
                let _ = finish(reconcile()).await;
                let _ = request_hosts_sync().await;
                return Err(ExternalExit(code).into());
            },
        }
    }
}
/// Project directories by Compose project, so bookkeeping for a project whose
/// folder is gone can be dropped.
fn compose_dirs_path() -> PathBuf {
    state_file("compose-projects.json")
}
fn read_json_map<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
fn remember_compose_dir(project: &str, dir: &Path) {
    let path = compose_dirs_path();
    let mut dirs: BTreeMap<String, PathBuf> = read_json_map(&path);
    dirs.insert(project.into(), dir.to_path_buf());
    if let Ok(bytes) = serde_json::to_vec_pretty(&dirs) {
        let _ = write_state(&path, bytes);
    }
}
/// Drop a project's reserved ports, resolved model, plan and directory record.
fn forget_compose_project(project: &str) -> Result<()> {
    let ports_path = state_file("compose-ports.json");
    let mut stored: BTreeMap<String, BTreeMap<String, u16>> = read_json_map(&ports_path);
    if stored.remove(project).is_some() {
        write_state(&ports_path, serde_json::to_vec_pretty(&stored)?)?;
    }
    let dirs_path = compose_dirs_path();
    let mut dirs: BTreeMap<String, PathBuf> = read_json_map(&dirs_path);
    if dirs.remove(project).is_some() {
        write_state(&dirs_path, serde_json::to_vec_pretty(&dirs)?)?;
    }
    let (model, plan) = compose_paths(project);
    for path in [model, plan] {
        if let Err(e) = fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e.into());
            }
        }
    }
    Ok(())
}
/// Forget projects whose directory no longer exists and that have no routes.
fn prune_compose_projects() {
    let dirs: BTreeMap<String, PathBuf> = read_json_map(&compose_dirs_path());
    let state = crate::state::load().unwrap_or_default();
    for (project, dir) in dirs {
        let routed = state
            .compose_projects
            .get(&project)
            .is_some_and(|names| !names.is_empty());
        if !dir.exists() && !routed {
            let _ = forget_compose_project(&project);
        }
    }
}

#[derive(Debug)]
pub struct ExternalExit(pub i32);
impl std::fmt::Display for ExternalExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "external command exited with {}", self.0)
    }
}
impl std::error::Error for ExternalExit {}
fn require_status(status: std::process::ExitStatus) -> Result<()> {
    if status.success() {
        return Ok(());
    }
    #[cfg(unix)]
    let code = {
        use std::os::unix::process::ExitStatusExt;
        status.code().unwrap_or(128 + status.signal().unwrap_or(1))
    };
    #[cfg(not(unix))]
    let code = status.code().unwrap_or(1);
    Err(ExternalExit(code).into())
}
async fn stop_compose(child: &mut tokio::process::Child, signal: i32) {
    #[cfg(unix)]
    kill_group(child.id(), signal);
    // Compose runs in its own console process group under this console.
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        if signal == 9 {
            crate::shutdown::kill_tree(pid);
        } else {
            crate::shutdown::interrupt_group(pid);
        }
    }
    // Compose stops each container gracefully, waiting up to its stop timeout
    // (10 s by default) before killing it: give it longer than that, and pass
    // a second Ctrl-C on, which Compose takes as "force".
    let waited = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            tokio::select! {
                _ = child.wait() => break,
                _ = tokio::signal::ctrl_c() => {
                    #[cfg(unix)]
                    kill_group(child.id(), libc::SIGINT);
                    #[cfg(windows)]
                    if let Some(pid) = child.id() {
                        crate::shutdown::interrupt_group(pid);
                    }
                }
            }
        }
    })
    .await;
    if waited.is_err() {
        #[cfg(unix)]
        kill_group(child.id(), libc::SIGKILL);
        let _ = child.kill().await;
    }
}
async fn terminate_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut stream) = signal(SignalKind::terminate()) {
            stream.recv().await;
        }
    }
    #[cfg(windows)]
    {
        if crate::shutdown::listen().is_ok() {
            crate::shutdown::requested().await;
        } else {
            std::future::pending::<()>().await;
        }
    }
    #[cfg(not(any(unix, windows)))]
    std::future::pending::<()>().await;
}

pub async fn run(args: Vec<String>) -> Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest = &args[args.len().min(1)..];
    if rest.iter().any(|s| s == "--help" || s == "-h") {
        println!("{}",match sub {
        "hosts"=>"porch hosts sync|clean\nManage only the Porch block in the system hosts file.",
        "service"=>"porch service install|status|uninstall\nInstall options: --port/-p N --https --no-tls --unprivileged --lan --ip IP --tld DOMAIN (repeatable) --wildcard --cert FILE --key FILE --state-dir DIR",
        "compose"=>"porch compose [Docker Compose global flags] up|down [arguments]\nHTTP publications use stable loopback ports; database and UDP ports are retained.",
        "share"=>"porch share tailscale|funnel|ngrok|cloudflare PORT\nOwn the sharing session until Ctrl-C.",_=>"porch doctor | trust | lan"
    });
        return Ok(());
    }
    let action = |default| rest.first().map_or(default, String::as_str);
    match sub {
        "hosts" => hosts(action("sync")),
        "service" => service_command(action("status"), &rest[rest.len().min(1)..]).await,
        "trust" => trust(rest.iter().any(|a| a == "--system")),
        "compose" => compose(rest).await,
        "share" => {
            let provider = rest
                .first()
                .context("usage: share tailscale|funnel|ngrok|cloudflare PORT")?
                .clone();
            let port = rest.get(1).context("share port missing")?.parse()?;
            let session = start_shares(port, &[provider]).await?;
            for (kind, url) in &session.urls {
                println!("{kind}={url}");
            }
            tokio::signal::ctrl_c().await?;
            drop(session);
            Ok(())
        }
        "lan" => lan_status(),
        "doctor" => doctor().await,
        _ => bail!("expected hosts, service, trust, share, lan, compose, or doctor"),
    }
}
/// `porch lan`: whether other devices can reach the proxy, at which address,
/// and each app's `.local` URL. The proxy itself announces the names.
fn lan_status() -> Result<()> {
    use crate::style::{self, Stream::Stdout};
    let settings = crate::state::proxy_settings()?;
    if !settings.lan {
        println!("LAN mode is off: only this computer can open your apps.");
        println!(
            "{}",
            style::dim(
                Stdout,
                "Turn it on with `porch proxy stop && porch proxy start --lan`, or for one app with `porch run --lan`."
            )
        );
        return Ok(());
    }
    println!(
        "LAN mode is {}: devices on your network can open your apps{}.",
        style::green(Stdout, "on"),
        if settings.lan_temporary.is_some() {
            " until the proxy restarts"
        } else {
            ""
        }
    );
    match lan_ip(&settings) {
        Ok(ip) => println!("Address: {ip}"),
        Err(e) => println!("Address: not detected ({e}); set one with `--ip`"),
    }
    if !crate::cli::proxy_running() {
        println!(
            "The proxy is stopped, so nothing answers yet; start it with `porch proxy start`."
        );
    }
    let state = crate::state::load()?;
    let live = state
        .routes
        .iter()
        .filter(|r| crate::state::route_alive(&state, r));
    let urls: Vec<String> = live.map(|r| settings.url(&r.name)).collect();
    if urls.is_empty() {
        println!("No apps are running.");
    }
    for url in urls {
        println!("  {}", style::url(Stdout, &url));
    }
    println!(
        "{}",
        style::dim(
            Stdout,
            "Turn it off with `porch proxy stop && porch proxy start --no-lan`."
        )
    );
    Ok(())
}
/// Problems the last `doctor` report marked with ✗, for its exit code.
pub static DOCTOR_FAILURES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
async fn doctor() -> Result<()> {
    use crate::style::{self, Stream::Stdout};
    // Each section pads its labels to one width, so the details line up.
    let width = std::cell::Cell::new(0usize);
    let line = |mark: String, label: &str, detail: String| {
        println!("  {mark} {label:<w$}  {detail}", w = width.get())
    };
    let good = |label: &str, detail: &str| {
        line(style::green(Stdout, "✓"), label, style::dim(Stdout, detail))
    };
    let bad = |label: &str, detail: &str| {
        DOCTOR_FAILURES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        line(style::red(Stdout, "✗"), label, detail.into())
    };
    let info = |label: &str, detail: &str| {
        line(style::dim(Stdout, "·"), label, style::dim(Stdout, detail))
    };
    let warn = |label: &str, detail: String| line(style::yellow(Stdout, "!"), label, detail);
    let section = |title: &str, label_width: usize| {
        width.set(label_width);
        println!("\n{}", style::bold(Stdout, title))
    };
    let settings = crate::state::proxy_settings()?;
    let state = crate::state::load()?;
    let version = format!("Porch {}", env!("CARGO_PKG_VERSION"));
    println!("{}", style::bold(Stdout, &version));
    section("Settings", "LAN mode".len());
    info("state", &crate::state::dir().display().to_string());
    info(
        "proxy",
        &format!(
            "{} · {} · port {}{}",
            settings.url("<app>"),
            if settings.tls { "HTTPS" } else { "HTTP" },
            settings.port,
            if settings.unprivileged {
                " · no sudo"
            } else {
                " · uses sudo"
            }
        ),
    );
    info("domains", &settings.tlds.join(", "));
    if settings.lan {
        info(
            "LAN mode",
            settings.lan_ip.as_deref().unwrap_or("automatic address"),
        );
    }
    section("Proxy", "listener 127.0.0.1".len());
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()?;
    let identity = fs::read(state_file("proxy.identity"))
        .ok()
        .and_then(|v| serde_json::from_slice::<crate::state::ProcessIdentity>(&v).ok());
    let ready = fs::read_to_string(state_file("proxy.ready")).unwrap_or_default();
    let owned_ready = identity.as_ref().is_some_and(|i| {
        crate::state::matches(i) && ready.trim().parse::<u32>().ok() == Some(i.pid)
    });
    let token = fs::read_to_string(state_file("proxy.hosts-sync-token")).unwrap_or_default();
    let challenge = "ab".repeat(32);
    let mut stopped = 0;
    let mut foreign = false;
    for address in ["127.0.0.1", "[::1]"] {
        let label = format!("listener {address}");
        let response = client
            .head(format!(
                "http://{address}:{}/_porch/hosts-sync",
                settings.port
            ))
            .header("host", "localhost")
            .header("x-porch-hosts-sync-challenge", &challenge)
            .send()
            .await;
        match response {
            Ok(response) => {
                let proof = hosts_sync_header(&response);
                let authenticated = verify_hosts_sync(token.trim(), &challenge, proof);
                let disabled = settings.unprivileged
                    && response.status() == reqwest::StatusCode::CONFLICT
                    && response.headers().contains_key("x-porch");
                if owned_ready && (authenticated || disabled) {
                    good(&label, "Porch is ready (identity verified)");
                    continue;
                }
                let who = crate::ports::describe_owner(settings.port);
                let detail = format!(
                    "foreign/unverified listener ({who}); port collision or stale daemon state"
                );
                if owned_ready {
                    bad(&label, &detail);
                } else {
                    // Porch's proxy is stopped and another program holds
                    // its port: the busy-port check below reports (and
                    // with --fix resolves) that, so don't count it twice.
                    warn(&label, detail);
                }
            }
            Err(e) if e.is_connect() && !owned_ready => stopped += 1,
            Err(e) if e.is_connect() => bad(
                &label,
                "the proxy should be here but nothing answers; run `porch proxy start`",
            ),
            Err(e) if owned_ready => bad(
                &label,
                &format!("unavailable ({e}); run `porch proxy start`"),
            ),
            Err(_) => {
                foreign = true;
                warn(
                    &label,
                    "another program answers on this port (see Issues)".into(),
                );
            }
        }
    }
    let apps_running = state
        .routes
        .iter()
        .any(|r| r.pid.is_some() && crate::state::route_alive(&state, r));
    match stopped {
        _ if foreign => {}
        2 if apps_running => bad(
            "stopped",
            "apps are running but their URLs won't answer until the proxy starts; run `porch proxy start`",
        ),
        2 => info(
            "stopped",
            "the proxy starts with your next app, or run `porch proxy start`",
        ),
        1 => info(
            "one listener",
            "only one loopback address answers (IPv6 may be off)",
        ),
        _ => {}
    }
    let urls = state.routes.iter().map(|r| settings.url(&r.name).len());
    section("Routes", urls.max().unwrap_or(0));
    if state.routes.is_empty() {
        info("none", "start an app with `porch run <command>`");
    }
    for r in state.routes {
        let owner = state.owners.get(&r.name).map(crate::state::matches);
        let host = settings.hostname(&r.name);
        let resolves = tokio::net::lookup_host((host.as_str(), settings.port))
            .await
            .is_ok_and(|mut a| a.next().is_some());
        let label = settings.url(&r.name);
        let stale = if owner == Some(false) {
            " (stale launcher)"
        } else {
            ""
        };
        let detail = format!("-> {}{stale}", r.target);
        let target = r.target.clone();
        let listening =
            tokio::task::spawn_blocking(move || crate::health::target_listening(&target))
                .await
                .unwrap_or(false);
        if !resolves && (host == "localhost" || host.ends_with(".localhost")) {
            // Browsers resolve *.localhost themselves, so the URL works there;
            // only tools that ask the system resolver (curl, older macOS) miss it.
            warn(&label, style::dim(
                Stdout,
                &format!("{detail} · browsers open it; for curl and other tools on this computer, run `sudo porch hosts sync`"),
            ));
        } else if !resolves {
            bad(
                &label,
                &format!("{host} does not resolve on this computer; run `sudo porch hosts sync`"),
            );
        } else if !listening {
            let not_listening = style::yellow(Stdout, "(not listening)");
            warn(
                &label,
                format!("{} {not_listening}", style::dim(Stdout, &detail)),
            );
        } else if owner == Some(false) {
            bad(&label, &detail);
        } else {
            good(&label, &detail);
        }
    }
    section("HTTPS", "trust policy".len());
    if !settings.tls {
        info(
            "off",
            "turn it on with `porch setup` or `porch proxy start --https`",
        );
    } else if settings.cert.is_some() {
        info("your certificate", "using --cert/--key; trust is up to you");
    } else {
        let ca = "local CA";
        match ca_trust() {
            CaTrust::NoCa => bad(
                ca,
                "missing; it is created when the proxy starts with --https",
            ),
            CaTrust::Trusted(scope) if scope == "user" => {
                good(ca, "trusted for this user (checked in the trust store)")
            }
            CaTrust::Trusted(_) => good(ca, "trusted system-wide (checked in the trust store)"),
            CaTrust::Unverified(_) => info(
                ca,
                "trust was installed, but the trust store couldn't be checked here",
            ),
            CaTrust::NotInstalled => bad(ca, "not trusted yet; run `porch trust`"),
            CaTrust::Stale => bad(
                ca,
                "the trusted CA is an older one; run `porch trust` to trust the current CA",
            ),
            CaTrust::Removed => bad(
                ca,
                "its trust was removed from the trust store; run `porch trust` again",
            ),
        }
        let pem = fs::read_to_string(state_file("ca.pem"));
        if pem.is_ok_and(|pem| !crate::tls::ca_server_auth_only(&pem)) {
            info("CA purpose", crate::tls::LEGACY_CA_NOTICE);
        }
        let record = trust_record().ok().flatten();
        if record.is_some_and(|r| r.platform == "macos" && !r.tls_only) {
            info(
                "trust policy",
                "macOS trusts the CA for every purpose (set by Porch 0.5.2 or earlier); run `porch trust` again (`porch trust --system` for system-wide trust) to limit it to TLS",
            );
        }
    }
    if let Some(warning) = service_warning() {
        section("Start at login", 0);
        bad("startup service", &warning);
    }
    section("Tools", "cloudflared".len());
    for (tool, flag, why) in [
        ("node", "--version", "Turborepo and Node apps"),
        ("docker", "--version", "porch compose"),
        ("tailscale", "version", "--tailscale and --funnel"),
        ("ngrok", "version", "--ngrok"),
        ("cloudflared", "--version", "--cloudflare"),
    ] {
        match exec(tool, &[flag]) {
            Ok(out) => good(tool, out.lines().next().unwrap_or("").trim()),
            Err(_) => info(tool, &format!("not installed (only needed for {why})")),
        }
    }
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn oversized_command_output_is_an_error() {
        // Far past the limit the writer is cut off by SIGPIPE, which must not
        // turn the oversize report into an exit-status failure.
        for size in [COMMAND_OUTPUT_LIMIT + 1, 4 * COMMAND_OUTPUT_LIMIT] {
            let err = exec("head", &["-c", &size.to_string(), "/dev/zero"]).unwrap_err();
            assert!(err.to_string().contains("more than"), "{err:#}");
        }
        assert_eq!(exec("head", &["-c", "3", "/dev/zero"]).unwrap().len(), 3);
    }
    #[test]
    fn ca_fingerprint_matches_openssl_format() {
        // Pinned against `openssl x509 -noout -fingerprint -sha1` (colons stripped), the
        // format trust.json records used through 0.3.x.
        let fixture = |name: &str| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name);
        let ca = fixture("tests/fixtures/porch-ca.pem");
        assert_eq!(
            ca_fingerprint(&ca).unwrap(),
            "8B7699335C1F0EDA581E025A5F45400A8BEF9354"
        );
        verify_porch_ca(&ca).unwrap();
        // The anchor `porch trust` installs is the same certificate, re-encoded.
        let pem = encode_cert_pem(&ca_der(&ca).unwrap());
        let fixture_pem = fs::read_to_string(&ca).unwrap().replace("\r\n", "\n");
        assert_eq!(pem, fixture_pem);
        assert!(verify_porch_ca(&fixture("tests/fixtures/other-ca.pem")).is_err());
        let dir = std::env::temp_dir().join(format!("porch-ca-garbage-{}", std::process::id()));
        fs::write(&dir, "not a certificate").unwrap();
        assert!(ca_fingerprint(&dir).is_err());
        assert!(verify_porch_ca(&dir).is_err());
        let _ = fs::remove_file(&dir);
    }
    #[test]
    fn nss_listing_matches_exact_nickname() {
        let header = "\nCertificate Nickname                                         Trust Attributes\n                                                             SSL,S/MIME,JAR/XPI\n\n";
        let listing = format!("{header}Porch Local CA 8B7699335C1F                                  C,,\nPorch Local CA 8B7699335C1F0 other                           CT,C,C\n");
        assert!(nss_listing_has(&listing, "Porch Local CA 8B7699335C1F"));
        assert!(!nss_listing_has(&listing, "Porch Local CA 8B7699335C"));
        assert!(!nss_listing_has(&listing, "Porch Local CA ABCDEF012345"));
        assert!(!nss_listing_has(header, "Porch Local CA 8B7699335C1F"));
    }
    #[test]
    fn hosts_preserve_unmanaged() {
        let hosts = "127.0.0.1 localhost\n# porch-start\nold\n# porch-end\n# custom\n";
        let cleaned = hosts_content(hosts, &[]).unwrap();
        assert_eq!(cleaned, "127.0.0.1 localhost\n# custom\n");
        assert!(hosts_content("# porch-start\n", &[]).is_err());
        assert!(valid_hostname("evil\n127.0.0.1 injected").is_err());
    }
    #[test]
    fn proof_is_authenticated() {
        let (t, c) = ("a".repeat(64), "b".repeat(64));
        let p = hosts_sync_proof(&t, &c).unwrap();
        assert_eq!(
            p,
            "f6cbb37b326d36f2f27d294ac3bb46a6aac29c1c9936b985576041bfb338ae70"
        );
        assert!(verify_hosts_sync(&t, &c, &p));
        assert!(!verify_hosts_sync(&"c".repeat(64), &c, &p));
        assert!(hosts_sync_proof("invalid", &c).is_none());
    }
    #[test]
    fn compose_global_flags() {
        let args = [
            "-f",
            "dev.yml",
            "--profile=dev",
            "-p",
            "shop",
            "up",
            "-d",
            "api",
        ];
        let p = compose_args(&args.map(str::to_string)).unwrap();
        assert_eq!(p.subcommand, "up");
        assert_eq!(global_value(&p.globals, &["-p"]), Some("shop".into()));
        assert_eq!(p.rest, ["-d", "api"]);
    }
    #[test]
    fn compose_plan_routes_http_and_respects_labels() {
        let settings = crate::state::ProxySettings::default();
        let source = json!({"name":"my-shop","services":{"web":{"ports":[{"target":3000,"published":"3000"},{"target":3000,"published":"3001"},{"target":8080}]},"db":{"ports":[{"target":5432,"published":"5432"}]},"other":{"labels":{"portless.enable":"false"},"ports":[{"target":80,"published":"80"}]}}});
        let (model, routes) = compose_plan(source, &settings).unwrap();
        assert_eq!(routes.len(), 3);
        assert_eq!(routes[0].name, "web.my-shop");
        let web = &model["services"]["web"]["ports"];
        assert_eq!(web.as_array().unwrap().len(), 2);
        assert!(web[0].get("published").is_none());
        assert_eq!(model["services"]["db"]["ports"][0]["published"], "5432");
        // porch.* labels work like (and win over) portless.* ones.
        let source = json!({"name":"shop","services":{"web":{"labels":{"porch.name":"store","portless.name":"old"},"ports":[{"target":3000}]},"db":{"labels":{"porch.enable":"false"},"ports":[{"target":80}]}}});
        let (_, routes) = compose_plan(source, &settings).unwrap();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].name, "store.shop");
    }
    #[test]
    fn tunnel_output_waits_for_cloudflare_connection() {
        let url = |provider, output| extract_tunnel_url(provider, output);
        assert!(url("cloudflare", "https://abc.trycloudflare.com").is_none());
        let connected = "https://abc.trycloudflare.com\nRegistered tunnel connection";
        assert_eq!(
            url("cloudflare", connected).as_deref(),
            Some("https://abc.trycloudflare.com")
        );
        assert_eq!(
            url("ngrok", "started tunnel url=https://abc.ngrok.app").as_deref(),
            Some("https://abc.ngrok.app")
        );
        assert!(url("ngrok", "documentation https://ngrok.com").is_none());
    }
    #[test]
    fn linux_trust_layouts() {
        for (os, layout) in [
            (
                "ID=arch",
                (
                    "/etc/ca-certificates/trust-source/anchors",
                    "update-ca-trust",
                ),
            ),
            (
                "ID=ubuntu",
                ("/usr/local/share/ca-certificates", "update-ca-certificates"),
            ),
            (
                "ID=fedora",
                ("/etc/pki/ca-trust/source/anchors", "update-ca-trust"),
            ),
            (
                "ID=opensuse",
                ("/etc/pki/trust/anchors", "update-ca-certificates"),
            ),
        ] {
            assert_eq!(linux_ca_layout(os), layout, "{os}");
        }
    }
    #[test]
    fn keychain_listings_match_exact_fingerprints() {
        let listing = "SHA-256 hash: 00\nSHA-1 hash: AAAA\n-----BEGIN CERTIFICATE-----\nb25l\n-----END CERTIFICATE-----\nSHA-1 hash: BBBB\n-----BEGIN CERTIFICATE-----\ndHdv\n-----END CERTIFICATE-----\n";
        assert!(listing_has_sha1(listing, "aaaa"));
        assert!(!listing_has_sha1(listing, "AAA"));
        assert_eq!(
            pem_with_sha1(listing, "BBBB").unwrap(),
            "-----BEGIN CERTIFICATE-----\ndHdv\n-----END CERTIFICATE-----\n"
        );
        assert!(pem_with_sha1(listing, "CCCC").is_none());
    }
    #[test]
    fn hosts_rewrite_goes_through_the_locked_handle_and_never_truncates_first() {
        let path = std::env::temp_dir().join(format!("porch-hosts-rewrite-{}", std::process::id()));
        let long =
            "127.0.0.1 localhost\n# porch-start\n127.0.0.1 a.test\n::1 a.test\n# porch-end\n";
        fs::write(&path, long).unwrap();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        rewrite_locked(&mut file, |old| hosts_content(old, &[])).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "127.0.0.1 localhost\n");
        // Unchanged content is never written: a read-only handle is enough.
        let mut read_only = fs::File::open(&path).unwrap();
        rewrite_locked(&mut read_only, |old| hosts_content(old, &[])).unwrap();
        // A grown file is written whole.
        rewrite_locked(&mut file, |old| hosts_content(old, &["b.test".into()])).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "127.0.0.1 localhost\n# porch-start\n127.0.0.1 b.test\n::1 b.test\n# porch-end\n"
        );
        let _ = fs::remove_file(path);
    }
    #[test]
    fn startup_service_runs_as_the_user_wherever_it_can() {
        use ServiceScope::*;
        let settings = |port: u16| crate::state::ProxySettings {
            port,
            ..Default::default()
        };
        let mut https = settings(8443);
        https.tls = true;
        https.redirect_port = Some(80);
        let mut bound = settings(80);
        bound.bind = Some("127.0.0.1".into());
        let (high, low, l443) = (settings(7462), settings(80), settings(443));
        // (platform, settings, root, --system, may bind low ports, scope or error)
        let cases = [
            // High ports never need privileges, anywhere.
            ("macos", &high, false, false, false, Some(User)),
            ("linux", &high, false, false, false, Some(User)),
            ("windows", &high, false, false, false, Some(User)),
            // Low ports this user may bind: a login item too.
            ("macos", &low, false, false, true, Some(User)),
            ("linux", &low, false, false, true, Some(User)),
            ("windows", &l443, false, false, false, Some(User)),
            // Only Linux without unprivileged low ports needs a system unit.
            ("linux", &low, false, false, false, Some(System)),
            ("linux", &low, true, true, false, Some(System)),
            ("linux", &https, false, false, false, Some(System)),
            ("macos", &low, false, false, false, None),
            ("macos", &bound, false, false, true, None),
            ("macos", &low, false, true, true, None),
            ("linux", &high, false, true, false, None),
            // Under sudo, nothing but the Linux system unit is installed.
            ("macos", &high, true, false, true, None),
            ("linux", &high, true, false, true, None),
        ];
        for (i, (platform, settings, root, system, bindable, expected)) in
            cases.into_iter().enumerate()
        {
            let scope = service_scope(platform, settings, root, system, |_| bindable);
            assert_eq!(scope.ok(), expected, "case {i}: {platform}");
        }
    }
    #[test]
    fn linux_system_unit_never_runs_as_root() {
        let settings = crate::state::ProxySettings {
            port: 80,
            unprivileged: false,
            ..Default::default()
        };
        let render = |scope, exe: &str, args: &[String]| {
            let state = Path::new("/home/me/.porch");
            render_service(
                "linux",
                scope,
                Path::new(exe),
                state,
                args,
                (1000, 1000),
                "",
            )
            .unwrap()
        };
        let exe = "/usr/local/lib/porch/porch";
        let body = render(ServiceScope::System, exe, &settings_args(&settings));
        for line in [
            "User=1000",
            "Group=1000",
            "AmbientCapabilities=CAP_NET_BIND_SERVICE",
            "CapabilityBoundingSet=CAP_NET_BIND_SERVICE",
            "NoNewPrivileges=yes",
            "ExecStart=\"/usr/local/lib/porch/porch\" \"proxy\"",
            "WantedBy=multi-user.target",
        ] {
            assert!(body.contains(line), "{line}: {body}");
        }
        let user = render(ServiceScope::User, "/home/me/bin/porch", &[]);
        assert!(!user.contains("User=") && user.contains("WantedBy=default.target"));
    }
    #[test]
    fn service_rendering_options_and_escaping() {
        let s = crate::state::ProxySettings {
            port: 8443,
            tlds: vec!["test".into(), "localhost".into()],
            wildcard: true,
            lan: true,
            ..Default::default()
        };
        let a = settings_args(&s);
        assert!(a.contains(&"--wildcard".into()));
        assert!(a.contains(&"--skip-trust".into()));
        assert_eq!(a.iter().filter(|a| *a == "--tld").count(), 2);
        assert_eq!(xml("a&<b>"), "a&amp;&lt;b&gt;");
        assert!(systemd_quote("bad\n").is_err());
    }
}
