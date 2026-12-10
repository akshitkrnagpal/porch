//! The menu's own settings, kept in `tray.json` in the state directory, and
//! the update check's result.
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const FILE: &str = "tray.json";
/// How often the menu checks for a new release while automatic checks are on.
pub const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// Check GitHub for a newer release once a day.
    pub check_updates: bool,
    /// When the last check succeeded, in seconds since the Unix epoch.
    pub last_check: Option<u64>,
}
impl Default for Prefs {
    fn default() -> Self {
        Self {
            check_updates: true,
            last_check: None,
        }
    }
}
impl Prefs {
    pub fn load() -> Self {
        let dir = crate::state::dir();
        if dir.as_os_str().is_empty() {
            return Self::default();
        }
        std::fs::read(dir.join(FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }
    pub fn save(&self) -> anyhow::Result<()> {
        crate::state::atomic_write(FILE, &serde_json::to_vec_pretty(self)?)
    }
    /// How long until the next automatic check is due (zero when it is now),
    /// or `None` with automatic checks off.
    pub fn check_due_in(&self, now: u64) -> Option<Duration> {
        if !self.check_updates {
            return None;
        }
        let next = self
            .last_check
            .filter(|last| *last <= now)
            .map_or(now, |last| last.saturating_add(CHECK_EVERY.as_secs()));
        Some(Duration::from_secs(next.saturating_sub(now)))
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Where an update stands, as the menu and the settings window show it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    #[default]
    Unknown,
    Checking,
    UpToDate,
    Available(String),
    Installing(String),
    /// Installed; the menu runs the old build until it restarts.
    Installed(String),
    Failed(String),
}
impl UpdateStatus {
    pub fn busy(&self) -> bool {
        matches!(self, Self::Checking | Self::Installing(_))
    }
}

/// `porch self-update --check --json`.
#[derive(Debug, Deserialize)]
pub struct Check {
    pub latest: String,
    pub update_available: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_checks_run_daily_and_can_be_turned_off() {
        let day = CHECK_EVERY.as_secs();
        let never = Prefs::default();
        assert_eq!(never.check_due_in(1_000), Some(Duration::ZERO));
        let checked = Prefs {
            last_check: Some(1_000),
            ..Prefs::default()
        };
        assert_eq!(checked.check_due_in(1_000), Some(CHECK_EVERY));
        assert_eq!(checked.check_due_in(1_000 + day), Some(Duration::ZERO));
        // A clock that went backwards checks now rather than in days.
        assert_eq!(checked.check_due_in(10), Some(Duration::ZERO));
        let off = Prefs {
            check_updates: false,
            ..checked
        };
        assert_eq!(off.check_due_in(1_000 + day), None);
    }

    #[test]
    fn missing_fields_keep_their_defaults() {
        let prefs: Prefs = serde_json::from_str("{}").unwrap();
        assert_eq!(prefs, Prefs::default());
        let check: Check = serde_json::from_str(
            r#"{"current":"0.10.1","latest":"0.11.0","update_available":true,"command":"porch self-update"}"#,
        )
        .unwrap();
        assert!(check.update_available);
        assert_eq!(check.latest, "0.11.0");
    }
}
