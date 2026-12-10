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
const DEFAULT_API: &str = "https://api.github.com";
const SUMS_ASSET: &str = "SHA256SUMS";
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

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Asset {
    pub name: String,
    /// API URL; with `Accept: application/octet-stream` it serves the bytes
    /// for public and (authenticated) private repositories alike.
    pub url: String,
    #[serde(default)]
    pub browser_download_url: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Release {
    pub tag_name: String,
    #[serde(default)]
    pub assets: Vec<Asset>,
}

impl Release {
    pub fn version(&self) -> Result<Version> {
        Version::parse(&self.tag_name)
            .with_context(|| format!("latest release tag {:?} is not a version", self.tag_name))
    }
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.name == name)
    }
}

/// Pick the tarball for `target` from a release.
pub fn select_asset<'a>(release: &'a Release, target: &str) -> Result<&'a Asset> {
    let name = asset_name(&release.version()?, target);
    release.asset(&name).with_context(|| {
        let available: Vec<_> = release.assets.iter().map(|a| a.name.as_str()).collect();
        let available = match available.is_empty() {
            true => "none".to_owned(),
            false => available.join(", "),
        };
        format!(
            "release {} has no {name} (available: {available})",
            release.tag_name
        )
    })
}

// ---------------------------------------------------------------------------
// SHA256SUMS

