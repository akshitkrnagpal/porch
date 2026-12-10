//! Fake executable acceptance tests: never mutate machine hosts, trust, services or tunnels.
#![cfg(unix)]
mod common;
use common::{check, read_json, run_with_input, spawn_quiet, stderr, stdout, Args};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};
/// A real "Porch Local CA" certificate; its SHA-1 was computed with `openssl x509 -fingerprint -sha1`.
const PORCH_CA: &str = include_str!("fixtures/porch-ca.pem");
const PORCH_CA_SHA1: &str = "8B7699335C1F0EDA581E025A5F45400A8BEF9354";
/// One test at a time.
fn serial() -> MutexGuard<'static, ()> {
    static TEST_LOCK: Mutex<()> = Mutex::new(());
    TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}
struct Sandbox {
    dir: PathBuf,
    path: String,
    port: u16,
}
impl Sandbox {
    fn new() -> Self {
        let dir = common::temp_dir("integrations");
        for sub in ["bin", "state", "home"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        fs::write(dir.join("hosts"), "127.0.0.1 localhost\n# retain me\n").unwrap();
        let path = common::path_with(&dir.join("bin"));
        let port = common::free_port();
        Self { dir, path, port }
    }
    /// A fake `name` on PATH that logs its arguments, then runs `script`
    /// (Python, with the arguments in `a`).
    fn fake(&self, name: &str, script: &str) {
        let p = self.dir.join("bin").join(name);
        common::write_executable(&p,&format!("#!/usr/bin/env python3\nimport os,sys,json,time\na=sys.argv[1:]\nwith open(os.environ['PORCH_TEST_LOG'],'a') as f:f.write(json.dumps([os.path.basename(sys.argv[0])]+a)+'\\n')\n{script}\n"));
    }
    fn cmd(&self) -> Command {
        let mut c = common::porch_on(self.dir.join("state"), self.port);
        c.env("PORCH_HOSTS_FILE", self.dir.join("hosts"))
            .env("PORCH_SERVICE_FILE", self.dir.join("service"))
            .env("PORCH_SYSTEM_SERVICE_FILE", self.dir.join("system-service"))
            .env("PORCH_TRUST_DIR", self.dir.join("trust"))
            .env("HOME", self.dir.join("home"))
            .env("PORCH_TEST_ROOT", &self.dir)
            .env("PORCH_TEST_LOG", self.dir.join("log"))
            .env("PATH", &self.path);
        c
    }
    fn run(&self, args: impl Args) -> Output {
        self.cmd().args(args.args()).output().unwrap()
    }
    /// Run with extra environment variables.
    fn with(&self, vars: &[(&str, &str)], args: impl Args) -> Output {
        let mut c = self.cmd();
        c.envs(vars.iter().copied());
        c.args(args.args()).output().unwrap()
    }
    /// Run on a trust `platform`.
    fn trust(&self, platform: &str, args: impl Args) -> Output {
        self.with(&[("PORCH_TRUST_PLATFORM", platform)], args)
    }
    fn ok(&self, args: impl Args) -> Output {
        let args = args.args();
        let out = self.run(args.clone());
        assert!(
            out.status.success(),
            "{args:?}: {}\nproxy log: {}",
            stderr(&out),
            fs::read_to_string(self.dir.join("state/proxy.log")).unwrap_or_default()
        );
        out
    }
    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("log")).unwrap_or_default()
    }
    fn write(&self, name: &str, contents: impl AsRef<[u8]>) {
        fs::write(self.dir.join(name), contents).unwrap();
    }
    fn exists(&self, name: &str) -> bool {
        self.dir.join(name).exists()
    }
    fn json(&self, name: &str) -> Value {
        read_json(self.dir.join(name))
    }
    fn route_names(&self) -> Vec<String> {
        let state = self.json("state/state.json");
        let routes = state["routes"].as_array().unwrap();
        routes
            .iter()
            .map(|r| r["name"].as_str().unwrap().to_owned())
            .collect()
    }
    fn files(&self, dir: &str) -> Vec<String> {
        fs::read_dir(self.dir.join(dir))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }
    fn write_ca(&self) {
        self.write("state/ca.pem", PORCH_CA);
    }
    /// A fake `security` whose keychains hold the fixture CA, plus `extra`.
    fn fake_security(&self, extra: &str) {
        self.fake(
            "security",
            &format!("if a[0]=='find-certificate':print('SHA-1 hash: {PORCH_CA_SHA1}')\n{extra}"),
        );
    }
    /// Replace the CA with a new self-signed "Porch Local CA"; false without openssl.
    fn new_ca(&self) -> bool {
        Command::new("openssl")
            .args("req -x509 -newkey rsa:2048 -nodes -days 1 -subj".split(' '))
            .args(["/CN=Porch Local CA", "-keyout"])
            .arg(self.dir.join("state/ca-key.pem"))
            .arg("-out")
            .arg(self.dir.join("state/ca.pem"))
            .output()
            .is_ok_and(|o| o.status.success())
    }
    /// Seed a per-user Linux trust record covering the shared NSS database.
    fn linux_user_trust(&self) -> PathBuf {
        self.write_ca();
        let db = self.dir.join("home/.pki/nssdb");
        fs::create_dir_all(&db).unwrap();
        let record = json!({
            "platform": "linux",
            "fingerprint": PORCH_CA_SHA1,
            "installed": null,
            "update": null,
            "windows": false,
            "scope": "user",
            "nss_dbs": [db],
        });
        self.write("state/trust.json", record.to_string());
        db
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.run("proxy stop");
        let _ = fs::remove_dir_all(&self.dir);
    }
}
/// Wait until `pid` has exited. A killed process Porch did not reap stays a
/// zombie until its new parent reaps it, which a container's init may never
/// do; a zombie has exited, so it counts as gone.
fn wait_gone(pid: i32, what: &str) {
    common::wait_for(
        format!("{what}: pid {pid}"),
        Duration::from_secs(10),
        || !porch::state::alive(pid as u32),
    );
}
/// The pid a fixture wrote to `name`.
fn pid_in(s: &Sandbox, name: &str) -> i32 {
    fs::read_to_string(s.dir.join(name))
        .unwrap()
        .parse()
        .unwrap()
}
/// Wait for `file` while `children` keep running; kill them on timeout.
fn wait_launch(
    children: &mut [std::process::Child],
    files: &[PathBuf],
    within: Duration,
    what: &str,
) {
    let deadline = Instant::now() + within;
    while !files.iter().all(|f| f.exists()) {
        for child in children.iter_mut() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "{what}: launcher exited"
            );
        }
        if Instant::now() > deadline {
            for child in children.iter_mut() {
                let _ = child.kill();
            }
            panic!("{what}: readiness timed out");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}
