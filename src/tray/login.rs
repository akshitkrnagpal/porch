//! "Launch at Login" for the macOS menu: the same per-user LaunchAgent
//! (`dev.porch.tray`) that `porch-login enable` writes, so either can turn
//! off what the other turned on.
//!
//! The settings window only writes or removes the file. launchd reads it at
//! the next login; loading it now would start a second menu, and unloading
//! it would quit this one if launchd started it.
use crate::integrations::xml;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

const LABEL: &str = "dev.porch.tray";

/// `~/Library/LaunchAgents/dev.porch.tray.plist`, or `PORCH_TRAY_LOGIN_FILE`
/// so a test menu never touches the real one.
pub fn file() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("PORCH_TRAY_LOGIN_FILE").filter(|p| !p.is_empty()) {
        return Ok(path.into());
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .context("HOME is not set")?;
    Ok(PathBuf::from(home)
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist")))
}

fn owned(body: &str) -> bool {
    body.contains(&format!("<string>{LABEL}</string>"))
}

pub fn enabled_at(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|body| owned(&body))
}

pub fn enabled() -> bool {
    file().is_ok_and(|path| enabled_at(&path))
}

/// The LaunchAgent that starts `program` at login, as `porch-login` writes it.
pub fn render(program: &Path, logs: &Path, state_dir: Option<&str>) -> String {
    let log = xml(&logs.join("tray.log").to_string_lossy());
    let env = state_dir.map_or(String::new(), |dir| {
        format!(
            "\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>PORCH_STATE_DIR</key>\n\t\t<string>{}</string>\n\t</dict>\n",
            xml(dir)
        )
    });
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{program}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<false/>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
{env}</dict>
</plist>
"#,
        program = xml(&program.to_string_lossy()),
    )
}

/// Turn login startup on or off for `path`.
pub fn set_at(path: &Path, on: bool, program: &Path, logs: &Path) -> Result<()> {
    if let Ok(body) = std::fs::read_to_string(path) {
        if !owned(&body) {
            bail!(
                "refusing to modify unrelated startup file: {}",
                path.display()
            );
        }
    }
    if !on {
        return match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        };
    }
    let dir = path.parent().context("startup file has no directory")?;
    std::fs::create_dir_all(dir)?;
    // Best effort: launchd still starts the menu without its log.
    let _ = std::fs::create_dir_all(logs);
    let state = std::env::var("PORCH_STATE_DIR")
        .ok()
        .filter(|d| !d.is_empty());
    let body = render(program, logs, state.as_deref());
    let name = path
        .file_name()
        .context("startup file has no name")?
        .to_string_lossy();
    crate::state::atomic_write_in(dir, &name, body.as_bytes())
}

pub fn set(on: bool) -> Result<()> {
    let program = std::env::current_exe().context("cannot locate porch-tray")?;
    let program = program.canonicalize().unwrap_or(program);
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    let logs = PathBuf::from(home).join("Library/Logs/Porch");
    set_at(&file()?, on, &program, &logs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_on_and_off_and_leaves_other_files_alone() {
        let dir = std::env::temp_dir().join(format!("porch-login-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("LaunchAgents/dev.porch.tray.plist");
        let program = Path::new("/Apps/Porch & Co.app/Contents/MacOS/porch-tray");
        assert!(!enabled_at(&path));
        set_at(&path, true, program, &dir.join("logs")).unwrap();
        assert!(enabled_at(&path));
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(
            body.contains("<string>/Apps/Porch &amp; Co.app/Contents/MacOS/porch-tray</string>")
        );
        assert!(body.contains("<key>RunAtLoad</key>\n\t<true/>"));
        set_at(&path, false, program, &dir.join("logs")).unwrap();
        assert!(!enabled_at(&path));
        // Off when already off is fine.
        set_at(&path, false, program, &dir.join("logs")).unwrap();

        std::fs::write(&path, "<plist><string>com.example.other</string></plist>").unwrap();
        assert!(!enabled_at(&path));
        assert!(set_at(&path, true, program, &dir.join("logs")).is_err());
        assert!(set_at(&path, false, program, &dir.join("logs")).is_err());
        assert!(path.exists(), "an unrelated file is never removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keeps_an_isolated_state_directory() {
        let body = render(
            Path::new("/bin/porch-tray"),
            Path::new("/logs"),
            Some("/tmp/p"),
        );
        assert!(body.contains("<key>PORCH_STATE_DIR</key>\n\t\t<string>/tmp/p</string>"));
        let body = render(Path::new("/bin/porch-tray"), Path::new("/logs"), None);
        assert!(!body.contains("EnvironmentVariables"));
    }
}
