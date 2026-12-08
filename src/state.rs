use anyhow::{bail, Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::PathBuf,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct State {
    pub routes: Vec<Route>,
    #[serde(default)]
    pub owners: BTreeMap<String, ProcessIdentity>,
    #[serde(default)]
    pub shares: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    pub compose_projects: BTreeMap<String, Vec<String>>,
    /// Aliases that dial a loopback port with their own scheme, Host and TLS
    /// name (`porch alias NAME PORT --upstream ...`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub upstreams: BTreeMap<String, Upstream>,
    /// Routes never offered to paired machines (`--private`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub private: std::collections::BTreeSet<String>,
    /// Unix seconds when a route's processes were first seen job-control stopped.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stopped_since: BTreeMap<String, u64>,
    /// The oldest state format version allowed to rewrite this file. A future
    /// Porch that stores a field older writers must not drop sets it, and
    /// writers older than that refuse to save instead of silently erasing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_writer: Option<u32>,
    /// Fields written by a newer Porch, kept as they are on every rewrite.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}
/// This binary's state format version, compared with `min_writer` before it
/// rewrites `state.json` or `proxy.json`.
pub const FORMAT_VERSION: u32 = 1;
fn check_writer(file: &str, min_writer: Option<u32>) -> Result<()> {
    if let Some(v) = min_writer.filter(|v| *v > FORMAT_VERSION) {
        bail!("{file} was written by a newer Porch (format {v}, this one understands {FORMAT_VERSION}); update porch before changing it")
    }
    Ok(())
}
/// How the proxy talks to an alias's loopback port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upstream {
    /// Speak TLS to the backend.
    pub tls: bool,
    /// `host[:port]` sent as Host (and, for TLS, the server name checked);
    /// `None` keeps the browser's Host.
    pub authority: Option<String>,
    /// Skip backend certificate verification (explicit `--insecure` only).
    #[serde(default)]
    pub insecure: bool,
}
impl Upstream {
    /// Parse `https`, `https://host[:port]` or `http://host[:port]`.
    pub fn parse(spec: &str, insecure: bool) -> Result<Upstream> {
        if spec == "https" {
            return Ok(Upstream {
                tls: true,
                authority: None,
                insecure,
            });
        }
        let u = url::Url::parse(spec).with_context(|| {
            format!(
                "--upstream must be https, https://HOST[:PORT] or http://HOST[:PORT], not {spec:?}"
            )
        })?;
        let tls = match u.scheme() {
            "https" => true,
            "http" => false,
            _ => bail!("--upstream must use http or https"),
        };
        if u.host_str().is_none()
            || !u.username().is_empty()
            || u.password().is_some()
            || !matches!(u.path(), "" | "/")
            || u.query().is_some()
            || u.fragment().is_some()
            || spec.chars().any(char::is_whitespace)
        {
            bail!("--upstream takes only a scheme, host and optional port, like https://api.internal:8443");
        }
        if insecure && !tls {
            bail!("--insecure only applies to an https upstream");
        }
        Ok(Upstream {
            tls,
            authority: Some(u[url::Position::BeforeHost..url::Position::AfterPort].to_owned()),
            insecure,
        })
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Route {
    pub name: String,
    pub target: String,
    pub pid: Option<u32>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub started: String,
    pub child: Option<u32>,
    #[serde(default)]
    pub child_started: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxySettings {
    pub port: u16,
    pub tls: bool,
    pub tlds: Vec<String>,
    pub wildcard: bool,
    pub lan: bool,
    pub lan_ip: Option<String>,
    pub unprivileged: bool,
    pub bind: Option<String>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    pub redirect_port: Option<u16>,
    /// The no-sudo standard port (80/443) to return to when it frees up,
    /// after a busy moment made this run fall back to a high port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_port: Option<u16>,
    /// Set while LAN mode was turned on by an app launch (`porch NAME --lan`,
    /// `PORCH_LAN=1`) rather than saved with `porch proxy start --lan`: the
    /// domains to go back to when the proxy next starts. LAN mode then lasts
    /// only as long as this proxy runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_temporary: Option<Vec<String>>,
    /// See [`State::min_writer`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_writer: Option<u32>,
    /// Settings written by a newer Porch, kept as they are on every rewrite.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}
impl Default for ProxySettings {
    fn default() -> Self {
        Self {
            port: crate::ports::DEFAULT_PROXY_PORT,
            tls: false,
            tlds: vec!["localhost".into()],
            wildcard: false,
            lan: false,
            lan_ip: None,
            unprivileged: true,
            bind: None,
            cert: None,
            key: None,
            redirect_port: None,
            preferred_port: None,
            lan_temporary: None,
            min_writer: None,
            extra: Default::default(),
        }
    }
}
impl ProxySettings {
    pub fn hostname(&self, name: &str) -> String {
        let n = name.trim_end_matches('.');
        if self.lan {
            if n.ends_with(".local") {
                n.into()
            } else {
                format!("{n}.local")
            }
        } else if self.tlds.iter().any(|t| n.ends_with(&format!(".{t}"))) {
            n.into()
        } else {
            format!(
                "{n}.{}",
                self.tlds.first().map(String::as_str).unwrap_or("localhost")
            )
        }
    }
    pub fn url(&self, name: &str) -> String {
        let suffix = if self.port == if self.tls { 443 } else { 80 } {
            String::new()
        } else {
            format!(":{}", self.port)
        };
        format!(
            "{}://{}{suffix}",
            if self.tls { "https" } else { "http" },
            self.hostname(name)
        )
    }
}
pub fn env(key: &str) -> Option<String> {
    std::env::var(format!("PORCH_{key}"))
        .ok()
        .or_else(|| std::env::var(format!("PORTLESS_{key}")).ok())
}
/// Read an on/off value: 1/true/yes/on or 0/false/no/off, in any case.
pub fn parse_flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}
/// The on/off environment variable `PORCH_{key}` (or `PORTLESS_{key}`), or an
/// error naming it when it holds anything else.
pub fn env_flag(key: &str) -> Result<Option<bool>> {
    for name in [format!("PORCH_{key}"), format!("PORTLESS_{key}")] {
        if let Ok(v) = std::env::var(&name) {
            return parse_flag(&v).map(Some).with_context(|| {
                format!(
                    "{name}={v:?} is not on or off; use 1, true, yes or on, or 0, false, no or off"
                )
            });
        }
    }
    Ok(None)
}
pub fn dir() -> PathBuf {
    env("STATE_DIR")
        .map(PathBuf::from)
        .or_else(|| invoking_home().map(|h| h.join(".porch")))
        // Never a relative `.porch`: that would load whatever the current
        // directory ships. `check_dir` and `prepare` refuse this empty path.
        .unwrap_or_default()
}
/// Fail clearly when there is no state directory: no PORCH_STATE_DIR and no
/// home directory in HOME or the user database.
pub fn check_dir() -> Result<()> {
    if dir().as_os_str().is_empty() {
        bail!("cannot find your home directory for Porch's state: HOME is unset and the user database has no home for this user; set HOME, or choose a directory with PORCH_STATE_DIR")
    }
    Ok(())
}
fn prepare() -> Result<()> {
    check_dir()?;
    let d = dir();
    if fs::symlink_metadata(&d).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("state directory cannot be a symlink")
    };
    let existed = d.exists();
    fs::create_dir_all(&d)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        use std::os::unix::io::AsRawFd;
        let dir_fd = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&d)
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    anyhow::anyhow!("state directory cannot be a symlink")
                } else {
                    e.into()
                }
            })?;
        if !existed && unsafe { libc::geteuid() } == 0 {
            if let (Ok(uid), Ok(gid)) = (std::env::var("SUDO_UID"), std::env::var("SUDO_GID")) {
                if let (Ok(uid), Ok(gid)) = (uid.parse::<u32>(), gid.parse::<u32>()) {
                    if unsafe { libc::fchown(dir_fd.as_raw_fd(), uid, gid) } != 0 {
                        return Err(std::io::Error::last_os_error().into());
                    }
                }
            }
        }
        dir_fd.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = existed;
    Ok(())
}
fn options() -> OpenOptions {
    let mut o = OpenOptions::new();
    o.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    o
}
/// Unique per-call suffix for temporary files in the same process.
pub fn next_tmp_id() -> u64 {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
pub fn atomic_write_in(dir: &std::path::Path, name: &str, bytes: &[u8]) -> Result<()> {
    let p = dir.join(format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        next_tmp_id()
    ));
    let mut o = options();
    o.create_new(true);
    let mut f = o.open(&p)?;
    let write_res = (|| -> Result<()> {
        if dir == self::dir() {
            inherit_owner(&p)?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        drop(f);
        let _ = fs::remove_file(&p);
        return Err(e);
    }
    drop(f);
    if let Err(e) = fs::rename(&p, dir.join(name)) {
        let _ = fs::remove_file(&p);
        return Err(e.into());
    }
    #[cfg(unix)]
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}
pub fn atomic_write(name: &str, bytes: &[u8]) -> Result<()> {
    prepare()?;
    atomic_write_in(&dir(), name, bytes)
}
pub fn load() -> Result<State> {
    prepare()?;
    match fs::read(dir().join("state.json")) {
        Ok(b) => Ok(serde_json::from_slice(&b).context("invalid route state")?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(e.into()),
    }
}
pub fn transaction<T>(f: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
    prepare()?;
    let mut o = options();
    o.create(true);
    let lock = o.open(dir().join("state.lock"))?;
    inherit_owner(&dir().join("state.lock"))?;
    lock.lock_exclusive()?;
    let mut s = load()?;
    check_writer("state.json", s.min_writer)?;
    let result = f(&mut s)?;
    atomic_write("state.json", &serde_json::to_vec_pretty(&s)?)?;
    Ok(result)
}
pub fn mutate(f: impl FnOnce(&mut State)) -> Result<()> {
    transaction(|s| {
        f(s);
        Ok(())
    })
}
pub fn proxy_settings() -> Result<ProxySettings> {
    prepare()?;
    match fs::read(dir().join("proxy.json")) {
        Ok(b) => Ok(serde_json::from_slice(&b).context("invalid proxy settings")?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ProxySettings::default()),
        Err(e) => Err(e.into()),
    }
}
pub fn save_proxy_settings(s: &ProxySettings) -> Result<()> {
    prepare()?;
    let mut o = options();
    o.create(true);
    let lock_path = dir().join("proxy-settings.lock");
    let lock = o.open(&lock_path)?;
    inherit_owner(&lock_path)?;
    lock.lock_exclusive()?;
    // A newer Porch's marker on disk wins over the copy this one loaded.
    let saved = match fs::read(dir().join("proxy.json")) {
        Ok(b) => serde_json::from_slice::<serde_json::Value>(&b)
            .ok()
            .and_then(|v| v["min_writer"].as_u64())
            .map(|v| u32::try_from(v).unwrap_or(u32::MAX)),
        Err(_) => None,
    };
    check_writer("proxy.json", saved.max(s.min_writer))?;
    atomic_write("proxy.json", &serde_json::to_vec_pretty(s)?)
}
pub fn identity(pid: u32) -> Option<ProcessIdentity> {
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let count = unsafe {
            libc::proc_pidinfo(
                pid as i32,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if count == size {
            let info = unsafe { info.assume_init() };
            if info.pbi_status == libc::SZOMB {
                return None;
            }
            return Some(ProcessIdentity {
                pid,
                started: format!("{}:{}", info.pbi_start_tvsec, info.pbi_start_tvusec),
                child: None,
                child_started: None,
            });
        }
        // `proc_pidinfo` fails with EPERM when a non-root user queries a root-owned
        // proxy; `sysctl(KERN_PROC_PID)` works across UIDs.
        #[repr(C)]
        struct KinfoProc {
            p_starttime: libc::timeval,
            _pad1: [u8; 20],
            p_stat: i8,
            _pad2: [u8; 648 - 37],
        }
        const _: () = assert!(std::mem::size_of::<KinfoProc>() == 648);
        let mut mib = [
            libc::CTL_KERN,
            libc::KERN_PROC,
            libc::KERN_PROC_PID,
            pid as i32,
        ];
        let mut kp = std::mem::MaybeUninit::<KinfoProc>::zeroed();
        let mut len = std::mem::size_of::<KinfoProc>();
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as u32,
                kp.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || len < std::mem::size_of::<KinfoProc>() {
            return None;
        }
        let kp = unsafe { kp.assume_init() };
        if kp.p_stat == libc::SZOMB as i8 {
            return None;
        }
        Some(ProcessIdentity {
            pid,
            started: format!("{}:{}", kp.p_starttime.tv_sec, kp.p_starttime.tv_usec),
            child: None,
            child_started: None,
        })
    }
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = stat.rsplit_once(") ")?.1;
        let fields: Vec<_> = rest.split_whitespace().collect();
        if fields.first() == Some(&"Z") {
            return None;
        }
        Some(ProcessIdentity {
            pid,
            started: fields.get(19)?.to_string(),
            child: None,
            child_started: None,
        })
    }
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
    {
        let out = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "lstart="])
            .output()
            .ok()?;
        let started = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if out.status.success() && !started.is_empty() {
            Some(ProcessIdentity {
                pid,
                started,
                child: None,
                child_started: None,
            })
        } else {
            None
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, FILETIME},
            System::Threading::{
                GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        };
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return None;
        }
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let mut code = 0;
        let okay = unsafe {
            GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0
                && GetExitCodeProcess(handle, &mut code) != 0
                && code == 259
        };
        unsafe { CloseHandle(handle) };
        okay.then(|| ProcessIdentity {
            pid,
            started: (((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64)
                .to_string(),
            child: None,
            child_started: None,
        })
    }
}
pub fn matches(i: &ProcessIdentity) -> bool {
    identity(i.pid).is_some_and(|x| x.started == i.started)
}
pub fn alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    #[cfg(unix)]
    {
        if unsafe { libc::kill(pid as i32, 0) } != 0 {
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        }
        identity(pid).is_some()
    }
    #[cfg(windows)]
    {
        identity(pid).is_some()
    }
}
pub fn route_alive(s: &State, r: &Route) -> bool {
    r.pid.is_none()
        || s.owners
            .get(&r.name)
            .map_or_else(|| r.pid.is_some_and(alive), matches)
}
pub fn remove_route(s: &mut State, name: &str) {
    s.routes.retain(|r| r.name != name);
    s.owners.remove(name);
    s.shares.remove(name);
    s.stopped_since.remove(name);
    s.private.remove(name);
    s.upstreams.remove(name);
    for names in s.compose_projects.values_mut() {
        names.retain(|n| n != name);
    }
}

/// The home directory of the user Porch acts for, always absolute: the sudo
/// caller's, then HOME (USERPROFILE on Windows), then the user database.
/// `None` when none of them gives one.
fn invoking_home() -> Option<PathBuf> {
    home_with(std::env::var_os("HOME"))
}
fn home_with(home: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let absolute = |p: PathBuf| p.is_absolute().then_some(p);
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        if let Some(home) = std::env::var("SUDO_USER")
            .ok()
            .and_then(|user| std::ffi::CString::new(user).ok())
            .and_then(|user| passwd_home_by_name(&user))
        {
            return Some(home);
        }
    }
    // Windows does not set HOME; without this the state directory would be a
    // relative `.porch` in whatever directory Porch was started from.
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE").and_then(|p| absolute(p.into())) {
        return Some(profile);
    }
    if let Some(home) = home.and_then(|h| absolute(h.into())) {
        return Some(home);
    }
    #[cfg(unix)]
    return passwd_home_by_uid(unsafe { libc::getuid() });
    #[cfg(not(unix))]
    None
}
#[cfg(unix)]
fn passwd_home_by_name(user: &std::ffi::CStr) -> Option<PathBuf> {
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut buf = vec![0u8; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    loop {
        let rc = unsafe {
            libc::getpwnam_r(
                user.as_ptr(),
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
        if rc != 0 || result.is_null() {
            return None;
        }
        return passwd_dir(unsafe { &*result });
    }
}
#[cfg(unix)]
fn passwd_home_by_uid(uid: libc::uid_t) -> Option<PathBuf> {
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
    let mut buf = vec![0u8; 4096];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    loop {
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
        if rc != 0 || result.is_null() {
            return None;
        }
        return passwd_dir(unsafe { &*result });
    }
}
#[cfg(unix)]
fn passwd_dir(info: &libc::passwd) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    if info.pw_dir.is_null() {
        return None;
    }
    let bytes = unsafe { std::ffi::CStr::from_ptr(info.pw_dir) }.to_bytes();
    let dir = PathBuf::from(std::ffi::OsStr::from_bytes(bytes));
    dir.is_absolute().then_some(dir)
}
#[cfg(unix)]
fn chown(path: &std::path::Path, uid: u32, gid: u32) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let p = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    if unsafe { libc::lchown(p.as_ptr(), uid, gid) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
pub fn inherit_owner(path: &std::path::Path) -> Result<()> {
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        use std::os::unix::fs::MetadataExt;
        let m = fs::metadata(dir())?;
        chown(path, m.uid(), m.gid())?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Elevated cleanup may signal only app processes belonging to the state-directory owner.
pub fn process_owned(pid: u32) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if unsafe { libc::geteuid() } != 0 {
            return true;
        }
        let Ok(owner) = fs::metadata(dir()).map(|m| m.uid()) else {
            return false;
        };
        #[cfg(target_os = "macos")]
        {
            let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
            let n = unsafe {
                libc::proc_pidinfo(
                    pid as i32,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            n == size && unsafe { info.assume_init() }.pbi_uid == owner
        }
        #[cfg(target_os = "linux")]
        {
            fs::metadata(format!("/proc/{pid}")).is_ok_and(|m| m.uid() == owner)
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (pid, owner);
            false
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Identify surviving members even when an orphaned group's original leader exited.
///
/// Apps start in their own session (`setsid`), so every genuine member's
/// session id is the group id: a process can't join a group in another
/// session. Without the leader, its recorded start time still has to fit:
/// it must be from this boot, and no member can be older than its leader.
/// Together these keep a route recorded before a reboot, or before the group
/// id was reused, from matching someone else's processes.
pub fn group_matches(group: u32, started: Option<&str>) -> bool {
    #[cfg(unix)]
    {
        let Some(members) = crate::process::group_members(group) else {
            return false;
        };
        if members.is_empty() || members.iter().any(|pid| !process_owned(*pid)) {
            return false;
        }
        if members.contains(&group) {
            return identity(group).is_some_and(|i| Some(i.started.as_str()) == started);
        }
        if members
            .iter()
            .any(|pid| crate::process::session(*pid) != Some(group))
        {
            return false;
        }
        let Some(started) = started else {
            return false;
        };
        if crate::process::started_this_boot(started) == Some(false) {
            return false;
        }
        match crate::process::start_key(started) {
            Some(leader) => members.iter().all(|pid| {
                identity(*pid)
                    .and_then(|i| crate::process::start_key(&i.started))
                    // Exited since the listing: no longer a member.
                    .is_none_or(|member| member >= leader)
            }),
            None => false,
        }
    }
    #[cfg(windows)]
    {
        identity(group).is_some_and(|i| Some(i.started.as_str()) == started)
    }
}

/// Routes the proxy can serve, cached between requests.
///
/// The proxy used to re-read `state.json` and re-check every route's process on
/// each request. This keeps the parsed state until the file changes and keeps
/// the liveness answers for a short window, so a request costs one `stat`.
///
/// The cache lock is held only to copy an `Arc`: the `stat`, the file read and
/// the process checks run outside it. One caller refreshes at a time; while it
/// re-checks liveness of an unchanged file, other callers keep the previous
/// answer instead of waiting.
pub fn live_routes() -> Result<std::sync::Arc<State>> {
    use std::sync::{Arc, Mutex, TryLockError};
    use std::time::{Duration, Instant, SystemTime};
    #[derive(PartialEq, Clone)]
    struct Stamp {
        modified: Option<SystemTime>,
        len: u64,
        #[cfg(unix)]
        ino: u64,
    }
    struct Cached {
        path: PathBuf,
        stamp: Option<Stamp>,
        at: Instant,
        /// Every route in the file, for liveness re-checks without a re-read.
        parsed: Arc<State>,
        live: Arc<State>,
    }
    static CACHE: Mutex<Option<Arc<Cached>>> = Mutex::new(None);
    static REFRESH: Mutex<()> = Mutex::new(());
    const LIVENESS_TTL: Duration = Duration::from_millis(750);
    let path = dir().join("state.json");
    let stat_file = || -> Result<Option<Stamp>> {
        match fs::metadata(&path) {
            Ok(m) => Ok(Some(Stamp {
                modified: m.modified().ok(),
                len: m.len(),
                #[cfg(unix)]
                ino: std::os::unix::fs::MetadataExt::ino(&m),
            })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    };
    let stamp = stat_file()?;
    let current = || CACHE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let same_file = |c: &Cached, s: &Option<Stamp>| c.path == path && &c.stamp == s;
    let fresh = |c: &Cached, s: &Option<Stamp>| same_file(c, s) && c.at.elapsed() < LIVENESS_TTL;
    if let Some(c) = current().filter(|c| fresh(c, &stamp)) {
        return Ok(c.live.clone());
    }
    let _refreshing = match REFRESH.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            // Another caller is refreshing. Only a changed file is worth
            // waiting for; slightly old liveness answers are not.
            if let Some(c) = current().filter(|c| same_file(c, &stamp)) {
                return Ok(c.live.clone());
            }
            REFRESH.lock().unwrap_or_else(|e| e.into_inner())
        }
    };
    // Re-stat under the refresh lock so we never pair a stale stamp with a
    // newer state.json read.
    let stamp = stat_file()?;
    let cached = current();
    if let Some(c) = cached.as_ref().filter(|c| fresh(c, &stamp)) {
        return Ok(c.live.clone());
    }
    let parsed = match cached.filter(|c| same_file(c, &stamp)) {
        Some(c) => c.parsed.clone(),
        None => Arc::new(load()?),
    };
    let mut live = (*parsed).clone();
    live.routes.retain(|r| route_alive(&parsed, r));
    let live = Arc::new(live);
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(Cached {
        path,
        stamp,
        at: Instant::now(),
        parsed,
        live: live.clone(),
    }));
    Ok(live)
}

#[cfg(test)]
mod upstream_tests {
    use super::Upstream;
    #[test]
    fn upstream_specs() {
        assert_eq!(
            Upstream::parse("https", false).unwrap(),
            Upstream {
                tls: true,
                authority: None,
                insecure: false
            }
        );
        assert_eq!(
            Upstream::parse("https://api.internal:8443", true).unwrap(),
            Upstream {
                tls: true,
                authority: Some("api.internal:8443".into()),
                insecure: true
            }
        );
        assert_eq!(
            Upstream::parse("http://api.internal", false).unwrap(),
            Upstream {
                tls: false,
                authority: Some("api.internal".into()),
                insecure: false
            }
        );
        for bad in [
            "ftp://x",
            "https://u:p@x",
            "https://x/path",
            "https://x?q=1",
            "https://x#f",
            "tls",
        ] {
            assert!(Upstream::parse(bad, false).is_err(), "{bad}");
        }
        assert!(
            Upstream::parse("http://x", true).is_err(),
            "--insecure needs https"
        );
    }
}

#[cfg(all(test, unix))]
mod home_tests {
    use super::home_with;
    #[test]
    fn missing_or_relative_home_falls_back_to_the_user_database() {
        if std::env::var_os("SUDO_USER").is_some() {
            return; // the sudo caller's home wins over everything below
        }
        let from_passwd = home_with(None).expect("this user has a home in the user database");
        assert!(from_passwd.is_absolute(), "{}", from_passwd.display());
        assert_eq!(home_with(Some("".into())), Some(from_passwd.clone()));
        assert_eq!(home_with(Some(".".into())), Some(from_passwd.clone()));
        assert_eq!(home_with(Some("repo".into())), Some(from_passwd));
        assert_eq!(
            home_with(Some("/somewhere/else".into())),
            Some("/somewhere/else".into())
        );
    }
    #[test]
    fn on_off_values() {
        for v in ["1", "true", "TRUE", "yes", "On", " on "] {
            assert_eq!(super::parse_flag(v), Some(true), "{v}");
        }
        for v in ["0", "false", "No", "off", "OFF"] {
            assert_eq!(super::parse_flag(v), Some(false), "{v}");
        }
        for v in ["", "y", "2", "enabled", "maybe"] {
            assert_eq!(super::parse_flag(v), None, "{v}");
        }
    }
}