/// A Python app that records its environment to `env` in PORCH_TEST_ROOT and idles.
fn env_app(env: &str) -> String {
    format!("import os,time,json;root=os.environ['PORCH_TEST_ROOT'];open(root+'/{env}.tmp','w').write(json.dumps(dict(os.environ)));os.replace(root+'/{env}.tmp',root+'/{env}');time.sleep(60)")
}
/// A startup service record.
fn service_record(state: &Path, platform: &str, path: &Path, port: u16, scope: Option<Value>) {
    let mut record =
        json!({"platform": platform, "path": path, "state_dir": state, "settings": {"port": port}});
    if let Some(scope) = scope {
        record["scope"] = scope;
    }
    fs::write(state.join("service.json"), record.to_string()).unwrap();
}
#[test]
fn compose_rewrites_ports_and_reconciles_only_its_project() {
    use std::os::unix::fs::MetadataExt;
    let _serial = serial();
    let s = Sandbox::new();
    s.fake("docker",r#"
if 'config' in a:
 if os.environ.get('PORCH_COMPOSE_STDIN_TEST'):
  assert open(a[a.index('-f')+1]).read()=='services: {}\n'
  assert '--project-directory' in a
 print(json.dumps({'name':'shop','services':{'web':{'ports':[{'target':3000,'published':'3000'},{'target':8080,'published':'8080'}]},'db':{'ports':[{'target':5432,'published':'5432'}]}}}))
elif 'ps' in a:
 print(open(os.environ['PORCH_TEST_ROOT']+'/containers').read())
elif 'up' in a:
 model=json.load(open(a[a.index('-f')+1]));assert model['services']['db']['ports'][0]['published']=='5432'
 assert model['services']['web']['ports'][0]['host_ip']=='127.0.0.1'
 rows=[{'Project':'shop','Service':'web','State':'running','Publishers':[{'TargetPort':p['target'],'PublishedPort':int(p['published']),'Protocol':'tcp'} for p in model['services']['web']['ports']]}]
 open(os.environ['PORCH_TEST_ROOT']+'/containers','w').write(json.dumps(rows))
elif 'down' in a:
 open(os.environ['PORCH_TEST_ROOT']+'/containers','w').write('[]')
else:raise Exception(a)
"#);
    s.write("containers", "[]");
    // Bookkeeping for a project whose folder is gone is dropped.
    s.write(
        "state/compose-projects.json",
        r#"{"gone":"/nonexistent/porch-compose-project"}"#,
    );
    s.write("state/compose-ports.json", r#"{"gone":{"web:3000":5999}}"#);
    s.ok("alias independent 3456");
    s.ok("compose -f compose.test.yml --profile=development -p shop up -d web");
    let names = s.route_names();
    for name in ["independent", "web.shop", "3000.web.shop", "8080.web.shop"] {
        assert!(names.iter().any(|n| n == name), "{names:?}");
    }
    assert!(!names.iter().any(|n| n.contains("db")));
    let ports = || fs::read(s.dir.join("state/compose-ports.json")).unwrap();
    let first = ports();
    assert!(!String::from_utf8_lossy(&first).contains("gone"));
    let inode = || fs::metadata(s.dir.join("state/state.json")).unwrap().ino();
    let before = inode();
    s.ok("compose -p shop up -d");
    assert_eq!(ports(), first);
    // Nothing changed, so the route state wasn't rewritten.
    assert_eq!(inode(), before);
    let mut stdin = s.cmd();
    stdin
        .env("PORCH_COMPOSE_STDIN_TEST", "1")
        .args("compose -f - -p shop up -d".args());
    check(
        &run_with_input(&mut stdin, b"services: {}\n"),
        "stdin compose",
    );
    let files = s.files("state");
    assert!(!files.iter().any(|n| n.starts_with("compose-stdin-")));
    s.ok("compose -p shop down");
    // Down releases the project's ports and deletes its resolved model, which
    // can hold secrets from .env files.
    let ports = String::from_utf8(ports()).unwrap();
    assert!(!ports.contains("shop"), "{ports}");
    let leftovers: Vec<_> = s
        .files("state")
        .into_iter()
        .filter(|n| {
            n.starts_with("compose-") && n != "compose-ports.json" && n != "compose-projects.json"
        })
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    assert_eq!(s.route_names(), ["independent"]);
    assert!(s.log().contains("--profile=development"));
    s.ok("alias web.shop.localhost 3457");
    let ups = || s.log().lines().filter(|l| l.contains("\"up\"")).count();
    let count = ups();
    assert!(!s.run("compose -p shop up -d").status.success());
    assert_eq!(
        ups(),
        count,
        "Docker up ran despite canonical-host collision"
    );
    assert!(s.route_names().iter().any(|n| n == "web.shop.localhost"));
}
/// Fake service managers that remember what is loaded, as files in the sandbox.
fn fake_service_managers(s: &Sandbox) {
    s.fake(
        "launchctl",
        r#"
st=os.environ['PORCH_TEST_ROOT']+'/launchd-'+a[-1].replace('/','_') if a[0] in ('bootout','print') else None
if a[0]=='bootstrap':
 st=os.environ['PORCH_TEST_ROOT']+'/launchd-'+(a[1]+'/dev.porch.proxy').replace('/','_')
 if os.path.exists(st):sys.exit(5)
 open(st,'w').write(a[2])
elif a[0]=='bootout':
 if not os.path.exists(st):sys.exit(3)
 os.remove(st)
elif a[0]=='print':sys.exit(0 if os.path.exists(st) else 113)
"#,
    );
    s.fake(
        "systemctl",
        r#"
b=[x for x in a if x!='--user']
st=os.environ['PORCH_TEST_ROOT']+('/systemd-user' if '--user' in a else '/systemd-system')
if b[0]=='restart':open(st,'w').write('1')
elif b[:2]==['disable','--now']:
 if not os.path.exists(st):sys.exit(1)
 os.remove(st)
elif b[0]=='is-active':sys.exit(0 if os.path.exists(st) else 3)
"#,
    );
    s.fake(
        "schtasks",
        r#"
st=os.environ['PORCH_TEST_ROOT']+'/task-'+a[a.index('/TN')+1]
if a[0]=='/Create':open(st,'w').write('1')
elif a[0] in ('/Delete','/End','/Query','/Run'):
 if not os.path.exists(st):sys.exit(1)
 if a[0]=='/Delete':os.remove(st)
"#,
    );
}
/// The file a fake service manager keeps for the root service of `platform`.
fn system_loaded(platform: &str) -> &'static str {
    match platform {
        "macos" => "launchd-system_dev.porch.proxy",
        "linux" => "systemd-system",
        _ => "task-PorchProxy",
    }
}
#[test]
fn service_templates_persist_every_setting_for_each_platform() {
    let _serial = serial();
    for platform in ["macos", "linux", "windows"] {
        let s = Sandbox::new();
        fake_service_managers(&s);
        let run = |args: Vec<String>| {
            let vars = [("PORCH_SERVICE_PLATFORM", platform), ("USERNAME", "me")];
            let out = s.with(&vars, args.clone());
            check(&out, format!("{platform} {args:?}"));
            stdout(&out)
        };
        let install = [
            "service install --port 8443 --https --tld localhost --tld test --lan --ip 192.168.1.50 --wildcard --cert".args(),
            ["certificate & file.pem", "--key", "private key.pem"].args(),
        ]
        .concat();
        run(install.clone());
        let content = fs::read_to_string(s.dir.join("service")).unwrap();
        for setting in ["8443", "--wildcard", "192.168.1.50", "--cert"] {
            assert!(content.contains(setting), "{setting}: {content}");
        }
        let log = s.log();
        // A login item that runs as this user, never as root.
        match platform {
            "macos" => {
                assert!(content.contains("certificate &amp; file.pem"));
                assert!(content.contains("<key>SuccessfulExit</key><false/>"));
                assert!(log.contains("\"gui/"), "{log}");
                assert!(!log.contains("\"system\""), "{log}");
            }
            "linux" => {
                assert!(content.contains("WantedBy=default.target"));
                assert!(!content.contains("User="));
                assert!(log.contains("[\"systemctl\", \"--user\", \"restart\""));
            }
            _ => {
                assert!(!content.contains("S-1-5-18"));
                assert!(content.contains("<LogonTrigger>"));
                assert!(content.contains("<RunLevel>LeastPrivilege</RunLevel>"));
                assert!(content.contains("--state-dir"));
                assert!(log.contains("PorchProxy-me"), "{log}");
            }
        }
        let status = run("service status".args());
        assert!(status.contains("wildcard: true"), "{status}");
        assert!(status.contains("runs as: you"), "{status}");
        assert!(!status.contains("warning"), "{status}");
        // Installing again replaces the running service instead of failing.
        run(install);
        if platform == "macos" {
            let log = s.log();
            assert_eq!(log.matches("\"bootstrap\"").count(), 2, "{log}");
        }
        // Uninstall succeeds when the service manager no longer has it loaded,
        // and still removes the startup file and record.
        for name in s.files(".") {
            if ["launchd-", "systemd-", "task-"]
                .iter()
                .any(|p| name.starts_with(p))
            {
                fs::remove_file(s.dir.join(name)).unwrap();
            }
        }
        run("service uninstall".args());
        assert!(!s.exists("service"));
        assert!(!s.exists("state/service.json"));
        run("service uninstall".args());
        assert!(run("service status".args()).contains("not installed"));
    }
}
#[test]
fn service_install_replaces_a_root_service_from_older_versions() {
    let _serial = serial();
    for platform in ["macos", "linux", "windows"] {
        let s = Sandbox::new();
        fake_service_managers(&s);
        // What Porch 0.5.2 installed: a root unit and a record without a scope.
        let legacy = s.dir.join(match platform {
            "windows" => "state/porch-service.xml",
            _ => "system-service",
        });
        fs::write(
            &legacy,
            match platform {
                "macos" => "<plist><string>dev.porch.proxy</string></plist>",
                "linux" => "[Service]\nExecStart=/home/me/.cargo/bin/porch proxy start\n",
                _ => "<Task><UserId>S-1-5-18</UserId></Task>",
            },
        )
        .unwrap();
        s.write(system_loaded(platform), "1");
        service_record(&s.dir.join("state"), platform, &legacy, 7462, None);
        let cmd = |args: &str| {
            let vars = [("PORCH_SERVICE_PLATFORM", platform), ("USERNAME", "me")];
            s.with(&vars, args)
        };
        let status = stdout(&cmd("service status"));
        assert!(status.contains("runs as: root"), "{platform}: {status}");
        assert!(status.contains("warning: the startup service runs Porch as root"));
        check(&cmd("service install"), platform);
        assert!(!legacy.exists(), "{platform}: the root unit is removed");
        for p in ["macos", "linux", "windows"] {
            assert!(!s.exists(system_loaded(p)));
        }
        assert!(s.exists("service"));
        let status = stdout(&cmd("service status"));
        assert!(status.contains("runs as: you"), "{platform}: {status}");
        assert!(!status.contains("warning"), "{platform}: {status}");
        assert!(cmd("service uninstall").status.success());
    }
}
#[test]
fn clean_of_an_isolated_state_dir_keeps_another_installs_startup_service() {
    let _serial = serial();
    for platform in ["macos", "linux"] {
        let s = Sandbox::new();
        fake_service_managers(&s);
        // The user's real install owns the (per-user, shared) startup file.
        let real = s.dir.join("real-state");
        fs::create_dir_all(&real).unwrap();
        let run = |state: &Path, args: &str| {
            let state = state.to_str().unwrap();
            let vars = [
                ("PORCH_STATE_DIR", state),
                ("PORCH_SERVICE_PLATFORM", platform),
            ];
            s.with(&vars, args)
        };
        check(&run(&real, "service install"), platform);
        let body = fs::read_to_string(s.dir.join("service")).unwrap();
        let loaded = || {
            s.files(".")
                .iter()
                .any(|name| name.starts_with("launchd-gui") || name == "systemd-user")
        };
        assert!(loaded(), "{platform}: {}", s.log());
        // An isolated state directory, even one that once recorded a service
        // of its own, cleans without touching it.
        let isolated = s.dir.join("state");
        let service = s.dir.join("service");
        service_record(&isolated, platform, &service, 7462, Some(json!("user")));
        let log_before = s.log();
        let out = run(&isolated, "clean --force");
        let err = stderr(&out);
        assert!(out.status.success(), "{platform}: {err}");
        assert!(err.contains("Left the startup service in place"), "{err}");
        assert_eq!(
            fs::read_to_string(&service).unwrap(),
            body,
            "{platform}: the other install's startup file survives"
        );
        assert!(loaded(), "{platform}: still loaded");
        let log = s.log()[log_before.len()..].to_owned();
        assert!(
            !log.contains("bootout") && !log.contains("disable"),
            "{platform}: {log}"
        );
        // Cleaning the state directory it serves still removes it.
        check(&run(&real, "clean --force"), platform);
        assert!(!service.exists(), "{platform}");
        assert!(!loaded(), "{platform}: {}", s.log());
    }
}
/// What `porch clean` must do with the machine-wide startup unit
/// (`PORCH_SYSTEM_SERVICE_FILE`): the root LaunchDaemon of Porch 0.5.2 and
/// earlier, or a Linux system unit.
#[test]
fn clean_of_an_isolated_state_dir_keeps_another_installs_system_service() {
    let _serial = serial();
    // (platform, how the real install's system unit got there)
    for (platform, install) in [
        ("macos", "0.5.2"),
        ("linux", "0.5.2"),
        ("linux", "install --system"),
    ] {
        let what = format!("{platform} ({install})");
        let s = Sandbox::new();
        fake_service_managers(&s);
        let system = s.dir.join("system-service");
        let running = s.dir.join(system_loaded(platform));
        let real = s.dir.join("real-state");
        fs::create_dir_all(&real).unwrap();
        let run = |state: &Path, args: &str| {
            let state = state.to_str().unwrap();
            let vars = [
                ("PORCH_STATE_DIR", state),
                ("PORCH_SERVICE_PLATFORM", platform),
            ];
            s.with(&vars, args)
        };
        let record = |state: &Path, scope: Option<&str>| {
            service_record(state, platform, &system, 80, Some(json!(scope)));
        };
        if install == "0.5.2" {
            // Exactly what Porch 0.5.2 wrote (its Linux unit has no label).
            let body = match platform {
                "macos" => format!(
                    "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>Label</key><string>dev.porch.proxy</string><key>ProgramArguments</key><array><string>/usr/local/bin/porch</string><string>proxy</string><string>start</string><string>--foreground</string></array><key>EnvironmentVariables</key><dict><key>PORCH_STATE_DIR</key><string>{}</string></dict><key>RunAtLoad</key><true/><key>KeepAlive</key><true/></dict></plist>",
                    real.display()
                ),
                _ => format!(
                    "[Unit]\nDescription=Porch proxy\nAfter=network.target\n[Service]\nExecStart=\"/usr/local/bin/porch\" \"proxy\" \"start\" \"--foreground\"\nEnvironment=\"PORCH_STATE_DIR={}\"\nRestart=on-failure\n[Install]\nWantedBy=multi-user.target\n",
                    real.display()
                ),
            };
            fs::write(&system, body).unwrap();
            fs::write(&running, "1").unwrap();
            record(&real, None);
        } else {
            check(&run(&real, "service install --system --port 80"), &what);
        }
        let body = fs::read_to_string(&system).unwrap();
        assert!(running.exists(), "{what}: {}", s.log());
        // An isolated state directory that once recorded a service of its own
        // cleans without touching the real install's.
        let isolated = s.dir.join("state");
        record(&isolated, Some("system"));
        let log_before = s.log();
        let out = run(&isolated, "clean --force");
        let err = stderr(&out);
        assert!(out.status.success(), "{what}: {err}");
        assert!(
            err.contains("Left the system startup service in place"),
            "{what}: {err}"
        );
        assert_eq!(
            fs::read_to_string(&system).unwrap(),
            body,
            "{what}: the other install's system unit survives"
        );
        assert!(running.exists(), "{what}: still loaded");
        let log = s.log()[log_before.len()..].to_owned();
        assert!(
            !log.contains("bootout") && !log.contains("disable"),
            "{what}: {log}"
        );
        if install != "0.5.2" {
            assert!(
                s.exists("porch-service-bin"),
                "{what}: the program it runs survives"
            );
        }
        // Cleaning the state directory it serves still removes it.
        let out = run(&real, "clean --force");
        let err = stderr(&out);
        assert!(out.status.success(), "{what}: {err}");
        assert!(
            !err.contains("Left the system startup service"),
            "{what}: {err}"
        );
        assert!(!system.exists(), "{what}");
        assert!(!running.exists(), "{what}: {}", s.log());
        assert!(!s.exists("porch-service-bin"), "{what}");
    }
}
/// A system unit that names no state directory at all can't be shown to be
/// this install's, so `porch clean` leaves it; `porch service uninstall`
/// still removes it, as before.
#[test]
fn clean_leaves_a_system_service_naming_no_state_dir_for_service_uninstall() {
    let _serial = serial();
    for platform in ["macos", "linux"] {
        let s = Sandbox::new();
        fake_service_managers(&s);
        let system = s.dir.join("system-service");
        let running = s.dir.join(system_loaded(platform));
        let body = match platform {
            "macos" => "<plist><string>dev.porch.proxy</string></plist>",
            _ => "[Service]\nExecStart=/home/me/.cargo/bin/porch proxy start\n",
        };
        fs::write(&system, body).unwrap();
        fs::write(&running, "1").unwrap();
        service_record(&s.dir.join("state"), platform, &system, 80, None);
        let run = |args: &str| {
            let out = s.with(&[("PORCH_SERVICE_PLATFORM", platform)], args);
            check(&out, format!("{platform} {args}"));
            stderr(&out)
        };
        let err = run("clean --force");
        assert!(
            err.contains("Left the system startup service in place")
                && err.contains("porch service uninstall"),
            "{platform}: {err}"
        );
        assert_eq!(fs::read_to_string(&system).unwrap(), body, "{platform}");
        assert!(running.exists(), "{platform}: {}", s.log());
        run("service uninstall");
        assert!(!system.exists(), "{platform}");
        assert!(!running.exists(), "{platform}: {}", s.log());
    }
}
#[test]
fn hosts_manage_only_own_block_and_reject_symlinks() {
    let _serial = serial();
    let s = Sandbox::new();
    s.ok("alias api.demo 3456");
    s.write(
        "state/proxy.json",
        r#"{"port":8443,"tls":true,"tlds":["localhost","dev.test"]}"#,
    );
    s.ok("hosts sync");
    let content = fs::read_to_string(s.dir.join("hosts")).unwrap();
    assert!(content.contains("127.0.0.1 api.demo.localhost\n::1 api.demo.localhost"));
    assert!(content.contains("api.demo.dev.test"));
    assert!(content.contains("# retain me"));
    s.ok("hosts clean");
    assert_eq!(
        fs::read_to_string(s.dir.join("hosts")).unwrap(),
        "127.0.0.1 localhost\n# retain me\n"
    );
    fs::remove_file(s.dir.join("hosts")).unwrap();
    s.write("unrelated", "unrelated");
    std::os::unix::fs::symlink(s.dir.join("unrelated"), s.dir.join("hosts")).unwrap();
    assert!(!s.run("hosts sync").status.success());
    assert_eq!(
        fs::read_to_string(s.dir.join("unrelated")).unwrap(),
        "unrelated"
    );
}
#[test]
fn tunnel_readiness_environment_and_owned_cleanup() {
    let _serial = serial();
    let s = Sandbox::new();
    s.fake("tailscale",r#"
if a==['version']: print('1.2')
elif a==['status','--json']: print(json.dumps({'Self':{'DNSName':'box.team.ts.net.','Capabilities':['https','funnel']}}))
elif a==['serve','status','--json']: print(json.dumps({'TCP':{'443':{}}}))
"#);
    s.fake(
        "ngrok",
        r#"
if a==['version']: print('3.0')
else:
 open(os.environ['PORCH_TEST_ROOT']+'/ngrok-pid','w').write(str(os.getpid()))
 print('started tunnel url=https://demo.ngrok.app',flush=True)
 time.sleep(60)
"#,
    );
    s.fake(
        "cloudflared",
        r#"
if a==['--version']:print('1.0')
else:
 open(os.environ['PORCH_TEST_ROOT']+'/cloudflare-pid','w').write(str(os.getpid()))
 print('https://demo.trycloudflare.com',flush=True)
 time.sleep(0.1)
 print('Registered tunnel connection',flush=True)
 time.sleep(60)
"#,
    );
    let app = env_app("app-env");
    let mut child = spawn_quiet(s.cmd().args([
        "shared",
        "--tailscale",
        "--ngrok",
        "--cloudflare",
        "python3",
        "-c",
        &app,
    ]));
    wait_launch(
        std::slice::from_mut(&mut child),
        &[s.dir.join("app-env")],
        Duration::from_secs(12),
        "sharing CLI",
    );
    let env = s.json("app-env");
    assert_eq!(
        env["PORTLESS_TAILSCALE_URL"],
        "https://box.team.ts.net:8443"
    );
    assert_eq!(env["PORTLESS_NGROK_URL"], "https://demo.ngrok.app");
    for provider in ["TAILSCALE", "NGROK", "CLOUDFLARE"] {
        assert_eq!(
            env[format!("PORCH_{provider}_URL")],
            env[format!("PORTLESS_{provider}_URL")]
        );
    }
    assert_eq!(
        env["PORTLESS_CLOUDFLARE_URL"],
        "https://demo.trycloudflare.com"
    );
    common::kill(child.id() as i32, libc::SIGTERM);
    assert_eq!(child.wait().unwrap().code(), Some(143));
    // Porch removes the Tailscale registration before it exits.
    assert!(s
        .log()
        .contains("\"serve\", \"--yes\", \"--https=8443\", \"off\""));
    for name in ["ngrok-pid", "cloudflare-pid"] {
        wait_gone(pid_in(&s, name), "owned tunnel survived Drop");
    }
}

#[test]
fn trust_install_and_cleanup_use_only_recorded_certificate() {
    let _serial = serial();
    for (platform, system) in [
        ("macos", true),
        ("linux", true),
        ("windows", false),
        ("macos", false),
        ("linux", false),
    ] {
        let s = Sandbox::new();
        s.fake("update-ca-certificates", "");
        s.fake_security("");
        // Listing a database shows the nickname Porch installed.
        s.fake(
            "certutil",
            &format!(
                "if a==['-L','-d',a[2]]:print('Porch Local CA {}   C,,')",
                &PORCH_CA_SHA1[..12]
            ),
        );
        // A Firefox profile alongside the shared Chrome NSS database.
        let profile = s.dir.join("home/.mozilla/firefox/abc.default");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("cert9.db"), "").unwrap();
        s.write_ca();
        s.write("state/ca-key.pem", "fixture key");
        let label = format!("{platform} system={system}");
        let args = if system { "trust --system" } else { "trust" };
        check(&s.trust(platform, args), &label);
        let record = s.json("state/trust.json");
        assert_eq!(record["platform"], platform);
        let scope = if system { "system" } else { "user" };
        assert_eq!(record["scope"], scope, "{label}");
        let log = s.log();
        match (platform, system) {
            ("linux", true) => {
                use std::os::unix::fs::PermissionsExt;
                let anchor = s.dir.join("trust/porch-8B7699335C1F.crt");
                // Readable by tools that read the hashed directory as a normal user.
                let mode = fs::metadata(&anchor).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o644);
            }
            ("macos", true) => {
                assert!(log.contains("/Library/Keychains/System.keychain"));
                assert!(log.contains("\"-p\", \"ssl\", \"-p\", \"basic\""), "{log}");
            }
            ("macos", false) => {
                let keychain = s.dir.join("home/Library/Keychains/login.keychain-db");
                assert!(log.contains(&*keychain.to_string_lossy()), "{log}");
                assert!(!log.contains("System.keychain"), "{log}");
                // Trusted for TLS only, never S/MIME or code signing.
                assert!(log.contains("\"-p\", \"ssl\", \"-p\", \"basic\""), "{log}");
            }
            ("linux", false) => {
                // No system CA tooling: the shared NSS db is created, and both dbs get the CA.
                assert!(!log.contains("update-ca-certificates"), "{log}");
                assert!(s.dir.join("home/.pki/nssdb").is_dir());
                assert!(log.contains("--empty-password"), "{log}");
                assert_eq!(log.matches("\"-A\"").count(), 2, "{log}");
                assert!(log.contains(&*profile.to_string_lossy()), "{log}");
            }
            _ => {}
        }
        check(&s.trust(platform, "clean --force"), &label);
        assert!(!s.exists("state/trust.json"));
        let log = s.log();
        if (platform, system) == ("macos", true) {
            // The admin trust setting goes too, not only the certificate.
            assert!(
                log.contains("[\"security\", \"remove-trusted-cert\", \"-d\""),
                "{log}"
            );
        }
        let removal = match (platform, system) {
            ("macos", _) => "delete-certificate",
            ("linux", true) => "update-ca-certificates",
            ("linux", false) => "\"-D\"",
            _ => "-delstore",
        };
        assert!(log.contains(removal), "{label}: {log}");
    }
}