/// Parse `sha256sum` output: `<64 hex>  <name>` (or `*<name>` binary mode).
pub fn parse_sums(text: &str) -> Result<BTreeMap<String, String>> {
    let mut sums = BTreeMap::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let malformed = || anyhow!("SHA256SUMS line {} is malformed", number + 1);
        let (digest, name) = line.split_once(char::is_whitespace).ok_or_else(malformed)?;
        let name = name.trim().trim_start_matches('*');
        if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) || name.is_empty() {
            return Err(malformed());
        }
        let digest = digest.to_ascii_lowercase();
        if sums
            .insert(name.to_owned(), digest.clone())
            .is_some_and(|previous| previous != digest)
        {
            bail!("SHA256SUMS lists {name} twice with different digests");
        }
    }
    Ok(sums)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn verify_checksum(bytes: &[u8], name: &str, sums: &BTreeMap<String, String>) -> Result<()> {
    let expected = sums
        .get(name)
        .with_context(|| format!("SHA256SUMS has no entry for {name}"))?;
    let actual = sha256_hex(bytes);
    if &actual != expected {
        bail!("checksum mismatch for {name}: expected {expected}, got {actual}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Build provenance

/// How strictly `porch self-update` checks the build attestation
/// (`PORCH_UPDATE_VERIFY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerifyMode {
    /// Check it when the GitHub CLI can; otherwise say so and continue.
    #[default]
    Auto,
    /// Refuse to install unless it verifies.
    Require,
}

impl VerifyMode {
    pub fn parse(value: Option<&str>) -> Result<VerifyMode> {
        match value.map(str::trim).unwrap_or("") {
            "" => Ok(VerifyMode::Auto),
            v if v.eq_ignore_ascii_case("auto") => Ok(VerifyMode::Auto),
            v if v.eq_ignore_ascii_case("require") => Ok(VerifyMode::Require),
            other => bail!(
                "PORCH_UPDATE_VERIFY must be `require` or `auto` (the default), got {other:?}"
            ),
        }
    }

    pub fn from_env() -> Result<VerifyMode> {
        VerifyMode::parse(std::env::var("PORCH_UPDATE_VERIFY").ok().as_deref())
    }
}

/// Settings for the attestation check; `gh` is the GitHub CLI to run.
#[derive(Debug, Clone)]
pub struct Provenance {
    pub mode: VerifyMode,
    pub gh: PathBuf,
}

impl Provenance {
    pub fn from_env() -> Result<Provenance> {
        Ok(Provenance {
            mode: VerifyMode::from_env()?,
            gh: PathBuf::from("gh"),
        })
    }
}

/// What `gh attestation verify` could establish about an archive.
#[derive(Debug, PartialEq, Eq)]
enum Attestation {
    /// Verified; `pinned_ref` says whether the release tag was checked too.
    Verified { pinned_ref: bool },
    /// The check could not run here: no usable gh, no login, offline, a mirror.
    Unavailable { reason: String, detail: String },
    /// gh could not show that this repository's release workflow built the
    /// archive from this tag, for any reason other than not reaching GitHub.
    Failed { detail: String },
}

fn gh_output(gh: &Path, args: &[&OsStr]) -> std::io::Result<std::process::Output> {
    Command::new(gh).args(args).stdin(Stdio::null()).output()
}

fn lossy_trim(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

/// What `gh attestation verify` prints (compared lowercased) when it couldn't
/// ask GitHub at all: offline, a proxy or DNS failure, a rejected token, rate
/// limiting or a GitHub outage. Every phrase has a space, so none can come
/// from a repository, workflow or tag name in a forged attestation.
/// scripts/install.sh and scripts/install.ps1 match the same phrases
/// (`gh_unreachable` there).
const GH_UNREACHABLE: &[&str] = &[
    "dial tcp",
    "no such host",
    "connection refused",
    "connection reset",
    "network is unreachable",
    "i/o timeout",
    "tls handshake timeout",
    "context deadline exceeded",
    "client.timeout exceeded",
    "error connecting to",
    "could not resolve host",
    "http 401",
    "bad credentials",
    "rate limit exceeded",
    "http 500",
    "http 502",
    "http 503",
    "http 504",
];

/// Whether gh's output says it couldn't reach GitHub, rather than that the
/// attestation didn't verify.
fn gh_unreachable(output: &str) -> bool {
    let output = output.to_ascii_lowercase();
    GH_UNREACHABLE.iter().any(|phrase| output.contains(phrase))
}

/// Run `gh attestation verify` for `tarball` and classify the result.
///
/// gh exits 4 when it has no login. Any other failure is classified from what
/// gh itself printed: a network, token or GitHub-side error (see
/// [`GH_UNREACHABLE`]) means the check could not run here (offline, a revoked
/// token, an Enterprise-only login); anything else, including output this
/// doesn't recognize, is a verification failure. A separate probe of the API
/// must not decide this: whoever can block that one endpoint could otherwise
/// turn a failed verification into a skipped one.
fn check_attestation(gh: &Path, repo: &str, tag: &str, tarball: &Path) -> Attestation {
    let unavailable = |reason: &str, detail: &[u8]| Attestation::Unavailable {
        reason: reason.to_owned(),
        detail: lossy_trim(detail),
    };
    let os = OsStr::new;
    if gh_output(gh, &[os("--version")]).is_err() {
        return unavailable("the GitHub CLI (gh) is not installed", b"");
    }
    let help = match gh_output(gh, &[os("attestation"), os("verify"), os("--help")]) {
        Ok(help) if help.status.success() => help,
        _ => {
            let reason = "this gh has no `attestation` command (it needs gh 2.49 or newer)";
            return unavailable(reason, b"");
        }
    };
    let pinned_ref = String::from_utf8_lossy(&help.stdout).contains("--source-ref");
    let workflow = format!("{repo}/.github/workflows/release.yml");
    let source_ref = format!("refs/tags/{tag}");
    let mut args = vec![os("attestation"), os("verify"), tarball.as_os_str()];
    args.extend([
        os("--repo"),
        os(repo),
        os("--signer-workflow"),
        os(&workflow),
    ]);
    if pinned_ref {
        args.extend([os("--source-ref"), os(&source_ref)]);
    }
    let result = match gh_output(gh, &args) {
        Ok(result) => result,
        Err(error) => {
            let error = error.to_string();
            return unavailable("gh attestation verify could not run", error.as_bytes());
        }
    };
    if result.status.success() {
        return Attestation::Verified { pinned_ref };
    }
    if result.status.code() == Some(4) {
        let reason = "gh is not logged in (run `gh auth login`, or set GH_TOKEN)";
        return unavailable(reason, &result.stderr);
    }
    let said = format!(
        "{}\n{}",
        String::from_utf8_lossy(&result.stderr),
        String::from_utf8_lossy(&result.stdout)
    );
    if gh_unreachable(&said) {
        let reason = "gh could not reach the GitHub API, or its token was rejected";
        return unavailable(reason, &result.stderr);
    }
    Attestation::Failed {
        detail: lossy_trim(&result.stderr),
    }
}

fn indent(text: &str) -> String {
    let lines: Vec<_> = text.lines().map(|line| format!("  {line}")).collect();
    lines.join("\n")
}

/// Check the archive's GitHub build attestation and report what was checked.
///
/// `SHA256SUMS` comes from the same release as the archive, so it shows only
/// that the download is intact. The attestation, checked by the GitHub CLI,
/// shows that this repository's release workflow built the archive from the
/// release's tag. When gh can't check it, the update continues with a clear
/// note, unless `PORCH_UPDATE_VERIFY=require`. A failed check always stops.
fn verify_provenance(
    github: &GitHub,
    provenance: &Provenance,
    tag: &str,
    tarball: &Path,
    out: &mut dyn Write,
) -> Result<()> {
    let result = if github.api != DEFAULT_API {
        Attestation::Unavailable {
            reason: format!(
                "PORCH_UPDATE_API points at {}, and attestations are checked against github.com only",
                github.api
            ),
            detail: String::new(),
        }
    } else {
        check_attestation(&provenance.gh, &github.repo, tag, tarball)
    };
    let workflow = format!("{}/.github/workflows/release.yml", github.repo);
    let require = provenance.mode == VerifyMode::Require;
    match result {
        Attestation::Verified { pinned_ref: true } => writeln!(
            out,
            "Verified build attestation: built by {workflow} from refs/tags/{tag}"
        )?,
        Attestation::Verified { pinned_ref: false } => {
            if require {
                bail!(
                    "PORCH_UPDATE_VERIFY=require: this gh can't check which tag the release was built from (no --source-ref); update the GitHub CLI"
                );
            }
            writeln!(
                out,
                "Verified build attestation: built by {workflow} (update the GitHub CLI to also check it was built from {tag})"
            )?;
        }
        Attestation::Unavailable { reason, detail } => {
            let detail = match detail.is_empty() {
                true => String::new(),
                false => format!("\n{}", indent(&detail)),
            };
            if require {
                bail!("PORCH_UPDATE_VERIFY=require: cannot check the build attestation: {reason}{detail}");
            }
            writeln!(
                out,
                "Skipped the build attestation check: {reason}.{detail}\n\
                 Only the SHA-256 checksum was checked. It comes from the same release, so it shows\n\
                 the download is intact, not that Porch's release workflow built it. To check that,\n\
                 install the GitHub CLI (2.49 or newer) and run `gh auth login`, or set GH_TOKEN.\n\
                 Set PORCH_UPDATE_VERIFY=require to refuse updates that can't be checked."
            )?;
        }
        Attestation::Failed { detail } => bail!(
            "the release archive's build attestation did not verify; not installing it.\n{}",
            indent(&detail)
        ),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// GitHub client

pub struct GitHub {
    client: reqwest::Client,
    api: String,
    /// Scheme, host and port of `api`: the only origin a token is sent to.
    origin: url::Origin,
    /// `api` is plain HTTP on a loopback address (a test server).
    loopback_http: bool,
    repo: String,
    token: Option<String>,
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// Which credentials a GitHub client may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    /// No token: the passive daily check, which needs none for a public repository.
    Anonymous,
    /// `GITHUB_TOKEN`/`GH_TOKEN`, then `gh auth token`.
    EnvOrGhCli,
}

fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

impl GitHub {
    /// `api` must be `https://`, or `http://` on a loopback address.
    pub fn new(api: &str, repo: &str, token: Option<String>, timeout: Duration) -> Result<GitHub> {
        let valid_part = |s: &str| {
            !matches!(s, "" | "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        };
        if repo.split('/').count() != 2 || !repo.split('/').all(valid_part) {
            bail!("update repository must look like owner/name, got {repo:?}");
        }
        let api = api.trim_end_matches('/').to_owned();
        let parsed =
            url::Url::parse(&api).with_context(|| format!("update API {api:?} is not a URL"))?;
        let loopback_http = parsed.scheme() == "http" && is_loopback(&parsed);
        if parsed.scheme() != "https" && !loopback_http {
            bail!("update API {api:?} must use https://");
        }
        let client = reqwest::Client::builder()
            .user_agent(format!("porch/{CURRENT_VERSION}"))
            .https_only(!loopback_http)
            .connect_timeout(timeout.min(Duration::from_secs(10)))
            .timeout(timeout)
            .build()?;
        Ok(GitHub {
            client,
            origin: parsed.origin(),
            loopback_http,
            api,
            repo: repo.to_owned(),
            token,
        })
    }

    /// Repository from `PORCH_UPDATE_REPO`, API base from `PORCH_UPDATE_API`.
    /// With [`Auth::EnvOrGhCli`], a token from `GITHUB_TOKEN`/`GH_TOKEN` or
    /// `gh auth token`, but only for the default GitHub API: a token is never
    /// sent to a host named in `PORCH_UPDATE_API`.
    pub fn from_env(timeout: Duration, auth: Auth) -> Result<GitHub> {
        let repo = env_nonempty("PORCH_UPDATE_REPO").unwrap_or_else(|| DEFAULT_REPO.to_owned());
        let api = env_nonempty("PORCH_UPDATE_API").unwrap_or_else(|| DEFAULT_API.to_owned());
        let api = api.trim_end_matches('/');
        let token = (auth == Auth::EnvOrGhCli && api == DEFAULT_API)
            .then(|| {
                env_nonempty("GITHUB_TOKEN")
                    .or_else(|| env_nonempty("GH_TOKEN"))
                    .or_else(|| stdout_of("gh", &["auth", "token"]))
            })
            .flatten();
        GitHub::new(api, &repo, token, timeout)
    }

    /// The token, if one is set and `url` is on the API's own origin.
    fn token_for(&self, url: &str) -> Option<&str> {
        let token = self.token.as_deref()?;
        (url::Url::parse(url).ok()?.origin() == self.origin).then_some(token)
    }

    /// GET `url`, with the token when it may go there. A public repository
    /// needs none, so if GitHub rejects the token (401/403: expired, or one
    /// for another GitHub host) the request is retried without it.
    async fn get(&self, url: &str, accept: &str) -> reqwest::Result<reqwest::Response> {
        let request = || {
            self.client
                .get(url)
                .header(reqwest::header::ACCEPT, accept)
                .header("X-GitHub-Api-Version", "2022-11-28")
        };
        let Some(token) = self.token_for(url) else {
            return request().send().await;
        };
        let response = request().bearer_auth(token).send().await?;
        if matches!(
            response.status(),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            return request().send().await;
        }
        Ok(response)
    }

    pub async fn latest(&self) -> Result<Release> {
        let url = format!("{}/repos/{}/releases/latest", self.api, self.repo);
        let response = self
            .get(&url, "application/vnd.github+json")
            .await
            .with_context(|| format!("cannot reach {url}"))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            let hint = match self.token {
                None => " (the repository may be private: set GITHUB_TOKEN or GH_TOKEN)",
                Some(_) => "",
            };
            bail!("no published release found for {}{hint}", self.repo);
        }
        if !status.is_success() {
            bail!("GitHub API returned {status} for {url}");
        }
        response
            .json()
            .await
            .context("unexpected GitHub release response")
    }

    pub async fn download(&self, asset: &Asset) -> Result<Vec<u8>> {
        const MAX_DOWNLOAD_BYTES: usize = 128 * 1024 * 1024;
        let url = url::Url::parse(&asset.url)
            .with_context(|| format!("{} has an invalid URL {:?}", asset.name, asset.url))?;
        if url.scheme() != "https" && !(self.loopback_http && is_loopback(&url)) {
            bail!("refusing to download {} over {}", asset.name, url.scheme());
        }
        // The token goes only to the API origin, and reqwest drops it when the
        // asset redirect leaves that host.
        let mut response = self
            .get(&asset.url, "application/octet-stream")
            .await
            .with_context(|| format!("cannot download {}", asset.name))?;
        if !response.status().is_success() {
            bail!("downloading {} returned {}", asset.name, response.status());
        }
        let too_big = || anyhow!("{} exceeds maximum allowed download size", asset.name);
        if response
            .content_length()
            .is_some_and(|len| len > MAX_DOWNLOAD_BYTES as u64)
        {
            return Err(too_big());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len().saturating_add(chunk.len()) > MAX_DOWNLOAD_BYTES {
                return Err(too_big());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// Whether this client looks at Porch's own releases, which the tap follows.
    fn is_default(&self) -> bool {
        self.api == DEFAULT_API && self.repo == DEFAULT_REPO
    }

    /// The newest version a Homebrew install can upgrade to: the tap
    /// formula's version (anonymous; it's public), or the latest release when
    /// `PORCH_UPDATE_REPO`/`PORCH_UPDATE_API` point elsewhere.
    pub async fn latest_for_homebrew(&self) -> Result<Version> {
        if !self.is_default() {
            return self.latest().await?.version();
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
            false => self.latest().await?.version(),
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
    github: &GitHub,
    provenance: &Provenance,
    target: &str,
    exe: &Path,
    app: Option<&Path>,
    args: &SelfUpdateArgs,
    out: &mut dyn Write,
) -> Result<Outcome> {
    let release = github.latest().await?;
    let latest = release.version()?;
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
    let asset = select_asset(&release, target)?;
    let sums_asset = release
        .asset(SUMS_ASSET)
        .with_context(|| format!("release {} has no {SUMS_ASSET}", release.tag_name))?;
    // Refuse before anything is replaced, not halfway through.
    app.map(refuse_unrelated_app).transpose()?;
    if args.dry_run {
        let gh_mode = match provenance.mode {
            VerifyMode::Auto => "skipped with a note if gh can't check it",
            VerifyMode::Require => "required",
        };
        writeln!(out, "Would download {} from {}", asset.name, github.repo)?;
        writeln!(out, "Would verify it against {SUMS_ASSET}")?;
        writeln!(
            out,
            "Would check its build attestation with the GitHub CLI ({gh_mode})"
        )?;
        for path in std::iter::once(exe).chain(app) {
            writeln!(out, "Would replace {}", path.display())?;
        }
        return Ok(Outcome::Planned(latest.text));
    }
    writeln!(out, "Downloading {} ...", asset.name)?;
    let sums = github.download(sums_asset).await?;
    let sums = parse_sums(&String::from_utf8_lossy(&sums))?;
    let archive = github.download(asset).await?;
    verify_checksum(&archive, &asset.name, &sums)?;
    writeln!(out, "Verified SHA-256 {}", sha256_hex(&archive))?;

    let exe_dir = parent_dir(exe)?;
    let work = TempDir::new(&std::env::temp_dir(), "update")?;
    let tarball = work.0.join(&asset.name);
    fs::write(&tarball, &archive)?;
    verify_provenance(github, provenance, &release.tag_name, &tarball, out)?;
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
        bail!("tar could not extract {}", asset.name);
    }
    let package = work.0.join(asset.name.trim_end_matches(".tar.gz"));
    let new_porch = package.join(exe_name("porch"));
    if !new_porch.is_file() {
        bail!("{} does not contain porch", asset.name);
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

async fn check(github: &GitHub, json: bool) -> Result<i32> {
    let homebrew = is_homebrew_install();
    let latest = github.latest_version(homebrew).await?;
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
        let github = GitHub::from_env(Duration::from_secs(30), Auth::EnvOrGhCli)?;
        return Ok(check(&github, args.json).await.unwrap_or_else(|error| {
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
    // Before any download, so a typo fails fast instead of skipping the check.
    let provenance = Provenance::from_env()?;
    let target = current_target().context("no prebuilt Porch release exists for this platform")?;
    let target = exe
        .parent()
        .map_or(target, |dir| update_target(target, dir));
    let github = GitHub::from_env(Duration::from_secs(300), Auth::EnvOrGhCli)?;
    let app = cfg!(target_os = "macos").then(installed_app).flatten();
    let mut stdout = std::io::stdout();
    let outcome = perform(
        &github,
        &provenance,
        target,
        &exe,
        app.as_deref(),
        &args,
        &mut stdout,
    )
    .await?;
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
                    let github = GitHub::from_env(BACKGROUND_TIMEOUT, Auth::Anonymous).ok()?;
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .ok()?;
                    let homebrew = is_homebrew_install();
                    // The timer must be created inside the runtime.
                    let check = github.latest_version(homebrew);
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
    fn verify_mode_rejects_unknown_values() {
        use VerifyMode::*;
        for (value, mode) in [
            (None, Auto),
            (Some(" "), Auto),
            (Some("auto"), Auto),
            (Some("require"), Require),
            (Some("REQUIRE"), Require),
        ] {
            assert_eq!(VerifyMode::parse(value).unwrap(), mode, "{value:?}");
        }
        for typo in ["required", "1", "true", "yes", "off"] {
            let err = VerifyMode::parse(Some(typo)).unwrap_err().to_string();
            assert!(
                err.contains("PORCH_UPDATE_VERIFY") && err.contains(typo),
                "{err}"
            );
        }
    }

    /// A provenance setting whose gh does not exist.
    #[cfg(unix)]
    fn auto() -> Provenance {
        Provenance {
            mode: VerifyMode::Auto,
            gh: PathBuf::from("/nonexistent/porch-test/gh"),
        }
    }

    #[test]
    fn tokens_go_only_to_the_api_origin_over_https() {
        let github =
            |api: &str| GitHub::new(api, "owner/porch", Some("t".into()), Duration::from_secs(1));
        for bad in [
            "http://api.example.com",
            "ftp://api.example.com",
            "not a url",
        ] {
            assert!(github(bad).is_err(), "{bad}");
        }
        let api = github("https://api.github.com/").unwrap();
        let local = github("http://127.0.0.1:9").unwrap();
        for (client, url, token) in [
            (
                &api,
                "https://api.github.com/repos/o/r/releases/assets/1",
                Some("t"),
            ),
            (&api, "https://evil.example/asset", None),
            (&api, "http://api.github.com/asset", None),
            (&api, "https://api.github.com:8443/asset", None),
            (&local, "http://127.0.0.1:9/assets/x", Some("t")),
            (&local, "http://127.0.0.1:10/assets/x", None),
        ] {
            assert_eq!(client.token_for(url), token, "{url}");
        }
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

    /// A fake `gh`: `--version` works; `attestation verify --help` prints
    /// `help`; `attestation verify FILE ...` exits `verify` after printing
    /// `said`, `porch-test-stderr` and its arguments. `api` (such as
    /// `gh api rate_limit`) always fails, as when that endpoint is blocked,
    /// and leaves `api-called` behind.
    #[cfg(unix)]
    fn fake_gh(dir: &Path, help: &str, verify: i32, said: &str) -> PathBuf {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("gh-{n}"));
        let called = dir.join("api-called");
        crate::test_support::write_executable(
            &path,
            &format!(
                "#!/bin/sh\n\
                 case \"$1 $2 $3\" in\n\
                 '--version  ') exit 0 ;;\n\
                 'attestation verify --help') printf '%s\\n' '{help}'; exit 0 ;;\n\
                 'attestation verify '*) printf '%s\\n' '{said}' >&2; echo porch-test-stderr \"$@\" >&2; exit {verify} ;;\n\
                 'api '*) : > '{}'; exit 1 ;;\n\
                 esac\n\
                 exit 1\n",
                called.display()
            ),
        );
        path
    }

    #[cfg(unix)]
    const FLAGS: &str = "--signer-workflow --source-ref";

    #[cfg(unix)]
    fn temp_tarball(label: &str) -> (TempDir, PathBuf) {
        let dir = temp(label);
        let tarball = dir.0.join("porch.tar.gz");
        fs::write(&tarball, b"archive").unwrap();
        (dir, tarball)
    }

    #[cfg(unix)]
    #[test]
    fn attestation_results_are_classified() {
        let (dir, tarball) = temp_tarball("gh-test");
        let check_with = |gh: &Path| check_attestation(gh, "owner/porch", "v1.2.3", &tarball);
        let check = |help, verify, said| check_with(&fake_gh(&dir.0, help, verify, said));
        let unavailable = |result: Attestation, needle: &str| {
            assert!(
                matches!(&result, Attestation::Unavailable { reason, .. } if reason.contains(needle)),
                "{result:?}"
            );
        };
        let failed = |result: Attestation| {
            assert!(matches!(result, Attestation::Failed { .. }), "{result:?}");
        };

        assert_eq!(
            check(FLAGS, 0, ""),
            Attestation::Verified { pinned_ref: true }
        );
        // An older gh without --source-ref still checks repository and workflow.
        assert_eq!(
            check("--signer-workflow", 0, ""),
            Attestation::Verified { pinned_ref: false }
        );
        // Not logged in (gh exits 4): can't check, not a failure.
        assert!(matches!(
            check(FLAGS, 4, ""),
            Attestation::Unavailable { reason, detail }
                if reason.contains("not logged in") && detail.contains("porch-test-stderr")
        ));
        // Verification failed: a real failure, with gh's stderr, even though
        // `gh api rate_limit` would fail (a blocked endpoint can't downgrade it).
        let Attestation::Failed { detail } = check(FLAGS, 1, "Error: no attestations found") else {
            panic!("not a failure");
        };
        for needle in [
            "no attestations found",
            "porch-test-stderr",
            "--source-ref refs/tags/v1.2.3",
            "--signer-workflow owner/porch/.github/workflows/release.yml",
        ] {
            assert!(detail.contains(needle), "{detail}");
        }
        failed(check(
            FLAGS,
            1,
            "expected SourceRepositoryURI to be https://github.com/owner/porch, got https://github.com/evil/timeout",
        ));
        // Output this doesn't recognize fails closed.
        failed(check(FLAGS, 1, "something unexpected"));
        // gh says it couldn't reach GitHub (offline, bad token, outage): can't check.
        for said in [
            "error connecting to api.github.com",
            "Get \"https://api.github.com/\": dial tcp: lookup api.github.com: no such host",
            "failed to fetch attestations: HTTP 401: Bad credentials (https://api.github.com/)",
            "HTTP 503: Service Unavailable",
            "API rate limit exceeded for user",
        ] {
            unavailable(check(FLAGS, 1, said), "could not reach");
        }
        assert!(
            !dir.0.join("api-called").exists(),
            "classified with a separate API probe"
        );
        // gh without the attestation command, and no gh at all.
        let old = dir.0.join("gh-old");
        crate::test_support::write_executable(
            &old,
            "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\nexit 1\n",
        );
        unavailable(check_with(&old), "2.49");
        let missing = Path::new("/nonexistent/porch-test/gh");
        unavailable(check_with(missing), "not installed");
    }

    #[cfg(unix)]
    #[test]
    fn verification_modes_report_and_enforce() {
        use VerifyMode::*;
        let (dir, tarball) = temp_tarball("provenance-test");
        let github = |api| GitHub::new(api, "owner/porch", None, Duration::from_secs(1)).unwrap();
        let (github, mirror) = (github(DEFAULT_API), github("https://mirror.example"));
        let run = |github: &GitHub, help, verify, mode| {
            let gh = fake_gh(&dir.0, help, verify, "");
            let mut out = Vec::new();
            let provenance = Provenance { mode, gh };
            let result = verify_provenance(github, &provenance, "v1.2.3", &tarball, &mut out);
            let out = String::from_utf8(out).unwrap();
            (result.map_err(|e| format!("{e:#}")), out)
        };
        let err = |github, help, verify, mode| run(github, help, verify, mode).0.unwrap_err();

        let (result, out) = run(&github, FLAGS, 0, Require);
        result.unwrap();
        assert!(out.contains("refs/tags/v1.2.3"), "{out}");

        // Can't check: a clear note in auto mode, an error when required.
        let (result, out) = run(&github, FLAGS, 4, Auto);
        result.unwrap();
        for needle in [
            "Skipped the build attestation check: gh is not logged in",
            "porch-test-stderr", // gh's stderr is shown
            "PORCH_UPDATE_VERIFY=require",
        ] {
            assert!(out.contains(needle), "{out}");
        }
        assert!(err(&github, FLAGS, 4, Require).contains("not logged in"));

        // A real failure stops the update in every mode.
        let failed = err(&github, FLAGS, 1, Auto);
        assert!(
            failed.contains("did not verify") && failed.contains("porch-test-stderr"),
            "{failed}"
        );

        // Required, but gh can't pin the tag.
        assert!(err(&github, "--signer-workflow", 0, Require).contains("--source-ref"));

        // A mirror API: attestations can't be checked there.
        let mirror_err = err(&mirror, FLAGS, 0, Require);
        assert!(mirror_err.contains("PORCH_UPDATE_API"), "{mirror_err}");
        let (result, out) = run(&mirror, FLAGS, 0, Auto);
        result.unwrap();
        assert!(out.contains("Skipped the build attestation check: PORCH_UPDATE_API"));
    }

    fn release(tag: &str, names: &[&str]) -> Release {
        let assets = names.iter().map(|n| Asset {
            name: n.to_string(),
            url: format!("https://api.example/{n}"),
            browser_download_url: String::new(),
        });
        Release {
            tag_name: tag.into(),
            assets: assets.collect(),
        }
    }

    #[test]
    fn asset_selection_matches_version_and_target() {
        let arm = "porch-0.3.1-aarch64-apple-darwin.tar.gz";
        let linux = "porch-0.3.1-x86_64-unknown-linux-gnu.tar.gz";
        let r = release("v0.3.1", &["SHA256SUMS", arm, linux]);
        assert_eq!(select_asset(&r, "aarch64-apple-darwin").unwrap().name, arm);
        assert_eq!(
            select_asset(&r, "x86_64-unknown-linux-gnu").unwrap().name,
            linux
        );
        let missing = select_asset(&r, "x86_64-apple-darwin").unwrap_err();
        assert!(missing
            .to_string()
            .contains("porch-0.3.1-x86_64-apple-darwin.tar.gz"));
        // An asset from another version never matches.
        let stale = release("v0.4.0", &[arm]);
        assert!(select_asset(&stale, "aarch64-apple-darwin").is_err());
        assert!(select_asset(&release("nightly", &[]), "aarch64-apple-darwin").is_err());
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(current_target(), Some("aarch64-apple-darwin"));
        }
    }

    #[test]
    fn sums_parse_and_verify() {
        let good = sha256_hex(b"archive");
        let text = format!(
            "# comment\n{good}  porch-a.tar.gz\n{} *porch-b.tar.gz\n\n",
            sha256_hex(b"other").to_uppercase()
        );
        let sums = parse_sums(&text).unwrap();
        assert_eq!(sums.len(), 2);
        assert_eq!(sums["porch-b.tar.gz"], sha256_hex(b"other"));
        verify_checksum(b"archive", "porch-a.tar.gz", &sums).unwrap();
        verify_checksum(b"other", "porch-b.tar.gz", &sums).unwrap();
        let err = verify_checksum(b"tampered", "porch-a.tar.gz", &sums).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
        assert!(verify_checksum(b"archive", "missing.tar.gz", &sums).is_err());
        let conflicting = format!("{good}  x\n{}  x\n", sha256_hex(b"y"));
        for bad in ["abc  file", &good, &conflicting] {
            assert!(parse_sums(bad).is_err(), "{bad}");
        }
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

    /// `fixture` acts like GitHub given an expired token: 401 for any
    /// Authorization header, while anonymous requests work.
    #[cfg(unix)]
    const REJECT_TOKENS: &str = "!reject-tokens";

    /// Serve a fake GitHub API + asset host on loopback. The release lists
    /// every file, with asset URLs pointing back at this server.
    #[cfg(unix)]
    async fn fixture(
        tag: &str,
        files: BTreeMap<String, Vec<u8>>,
        expect_token: Option<&'static str>,
    ) -> String {
        use axum::{
            extract::{Path as UrlPath, State},
            http::{HeaderMap, StatusCode},
            routing::get,
            Router,
        };
        type Shared = std::sync::Arc<(serde_json::Value, BTreeMap<String, Vec<u8>>)>;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let release = serde_json::json!({
            "tag_name": tag,
            "assets": files.keys().map(|n| serde_json::json!({
                "name": n,
                "url": format!("{base}/assets/{n}"),
                "browser_download_url": format!("{base}/download/{n}"),
            })).collect::<Vec<_>>(),
        });
        let authorized = move |headers: &HeaderMap| match expect_token {
            None => Ok(()),
            Some(REJECT_TOKENS) if headers.contains_key("authorization") => {
                Err(StatusCode::UNAUTHORIZED)
            }
            Some(REJECT_TOKENS) => Ok(()),
            Some(token) => headers
                .get("authorization")
                .is_some_and(|v| v == format!("Bearer {token}").as_str())
                .then_some(())
                .ok_or(StatusCode::NOT_FOUND),
        };
        let latest = move |State(s): State<Shared>, headers: HeaderMap| async move {
            authorized(&headers)?;
            Ok::<_, StatusCode>(axum::Json(s.0.clone()))
        };
        let asset = move |State(s): State<Shared>,
                          UrlPath(name): UrlPath<String>,
                          headers: HeaderMap| async move {
            if headers
                .get("accept")
                .is_none_or(|v| v != "application/octet-stream")
            {
                return Err(StatusCode::NOT_FOUND);
            }
            authorized(&headers)?;
            s.1.get(&name).cloned().ok_or(StatusCode::NOT_FOUND)
        };
        let app = Router::new()
            .route("/repos/{owner}/{repo}/releases/latest", get(latest))
            .route("/assets/{name}", get(asset))
            .with_state(std::sync::Arc::new((release, files)));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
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

    /// A client for a release whose archive holds `porch` printing `prints`.
    #[cfg(unix)]
    async fn release_fixture(dir: &Path, version: &str, prints: &str) -> GitHub {
        let (_, files) = release_files(dir, version, prints);
        client(&fixture(&format!("v{version}"), files, None).await, None)
    }

    #[cfg(unix)]
    fn client(base: &str, token: Option<&str>) -> GitHub {
        let token = token.map(str::to_owned);
        GitHub::new(base, "owner/porch", token, Duration::from_secs(10)).unwrap()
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
        github: &GitHub,
        provenance: &Provenance,
        exe: &Path,
        app: Option<&Path>,
        args: SelfUpdateArgs,
    ) -> (Result<Outcome>, String) {
        let mut out = Vec::new();
        let result = perform(github, provenance, TARGET, exe, app, &args, &mut out).await;
        (result, String::from_utf8(out).unwrap())
    }

    /// A plain `perform` for `TARGET` with gh unavailable.
    #[cfg(unix)]
    async fn plain_update(github: &GitHub, exe: &Path) -> Result<Outcome> {
        let args = SelfUpdateArgs::default();
        update(github, &auto(), exe, None, args).await.0
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn downloads_verifies_and_installs_from_local_fixture() {
        let dir = temp("download-test");
        let (asset, files) = release_files(&dir.0, "99.1.0", "99.1.0");
        let base = fixture("v99.1.0", files.clone(), Some("secret-token")).await;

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

        // Without a token the private fixture hides the release.
        let err = plain_update(&client(&base, None), &exe).await.unwrap_err();
        assert!(err.to_string().contains("GITHUB_TOKEN"), "{err:#}");

        let github = client(&base, Some("secret-token"));
        let latest = github.latest().await.unwrap().version().unwrap();
        assert_eq!(latest.to_string(), "99.1.0");

        // --dry-run leaves everything untouched.
        let dry_run = SelfUpdateArgs {
            dry_run: true,
            ..Default::default()
        };
        let (planned, _) = update(&github, &auto(), &exe, Some(&app), dry_run).await;
        assert_eq!(planned.unwrap(), Outcome::Planned("99.1.0".into()));
        assert!(reads(&exe, "0.0.1"));

        let (outcome, _) = update(&github, &auto(), &exe, Some(&app), Default::default()).await;
        assert_eq!(outcome.unwrap(), Outcome::Updated("99.1.0".into()));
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
        let err = perform(&github, &auto(), other, &exe, None, &args, &mut out)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("aarch64-apple-darwin"), "{err:#}");

        // A tampered archive is rejected before anything is replaced.
        fake_binary(&exe, "0.0.1");
        let mut tampered = files;
        tampered.insert(asset, b"tampered".to_vec());
        let tampered = client(&fixture("v99.1.0", tampered, None).await, None);
        let err = plain_update(&tampered, &exe).await.unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err:#}");
        assert!(reads(&exe, "0.0.1"));

        // Already current: nothing is downloaded.
        let current = fixture(&format!("v{CURRENT_VERSION}"), BTreeMap::new(), None).await;
        let outcome = plain_update(&client(&current, None), &exe).await.unwrap();
        assert_eq!(outcome, Outcome::UpToDate(CURRENT_VERSION.into()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejected_token_falls_back_to_anonymous() {
        let dir = temp("reject-token-test");
        let (_, files) = release_files(&dir.0, "99.3.0", "99.3.0");
        let base = fixture("v99.3.0", files, Some(REJECT_TOKENS)).await;
        let (_, exe) = installed(&dir.0);
        let outcome = plain_update(&client(&base, Some("expired")), &exe).await;
        assert_eq!(outcome.unwrap(), Outcome::Updated("99.3.0".into()));
        assert!(reads(&exe, "99.3.0"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn porch_is_replaced_last_so_a_failed_update_is_retried() {
        let dir = temp("order-test");
        // The new porch reports the wrong version, so it fails verification.
        let github = release_fixture(&dir.0, "99.2.0", "0.0.0-broken").await;
        let (install, exe) = installed(&dir.0);
        fake_binary(&install.join("porch-tray"), "0.0.1");
        fs::write(install.join("porch-login"), "#!/bin/sh\n# old login\n").unwrap();
        let (result, out) = update(&github, &auto(), &exe, None, Default::default()).await;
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
    async fn force_does_not_downgrade_and_require_is_enforced() {
        let dir = temp("downgrade-test");
        let (_, exe) = installed(&dir.0);

        let old = client(&fixture("v0.0.1", BTreeMap::new(), None).await, None);
        let force = SelfUpdateArgs {
            force: true,
            ..Default::default()
        };
        let err = update(&old, &auto(), &exe, None, force)
            .await
            .0
            .unwrap_err();
        assert!(err.to_string().contains("does not downgrade"), "{err:#}");

        // PORCH_UPDATE_VERIFY=require with a server that isn't api.github.com
        // stops before anything is replaced.
        let github = release_fixture(&dir.0, "99.4.0", "99.4.0").await;
        let required = Provenance {
            mode: VerifyMode::Require,
            ..auto()
        };
        let (result, _) = update(&github, &required, &exe, None, Default::default()).await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("PORCH_UPDATE_VERIFY=require"), "{err}");
        assert!(reads(&exe, "0.0.1"));
    }
}
