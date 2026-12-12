//! `porch self-update` and the passive "newer release available" notice.
//!
//! Homebrew-managed binaries are upgraded through `brew`. Other installs fetch
//! the latest GitHub Release, verify the platform tarball against the release's
//! `SHA256SUMS`, and atomically replace the running executable (plus
//! `porch-tray`/`porch-login` beside it and, on macOS, the installed
//! `Porch.app`). Nothing here restarts the proxy, apps, or the tray.
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cmp::Ordering,
    collections::BTreeMap,
    ffi::OsStr,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const DEFAULT_REPO: &str = "akshitkrnagpal/porch";
pub const BREW_FORMULA: &str = "akshitkrnagpal/tap/porch";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const CACHE_FILE: &str = "update-check.json";
const DAY: u64 = 24 * 60 * 60;
const RETRY_AFTER_FAILURE: u64 = 60 * 60;
const BACKGROUND_TIMEOUT: Duration = Duration::from_secs(2);
const FINISH_WAIT: Duration = Duration::from_millis(500);
const APP_BUNDLE_ID: &str = "dev.porch.tray";
/// The formula `brew upgrade` installs from (the tap is `BREW_FORMULA`).
const TAP_FORMULA_URL: &str =
    "https://raw.githubusercontent.com/akshitkrnagpal/homebrew-tap/HEAD/Formula/porch.rb";

/// Executable file name on this platform (`porch` or `porch.exe`).
fn exe_name(base: &str) -> String {
    format!("{base}{}", std::env::consts::EXE_SUFFIX)
}

/// Trimmed stdout of a successful `program args` (stdin and stderr closed), if not empty.
fn stdout_of(program: &str, args: &[&str]) -> Option<String> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[derive(clap::Args, Debug, Default, Clone)]
pub struct SelfUpdateArgs {
    /// Only compare versions: exit 0 when up to date, 1 when an update is available, 2 on error.
    #[arg(long)]
    pub check: bool,
    /// With --check: print one JSON object (current, latest, update_available, command).
    #[arg(long, requires = "check")]
    pub json: bool,
    /// Print what would happen without downloading, running brew, or replacing anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Reinstall even when already on the latest release, or when running a source build.
    #[arg(long)]
    pub force: bool,
}

// ---------------------------------------------------------------------------
// Versions and assets

/// A semantic version. Build metadata (`+...`) is kept in the text, which
/// names release assets, but ignored when comparing, as semver requires.
#[derive(Debug, Clone)]
pub struct Version {
    core: [u64; 3],
    pre: Vec<String>,
    text: String,
}

fn is_identifier(part: &str) -> bool {
    !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

impl Version {
    pub fn parse(raw: &str) -> Option<Self> {
        let text = raw.trim().trim_start_matches('v');
        let (rest, build) = text
            .split_once('+')
            .map_or((text, None), |(r, b)| (r, Some(b)));
        if build.is_some_and(|b| !b.split('.').all(is_identifier)) {
            return None;
        }
        let (core, pre) = rest
            .split_once('-')
            .map_or((rest, None), |(c, p)| (c, Some(p)));
        let pre = match pre {
            Some(pre) if !pre.split('.').all(is_identifier) => return None,
            Some(pre) => pre.split('.').map(str::to_owned).collect(),
            None => Vec::new(),
        };
        // Digits only: `u64::from_str` would also take a leading `+`.
        let mut parts = core.split('.').map(|p| {
            p.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| p.parse::<u64>().ok())
                .flatten()
        });
        let core = [parts.next()??, parts.next()??, parts.next()??];
        parts.next().is_none().then(|| Self {
            core,
            pre,
            text: text.to_owned(),
        })
    }
}

/// Semver precedence of two dot-separated pre-release identifiers: numeric
/// ones compare as numbers and sort before alphanumeric ones.
fn compare_identifier(a: &str, b: &str) -> Ordering {
    let number = |s: &str| {
        s.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| s.parse::<u128>().ok())
            .flatten()
    };
    match (number(a), number(b)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Version {}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        // A release sorts after its pre-releases.
        self.core
            .cmp(&other.core)
            .then(self.pre.is_empty().cmp(&other.pre.is_empty()))
            .then_with(|| {
                let pairs = self.pre.iter().zip(&other.pre);
                pairs
                    .map(|(a, b)| compare_identifier(a, b))
                    .find(|order| order.is_ne())
                    .unwrap_or_else(|| self.pre.len().cmp(&other.pre.len()))
            })
    }
}

fn current_version() -> Version {
    Version::parse(CURRENT_VERSION).expect("Cargo package version is semver")
}

/// The release target triple of this build, when Porch publishes one.
pub fn current_target() -> Option<&'static str> {
    Some(match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "x86_64") if cfg!(target_env = "gnu") => "x86_64-unknown-linux-gnu",
        ("linux", "x86_64") if cfg!(target_env = "musl") => "x86_64-unknown-linux-musl",
        // Only a static build is published for ARM64 Linux.
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("windows", "x86_64") if cfg!(target_env = "msvc") => "x86_64-pc-windows-msvc",
        _ => return None,
    })
}

pub fn asset_name(version: &Version, target: &str) -> String {
    format!("porch-{version}-{target}.tar.gz")
}

/// `latest.json`, the release manifest: the newest version and the SHA-256
/// of every file it publishes. The release workflow signs it with minisign.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Manifest {
    pub version: String,
    /// File name to lowercase hex SHA-256.
    pub files: BTreeMap<String, String>,
}

/// A release named by a manifest whose signature verified.
#[derive(Debug, Clone)]
pub struct Release {
    pub version: Version,
    files: BTreeMap<String, String>,
}

impl Release {
    pub fn from_manifest(manifest: Manifest) -> Result<Release> {
        let version = Version::parse(&manifest.version)
            .with_context(|| format!("latest.json names version {:?}", manifest.version))?;
        for (name, digest) in &manifest.files {
            let plain = !name.is_empty()
                && !name.starts_with('.')
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'));
            if !plain {
                bail!("latest.json lists a file named {name:?}");
            }
            let hex = digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            if !hex {
                bail!("latest.json has a malformed SHA-256 for {name}");
            }
        }
        Ok(Release {
            version,
            files: manifest.files,
        })
    }

    /// The release's tag, `v<version>`.
    pub fn tag(&self) -> String {
        format!("v{}", self.version)
    }

    /// The archive for `target`.
    pub fn archive(&self, target: &str) -> Result<String> {
        let name = asset_name(&self.version, target);
        if self.files.contains_key(&name) {
            return Ok(name);
        }
        let available = match self.files.is_empty() {
            true => "none".to_owned(),
            false => self.files.keys().cloned().collect::<Vec<_>>().join(", "),
        };
        bail!(
            "release {} has no {name} (available: {available})",
            self.tag()
        )
    }
}