#[test]
fn user_trust_never_requests_sudo() {
    let _serial = serial();
    let s = Sandbox::new();
    s.fake("security", "");
    s.fake("sudo", "sys.exit(97)");
    s.write_ca();
    // Without PORCH_TRUST_DIR the system scope would elevate; per-user trust must not.
    let out = s
        .cmd()
        .env_remove("PORCH_TRUST_DIR")
        .env("PORCH_TRUST_PLATFORM", "macos")
        .arg("trust")
        .output()
        .unwrap();
    check(&out, "trust");
    assert!(!s.log().contains("[\"sudo\""), "{}", s.log());
}

#[test]
fn tunnel_failure_never_leaves_live_app_or_route() {
    let _serial = serial();
    for provider in ["ngrok", "cloudflare"] {
        for mode in ["early", "late"] {
            let s = Sandbox::new();
            s.fake(
                if provider == "ngrok" {
                    "ngrok"
                } else {
                    "cloudflared"
                },
                r#"
if a in [['version'],['--version']]:print('1.0')
else:
 if os.environ['PORCH_TUNNEL_TEST_MODE']=='early':
  print('authentication failed',file=sys.stderr,flush=True)
  sys.exit(2)
 print('started tunnel url=https://demo.ngrok.app',flush=True)
 print('https://demo.trycloudflare.com Registered tunnel connection',flush=True)
 # Fail only once the app runs, however long Porch takes to start it.
 app=os.environ['PORCH_TEST_ROOT']+'/app-pid'
 deadline=time.monotonic()+30
 while not os.path.exists(app) and time.monotonic()<deadline:time.sleep(0.02)
 sys.exit(9)
"#,
            );
            // The environment is complete before the pid appears (both renamed
            // into place): the fake tunnel fails as soon as it sees the pid.
            let script="import os,time,json;root=os.environ['PORCH_TEST_ROOT'];open(root+'/app-env.tmp','w').write(json.dumps(dict(os.environ)));os.replace(root+'/app-env.tmp',root+'/app-env');open(root+'/app-pid.tmp','w').write(str(os.getpid()));os.replace(root+'/app-pid.tmp',root+'/app-pid');time.sleep(60)";
            let flag = format!("--{provider}");
            let mut child = spawn_quiet(s.cmd().env("PORCH_TUNNEL_TEST_MODE", mode).args([
                "failure-app",
                &flag,
                "python3",
                "-c",
                script,
            ]));
            let mut status = None;
            if !common::poll(Duration::from_secs(10), || {
                status = child.try_wait().unwrap();
                status.is_some()
            }) {
                let _ = child.kill();
                panic!("app outlived failed {provider} {mode} tunnel");
            }
            assert!(!status.unwrap().success());
            assert!(s.route_names().is_empty());
            if mode == "early" {
                assert!(!s.exists("app-pid"));
            } else {
                wait_gone(pid_in(&s, "app-pid"), "app of a failed tunnel");
                let env = s.json("app-env");
                let url = &env[format!("PORTLESS_{}_URL", provider.to_uppercase())];
                assert!(url.as_str().is_some_and(|s| s.starts_with("https://")));
            }
        }
    }
}

