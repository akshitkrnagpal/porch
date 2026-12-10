//! First-run behavior: defaults, port conflicts, listen checks, stale cleanup,
//! proxy upgrades, setup and doctor --fix. Every case uses isolated state and
//! never binds the real default port 7462.
#![cfg(unix)]
mod common;
use common::{kill, read_json, spawn_quiet, stderr, stdout, Args};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

struct Sandbox {
    root: PathBuf,
    /// Slot whose top Porch assigns app ports from (see `common::app_ports`).
    apps: u16,
}
impl Sandbox {
    fn new() -> Self {
        let root = common::temp_dir("first-run");
        std::fs::create_dir_all(root.join("state")).unwrap();
        Self {
            root,
            apps: common::free_port(),
        }
    }
    /// A command without PORCH_PORT, so saved settings decide the port.
    fn command(&self, args: impl Args) -> Command {
        let mut c = common::porch(self.root.join("state"));
        c.args(args.args())
            .current_dir(&self.root)
            .env_remove("PORCH_PORT")
            .env_remove("PORTLESS_PORT")
            .env_remove("PORCH_HTTPS")
            .env("PORCH_APP_PORTS", common::app_ports(self.apps))
            .env("PORCH_SKIP_TRUST", "1")
            .env("CI", "1")
            .stdin(Stdio::null());
        c
    }
    fn run(&self, args: impl Args) -> Output {
        self.command(args).output().unwrap()
    }
    fn ok(&self, args: impl Args) -> (String, String) {
        let args = args.args();
        let o = self.run(args.clone());
        let (out, err) = (stdout(&o), stderr(&o));
        assert!(o.status.success(), "{args:?}: {out}\n{err}");
        (out, err)
    }
    fn out(&self, args: impl Args) -> String {
        self.ok(args).0
    }
    /// Save settings on a free high port so tests never touch 7462.
    fn save_port(&self, port: u16, extra: Value) {
        let mut v =
            json!({"port": port, "tls": false, "tlds": ["localhost"], "unprivileged": true});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        std::fs::write(self.root.join("state/proxy.json"), v.to_string()).unwrap();
    }
    fn settings(&self) -> Value {
        read_json(self.root.join("state/proxy.json"))
    }
    fn state(&self) -> Value {
        std::fs::read(self.root.join("state/state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| json!({"routes": []}))
    }
    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.root.join("state").join(name))
            .unwrap_or_default()
            .trim()
            .to_owned()
    }
    fn wait_for(&self, what: &str, f: impl FnMut() -> bool) {
        common::wait_for(what, Duration::from_secs(20), f);
    }
    fn status(&self) -> String {
        self.out("proxy status").trim().to_owned()
    }
    /// The health `porch list` shows for `name`, or `None` without a route.
    fn health(&self, name: &str) -> Option<String> {
        let v: Value = serde_json::from_str(&self.out("list --json")).unwrap();
        v["routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name)
            .map(|r| r["health"].as_str().unwrap().to_owned())
    }
    fn wait_health(&self, name: &str, want: Option<&str>) {
        self.wait_for(&format!("{name} health {want:?}"), || {
            self.health(name).as_deref() == want
        });
    }
    /// Launch a server app; returns its launcher and the app's pid.
    fn launch_server(&self, name: &str) -> (std::process::Child, u32) {
        std::fs::write(
            self.root.join("serve.py"),
            "import os,socket,time\ns=socket.socket()\ns.bind(('127.0.0.1',int(os.environ['PORT'])))\ns.listen()\nwhile True: time.sleep(1)\n",
        )
        .unwrap();
        let child = spawn_quiet(&mut self.command([name, "python3", "serve.py"]));
        let mut app = 0;
        self.wait_for("app child", || {
            app = self.state()["owners"][name]["child"].as_u64().unwrap_or(0) as u32;
            app != 0
        });
        self.wait_health(name, Some("ok"));
        (child, app)
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.run("proxy stop");
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
/// A port whose next few neighbors are free too, outside the ephemeral range
/// that concurrently running tests allocate from.
fn quiet_port() -> u16 {
    // A private slot from the shared allocator, so neither concurrent test
    // binaries nor Porch's next-free-port probes from other tests reach it.
    // Tests here occupy a few ports above it, so those must be free too.
    loop {
        let p = common::free_port();
        if common::bindable(&(p..p + 6).collect::<Vec<_>>()) {
            return p;
        }
    }
}
/// Occupy a specific port on every interface like a real server does
/// (`SO_REUSEADDR`), from a child process that owns the listener.
fn hold(port: u16) -> common::ChildListener {
    common::ChildListener::bind("0.0.0.0", port, true)
        .unwrap_or_else(|e| panic!("cannot hold port {port}: {e}"))
        .0
}
/// A quiet port, already occupied by a process this test owns.
fn held_port() -> (u16, common::ChildListener) {
    let port = quiet_port();
    (port, hold(port))
}
/// A sandbox with settings saved on a quiet port.
fn saved() -> Sandbox {
    let s = Sandbox::new();
    s.save_port(quiet_port(), json!({}));
    s
}

#[test]
fn default_is_plain_http_on_7462_without_privileges() {
    let s = Sandbox::new();
    assert_eq!(
        s.out("get web --no-worktree").trim(),
        "http://web.localhost:7462"
    );
    let v: Value = serde_json::from_str(&s.out("list --json")).unwrap();
    assert_eq!(v["proxy"]["port"], 7462);
    assert_eq!(v["proxy"]["tls"], false);
    assert_eq!(v["proxy"]["unprivileged"], true);
}

/// Could a non-root user bind port 80 on every address right now?
fn port_80_bindable_without_sudo() -> bool {
    (unsafe { libc::geteuid() } != 0) && std::net::TcpListener::bind("0.0.0.0:80").is_ok()
}

#[test]
fn fresh_install_uses_port_free_urls_only_when_no_sudo_is_needed() {
    let s = Sandbox::new();
    let before = port_80_bindable_without_sudo();
    let out = s
        .command("get web --no-worktree")
        .env("PORCH_CLEAN_URLS", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let url = stdout(&out).trim().to_owned();
    // Port 80 can be taken or freed by other programs (or parallel tests)
    // between Porch's check and ours, so require agreement only when the
    // answer is the same before and after Porch decided.
    let after = port_80_bindable_without_sudo();
    assert!(
        url == "http://web.localhost" || url == "http://web.localhost:7462",
        "{url}"
    );
    if after && before {
        assert_eq!(url, "http://web.localhost");
    } else if !after && !before {
        assert_eq!(url, "http://web.localhost:7462");
    }
    // Opting out keeps the high port.
    assert_eq!(
        s.out("get web --no-worktree").trim(),
        "http://web.localhost:7462"
    );
}

#[test]
fn high_port_implies_no_hosts_sync_even_for_legacy_settings() {
    let s = Sandbox::new();
    let port = quiet_port();
    // Legacy hand-edited setting: high port with hosts sync left on.
    s.save_port(port, json!({"unprivileged": false}));
    s.ok("proxy start");
    assert_eq!(s.settings()["port"], port);
    assert_eq!(s.settings()["unprivileged"], true);
}

#[test]
fn busy_saved_port_moves_to_next_free_port_and_names_owner() {
    let s = Sandbox::new();
    let (port, held) = held_port();
    s.save_port(port, json!({}));
    let (_, err) = s.ok("proxy start");
    assert!(err.contains(&format!("Port {port} is used by")), "{err}");
    // The owner is the process holding the port.
    assert!(err.contains(&format!("pid {}", held.pid())), "{err}");
    let moved = s.settings()["port"].as_u64().unwrap() as u16;
    assert_ne!(moved, port);
    assert_ne!(moved, 7463);
    assert_eq!(s.status(), "running");
}

#[test]
fn explicit_busy_port_fails_with_owner_and_command() {
    let s = Sandbox::new();
    let (port, held) = held_port();
    let o = s.run(format!("proxy start --port {port}"));
    assert!(!o.status.success());
    let err = stderr(&o);
    assert!(err.contains("unavailable"), "{err}");
    assert!(err.contains(&format!("pid {}", held.pid())), "{err}");
    assert!(err.contains("`porch proxy start --port "), "{err}");
    assert!(!s.root.join("state/proxy.ready").exists());
}

#[test]
fn app_that_ignores_port_produces_listen_warning() {
    use std::{io::BufRead, os::fd::AsRawFd, os::unix::process::CommandExt};
    let s = saved();
    // A separately started proxy does not inherit the app's listener below.
    s.ok("proxy start");
    // The app's wrong-port listener exists before Porch's listen timer starts:
    // it is created here and inherited by Porch and then the app, so the
    // diagnosis never races the app's startup. The app stays up until the
    // warning is observed. Only this test's Porch child may inherit it.
    let other = quiet_port();
    let listener = std::net::TcpListener::bind(("127.0.0.1", other)).unwrap();
    let fd = listener.as_raw_fd();
    let mut command = s.command(["wrong", "python3", "-c", "import time;time.sleep(60)"]);
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut porch = command
        .env("PORCH_LISTEN_TIMEOUT", "1.5")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(listener);
    let (lines, received) = std::sync::mpsc::channel();
    let stderr = porch.stderr.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stderr)
            .lines()
            .map_while(Result::ok)
        {
            if lines.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut err = String::new();
    while !err.contains("`porch run --app-port") {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(line) = received.recv_timeout(left) else {
            break;
        };
        err.push_str(&line);
        err.push('\n');
    }
    kill(porch.id() as i32, libc::SIGTERM);
    let _ = porch.wait();
    assert!(err.contains("nothing is listening on port"), "{err}");
    assert!(
        err.contains(&format!("listening on {other} instead")),
        "{err}"
    );
    assert!(err.contains("`porch run --app-port"), "{err}");
}

#[test]
fn listen_check_is_silent_for_correct_apps_and_can_be_disabled() {
    let s = saved();
    // The app exits once Porch's listen check has connected, so the check's
    // outcome never depends on how long the app or the check takes to start.
    // The deadline only bounds a broken check; a passing run never waits it out.
    std::fs::write(
        s.root.join("good.py"),
        "import os,socket\ns=socket.socket()\ns.bind(('127.0.0.1',int(os.environ['PORT'])))\ns.listen()\ns.accept()\n",
    )
    .unwrap();
    let o = s
        .command("good python3 good.py")
        .env("PORCH_LISTEN_TIMEOUT", "60")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(!stderr(&o).contains("nothing is listening"));
    let o = s
        .command(["off", "python3", "-c", "import time;time.sleep(1.5)"])
        .env("PORCH_LISTEN_TIMEOUT", "0")
        .output()
        .unwrap();
    assert!(!stderr(&o).contains("nothing is listening"));
}

#[test]
fn killing_the_app_removes_its_route_and_list_shows_health() {
    let s = saved();
    let (mut launcher, app) = s.launch_server("killed");
    assert!(s.out("list").contains("HEALTH"));
    kill(app as i32, libc::SIGKILL);
    launcher.wait().unwrap();
    s.wait_health("killed", None);
}

#[test]
fn dead_launcher_route_is_pruned_automatically() {
    let s = saved();
    let pid = std::process::id();
    let state = json!({
        "routes": [
            {"name": "ghost", "target": "http://127.0.0.1:1", "pid": pid},
            {"name": "static", "target": "http://127.0.0.1:2", "pid": null}
        ],
        "owners": {"ghost": {"pid": pid, "started": "not this process", "child": null}}
    });
    std::fs::write(s.root.join("state/state.json"), state.to_string()).unwrap();
    assert_eq!(s.health("ghost"), None);
    assert_eq!(s.health("static").as_deref(), Some("not listening"));
    assert!(s.state()["routes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["name"] != "ghost"));
}

#[test]
fn a_running_launch_restarts_a_crashed_proxy_but_not_a_stopped_one() {
    let s = saved();
    let (mut launcher, app) = s.launch_server("guarded");
    let crashed: i32 = s.file("proxy.pid").parse().unwrap();
    kill(crashed, libc::SIGKILL);
    s.wait_for("proxy restart", || {
        s.file("proxy.pid")
            .parse::<i32>()
            .is_ok_and(|p| p != crashed)
            && s.status() == "running"
    });
    // A deliberate stop stays stopped.
    s.ok("proxy stop");
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(s.status(), "stopped");
    kill(-(app as i32), libc::SIGTERM);
    let _ = launcher.wait();
}

#[test]
fn stopped_launch_is_reported_and_doctor_fix_terminates_it() {
    let s = saved();
    let (mut launcher, app) = s.launch_server("frozen");
    kill(-(app as i32), libc::SIGSTOP);
    s.wait_health("frozen", Some("stopped"));
    // Without consent nothing is terminated.
    let o = s.run("doctor --fix");
    let out = stdout(&o);
    // The problem remains, so doctor fails.
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(out.contains("frozen"), "{out}");
    assert!(out.contains("porch doctor --fix --yes"), "{out}");
    assert_eq!(s.health("frozen").as_deref(), Some("stopped"));
    let out = s.out("doctor --fix --yes");
    assert!(out.contains("terminated the launch"), "{out}");
    launcher.wait().unwrap();
    s.wait_health("frozen", None);
    s.wait_for("app exit", || !porch::state::alive(app));
}

#[test]
fn outdated_proxy_restarts_transparently_and_keeps_routes() {
    let s = saved();
    s.ok("alias kept 45678");
    s.ok("proxy start");
    let before = s.file("proxy.pid");
    assert_eq!(s.file("proxy.version"), env!("CARGO_PKG_VERSION"));
    std::fs::write(s.root.join("state/proxy.version"), "0.0.1").unwrap();
    let (_, err) = s.ok("proxy start");
    assert!(err.contains("Restarting the Porch proxy"), "{err}");
    assert_ne!(s.file("proxy.pid"), before);
    assert_eq!(s.file("proxy.version"), env!("CARGO_PKG_VERSION"));
    // The restart isn't a deliberate stop: launchers still restart it after a crash.
    assert!(!s.root.join("state/proxy.stopped").exists());
    assert!(s.out("list").contains("kept.localhost"));
    // Same version: no restart.
    let pid = s.file("proxy.pid");
    s.ok("proxy start");
    assert_eq!(s.file("proxy.pid"), pid);
}

#[test]
fn setup_yes_and_doctor_fix_yes_run_cleanly_and_idempotently() {
    let s = Sandbox::new();
    let port = quiet_port();
    for _ in 0..2 {
        let out = s.out(format!("setup --yes --port {port}"));
        for expected in [
            "Porch is ready",
            "plain HTTP, no sudo",
            "Start at login: off",
            "porch run",
        ] {
            assert!(out.contains(expected), "{out}");
        }
        assert_eq!(s.settings()["port"], port);
        assert_eq!(s.status(), "running");
    }
    let out = s.out("doctor --fix --yes");
    assert!(out.contains("No problems found"), "{out}");
}

#[test]
fn setup_avoids_a_busy_port_and_doctor_fix_moves_a_stopped_proxy() {
    let s = Sandbox::new();
    let (port, held) = held_port();
    s.save_port(port, json!({}));
    let out = s.out("setup --yes");
    assert!(out.contains(&format!("Port {port} is used by")), "{out}");
    let moved = s.settings()["port"].as_u64().unwrap() as u16;
    assert_ne!(moved, port);
    s.ok("proxy stop");
    drop(held);
    // Now occupy the new port while the proxy is stopped.
    let _held = hold(moved);
    let out = s.out("doctor --fix --yes");
    assert!(
        out.contains(&format!("proxy port {moved} is used by")),
        "{out}"
    );
    assert!(out.contains("moved Porch to port"), "{out}");
    assert_ne!(s.settings()["port"], moved);
}

/// Sharing's own login item (`porch discovery autostart enable`, no sudo)
/// doesn't make `porch setup --yes` install the system startup service, and
/// keeping the default leaves that login item alone.
#[test]
fn setup_keeps_discovery_autostart_separate_from_the_startup_service() {
    let s = saved();
    let bin = s.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // Anything that would install a system service fails loudly and leaves a trace.
    let log = s.root.join("tools.log");
    for tool in ["sudo", "launchctl", "systemctl"] {
        let script = format!(
            "#!/bin/sh\necho {tool} \"$@\" >> \"{}\"\nexit 1\n",
            log.display()
        );
        common::write_executable(&bin.join(tool), &script);
    }
    let autostart = s.root.join("dev.porch.discovery.plist");
    std::fs::write(
        &autostart,
        format!(
            "<plist><dict><key>Label</key><string>dev.porch.discovery</string><key>PORCH_STATE_DIR</key><string>{}</string></dict></plist>",
            s.root.join("state").display()
        ),
    )
    .unwrap();
    let service = s.root.join("service.plist");
    let o = s
        .command("setup --yes")
        .env("PORCH_SERVICE_PLATFORM", "macos")
        .env("PORCH_DISCOVERY_AUTOSTART_FILE", &autostart)
        .env("PORCH_SERVICE_FILE", &service)
        .env("PATH", common::path_with(&bin))
        .output()
        .unwrap();
    let out = stdout(&o);
    let _ = s.run("proxy stop");
    assert!(o.status.success(), "{out}{}", stderr(&o));
    assert!(out.contains("Start at login: off"), "{out}");
    assert!(
        !service.exists(),
        "setup installed a service nobody asked for"
    );
    assert!(autostart.exists(), "setup removed sharing's login item");
    let tools = std::fs::read_to_string(log).unwrap_or_default();
    assert!(!tools.contains("sudo"), "setup ran sudo: {tools}");
}

/// `porch setup` replacing an old startup service when launchctl refuses the
/// new one, after the install has already stopped the running proxy for it.
/// With `hold`, launchctl also occupies the proxy port, so the proxy can't be
/// started again. Returns setup's output and launchctl's log.
fn setup_with_refused_service(s: &Sandbox, hold: bool) -> (Output, String) {
    let bin = s.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = s.root.join("launchctl.log");
    let holder = s.root.join("holder.pid");
    let port = s.settings()["port"].as_u64().unwrap();
    let script = format!(
        "#!/bin/sh\n\
         echo launchctl \"$@\" >> '{log}'\n\
         if [ \"$1\" = bootstrap ] && [ {hold} = 1 ] && [ ! -e '{holder}' ]; then\n\
         python3 -c 'import socket,sys,time\ns=socket.socket()\ns.bind((\"127.0.0.1\",int(sys.argv[1])))\ns.listen()\ntime.sleep(120)' {port} >/dev/null 2>&1 &\n\
         echo $! > '{holder}'\n\
         sleep 1\n\
         fi\n\
         exit 5\n",
        log = log.display(),
        holder = holder.display(),
        hold = u8::from(hold),
    );
    common::write_executable(&bin.join("launchctl"), &script);
    // A record from Porch 0.5.2 or earlier (no scope): setup replaces that
    // service with one that runs as you, even with --yes.
    let state = s.root.join("state");
    let plist = s.root.join("service.plist");
    let record =
        json!({"platform": "macos", "path": plist, "state_dir": state, "settings": {"port": port}});
    std::fs::write(state.join("service.json"), record.to_string()).unwrap();
    let o = s
        .command("setup --yes")
        .env("PORCH_SERVICE_PLATFORM", "macos")
        .env("PORCH_SERVICE_FILE", &plist)
        .env("PORCH_SYSTEM_SERVICE_FILE", s.root.join("system.plist"))
        .env("PATH", common::path_with(&bin))
        .output()
        .unwrap();
    if let Some(pid) = std::fs::read_to_string(&holder)
        .ok()
        .and_then(|p| p.trim().parse().ok())
    {
        kill(pid, 9);
    }
    (o, std::fs::read_to_string(log).unwrap_or_default())
}

/// Issue #63: setup must not report "Porch is ready" with the proxy stopped.
#[test]
fn setup_restarts_the_proxy_when_the_service_manager_refuses_the_service() {
    let s = saved();
    let (o, log) = setup_with_refused_service(&s, false);
    let (out, err) = (stdout(&o), stderr(&o));
    assert!(o.status.success(), "{out}{err}");
    assert!(log.contains("launchctl bootstrap"), "{log}");
    assert!(out.contains("Start at login was not set up"), "{out}");
    assert!(err.contains("the proxy was started again"), "{err}");
    assert!(out.contains("Porch is ready"), "{out}");
    assert!(out.contains("Start at login: off"), "{out}");
    assert_eq!(s.status(), "running");
    let list: Value = serde_json::from_str(&s.out("list --json")).unwrap();
    assert_eq!(list["running"], true, "{list}");
}

#[test]
fn setup_fails_naming_the_stopped_proxy_when_it_cannot_come_back() {
    let s = saved();
    let (o, _) = setup_with_refused_service(&s, true);
    let (out, err) = (stdout(&o), stderr(&o));
    assert!(!o.status.success(), "{out}{err}");
    assert!(!out.contains("Porch is ready"), "{out}");
    assert!(
        out.contains("The running proxy was stopped to hand it to the startup service"),
        "{out}"
    );
    assert!(err.contains("porch proxy start"), "{err}");
}

/// A launchctl that accepts every service and logs its calls to
/// `launchctl.log`; `print` fails, so no service ever looks loaded.
fn fake_launchctl(s: &Sandbox) -> PathBuf {
    let bin = s.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = format!(
        "#!/bin/sh\necho launchctl \"$@\" >> '{}'\n[ \"$1\" = print ] && exit 1\nexit 0\n",
        s.root.join("launchctl.log").display()
    );
    common::write_executable(&bin.join("launchctl"), &script);
    bin
}
/// `porch ARGS` with the macOS startup service pointed into the sandbox.
fn with_service(s: &Sandbox, bin: &std::path::Path, args: impl Args) -> Output {
    s.command(args)
        .env("PORCH_SERVICE_PLATFORM", "macos")
        .env("PORCH_SERVICE_FILE", s.root.join("service.plist"))
        .env("PORCH_SYSTEM_SERVICE_FILE", s.root.join("system.plist"))
        .env("PATH", common::path_with(bin))
        .output()
        .unwrap()
}

/// Issue #64: keeping start at login on while setup changes the port updates
/// the startup service; an unchanged rerun leaves it alone.
#[test]
fn setup_updates_the_startup_service_only_when_its_settings_change() {
    let s = saved();
    let bin = fake_launchctl(&s);
    let log = s.root.join("launchctl.log");
    let old = s.settings()["port"].as_u64().unwrap();
    let o = with_service(&s, &bin, format!("service install --port {old}"));
    assert!(o.status.success(), "{}", stderr(&o));
    let service = |key: &str| read_json(s.root.join("state/service.json"))["settings"][key].clone();
    assert_eq!(service("port"), old);

    // Same settings: the service is not reinstalled or restarted.
    let before = std::fs::read_to_string(&log).unwrap();
    let o = with_service(&s, &bin, format!("setup --yes --port {old}"));
    let out = stdout(&o);
    assert!(o.status.success(), "{out}{}", stderr(&o));
    assert!(out.contains("Start at login: on"), "{out}");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), before);
    assert_eq!(service("port"), old);

    // A new port: the service definition and its record follow.
    let new = quiet_port();
    let o = with_service(&s, &bin, format!("setup --yes --port {new}"));
    let out = stdout(&o);
    assert!(o.status.success(), "{out}{}", stderr(&o));
    assert!(out.contains("Start at login: on"), "{out}");
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls[before.len()..].contains("launchctl bootstrap"),
        "{calls}"
    );
    assert_eq!(s.settings()["port"], new);
    assert_eq!(service("port"), new);
    let plist = std::fs::read_to_string(s.root.join("service.plist")).unwrap();
    assert!(
        plist.contains(&format!("<string>{new}</string>")),
        "{plist}"
    );
    assert!(
        !plist.contains(&format!("<string>{old}</string>")),
        "{plist}"
    );
}

/// Turn on discovery on loopback, sharing apps or only the catalog.
fn enable_discovery(s: &Sandbox, share_apps: bool) {
    let port = common::free_port();
    let mut args = format!("discovery enable --bind 127.0.0.1 --port {port} --no-advertise");
    if share_apps {
        args.push_str(" --share-apps");
    }
    s.ok(args);
}
fn discovery_config(s: &Sandbox) -> Value {
    let status: Value = serde_json::from_str(&s.out("discovery status --json")).unwrap();
    status["config"].clone()
}

/// Issue #65: discovery without app access is not reported as sharing apps.
#[test]
fn setup_reports_catalog_only_discovery_as_not_sharing_apps() {
    let s = saved();
    enable_discovery(&s, false);
    let o = s.run("setup --yes");
    let _ = s.run("discovery disable");
    let out = stdout(&o);
    assert!(o.status.success(), "{out}{}", stderr(&o));
    assert!(!out.contains("Sharing with your machines: on"), "{out}");
    assert!(
        out.contains("Sharing with your machines: catalog only"),
        "{out}"
    );
}

/// Issue #65: a non-interactive rerun keeps a catalog-only discovery config.
#[test]
fn setup_yes_keeps_a_catalog_only_discovery_config() {
    let s = saved();
    enable_discovery(&s, false);
    let o = s.run("setup --yes");
    let config = discovery_config(&s);
    let _ = s.run("discovery disable");
    assert!(o.status.success(), "{}{}", stdout(&o), stderr(&o));
    assert!(config.is_object(), "setup turned discovery off: {config}");
    assert_eq!(config["share_apps"], false, "{config}");
}

/// `porch setup ARGS` on a terminal, answering its prompts from `answers`.
fn setup_on_a_terminal(s: &Sandbox, args: &str, answers: &str) -> Output {
    use std::os::fd::{FromRawFd, OwnedFd};
    let (mut master, mut slave) = (0, 0);
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let mut tty = std::fs::File::from(master);
    std::io::Write::write_all(&mut tty, answers.as_bytes()).unwrap();
    let o = s
        .command(format!("setup {args}"))
        .env_remove("CI")
        .stdin(Stdio::from(slave))
        .output()
        .unwrap();
    drop(tty);
    o
}

/// Issue #65: answering yes to sharing apps turns on app access for a
/// discovery agent that only shared its catalog.
#[test]
fn setup_shares_apps_when_asked_with_discovery_already_on() {
    let s = saved();
    enable_discovery(&s, false);
    let port = s.settings()["port"].as_u64().unwrap();
    // --no-https skips the HTTPS question; then the port, start at login, sharing.
    let o = setup_on_a_terminal(&s, &format!("--no-https --port {port}"), "\n\ny\n");
    let config = discovery_config(&s);
    let _ = s.run("discovery disable");
    let out = stdout(&o);
    assert!(o.status.success(), "{out}{}", stderr(&o));
    assert!(out.contains("Share your apps"), "{out}");
    assert!(out.contains("Sharing with your machines: on"), "{out}");
    assert_eq!(config["share_apps"], true, "{config}");
}