// ---------------------------------------------------------------------------
// Checksums

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn verify_checksum(bytes: &[u8], name: &str, sums: &BTreeMap<String, String>) -> Result<()> {
    let expected = sums
        .get(name)
        .with_context(|| format!("latest.json has no entry for {name}"))?;
    let actual = sha256_hex(bytes);
    if &actual != expected {
        bail!("checksum mismatch for {name}: expected {expected}, got {actual}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Release client

/// Where releases are published. `latest/download/<file>` serves the newest
/// release's files and `download/<tag>/<file>` a given release's, from
/// GitHub's download servers: no API call, no token and no rate limit.
const DEFAULT_RELEASES: &str = "https://github.com/akshitkrnagpal/porch/releases";
const MANIFEST: &str = "latest.json";
/// Minisign public keys (Ed25519) that may sign `latest.json`: the release
/// workflow's key, then a spare kept offline to replace it. The release
/// workflow checks its signature with the first (`UPDATE_KEY` there).
pub const UPDATE_KEYS: [&str; 2] = [
    "RWQ9UfPSz4yDD3vevUYJuYLQw0EDitrcWcK35+5oJPqUv07RYDxFd8lE",
    "RWS/faDo025phXCMd22/04Gduxu4t5cDAfUz5yfcKcZjNw6Rt0kKLZZt",
];
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_DOWNLOAD_BYTES: usize = 128 * 1024 * 1024;

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Check a `.minisig` `signature` over `manifest` against `keys`.
fn verify_signature(
    manifest: &[u8],
    signature: &[u8],
    keys: &[minisign_verify::PublicKey],
) -> Result<()> {
    let signature = std::str::from_utf8(signature)
        .ok()
        .and_then(|text| minisign_verify::Signature::decode(text).ok())
        .context("latest.json.minisig is not a minisign signature")?;
    let results: Vec<_> = keys
        .iter()
        .map(|key| key.verify(manifest, &signature, false))
        .collect();
    if results.iter().any(Result::is_ok) {
        return Ok(());
    }
    let known_key = results
        .iter()
        .any(|result| !matches!(result, Err(minisign_verify::Error::UnexpectedKeyId)));
    match known_key {
        // Two separate downloads: a release published in between pairs the
        // new manifest with the old signature (or the reverse).
        true => bail!(
            "latest.json does not match its signature; not updating (if a release was just published, try again)"
        ),
        false => bail!("latest.json is not signed with Porch's release key; not updating"),
    }
}

/// Reads releases: the signed manifest, then the files it lists.
pub struct Releases {
    client: reqwest::Client,
    /// `https://github.com/<owner>/<repo>/releases`, or `PORCH_UPDATE_URL`.
    base: String,
    keys: Vec<minisign_verify::PublicKey>,
}

impl Releases {
    /// `base` must be `https://`, or `http://` on a loopback address.
    pub fn new(base: &str, keys: &[&str], timeout: Duration) -> Result<Releases> {
        let base = base.trim_end_matches('/').to_owned();
        let parsed =
            url::Url::parse(&base).with_context(|| format!("update URL {base:?} is not a URL"))?;
        let loopback_http = parsed.scheme() == "http" && is_loopback(&parsed);
        if parsed.scheme() != "https" && !loopback_http {
            bail!("update URL {base:?} must use https://");
        }
        let keys = keys
            .iter()
            .map(|key| {
                minisign_verify::PublicKey::from_base64(key)
                    .map_err(|error| anyhow!("update key {key:?} is invalid: {error}"))
            })
            .collect::<Result<_>>()?;
        let client = reqwest::Client::builder()
            .user_agent(format!("porch/{CURRENT_VERSION}"))
            .https_only(!loopback_http)
            .connect_timeout(timeout.min(Duration::from_secs(10)))
            .timeout(timeout)
            .build()?;
        Ok(Releases { client, base, keys })
    }

    /// Porch's releases, or the mirror in `PORCH_UPDATE_URL`. Either way the
    /// manifest must be signed with one of [`UPDATE_KEYS`].
    pub fn from_env(timeout: Duration) -> Result<Releases> {
        let base = env_nonempty("PORCH_UPDATE_URL").unwrap_or_else(|| DEFAULT_RELEASES.to_owned());
        Releases::new(&base, &UPDATE_KEYS, timeout)
    }

    /// GET `url`, refusing a body over `limit` bytes.
    async fn fetch(&self, url: &str, limit: usize) -> Result<Vec<u8>> {
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .with_context(|| format!("cannot reach {url}"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("{url} returned {status}");
        }
        let too_big = || anyhow!("{url} exceeds the maximum size ({limit} bytes)");
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(too_big());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .with_context(|| format!("cannot read {url}"))?
        {
            if body.len().saturating_add(chunk.len()) > limit {
                return Err(too_big());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// The newest release, from a `latest.json` whose signature verified.
    pub async fn latest(&self) -> Result<Release> {
        let url = format!("{}/latest/download/{MANIFEST}", self.base);
        let manifest = self.fetch(&url, MAX_MANIFEST_BYTES).await?;
        let signature = self
            .fetch(&format!("{url}.minisig"), MAX_MANIFEST_BYTES)
            .await?;
        verify_signature(&manifest, &signature, &self.keys)?;
        let manifest: Manifest =
            serde_json::from_slice(&manifest).context("latest.json is not a release manifest")?;
        Release::from_manifest(manifest)
    }

    /// Download `name` from `release` and check it against the manifest.
    pub async fn download(&self, release: &Release, name: &str) -> Result<Vec<u8>> {
        let url = format!("{}/download/{}/{name}", self.base, release.tag());
        let bytes = self
            .fetch(&url, MAX_DOWNLOAD_BYTES)
            .await
            .with_context(|| format!("cannot download {name}"))?;
        verify_checksum(&bytes, name, &release.files)?;
        Ok(bytes)
    }

    /// Whether this client looks at Porch's own releases, which the tap follows.
    fn is_default(&self) -> bool {
        self.base == DEFAULT_RELEASES
    }

    /// The newest version a Homebrew install can upgrade to: the tap
    /// formula's version, or the latest release when `PORCH_UPDATE_URL`
    /// points elsewhere.
    pub async fn latest_for_homebrew(&self) -> Result<Version> {
        if !self.is_default() {
            return Ok(self.latest().await?.version);
        }
        let response = self
            .client
            .get(TAP_FORMULA_URL)
            .send()
            .await
            .with_context(|| format!("cannot reach {TAP_FORMULA_URL}"))?;
        if !response.status().is_success() {
            bail!("{TAP_FORMULA_URL} returned {}", response.status());
        }
        parse_formula_version(&response.text().await?)
            .with_context(|| format!("{TAP_FORMULA_URL} has no version"))
    }

    /// The latest version this install can move to.
    async fn latest_version(&self, homebrew: bool) -> Result<Version> {
        match homebrew {
            true => self.latest_for_homebrew().await,
            false => Ok(self.latest().await?.version),
        }
    }
}

// ---------------------------------------------------------------------------
// Install locations

/// Whether two adjacent components of `path` satisfy `pair`.
fn has_pair(path: &Path, pair: impl Fn(&OsStr, &OsStr) -> bool) -> bool {
    let parts: Vec<_> = path.components().map(|c| c.as_os_str()).collect();
    parts.windows(2).any(|w| pair(w[0], w[1]))
}

/// True when `exe` (already canonicalized) lives in a Homebrew Cellar.
pub fn is_homebrew_path(exe: &Path, prefixes: &[PathBuf]) -> bool {
    prefixes.iter().any(|p| exe.starts_with(p.join("Cellar")))
        // Custom prefixes: <prefix>/Cellar/porch/<version>/bin/porch.
        || has_pair(exe, |a, b| a == "Cellar" && b == "porch")
}

fn homebrew_prefixes() -> Vec<PathBuf> {
    let mut prefixes: Vec<PathBuf> = env_nonempty("HOMEBREW_PREFIX")
        .map(PathBuf::from)
        .into_iter()
        .collect();
    let cellar = env_nonempty("HOMEBREW_CELLAR");
    prefixes.extend(cellar.and_then(|c| Path::new(&c).parent().map(Path::to_owned)));
    prefixes.extend(stdout_of("brew", &["--prefix"]).map(PathBuf::from));
    prefixes
        .extend(["/opt/homebrew", "/usr/local", "/home/linuxbrew/.linuxbrew"].map(PathBuf::from));
    prefixes
}

/// A binary inside a Cargo `target/` directory is a source build.
pub fn is_source_build(exe: &Path) -> bool {
    has_pair(exe, |a, b| {
        a == "target" && (b == "debug" || b == "release" || b.to_string_lossy().contains('-'))
    })
}

fn current_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot locate the running porch executable")?;
    Ok(fs::canonicalize(&exe).unwrap_or(exe))
}

/// Where scripts/install.py puts the app: `~/Applications/Porch.app`
/// (`PORCH_APP_DIR` overrides the directory).
fn installed_app() -> Option<PathBuf> {
    let dir = env_nonempty("PORCH_APP_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Applications")))?;
    let app = dir.join("Porch.app");
    is_porch_app(&app).then_some(app)
}

fn is_porch_app(app: &Path) -> bool {
    fs::read_to_string(app.join("Contents/Info.plist"))
        .is_ok_and(|plist| plist.contains(&format!("<string>{APP_BUNDLE_ID}</string>")))
}

fn refuse_unrelated_app(app: &Path) -> Result<()> {
    if app.exists() && !is_porch_app(app) {
        bail!("refusing to replace unrelated app at {}", app.display());
    }
    Ok(())
}

fn parent_dir(path: &Path) -> Result<&Path> {
    path.parent()
        .with_context(|| format!("{} has no parent directory", path.display()))
}

// ---------------------------------------------------------------------------
// Atomic replacement

struct TempDir(PathBuf);

impl TempDir {
    fn new(parent: &Path, label: &str) -> Result<TempDir> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let path = parent.join(format!(".porch-{label}-{}-{nanos}", std::process::id()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        Ok(TempDir(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(handle) = fs::File::open(dir) {
        let _ = handle.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn backup_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    dest.with_file_name(name)
}

/// Copies of `dest` moved aside by earlier updates on Windows: `NAME.old`
/// and `NAME.<pid>.old`. Each is deleted once the process running it exits.
#[cfg_attr(not(windows), allow(dead_code))]
fn stale_asides(dest: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (dest.parent(), dest.file_name().and_then(|n| n.to_str())) else {
        return Vec::new();
    };
    let is_aside = |file: &str| {
        let Some(middle) = file
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('.')?.strip_suffix("old"))
        else {
            return false;
        };
        middle.is_empty()
            || middle
                .strip_suffix('.')
                .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_str().is_some_and(is_aside))
        .map(|entry| entry.path())
        .collect()
}

/// Replace `dest` with `source`: copy to a temp file beside `dest`, fsync,
/// keep `dest.old` as a backup, rename into place, then run `verify`. On
/// failure the backup is restored; on success it is removed. A process that
/// still has the old executable open keeps running from the old inode.
pub fn replace_executable(
    source: &Path,
    dest: &Path,
    verify: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    let dir = parent_dir(dest)?;
    let name = dest.file_name().unwrap_or_default().to_string_lossy();
    let staging = dir.join(format!(".{name}.update-{}", std::process::id()));
    let backup = backup_path(dest);
    let _ = fs::remove_file(&staging);
    let result = (|| -> Result<()> {
        {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            let mut open_src = fs::OpenOptions::new();
            open_src.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o755);
                open_src.custom_flags(libc::O_NOFOLLOW);
            }
            let mut output = options.open(&staging).with_context(|| {
                format!(
                    "cannot write in {} (reinstall with sufficient permissions)",
                    dir.display()
                )
            })?;
            let mut input = open_src.open(source)?;
            std::io::copy(&mut input, &mut output)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                output.set_permissions(fs::Permissions::from_mode(0o755))?;
            }
            output.sync_all()?;
        }
        let had_original = dest.exists();
        #[cfg(unix)]
        if had_original {
            let _ = fs::remove_file(&backup);
            if fs::hard_link(dest, &backup).is_err() {
                fs::copy(dest, &backup)
                    .with_context(|| format!("cannot back up {}", dest.display()))?;
            }
        }
        // A running executable cannot be replaced or deleted on Windows, but it
        // can be renamed. Move it aside; a backup from an earlier update that is
        // still running keeps its name and this one gets a unique one.
        #[cfg(windows)]
        let backup = if had_original {
            for stale in stale_asides(dest) {
                let _ = fs::remove_file(stale); // fails while that copy still runs
            }
            let aside = if backup.exists() {
                dest.with_file_name(format!("{name}.{}.old", std::process::id()))
            } else {
                backup
            };
            fs::rename(dest, &aside)
                .with_context(|| format!("cannot move {} aside", dest.display()))?;
            aside
        } else {
            backup
        };
        if let Err(error) = fs::rename(&staging, dest) {
            #[cfg(windows)]
            if had_original {
                let _ = fs::rename(&backup, dest);
            }
            return Err(error).with_context(|| format!("cannot replace {}", dest.display()));
        }
        sync_dir(dir);
        if let Err(error) = verify(dest) {
            if had_original {
                fs::rename(&backup, dest).with_context(|| {
                    format!(
                        "verification failed ({error:#}) and restoring {} also failed",
                        backup.display()
                    )
                })?;
                sync_dir(dir);
            }
            return Err(error.context(format!("new {} failed verification", dest.display())));
        }
        let _ = fs::remove_file(&backup);
        sync_dir(dir);
        Ok(())
    })();
    let _ = fs::remove_file(&staging);
    result
}

fn copy_dir(source: &Path, dest: &Path) -> Result<()> {
    fs::create_dir(dest)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = dest.join(entry.file_name());
        if kind.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else if kind.is_symlink() {
            let link = fs::read_link(entry.path())?;
            if link.is_absolute()
                || link
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                bail!(
                    "refusing unsafe symlink {} -> {} in release archive",
                    entry.path().display(),
                    link.display()
                );
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(link, &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Replace an installed Porch.app bundle with `source`, staged beside it.
/// Refuses to replace a bundle that is not Porch's.
pub fn replace_app(source: &Path, dest: &Path) -> Result<()> {
    refuse_unrelated_app(dest)?;
    let parent = parent_dir(dest)?;
    let staging = TempDir::new(parent, "app-update")?;
    let staged = staging.0.join("Porch.app");
    copy_dir(source, &staged).context("cannot stage the new Porch.app")?;
    let backup = staging.0.join("Porch.app.old");
    let had_original = dest.exists();
    if had_original {
        fs::rename(dest, &backup)?;
    }
    if let Err(error) = fs::rename(&staged, dest) {
        if had_original {
            if let Err(restore_err) = fs::rename(&backup, dest) {
                let backup_path = backup.display().to_string();
                // Keep the staging directory so the user's previous Porch.app
                // backup is not deleted on drop.
                std::mem::forget(staging);
                return Err(error).with_context(|| {
                    format!(
                        "cannot replace {} (and restoring backup failed: {restore_err}; previous app preserved at {backup_path})",
                        dest.display()
                    )
                });
            }
        }
        return Err(error).with_context(|| format!("cannot replace {}", dest.display()));
    }
    sync_dir(parent);
    Ok(())
}

fn version_check(expected: Version) -> impl FnOnce(&Path) -> Result<()> {
    move |binary| {
        let output = Command::new(binary)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("cannot run {}", binary.display()))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() || !stdout.split_whitespace().any(|w| w == expected.text) {
            bail!(
                "`{} --version` printed {:?}",
                binary.display(),
                stdout.trim()
            );
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Self-update

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    UpToDate(String),
    Planned(String),
    Updated(String),
}

/// The release target to update to. On x86_64 Linux the default install is
/// the static CLI-only build; if a tray sits beside it (an earlier
/// `PORCH_TRAY=1` install, since overwritten by a default one), use the
/// glibc build that ships the tray, so the tray is updated too.
pub fn update_target<'a>(target: &'a str, exe_dir: &Path) -> &'a str {
    if target == "x86_64-unknown-linux-musl" && exe_dir.join("porch-tray").is_file() {
        "x86_64-unknown-linux-gnu"
    } else {
        target
    }
}

/// Download, verify, and install the latest release over `exe` (and its
/// companions beside it) and `app` when given. Testable with temp paths.
///
/// `porch` itself is replaced last: its version is what the next
/// `self-update` compares, so if anything fails earlier, rerunning the
/// update installs everything again rather than reporting "up to date".
pub async fn perform(
    releases: &Releases,
    target: &str,
    exe: &Path,
    app: Option<&Path>,
    args: &SelfUpdateArgs,
    out: &mut dyn Write,
) -> Result<Outcome> {
    let release = releases.latest().await?;
    let latest = release.version.clone();
    let current = current_version();
    if latest <= current && !args.force {
        writeln!(out, "porch {current} is up to date.")?;
        return Ok(Outcome::UpToDate(latest.text));
    }
    if latest < current {
        if !is_source_build(exe) {
            bail!(
                "porch {current} is newer than the latest release ({latest}); --force does not downgrade.\n\
                 To install {latest} anyway, rerun the install script with PORCH_VERSION={latest}."
            );
        }
        writeln!(
            out,
            "Replacing source build {current} with the latest release, {latest} (older)."
        )?;
    } else if latest == current {
        writeln!(out, "Reinstalling porch {latest} (--force).")?;
    }
    let asset = release.archive(target)?;
    // Refuse before anything is replaced, not halfway through.
    app.map(refuse_unrelated_app).transpose()?;
    if args.dry_run {
        writeln!(out, "Would download {asset} from {}", releases.base)?;
        writeln!(out, "Would verify it against the signed {MANIFEST}")?;
        for path in std::iter::once(exe).chain(app) {
            writeln!(out, "Would replace {}", path.display())?;
        }
        return Ok(Outcome::Planned(latest.text));
    }
    writeln!(out, "Downloading {asset} ...")?;
    let archive = releases.download(&release, &asset).await?;
    writeln!(
        out,
        "Verified SHA-256 {} against the signed {MANIFEST}",
        sha256_hex(&archive)
    )?;

    let exe_dir = parent_dir(exe)?;
    let work = TempDir::new(&std::env::temp_dir(), "update")?;
    let tarball = work.0.join(&asset);
    fs::write(&tarball, &archive)?;
    #[cfg(windows)]
    let tar_bin = Some(
        std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32")
            .join("tar.exe"),
    )
    .filter(|sys| sys.is_file())
    .unwrap_or_else(|| PathBuf::from("tar"));
    #[cfg(not(windows))]
    let tar_bin = PathBuf::from("tar");
    let status = Command::new(&tar_bin)
        .arg("-xzf")
        .arg(&tarball)
        .arg("-C")
        .arg(&work.0)
        .stdin(Stdio::null())
        .status()
        .context("cannot run tar to extract the release")?;
    if !status.success() {
        bail!("tar could not extract {asset}");
    }
    let package = work.0.join(asset.trim_end_matches(".tar.gz"));
    let new_porch = package.join(exe_name("porch"));
    if !new_porch.is_file() {
        bail!("{asset} does not contain porch");
    }
    // porch-login is a script everywhere; the tray is an executable.
    for companion in [exe_name("porch-tray"), "porch-login".to_owned()] {
        let (source, dest) = (package.join(&companion), exe_dir.join(&companion));
        if !dest.is_file() {
            continue;
        }
        if source.is_file() {
            replace_executable(&source, &dest, |_| Ok(()))?;
            writeln!(out, "Updated {}", dest.display())?;
        } else {
            writeln!(
                out,
                "Note: {} is left at its old version: the {target} release has no {companion}.\n\
                 Delete it if you no longer use it, or reinstall a build that includes it.",
                dest.display()
            )?;
        }
    }
    if let Some(app) = app {
        let source = package.join("Porch.app");
        if source.is_dir() {
            replace_app(&source, app)?;
            let app = app.display();
            writeln!(out, "Updated {app} (quit and reopen Porch to use it)")?;
        }
    }
    replace_executable(&new_porch, exe, version_check(latest.clone()))?;
    writeln!(out, "Updated {} to {latest}", exe.display())?;
    Ok(Outcome::Updated(latest.text))
}

fn proxy_running() -> Option<u32> {
    let dir = crate::state::dir();
    if dir.as_os_str().is_empty() {
        return None; // No home directory: never read a path relative to the cwd.
    }
    let identity: crate::state::ProcessIdentity =
        serde_json::from_slice(&fs::read(dir.join("proxy.identity")).ok()?).ok()?;
    crate::state::matches(&identity).then_some(identity.pid)
}

/// The version the Homebrew tap's formula installs. Releases reach the tap
/// a few minutes after GitHub (or later, if the tap update is skipped), and
/// `brew upgrade` can't install a release the tap doesn't have yet.
pub fn parse_formula_version(formula: &str) -> Option<Version> {
    formula.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("version ")?;
        Version::parse(rest.trim().trim_matches('"'))
    })
}

fn is_homebrew_install() -> bool {
    // Matching `Cellar/porch` in the resolved path needs no `brew` process.
    current_exe().is_ok_and(|exe| is_homebrew_path(&exe, &[]))
}

async fn check(releases: &Releases, json: bool) -> Result<i32> {
    let homebrew = is_homebrew_install();
    let latest = releases.latest_version(homebrew).await?;
    let current = current_version();
    remember(&latest);
    if json {
        let available = latest > current;
        println!(
            "{}",
            serde_json::json!({
                "current": current.to_string(),
                "latest": latest.to_string(),
                "update_available": available,
                "command": upgrade_command(homebrew),
            })
        );
        return Ok(i32::from(available));
    }
    if latest <= current {
        println!("porch {current} is up to date (latest release {latest}).");
        return Ok(0);
    }
    let how = upgrade_command(homebrew);
    println!("porch {current} (current)\nporch {latest} (latest)\nUpdate available: run {how}");
    Ok(1)
}

pub async fn run(args: SelfUpdateArgs) -> Result<i32> {
    if args.check {
        let releases = Releases::from_env(Duration::from_secs(30))?;
        return Ok(check(&releases, args.json).await.unwrap_or_else(|error| {
            eprintln!("porch: {error:#}");
            2
        }));
    }
    let exe = current_exe()?;
    if is_homebrew_path(&exe, &homebrew_prefixes()) {
        println!("porch is managed by Homebrew; running: brew upgrade {BREW_FORMULA}");
        if args.force {
            println!(
                "(--force has no effect on a Homebrew install; to reinstall, run: brew reinstall {BREW_FORMULA})"
            );
        }
        if args.dry_run {
            return Ok(0);
        }
        let status = Command::new("brew")
            .args(["upgrade", BREW_FORMULA])
            .status()
            .context("cannot run brew")?;
        if status.success() {
            note_proxy_restart();
        }
        return Ok(status.code().unwrap_or(1));
    }
    if is_source_build(&exe) && !args.force {
        bail!(
            "{} looks like a source build; rebuild it with cargo, or pass --force to replace it with a release",
            exe.display()
        );
    }
    let target = current_target().context("no prebuilt Porch release exists for this platform")?;
    let target = exe
        .parent()
        .map_or(target, |dir| update_target(target, dir));
    let releases = Releases::from_env(Duration::from_secs(300))?;
    let app = cfg!(target_os = "macos").then(installed_app).flatten();
    let mut stdout = std::io::stdout();
    let outcome = perform(&releases, target, &exe, app.as_deref(), &args, &mut stdout).await?;
    if let Outcome::Updated(version) = outcome {
        if let Some(version) = Version::parse(&version) {
            remember(&version);
        }
        note_proxy_restart();
    }
    Ok(0)
}

fn note_proxy_restart() {
    if let Some(pid) = proxy_running() {
        println!(
            "The running Porch proxy (pid {pid}) is still the previous version; it will be restarted on next use."
        );
    }
}

// ---------------------------------------------------------------------------
// Passive update notice

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoticeCache {
    /// Last successful check (unix seconds).
    pub checked_at: u64,
    /// Last attempted check, successful or not.
    pub attempted_at: u64,
    pub latest: Option<String>,
    /// Last time the notice line was printed.
    pub notified_at: u64,
}

impl NoticeCache {
    /// A network check is due at most once per day, and at most hourly after failures.
    pub fn check_due(&self, now: u64) -> bool {
        now.saturating_sub(self.checked_at) >= DAY
            && now.saturating_sub(self.attempted_at) >= RETRY_AFTER_FAILURE
    }

    /// The newer release to announce now, if one is known and no notice was
    /// shown today.
    pub fn notice_due(&self, current: &str, now: u64) -> Option<String> {
        let latest = Version::parse(self.latest.as_deref()?)?;
        let current = Version::parse(current)?;
        (latest > current && now.saturating_sub(self.notified_at) >= DAY).then_some(latest.text)
    }
}

fn upgrade_command(homebrew: bool) -> String {
    match homebrew {
        true => format!("brew upgrade {BREW_FORMULA}"),
        false => "porch self-update".to_owned(),
    }
}

pub fn notice_message(latest: &str, homebrew: bool) -> String {
    format!(
        "porch {latest} is available — run {}",
        upgrade_command(homebrew)
    )
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_cache(path: &Path) -> NoticeCache {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// An existing state directory that is not a symlink. The passive notice
/// only writes into one: creating it is `state`'s job, which also sets its
/// permissions and ownership.
fn usable_state_dir(dir: &Path) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
}

/// Best-effort cache write for the passive notice; never creates the state
/// directory.
fn write_cache(path: &Path, cache: &NoticeCache) {
    let Some(dir) = path.parent().filter(|dir| usable_state_dir(dir)) else {
        return;
    };
    let temporary = dir.join(format!(
        "{CACHE_FILE}.{}.{}.tmp",
        std::process::id(),
        crate::state::next_tmp_id()
    ));
    let written = serde_json::to_vec(cache).ok().and_then(|bytes| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        options.open(&temporary).ok()?.write_all(&bytes).ok()?;
        fs::rename(&temporary, path).ok()
    });
    if written.is_none() {
        let _ = fs::remove_file(&temporary);
    }
}

fn cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join(CACHE_FILE)
}

/// Record a freshly observed latest version (after `--check` or an update),
/// through `state`, which prepares the directory (and under sudo, gives it
/// and the file to the invoking user).
fn remember(latest: &Version) {
    let dir = crate::state::dir();
    if dir.as_os_str().is_empty() {
        return; // No home directory: nowhere to record it.
    }
    let mut cache = read_cache(&cache_path(&dir));
    cache.latest = Some(latest.text.clone());
    cache.checked_at = now();
    cache.attempted_at = cache.checked_at;
    if let Ok(bytes) = serde_json::to_vec(&cache) {
        let _ = crate::state::atomic_write(CACHE_FILE, &bytes);
    }
}

fn truthy(key: &str) -> bool {
    env_nonempty(key).is_some_and(|v| !matches!(v.as_str(), "0" | "false" | "no" | "off"))
}

/// Whether this invocation may show a passive notice at all.
pub fn notice_allowed(args: &[String], stderr_tty: bool) -> bool {
    if !stderr_tty || truthy("PORCH_NO_UPDATE_CHECK") || truthy("CI") {
        return false;
    }
    // `--json` after `--` belongs to a child command, not to porch.
    !own_args(args).any(|a| a == "--json")
        && first_command(args).is_none_or(|c| !QUIET.contains(&c))
}

/// Commands that speak protocols or are long-lived background helpers.
const QUIET: [&str; 4] = ["self-update", "mcp", "tray", "help"];

/// Porch's own arguments: those before a `--`.
fn own_args(args: &[String]) -> impl Iterator<Item = &String> {
    args.iter().take_while(|a| *a != "--")
}

fn first_command(args: &[String]) -> Option<&str> {
    let mut iter = own_args(args);
    while let Some(arg) = iter.next() {
        if arg == "--state-dir" {
            iter.next();
        } else if !arg.starts_with('-') {
            return Some(arg);
        }
    }
    None
}

fn state_dir_from(args: &[String]) -> PathBuf {
    let mut iter = own_args(args);
    while let Some(arg) = iter.next() {
        if arg == "--state-dir" {
            if let Some(dir) = iter.next() {
                return PathBuf::from(dir);
            }
        } else if let Some(dir) = arg.strip_prefix("--state-dir=") {
            return PathBuf::from(dir);
        }
    }
    crate::state::dir()
}

type Pending = std::thread::JoinHandle<Option<String>>;

/// Passive notice handle: created before the command runs, finished after.
pub struct Notice {
    path: PathBuf,
    cache: NoticeCache,
    pending: Option<Pending>,
}

impl Notice {
    /// Start a background check if one is due. Never blocks on the network.
    pub fn start(args: &[String]) -> Option<Notice> {
        use std::io::IsTerminal;
        if !notice_allowed(args, std::io::stderr().is_terminal()) {
            return None;
        }
        #[cfg(unix)]
        if unsafe { libc::geteuid() } == 0 {
            return None; // Never create root-owned files in a user's state dir.
        }
        let path = cache_path(&state_dir_from(args));
        if !path.parent().is_some_and(usable_state_dir) {
            // No state yet (or a symlink, which `state` refuses): nothing to
            // cache into. The first command that needs state creates it.
            return None;
        }
        let mut cache = read_cache(&path);
        let now = now();
        let mut pending = None;
        if cache.check_due(now) {
            cache.attempted_at = now;
            write_cache(&path, &cache);
            let cache_file = path.clone();
            // Everything slow happens on this thread, including building the
            // HTTP client (which loads the OS trust store). It records its
            // answer itself, so a check that outlasts `finish` still counts
            // when the command runs long enough.
            pending = std::thread::Builder::new()
                .name("porch-update-check".into())
                .spawn(move || {
                    let releases = Releases::from_env(BACKGROUND_TIMEOUT).ok()?;
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .ok()?;
                    let homebrew = is_homebrew_install();
                    // The timer must be created inside the runtime.
                    let check = releases.latest_version(homebrew);
                    let latest = runtime
                        .block_on(async { tokio::time::timeout(BACKGROUND_TIMEOUT, check).await })
                        .ok()?
                        .ok()?;
                    // Re-read: a concurrent porch may have written in the meantime.
                    let mut cache = read_cache(&cache_file);
                    cache.latest = Some(latest.text.clone());
                    cache.checked_at = self::now();
                    write_cache(&cache_file, &cache);
                    Some(latest.text)
                })
                .ok();
        }
        Some(Notice {
            path,
            cache,
            pending,
        })
    }

    /// Collect a finished background check (waiting briefly) and print the
    /// dim notice line to stderr if one is due.
    pub fn finish(mut self) {
        if let Some(handle) = self.pending.take() {
            let deadline = std::time::Instant::now() + FINISH_WAIT;
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if handle.is_finished() {
                if let Ok(Some(latest)) = handle.join() {
                    self.cache.latest = Some(latest);
                }
            }
        }
        let now = now();
        if let Some(latest) = self.cache.notice_due(CURRENT_VERSION, now) {
            let message = notice_message(&latest, is_homebrew_install());
            if std::env::var_os("NO_COLOR").is_some() {
                eprintln!("{message}");
            } else {
                eprintln!("\x1b[2m{message}\x1b[0m");
            }
            let mut cache = read_cache(&self.path);
            cache.notified_at = now;
            write_cache(&self.path, &cache);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(label: &str) -> TempDir {
        TempDir::new(&std::env::temp_dir(), label).unwrap()
    }

    #[cfg(unix)]
    fn reads(path: &Path, needle: &str) -> bool {
        fs::read_to_string(path).unwrap().contains(needle)
    }

    #[test]
    fn versions_order_semantically() {
        let v = |s| Version::parse(s).unwrap();
        assert!(v("v0.10.0") > v("0.9.9"));
        assert!(v("1.0.0") > v("1.0.0-rc.1"));
        assert!(v("1.0.0-rc.2") > v("1.0.0-rc.1"));
        assert_eq!(v("v0.3.1").to_string(), "0.3.1");
        assert!(Version::parse(CURRENT_VERSION).is_some());
        // Numeric pre-release identifiers compare as numbers (semver 11.4).
        assert!(v("1.0.0-rc.10") > v("1.0.0-rc.2"));
        assert!(v("1.0.0-alpha") < v("1.0.0-alpha.1"));
        assert!(v("1.0.0-alpha.1") < v("1.0.0-alpha.beta"));
        assert!(v("1.0.0-beta.11") < v("1.0.0-rc.1"));
        assert!(v("1.0.0-1") < v("1.0.0-alpha"));
        // Build metadata parses, is kept in the text, and doesn't affect order.
        assert_eq!(v("1.0.0+build-1").to_string(), "1.0.0+build-1");
        assert_eq!(v("1.0.0+build-1"), v("1.0.0"));
        assert!(v("1.0.0-rc.1+b.2") < v("1.0.0"));
        for bad in [
            "1.2",
            "1.2.3.4",
            "latest",
            "1.0.0-",
            "1.0.0+",
            "1.0.0-rc..1",
            "1.0.0-r!c",
            "1.+0.0",
            "01.x.0",
            "1.0.0 rc",
        ] {
            assert!(Version::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn update_keys_parse_and_match_the_release_workflow() {
        let releases = |base: &str| Releases::new(base, &UPDATE_KEYS, Duration::from_secs(1));
        assert!(releases(DEFAULT_RELEASES).unwrap().is_default());
        assert!(!releases("http://127.0.0.1:9/").unwrap().is_default());
        for bad in ["http://mirror.example", "ftp://mirror.example", "not a url"] {
            assert!(releases(bad).is_err(), "{bad}");
        }
        let bad_key = Releases::new(DEFAULT_RELEASES, &["nope"], Duration::from_secs(1));
        assert!(bad_key.is_err());
        // The workflow checks each release's signature with the first key.
        let workflow = include_str!("../.github/workflows/release.yml");
        let line = format!("UPDATE_KEY: {}", UPDATE_KEYS[0]);
        assert!(workflow.contains(&line), "release.yml must set {line}");
    }

    #[test]
    fn homebrew_formula_version_is_read_from_the_tap() {
        let formula = "class Porch < Formula\n  desc \"x\"\n  version \"0.5.2\"\nend\n";
        assert_eq!(parse_formula_version(formula).unwrap().to_string(), "0.5.2");
        assert!(parse_formula_version("class Porch\nend\n").is_none());
        assert_eq!(
            notice_message("1.0.0", true),
            format!("porch 1.0.0 is available — run brew upgrade {BREW_FORMULA}")
        );
        assert_eq!(
            notice_message("1.0.0", false),
            "porch 1.0.0 is available — run porch self-update"
        );
    }

    #[test]
    fn tray_installs_update_to_the_build_with_the_tray() {
        let dir = temp("target-test");
        let musl = "x86_64-unknown-linux-musl";
        assert_eq!(update_target(musl, &dir.0), musl);
        fs::write(dir.0.join("porch-tray"), b"tray").unwrap();
        assert_eq!(update_target(musl, &dir.0), "x86_64-unknown-linux-gnu");
        let arm = "aarch64-unknown-linux-musl";
        assert_eq!(update_target(arm, &dir.0), arm);
    }

    #[test]
    fn stale_windows_asides_are_found() {
        let dir = temp("aside-test");
        for name in [
            "porch.exe",
            "porch.exe.old",
            "porch.exe.123.old",
            "porch.exe.x1.old",
            "porch.exe.old.txt",
            "porch-tray.exe.old",
            "porch.exe..old",
        ] {
            fs::write(dir.0.join(name), b"").unwrap();
        }
        let mut found: Vec<_> = stale_asides(&dir.0.join("porch.exe"))
            .into_iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        found.sort();
        assert_eq!(found, ["porch.exe.123.old", "porch.exe.old"]);
    }

    #[test]
    fn notice_cache_is_never_written_into_a_missing_state_dir() {
        let dir = temp("cache-missing-test");
        let state = dir.0.join("state");
        write_cache(&cache_path(&state), &NoticeCache::default());
        assert!(
            !state.exists(),
            "the notice must not create the state directory"
        );
    }

    fn manifest_for(version: &str, names: &[&str]) -> Manifest {
        let files = names
            .iter()
            .map(|n| (n.to_string(), sha256_hex(n.as_bytes())));
        Manifest {
            version: version.into(),
            files: files.collect(),
        }
    }

    #[test]
    fn manifest_names_the_archive_for_each_target() {
        let arm = "porch-0.3.1-aarch64-apple-darwin.tar.gz";
        let linux = "porch-0.3.1-x86_64-unknown-linux-gnu.tar.gz";
        let release =
            |version, names: &[&str]| Release::from_manifest(manifest_for(version, names));
        let r = release("0.3.1", &["SHA256SUMS", arm, linux]).unwrap();
        assert_eq!(r.tag(), "v0.3.1");
        assert_eq!(r.archive("aarch64-apple-darwin").unwrap(), arm);
        assert_eq!(r.archive("x86_64-unknown-linux-gnu").unwrap(), linux);
        let missing = r.archive("x86_64-apple-darwin").unwrap_err().to_string();
        assert!(
            missing.contains("porch-0.3.1-x86_64-apple-darwin.tar.gz"),
            "{missing}"
        );
        // An archive from another version never matches.
        let stale = release("0.4.0", &[arm]).unwrap();
        assert!(stale.archive("aarch64-apple-darwin").is_err());
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(current_target(), Some("aarch64-apple-darwin"));
        }

        assert!(release("nightly", &[]).is_err());
        for name in ["", "../porch", "a/b", ".hidden", "a b"] {
            assert!(release("0.3.1", &[name]).is_err(), "{name:?}");
        }
        for digest in ["abc", &"A".repeat(64), &"g".repeat(64)] {
            let mut manifest = manifest_for("0.3.1", &[arm]);
            manifest.files.insert(arm.into(), digest.to_string());
            assert!(Release::from_manifest(manifest).is_err(), "{digest}");
        }
    }

    #[test]
    fn checksums_verify() {
        let sums = BTreeMap::from([("porch-a.tar.gz".to_owned(), sha256_hex(b"archive"))]);
        verify_checksum(b"archive", "porch-a.tar.gz", &sums).unwrap();
        let err = verify_checksum(b"tampered", "porch-a.tar.gz", &sums).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
        assert!(verify_checksum(b"archive", "missing.tar.gz", &sums).is_err());
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn homebrew_and_source_paths_are_detected() {
        let prefixes = vec![PathBuf::from("/opt/homebrew"), PathBuf::from("/usr/local")];
        let brew = |path: &str| is_homebrew_path(Path::new(path), &prefixes);
        for path in [
            "/opt/homebrew/Cellar/porch/0.3.0/bin/porch",
            "/usr/local/Cellar/porch/0.3.0/bin/porch",
            "/home/linuxbrew/.linuxbrew/Cellar/porch/0.3.0/bin/porch",
            "/custom/brew/Cellar/porch/0.3.0/bin/porch",
        ] {
            assert!(brew(path), "{path}");
        }
        for path in [
            "/Users/me/.local/bin/porch",
            "/usr/local/bin/porch",
            "/opt/homebrew-backup/porch",
            "/home/me/Cellar-notes/porch",
        ] {
            assert!(!brew(path), "{path}");
        }
        for (path, source) in [
            ("/src/porch/target/release/porch", true),
            ("/src/porch/target/aarch64-apple-darwin/release/porch", true),
            ("/Users/me/.local/bin/porch", false),
        ] {
            assert_eq!(is_source_build(Path::new(path)), source, "{path}");
        }
    }

    #[cfg(unix)]
    fn fake_binary(path: &Path, version: &str) {
        crate::test_support::write_executable(path, &format!("#!/bin/sh\necho porch {version}\n"));
    }

    #[cfg(unix)]
    #[test]
    fn atomic_replacement_keeps_running_inode_and_rolls_back() {
        // `replace_executable` writes the new binary and then runs it, as a
        // real self-update does in a process that starts nothing else
        // meanwhile. Here other tests start processes in parallel; one that
        // forks while the binary is open for writing keeps it open until it
        // execs, and running it then fails with "Text file busy". So the
        // body runs alone, in a fresh copy of this test binary.
        const ISOLATED: &str = "PORCH_TEST_ISOLATED_REPLACEMENT";
        if std::env::var_os(ISOLATED).is_none() {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "update::tests::atomic_replacement_keeps_running_inode_and_rolls_back",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env(ISOLATED, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use std::io::Read;
        use std::os::unix::fs::MetadataExt;
        let dir = temp("replace-test");
        let dest = dir.0.join("porch");
        let source = dir.0.join("new-porch");
        fake_binary(&dest, "0.1.0");
        fake_binary(&source, "9.9.9");
        let check = |v| version_check(Version::parse(v).unwrap());
        let mut running = fs::File::open(&dest).unwrap();
        let old_inode = running.metadata().unwrap().ino();
        replace_executable(&source, &dest, check("9.9.9")).unwrap();
        let mut old = String::new();
        running.read_to_string(&mut old).unwrap();
        assert!(old.contains("0.1.0"), "open handle keeps the old inode");
        assert!(reads(&dest, "9.9.9"));
        assert_ne!(fs::metadata(&dest).unwrap().ino(), old_inode);
        assert_eq!(fs::metadata(&dest).unwrap().mode() & 0o777, 0o755);
        let mut names: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["new-porch", "porch"], "no backup or temp left");

        // A binary that fails verification is rolled back from porch.old.
        let broken = dir.0.join("broken");
        fake_binary(&broken, "0.0.0-broken");
        let err = replace_executable(&broken, &dest, check("10.0.0")).unwrap_err();
        assert!(format!("{err:#}").contains("verification"));
        assert!(reads(&dest, "9.9.9"));
        assert!(!backup_path(&dest).exists());
        let staging = format!(".porch.update-{}", std::process::id());
        assert!(!dir.0.join(staging).exists());
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "helper process for windows_replacement_moves_a_running_executable_aside"]
    fn windows_running_helper() {
        std::thread::sleep(Duration::from_secs(60));
    }

    /// Windows can't overwrite or delete a running executable, only rename
    /// it. `replace_executable` moves it aside (`porch.exe.old`, or a unique
    /// name while an older aside still runs) and removes asides once free.
    #[cfg(windows)]
    #[test]
    fn windows_replacement_moves_a_running_executable_aside() {
        let dir = temp("windows-replace-test");
        let dest = dir.0.join("porch.exe");
        fs::copy(std::env::current_exe().unwrap(), &dest).unwrap();
        let mut running = Command::new(&dest)
            .args([
                "--exact",
                "update::tests::windows_running_helper",
                "--ignored",
                "--test-threads=1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let install = |name: &str, contents: &[u8]| {
            let source = dir.0.join(name);
            fs::write(&source, contents).unwrap();
            replace_executable(&source, &dest, |_| Ok(())).unwrap();
        };
        let while_running = || {
            install("first.exe", b"first build");
            assert_eq!(fs::read(&dest).unwrap(), b"first build");
            let aside = backup_path(&dest);
            assert!(aside.exists(), "the running copy stays as porch.exe.old");

            // porch.exe.old is still running: this update uses a unique aside.
            install("second.exe", b"second build");
            assert_eq!(fs::read(&dest).unwrap(), b"second build");
            assert!(aside.exists());
            assert_eq!(stale_asides(&dest), vec![aside.clone()]);

            // A failed verification restores the previous file.
            let broken = dir.0.join("broken.exe");
            fs::write(&broken, b"broken build").unwrap();
            let err = replace_executable(&broken, &dest, |_| bail!("does not start")).unwrap_err();
            assert!(format!("{err:#}").contains("verification"), "{err:#}");
            assert_eq!(fs::read(&dest).unwrap(), b"second build");
            aside
        };
        let aside = while_running();
        let _ = running.kill();
        let _ = running.wait();
        std::thread::sleep(Duration::from_millis(200));
        // Once nothing runs it, the next update removes the old aside.
        install("third.exe", b"third build");
        assert!(!aside.exists());
        assert!(stale_asides(&dest).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn app_replacement_refuses_unrelated_bundles() {
        let dir = temp("app-test");
        let make = |root: &Path, id: &str, marker: &str| {
            fs::create_dir_all(root.join("Contents/MacOS")).unwrap();
            fs::write(
                root.join("Contents/Info.plist"),
                format!("<plist><dict><key>CFBundleIdentifier</key><string>{id}</string></dict></plist>"),
            )
            .unwrap();
            fs::write(root.join("Contents/MacOS/porch-tray"), marker).unwrap();
        };
        let tray =
            |root: &Path| fs::read_to_string(root.join("Contents/MacOS/porch-tray")).unwrap();
        let new_app = dir.0.join("new/Porch.app");
        let installed = dir.0.join("Applications/Porch.app");
        make(&new_app, APP_BUNDLE_ID, "new");
        make(&installed, APP_BUNDLE_ID, "old");
        replace_app(&new_app, &installed).unwrap();
        assert_eq!(tray(&installed), "new");
        assert_eq!(fs::read_dir(dir.0.join("Applications")).unwrap().count(), 1);
        let foreign = dir.0.join("Other/Porch.app");
        make(&foreign, "other.app", "foreign");
        assert!(replace_app(&new_app, &foreign).is_err());
        assert_eq!(tray(&foreign), "foreign");
    }

    #[test]
    fn notice_is_throttled_daily() {
        let now = 10 * DAY;
        assert!(NoticeCache::default().check_due(now));
        let checked = NoticeCache {
            checked_at: now - DAY + 1,
            attempted_at: now - DAY + 1,
            latest: Some("99.0.0".into()),
            notified_at: 0,
        };
        assert!(!checked.check_due(now));
        assert!(checked.check_due(now + 1));
        // A recent failed attempt delays the retry by an hour.
        let failed = NoticeCache {
            attempted_at: now - 60,
            ..Default::default()
        };
        assert!(!failed.check_due(now));
        assert!(failed.check_due(now + RETRY_AFTER_FAILURE));

        assert_eq!(checked.notice_due("0.2.0", now).as_deref(), Some("99.0.0"));
        let notified = NoticeCache {
            notified_at: now - 10,
            ..checked.clone()
        };
        assert_eq!(notified.notice_due("0.2.0", now), None);
        assert!(notified.notice_due("0.2.0", now - 10 + DAY).is_some());
        assert_eq!(checked.notice_due("99.0.0", now), None);
        assert_eq!(checked.notice_due("100.0.0", now), None);
        assert_eq!(NoticeCache::default().notice_due("0.2.0", now), None);
    }

    #[test]
    fn notice_is_suppressed_for_machine_output_and_non_tty() {
        let strings = |args: &[&str]| args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let allowed = |args: &[&str], tty| notice_allowed(&strings(args), tty);
        // These assertions depend on the env; skip when the suite runs with opt-outs.
        if truthy("PORCH_NO_UPDATE_CHECK") || truthy("CI") {
            assert!(!allowed(&["list"], true));
            return;
        }
        assert!(allowed(&["list"], true));
        assert!(!allowed(&["list"], false));
        for args in [
            &["list", "--json"][..],
            &["--state-dir", "/x", "list", "--json"],
            &["self-update"],
            &["mcp"],
            &["--state-dir", "/x", "tray"],
        ] {
            assert!(!allowed(args, true), "{args:?}");
        }
        // `--json` after `--` belongs to the child command.
        assert!(allowed(&["run", "--", "tool", "--json"], true));
        for (args, dir) in [
            (&["--state-dir", "/tmp/s", "list"][..], "/tmp/s"),
            (&["--state-dir=/tmp/t", "list"], "/tmp/t"),
        ] {
            assert_eq!(state_dir_from(&strings(args)), PathBuf::from(dir));
        }
    }

    #[test]
    fn notice_cache_round_trips() {
        let dir = temp("cache-test");
        let path = cache_path(&dir.0);
        assert_eq!(read_cache(&path), NoticeCache::default());
        let cache = NoticeCache {
            checked_at: 1,
            attempted_at: 2,
            latest: Some("0.3.1".into()),
            notified_at: 3,
        };
        write_cache(&path, &cache);
        assert_eq!(read_cache(&path), cache);
        fs::write(&path, b"not json").unwrap();
        assert_eq!(read_cache(&path), NoticeCache::default());
    }

    /// A minisign key pair that signs test manifests.
    struct TestKey(minisign::KeyPair);

    impl TestKey {
        fn new() -> TestKey {
            let alg = minisign::KeyAlgorithm::Ed25519;
            TestKey(minisign::KeyPair::generate_unencrypted_keypair(alg).unwrap())
        }

        fn public(&self) -> String {
            self.0.pk.to_base64()
        }

        fn sign(&self, bytes: &[u8]) -> Vec<u8> {
            let (pk, sk) = (&self.0.pk, &self.0.sk);
            let reader = std::io::Cursor::new(bytes);
            let signature = minisign::sign(Some(pk), sk, reader, Some("porch test"), None);
            signature.unwrap().into_string().into_bytes()
        }
    }

    /// `latest.json` for `files` at `version`.
    fn manifest(version: &str, files: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
        let files = files.iter().map(|(n, b)| (n.clone(), sha256_hex(b)));
        let manifest = Manifest {
            version: version.into(),
            files: files.collect(),
        };
        serde_json::to_vec(&manifest).unwrap()
    }

    #[cfg(unix)]
    /// Serve a release host on loopback, laid out like GitHub's:
    /// `latest/download/latest.json` (and `.minisig`) and
    /// `download/v<version>/<file>`.
    async fn serve(
        version: &str,
        manifest: Vec<u8>,
        signature: Vec<u8>,
        files: BTreeMap<String, Vec<u8>>,
    ) -> String {
        use axum::{extract::Path as UrlPath, http::StatusCode, routing::get, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let tag = format!("v{version}");
        let latest = move |UrlPath(name): UrlPath<String>| async move {
            match name.as_str() {
                "latest.json" => Ok(manifest),
                "latest.json.minisig" => Ok(signature),
                _ => Err(StatusCode::NOT_FOUND),
            }
        };
        let download = move |UrlPath((at, name)): UrlPath<(String, String)>| async move {
            (at == tag)
                .then(|| files.get(&name).cloned())
                .flatten()
                .ok_or(StatusCode::NOT_FOUND)
        };
        let app = Router::new()
            .route("/latest/download/{name}", get(latest))
            .route("/download/{tag}/{name}", get(download));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }

    /// A release of `files` at `version`, signed with `key`.
    #[cfg(unix)]
    async fn fixture(version: &str, files: BTreeMap<String, Vec<u8>>, key: &TestKey) -> String {
        let manifest = manifest(version, &files);
        let signature = key.sign(&manifest);
        serve(version, manifest, signature, files).await
    }

    #[cfg(unix)]
    const TARGET: &str = "x86_64-unknown-linux-gnu";

    /// A release archive for `version` whose `porch` prints `prints`.
    #[cfg(unix)]
    fn tarball(dir: &Path, version: &str, prints: &str) -> (String, Vec<u8>) {
        let name = format!("porch-{version}-{TARGET}");
        let package = dir.join("pkg").join(&name);
        let macos = package.join("Porch.app/Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        fake_binary(&package.join("porch"), prints);
        fake_binary(&package.join("porch-tray"), version);
        // Release archives store the app's executables as hard links to the
        // copies at the package root (scripts/package.py).
        for name in ["porch", "porch-tray"] {
            fs::hard_link(package.join(name), macos.join(name)).unwrap();
        }
        fs::write(
            package.join("Porch.app/Contents/Info.plist"),
            format!("<string>{APP_BUNDLE_ID}</string><string>{version}</string>"),
        )
        .unwrap();
        let archive = dir.join(format!("{name}.tar.gz"));
        let status = Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(dir.join("pkg"))
            .arg(&name)
            .status()
            .unwrap();
        assert!(status.success());
        (format!("{name}.tar.gz"), fs::read(archive).unwrap())
    }

    /// The release files for `version`: its archive and a `SHA256SUMS` listing it.
    #[cfg(unix)]
    fn release_files(
        dir: &Path,
        version: &str,
        prints: &str,
    ) -> (String, BTreeMap<String, Vec<u8>>) {
        let (asset, bytes) = tarball(dir, version, prints);
        let sums = format!("{}  {asset}\n", sha256_hex(&bytes));
        let files = [
            (asset.clone(), bytes),
            ("SHA256SUMS".to_owned(), sums.into_bytes()),
        ];
        (asset, files.into())
    }

    /// A client for a signed release whose archive holds `porch` printing `prints`.
    #[cfg(unix)]
    async fn release_fixture(dir: &Path, version: &str, prints: &str) -> Releases {
        let key = TestKey::new();
        let (_, files) = release_files(dir, version, prints);
        client(&fixture(version, files, &key).await, &key)
    }

    /// A client that trusts only `key`.
    #[cfg(unix)]
    fn client(base: &str, key: &TestKey) -> Releases {
        Releases::new(base, &[&key.public()], Duration::from_secs(10)).unwrap()
    }

    /// `bin/porch` at 0.0.1 in `dir`: returns the bin directory and porch.
    #[cfg(unix)]
    fn installed(dir: &Path) -> (PathBuf, PathBuf) {
        let install = dir.join("bin");
        fs::create_dir_all(&install).unwrap();
        let exe = install.join("porch");
        fake_binary(&exe, "0.0.1");
        (install, exe)
    }

    /// `perform` for `TARGET`, returning what it printed.
    #[cfg(unix)]
    async fn update(
        releases: &Releases,
        exe: &Path,
        app: Option<&Path>,
        args: SelfUpdateArgs,
    ) -> (Result<Outcome>, String) {
        let mut out = Vec::new();
        let result = perform(releases, TARGET, exe, app, &args, &mut out).await;
        (result, String::from_utf8(out).unwrap())
    }

    /// A plain `perform` for `TARGET`.
    #[cfg(unix)]
    async fn plain_update(releases: &Releases, exe: &Path) -> Result<Outcome> {
        update(releases, exe, None, SelfUpdateArgs::default())
            .await
            .0
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn downloads_verifies_and_installs_from_local_fixture() {
        let dir = temp("download-test");
        let key = TestKey::new();
        let (asset, files) = release_files(&dir.0, "99.1.0", "99.1.0");
        let base = fixture("99.1.0", files.clone(), &key).await;

        // Everything lives in a temp dir; the real installed binary is never touched.
        let (install, exe) = installed(&dir.0);
        fake_binary(&install.join("porch-tray"), "0.0.1");
        let app = dir.0.join("Applications/Porch.app");
        fs::create_dir_all(app.join("Contents")).unwrap();
        fs::write(
            app.join("Contents/Info.plist"),
            format!("<string>{APP_BUNDLE_ID}</string>"),
        )
        .unwrap();

        let releases = client(&base, &key);
        let latest = releases.latest().await.unwrap();
        assert_eq!(latest.version.to_string(), "99.1.0");

        // --dry-run leaves everything untouched.
        let dry_run = SelfUpdateArgs {
            dry_run: true,
            ..Default::default()
        };
        let (planned, out) = update(&releases, &exe, Some(&app), dry_run).await;
        assert_eq!(planned.unwrap(), Outcome::Planned("99.1.0".into()));
        assert!(out.contains("signed latest.json"), "{out}");
        assert!(reads(&exe, "0.0.1"));

        let (outcome, out) = update(&releases, &exe, Some(&app), Default::default()).await;
        assert_eq!(outcome.unwrap(), Outcome::Updated("99.1.0".into()));
        assert!(out.contains("against the signed latest.json"), "{out}");
        assert!(reads(&exe, "99.1.0"));
        assert!(reads(&install.join("porch-tray"), "99.1.0"));
        assert!(
            !install.join("porch-login").exists(),
            "absent companions stay absent"
        );
        assert!(reads(&app.join("Contents/Info.plist"), "99.1.0"));
        for name in ["porch", "porch-tray"] {
            let inside = app.join("Contents/MacOS").join(name);
            assert!(reads(&inside, "99.1.0"), "{name} inside the app");
        }
        assert!(!backup_path(&exe).exists());

        // A release for another platform is reported, not guessed.
        let (args, mut out) = (SelfUpdateArgs::default(), Vec::new());
        let other = "aarch64-apple-darwin";
        let err = perform(&releases, other, &exe, None, &args, &mut out)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("aarch64-apple-darwin"), "{err:#}");

        // An archive that doesn't match the signed manifest is rejected
        // before anything is replaced.
        fake_binary(&exe, "0.0.1");
        let manifest = manifest("99.1.0", &files);
        let signature = key.sign(&manifest);
        let mut tampered = files;
        tampered.insert(asset, b"tampered".to_vec());
        let tampered = client(&serve("99.1.0", manifest, signature, tampered).await, &key);
        let err = plain_update(&tampered, &exe).await.unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err:#}");
        assert!(reads(&exe, "0.0.1"));

        // Already current: nothing is downloaded.
        let current = fixture(CURRENT_VERSION, BTreeMap::new(), &key).await;
        let outcome = plain_update(&client(&current, &key), &exe).await.unwrap();
        assert_eq!(outcome, Outcome::UpToDate(CURRENT_VERSION.into()));
    }

    #[test]
    fn manifest_signatures_are_checked() {
        let (key, spare, stranger) = (TestKey::new(), TestKey::new(), TestKey::new());
        let parse = |k: &TestKey| minisign_verify::PublicKey::from_base64(&k.public()).unwrap();
        let trusted = [parse(&key), parse(&spare)];
        let manifest = manifest("99.1.0", &BTreeMap::new());
        let check = |signature: &[u8]| {
            verify_signature(&manifest, signature, &trusted).map_err(|e| e.to_string())
        };
        // Either trusted key may sign.
        check(&key.sign(&manifest)).unwrap();
        check(&spare.sign(&manifest)).unwrap();
        let err = check(&stranger.sign(&manifest)).unwrap_err();
        assert!(err.contains("not signed with Porch's release key"), "{err}");
        // A trusted key's signature over another manifest.
        let err = check(&key.sign(b"{}")).unwrap_err();
        assert!(err.contains("does not match its signature"), "{err}");
        let err = check(b"not a signature").unwrap_err();
        assert!(err.contains("not a minisign signature"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unsigned_or_forged_manifests_install_nothing() {
        let dir = temp("forged-test");
        let (key, stranger) = (TestKey::new(), TestKey::new());
        let (_, files) = release_files(&dir.0, "99.5.0", "99.5.0");
        let (_, exe) = installed(&dir.0);
        let manifest = manifest("99.5.0", &files);
        for (signature, said) in [
            (
                stranger.sign(&manifest),
                "not signed with Porch's release key",
            ),
            (key.sign(b"{}"), "does not match its signature"),
            (Vec::new(), "not a minisign signature"),
        ] {
            let base = serve("99.5.0", manifest.clone(), signature, files.clone()).await;
            let err = plain_update(&client(&base, &key), &exe).await.unwrap_err();
            assert!(format!("{err:#}").contains(said), "{err:#}");
            assert!(reads(&exe, "0.0.1"));
        }
        // No release published at all.
        let empty = serve("99.5.0", Vec::new(), Vec::new(), BTreeMap::new()).await;
        let missing = client(&format!("{empty}/missing"), &key);
        let err = plain_update(&missing, &exe).await.unwrap_err();
        assert!(format!("{err:#}").contains("404"), "{err:#}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn porch_is_replaced_last_so_a_failed_update_is_retried() {
        let dir = temp("order-test");
        // The new porch reports the wrong version, so it fails verification.
        let releases = release_fixture(&dir.0, "99.2.0", "0.0.0-broken").await;
        let (install, exe) = installed(&dir.0);
        fake_binary(&install.join("porch-tray"), "0.0.1");
        fs::write(install.join("porch-login"), "#!/bin/sh\n# old login\n").unwrap();
        let (result, out) = update(&releases, &exe, None, Default::default()).await;
        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("verification"), "{err:#}");
        // porch keeps its old version, so the next self-update tries again.
        assert!(reads(&exe, "0.0.1"));
        assert!(reads(&install.join("porch-tray"), "99.2.0"));
        // A companion the archive lacks is reported, not silently left behind.
        assert!(
            out.contains("porch-login is left at its old version"),
            "{out}"
        );
        assert!(reads(&install.join("porch-login"), "old login"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn force_does_not_downgrade() {
        let dir = temp("downgrade-test");
        let (_, exe) = installed(&dir.0);
        let key = TestKey::new();
        let old = client(&fixture("0.0.1", BTreeMap::new(), &key).await, &key);
        let force = SelfUpdateArgs {
            force: true,
            ..Default::default()
        };
        let err = update(&old, &exe, None, force).await.0.unwrap_err();
        assert!(err.to_string().contains("does not downgrade"), "{err:#}");
        assert!(reads(&exe, "0.0.1"));
    }
}