#[test]
fn failed_trust_removal_retains_ca_for_retry() {
    let _serial = serial();
    let s = Sandbox::new();
    s.fake_security("if 'delete-certificate' in a:sys.exit(2)");
    s.write_ca();
    s.write("state/ca-key.pem", "fixture key");
    assert!(s.trust("macos", "trust").status.success());
    assert!(!s.run("clean --force").status.success());
    for kept in ["state/ca.pem", "state/ca-key.pem", "state/trust.json"] {
        assert!(s.exists(kept), "{kept}");
    }
}

#[test]
fn tailscale_allocation_is_serialized_across_state_directories() {
    let _serial = serial();
    let one = Sandbox::new();
    let two = Sandbox::new();
    let registry = one.dir.join("tailnet.json");
    fs::write(&registry, "{}").unwrap();
    let fake = r#"
p=os.environ['PORCH_TAILSCALE_REGISTRY']
if a==['version']:print('1.0')
elif a==['status','--json']:print(json.dumps({'Self':{'DNSName':'box.team.ts.net.','Capabilities':['https']}}))
elif a==['serve','status','--json']:
 r=json.load(open(p));print(json.dumps({'Web':{'box.team.ts.net:'+port:{'Handlers':{'/':{'Proxy':target}}} for port,target in r.items()}}))
elif a[0]=='serve':
 port=next(arg.split('=')[1] for arg in a if arg.startswith('--https='));r=json.load(open(p))
 if a[-1]=='off':r.pop(port,None)
 else:
  assert port not in r,'duplicate Tailscale port'
  time.sleep(0.05)
  r[port]=a[-1]
 open(p,'w').write(json.dumps(r))
"#;
    let app = env_app("env");
    let mut children: Vec<_> = [(&one, "one"), (&two, "two")]
        .into_iter()
        .map(|(s, name)| {
            s.fake("tailscale", fake);
            spawn_quiet(s.cmd().env("PORCH_TAILSCALE_REGISTRY", &registry).args([
                name,
                "--tailscale",
                "python3",
                "-c",
                &app,
            ]))
        })
        .collect();
    let envs = [one.dir.join("env"), two.dir.join("env")];
    wait_launch(
        &mut children,
        &envs,
        Duration::from_secs(15),
        "concurrent sharing",
    );
    let mut urls: Vec<_> = envs
        .iter()
        .map(|env| {
            read_json(env)["PORTLESS_TAILSCALE_URL"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    urls.sort();
    assert_eq!(
        urls,
        ["https://box.team.ts.net", "https://box.team.ts.net:8443"]
    );
    // Stop sequentially to keep the deliberately simple fake registry writes atomic.
    for mut child in children {
        common::kill(child.id() as i32, libc::SIGTERM);
        assert_eq!(child.wait().unwrap().code(), Some(143));
    }
    assert_eq!(fs::read_to_string(registry).unwrap(), "{}");
}

#[test]
fn compose_passthrough_preserves_stdin_output_and_exit_status() {
    let _serial = serial();
    let s = Sandbox::new();
    s.fake("docker","print('received:'+sys.stdin.read(),flush=True)\nprint('docker diagnostic',file=sys.stderr,flush=True)\nsys.exit(7)");
    let mut compose = s.cmd();
    compose.args("compose --profile dev exec app cat".args());
    let out = run_with_input(&mut compose, b"hello from terminal");
    assert_eq!(out.status.code(), Some(7));
    assert!(stdout(&out).contains("received:hello from terminal"));
    assert!(stderr(&out).contains("docker diagnostic"));
    assert!(s
        .log()
        .contains("\"--profile\", \"dev\", \"exec\", \"app\", \"cat\""));
}

#[test]
fn stalled_external_helper_has_bounded_lifetime() {
    let _serial = serial();
    let s = Sandbox::new();
    // A helper that never waits on the user gets the short timeout.
    s.fake("update-ca-certificates", "time.sleep(60)");
    s.write_ca();
    let start = Instant::now();
    let vars = [
        ("PORCH_TRUST_PLATFORM", "linux"),
        ("PORCH_COMMAND_TIMEOUT_MS", "500"),
    ];
    let out = s.with(&vars, "trust --system");
    assert!(!out.status.success());
    // The helper would run for a minute; returning well before proves the bound.
    assert!(start.elapsed() < Duration::from_secs(30));
    assert!(stderr(&out).contains("timed out"));
    // The helper may be killed before its interpreter runs a line, so find it
    // by its command line rather than by a file it would write.
    let helper = s.dir.join("bin/update-ca-certificates");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let running = Command::new("pgrep")
            .args(["-f", &helper.to_string_lossy()])
            .output()
            .unwrap();
        // pgrep exits 1 for "no match"; anything else but 0 is a failed check.
        match running.status.code() {
            Some(1) => break,
            Some(0) => {}
            other => panic!("pgrep failed ({other:?}): {}", stderr(&running)),
        }
        // pgrep lists zombies too; an exited helper waiting for its reaper is gone.
        let pids = stdout(&running);
        let mut pids = pids.split_whitespace().filter_map(|p| p.parse().ok());
        if pids.all(|pid| !porch::state::alive(pid)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "stalled helper survived its timeout: {}",
            stdout(&running)
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn hosts_permissions_are_actionable_and_localhost_hints_once() {
    use std::os::unix::fs::PermissionsExt;
    let _serial = serial();
    let s = Sandbox::new();
    fs::set_permissions(s.dir.join("hosts"), fs::Permissions::from_mode(0o444)).unwrap();
    let synced = |args: &str| s.with(&[("PORCH_SYNC_HOSTS", "1")], args);
    assert!(synced("proxy start --no-tls --tld test").status.success());
    let stderr = stderr(&synced("alias app 45678"));
    assert!(
        stderr.contains("porch hosts sync"),
        "permission guidance missing: {stderr}"
    );
    assert!(
        !stderr.contains("403"),
        "permission is not an authentication failure: {stderr}"
    );
    let token = fs::read_to_string(s.dir.join("state/proxy.hosts-sync-token")).unwrap();
    common::block_on(async {
        let r = common::client()
            .post(format!("http://127.0.0.1:{}/_porch/hosts-sync", s.port))
            .header("x-porch-hosts-sync-token", token.trim())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 409);
        assert!(r.text().await.unwrap().contains("porch hosts sync"));
    });
    s.ok("proxy stop");
    assert!(synced("proxy start --no-tls --tld localhost")
        .status
        .success());
    for (name, first) in [("one", true), ("two", false)] {
        let stderr = common::stderr(&synced(&format!("alias {name} 45678")));
        assert!(
            !stderr.contains("Hosts sync:"),
            "localhost route should use browser resolution: {stderr}"
        );
        assert_eq!(
            stderr.contains("Browsers resolve .localhost"),
            first,
            "{stderr}"
        );
    }
}

#[test]
fn doctor_does_not_call_a_foreign_listener_ready() {
    use std::io::{Read, Write};
    use std::sync::{atomic::AtomicBool, atomic::Ordering::SeqCst, Arc};
    let _serial = serial();
    let s = Sandbox::new();
    let settings = porch::state::ProxySettings {
        port: s.port,
        tls: false,
        ..Default::default()
    };
    s.write("state/proxy.json", serde_json::to_vec(&settings).unwrap());
    for name in ["node", "docker", "tailscale", "ngrok", "cloudflared"] {
        s.fake(name, "print('fixture version')");
    }
    // A foreign HTTP server that answers until doctor is done. It reads each
    // request's headers before replying: a reply followed by closing with the
    // request unread resets the connection, which doctor reports as
    // unavailable rather than foreign.
    let listener = std::net::TcpListener::bind(("127.0.0.1", s.port)).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let stop = done.clone();
    let server = std::thread::spawn(move || {
        for c in listener.incoming() {
            if stop.load(SeqCst) {
                break;
            }
            let Ok(mut c) = c else { continue };
            let mut request = Vec::new();
            let mut buf = [0; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match c.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let _ =
                c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    let out = s.run("doctor");
    // A foreign program on the proxy port is a problem: doctor fails.
    assert_eq!(out.status.code(), Some(1));
    done.store(true, SeqCst);
    // Wake the accept loop so it sees the flag.
    let _ = std::net::TcpStream::connect(("127.0.0.1", s.port));
    server.join().unwrap();
    let stdout = stdout(&out);
    assert!(stdout.contains("foreign/unverified listener"), "{stdout}");
    assert!(!stdout.contains("proxy listener: reachable"), "{stdout}");
}

#[test]
fn trust_records_from_before_scopes_stay_system_wide() {
    let _serial = serial();
    let s = Sandbox::new();
    for tool in ["update-ca-certificates", "certutil"] {
        s.fake(tool, "");
    }
    s.write_ca();
    fs::create_dir_all(s.dir.join("trust")).unwrap();
    let installed = s.dir.join("trust/porch-8B7699335C1F.crt");
    fs::write(&installed, PORCH_CA).unwrap();
    // A record written by Porch 0.3.x: no scope, keychain or NSS fields.
    let record = json!({
        "platform": "linux",
        "fingerprint": PORCH_CA_SHA1,
        "installed": installed,
        "update": "update-ca-certificates",
        "windows": false,
    });
    s.write("state/trust.json", record.to_string());
    // Re-running trust keeps the existing system-wide install instead of adding per-user trust.
    let out = s.trust("linux", "trust");
    check(&out, "trust");
    assert!(stdout(&out).contains("already trusted system-wide"));
    assert!(!s.log().contains("certutil"), "{}", s.log());
    // Clean removes it through the system CA tooling.
    check(&s.run("clean --force"), "clean --force");
    assert!(!installed.exists());
    assert!(s.log().contains("update-ca-certificates"));
    assert!(!s.exists("state/trust.json"));
}

#[test]
fn linux_user_trust_cleanup_removes_only_when_certutil_is_certain() {
    let _serial = serial();
    let nickname = format!("Porch Local CA {}", &PORCH_CA_SHA1[..12]);
    // A real-format `certutil -L -d` listing, with or without the Porch nickname.
    let list = |with: bool| {
        format!(
            "\nif a[0]=='-L':\n print('\\nCertificate Nickname{pad}Trust Attributes\\n{pad}SSL,S/MIME,JAR/XPI\\n'{row})",
            pad = " ".repeat(40),
            row = if with {
                format!("+'\\n{nickname}{}C,,'", " ".repeat(30))
            } else {
                String::new()
            }
        )
    };
    // (certutil script, clean succeeds, deletion attempted, stderr fragment)
    let cases = [
        (list(true), true, true, ""),
        (list(false), true, false, ""),
        (
            // A lookup failure reported with "not found" wording must not count as absent.
            "\nprint('certutil: Could not find cert: x\\n: PR_FILE_NOT_FOUND_ERROR: File not found',file=sys.stderr);sys.exit(255)".into(),
            false,
            false,
            "trust record kept for retry",
        ),
        (
            "\nprint('certutil: function failed: SEC_ERROR_BAD_DATABASE: security library: bad database.',file=sys.stderr);sys.exit(255)".into(),
            false,
            false,
            "bad database",
        ),
        (
            format!("{}\nif a[0]=='-D':\n print('certutil: could not delete',file=sys.stderr);sys.exit(255)", list(true)),
            false,
            true,
            "could not remove Porch CA",
        ),
    ];
    for (script, ok, deleted, stderr) in cases {
        let s = Sandbox::new();
        s.fake("certutil", &script);
        s.linux_user_trust();
        let out = s.trust("linux", "clean --force");
        let err = common::stderr(&out);
        let log = s.log();
        assert_eq!(out.status.success(), ok, "{script}: {err}");
        assert!(log.contains("\"-L\""), "{log}");
        assert_eq!(log.contains("\"-D\""), deleted, "{script}: {log}");
        if deleted {
            assert!(log.contains(&nickname), "{log}");
        }
        assert!(err.contains(stderr), "{err}");
        // The trust record survives every failure so cleanup can be retried.
        assert_eq!(!s.exists("state/trust.json"), ok, "{script}");
        assert_eq!(!s.exists("state/ca.pem"), ok, "{script}");
    }
}

/// Per-user Linux trust cleanup that can't check a database keeps the record:
/// without certutil, or with a database it may not read.
#[test]
fn linux_user_trust_cleanup_keeps_record_when_certutil_cannot_check() {
    use std::os::unix::fs::PermissionsExt;
    let _serial = serial();
    // Only the sandbox's empty bin directory: certutil cannot be found.
    let s = Sandbox::new();
    s.linux_user_trust();
    let path = s.dir.join("bin");
    let vars = [
        ("PATH", path.to_str().unwrap()),
        ("PORCH_TRUST_PLATFORM", "linux"),
    ];
    let out = s.with(&vars, "clean --force");
    let err = stderr(&out);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("could not start certutil"), "{err}");
    assert!(s.exists("state/trust.json"));
    assert!(s.exists("state/ca.pem"));
    // An inaccessible database; root ignores directory permissions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let s = Sandbox::new();
    s.fake("certutil", "");
    s.linux_user_trust();
    let pki = s.dir.join("home/.pki");
    fs::set_permissions(&pki, fs::Permissions::from_mode(0o000)).unwrap();
    let out = s.trust("linux", "clean --force");
    fs::set_permissions(&pki, fs::Permissions::from_mode(0o755)).unwrap();
    let err = stderr(&out);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("could not access NSS database"), "{err}");
    assert!(s.exists("state/trust.json"));
}

#[test]
fn trust_needs_no_openssl() {
    let _serial = serial();
    let s = Sandbox::new();
    s.fake("openssl", "sys.exit(99)");
    s.fake("certutil", "");
    s.write_ca();
    check(&s.trust("windows", "trust"), "trust");
    assert_eq!(s.json("state/trust.json")["fingerprint"], PORCH_CA_SHA1);
    assert!(!s.log().contains("openssl"), "{}", s.log());
    // A certificate that is not the Porch CA is refused before any trust store change.
    s.write("state/ca.pem", include_str!("fixtures/other-ca.pem"));
    fs::remove_file(s.dir.join("state/trust.json")).unwrap();
    let out = s.trust("windows", "trust");
    assert!(!out.status.success());
    assert!(stderr(&out).contains("not issued as Porch Local CA"));
}

#[test]
fn a_rotated_ca_loses_its_trust_when_the_new_one_is_trusted() {
    let _serial = serial();
    let s = Sandbox::new();
    s.fake_security("");
    s.write_ca();
    let trust = || {
        let out = s
            .cmd()
            .env_remove("PORCH_TRUST_DIR")
            .env("PORCH_TRUST_PLATFORM", "macos")
            .arg("trust")
            .output()
            .unwrap();
        check(&out, "trust");
    };
    trust();
    let fingerprint = || {
        let record = s.json("state/trust.json");
        record["fingerprint"].as_str().unwrap().to_owned()
    };
    let old = fingerprint();
    // The domains changed: the old CA is retired beside a new one.
    fs::rename(
        s.dir.join("state/ca.pem"),
        s.dir.join("state/ca.pem.retired-1"),
    )
    .unwrap();
    if !s.new_ca() {
        eprintln!("skipping: openssl unavailable");
        return;
    }
    trust();
    let log = s.log();
    assert!(
        log.contains("delete-certificate") && log.contains(&old),
        "the retired CA's trust must be removed: {log}"
    );
    assert_ne!(fingerprint(), old);
}

#[test]
fn clean_ends_pairing_and_removes_logs_and_leftovers() {
    let _serial = serial();
    let s = Sandbox::new();
    s.fake("launchctl", "");
    for name in [
        "discovery-auth.json",
        "discovery-key.pem",
        "discovery-cert.pem",
        "discovery-config.json",
        "discovery-machine.json",
        "discovery.log",
        "trust.json.123.tmp",
        "state.json.456.tmp",
        "compose-ports.json",
        "update-check.json",
        "tip-https",
        "proxy.log.1",
        "startup.owner",
        "ca-bundle-0123456789abcdef.pem",
    ] {
        s.write(&format!("state/{name}"), "{}");
    }
    s.write("state/discovery-peers.json", "[]");
    fs::create_dir_all(s.dir.join("state/logs")).unwrap();
    s.write("state/logs/web.log", "output");
    s.write("state/logs/api.logref", "web\n");
    s.write("state/logs/web.log.1", "earlier run");
    s.write("state/notes.txt", "mine");
    // Discovery's login startup for this state directory.
    let plist = s.dir.join("dev.porch.discovery.plist");
    fs::write(
        &plist,
        format!(
            "<string>dev.porch.discovery</string><key>PORCH_STATE_DIR</key><string>{}</string>",
            s.dir.join("state").display()
        ),
    )
    .unwrap();
    let vars = [
        ("PORCH_SERVICE_PLATFORM", "macos"),
        ("PORCH_DISCOVERY_AUTOSTART_FILE", plist.to_str().unwrap()),
    ];
    let out = s.with(&vars, "clean --force");
    let err = stderr(&out);
    assert!(out.status.success(), "{err}");
    assert!(!plist.exists());
    assert!(s.log().contains("bootout"), "{}", s.log());
    let left = s.files("state");
    assert_eq!(left, vec!["notes.txt".to_owned()], "{left:?}");
    assert!(err.contains("Kept notes.txt"), "{err}");
}

#[test]
fn trust_prompt_is_not_cut_off_by_the_helper_timeout() {
    let _serial = serial();
    let s = Sandbox::new();
    // The password or Touch ID dialog takes longer than ordinary helpers may.
    s.fake_security("if a[0]=='add-trusted-cert':time.sleep(1.5)");
    s.write_ca();
    let mut vars = vec![
        ("PORCH_TRUST_PLATFORM", "macos"),
        ("PORCH_COMMAND_TIMEOUT_MS", "300"),
    ];
    check(&s.with(&vars, "trust"), "trust");
    // The prompt still has its own (long) bound.
    fs::remove_file(s.dir.join("state/trust.json")).unwrap();
    vars.push(("PORCH_PROMPT_TIMEOUT_MS", "300"));
    let out = s.with(&vars, "trust");
    assert!(!out.status.success());
    assert!(stderr(&out).contains("timed out"));
}

#[test]
fn macos_trust_removed_by_hand_does_not_block_clean_or_rotation() {
    let _serial = serial();
    for system in [false, true] {
        let s = Sandbox::new();
        // The certificate was deleted in Keychain Access: listings don't show
        // it, and deleting it fails.
        s.fake(
            "security",
            "if a[0]=='delete-certificate':sys.exit(44)\nif a[0]=='remove-trusted-cert':sys.exit(1)",
        );
        s.write_ca();
        let args = if system { "trust --system" } else { "trust" };
        assert!(s.trust("macos", args).status.success());
        check(
            &s.trust("macos", "clean --force"),
            format!("system={system}"),
        );
        assert!(!s.exists("state/trust.json"));
        assert!(!s.log().contains("delete-certificate"), "{}", s.log());
    }
    // Porch's copy of a trusted CA is gone (deleted by hand) but the keychain
    // still has it: its trust is removed using the keychain's copy.
    let s = Sandbox::new();
    let pem = PORCH_CA.trim_end().replace('\n', "\\n");
    s.fake_security(&format!(
        "if a[0]=='find-certificate' and '-p' in a:print('{pem}')\nif a[0]=='remove-trusted-cert':assert open(a[-1]).read().startswith('-----BEGIN CERTIFICATE-----')"
    ));
    s.write_ca();
    assert!(s.trust("macos", "trust").status.success());
    fs::remove_file(s.dir.join("state/ca.pem")).unwrap();
    // A new CA now replaces it: trusting it first removes the old one's trust.
    if !s.new_ca() {
        eprintln!("skipping: openssl unavailable");
        return;
    }
    check(&s.trust("macos", "trust"), "trust");
    let log = s.log();
    assert!(log.contains("remove-trusted-cert"), "{log}");
    assert!(
        log.contains(&format!(
            "\"delete-certificate\", \"-Z\", \"{PORCH_CA_SHA1}\""
        )),
        "{log}"
    );
    assert!(!s.files("state").iter().any(|n| n.starts_with(".untrust-")));
}

#[test]
fn windows_trust_already_removed_by_hand_does_not_block_clean() {
    let _serial = serial();
    for (still_there, ok) in [(false, true), (true, false)] {
        let s = Sandbox::new();
        let verified = if still_there { 0 } else { 1 };
        s.fake(
            "certutil",
            &format!(
                "if '-delstore' in a:sys.exit(1)\nif '-verifystore' in a:sys.exit({verified})"
            ),
        );
        s.write_ca();
        assert!(s.trust("windows", "trust").status.success());
        let cleaned = s.trust("windows", "clean --force").status.success();
        assert_eq!(cleaned, ok, "{}", s.log());
        assert_eq!(s.exists("state/trust.json"), !ok);
    }
}

#[test]
fn unreadable_sharing_records_never_block_prune_or_clean() {
    let _serial = serial();
    let s = Sandbox::new();
    // An interrupted write (empty) and a corrupt record.
    s.write("state/sharing-1-3000.json", "");
    s.write("state/sharing-2-3001.json", "{not json");
    // A record from a launcher that is gone, whose Tailscale is unavailable.
    let record = json!({
        "owner": {"pid": 999_999, "started": "gone"},
        "local_port": 3002,
        "tailscale": [["serve", 443]],
        "tunnels": [],
    });
    s.write("state/sharing-3-3002.json", record.to_string());
    s.fake("tailscale", "sys.exit(1)");
    s.ok("prune");
    assert!(!s.exists("state/sharing-1-3000.json"));
    assert!(!s.exists("state/sharing-2-3001.json"));
    // Kept for the next prune, since its Tailscale sharing may still be on.
    assert!(s.exists("state/sharing-3-3002.json"));
    s.ok("clean --force");
    assert!(!s.exists("state/sharing-3-3002.json"));
}
/// Without a terminal to ask on, `porch clean` lists what it would remove,
/// asks for --force and removes nothing.
#[test]
fn clean_without_force_refuses_when_it_cannot_ask() {
    let _serial = serial();
    let s = Sandbox::new();
    s.write("state/proxy.json", r#"{"port": 7999}"#);
    let out = s.run("clean");
    assert!(!out.status.success());
    let err = stderr(&out);
    for needle in ["removes everything Porch installed", "porch clean --force"] {
        assert!(err.contains(needle), "{err}");
    }
    assert!(
        s.exists("state/proxy.json"),
        "clean removed state without --force"
    );
}
