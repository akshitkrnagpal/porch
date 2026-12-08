//! Regression acceptance for takeover, orphan recovery, reservations and TLD removal.
//! Every daemon, child, hosts setting and state file is isolated from the machine configuration.
#![cfg(unix)]
mod common;
use common::{free_port, kill, stderr, stdout, Args};
use std::{
    cell::RefCell,
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, ExitStatus, Output, Stdio},
    time::Duration,
};

struct Sandbox {
    root: PathBuf,
    port: u16,
    children: RefCell<Vec<Child>>,
    groups: RefCell<BTreeSet<u32>>,
}
impl Sandbox {
    fn new() -> Self {
        let root = common::temp_dir("lifecycle");
        fs::create_dir_all(root.join("state")).unwrap();
        Self {
            root,
            port: free_port(),
            children: RefCell::default(),
            groups: RefCell::default(),
        }
    }
    fn command(&self, args: impl Args) -> Command {
        use std::os::unix::process::CommandExt;
        let mut command = common::porch_on(self.root.join("state"), self.port);
        command
            .args(args.args())
            .current_dir(&self.root)
            .env("PORCH_PREFIX", "")
            .env("PORCH_SKIP_TRUST", "1")
            .env("CI", "1")
            .process_group(0);
        // PORCH_ACTIVE, PORCH_APP_PORT and PORCH, and their PORTLESS_ names.
        for var in ["ACTIVE", "APP_PORT", ""] {
            command.env_remove(format!("PORCH_{var}").trim_end_matches('_'));
            command.env_remove(format!("PORTLESS_{var}").trim_end_matches('_'));
        }
        command
    }
    fn run(&self, args: impl Args) -> Output {
        self.command(args).output().unwrap()
    }
    fn ok(&self, args: impl Args) -> Output {
        let args = args.args();
        let output = self.run(args.clone());
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        output
    }
    fn log(&self, index: usize) -> String {
        fs::read_to_string(self.root.join(format!("launcher-{index}.log"))).unwrap_or_default()
    }
    fn spawn(&self, args: impl Args) -> usize {
        let mut children = self.children.borrow_mut();
        let index = children.len();
        let log = fs::File::create(self.root.join(format!("launcher-{index}.log"))).unwrap();
        children.push(
            self.command(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        index
    }
    fn launcher_pid(&self, index: usize) -> i32 {
        self.children.borrow()[index].id() as i32
    }
    fn wait_launcher(&self, index: usize) -> ExitStatus {
        let mut status = None;
        let exited = common::poll(Duration::from_secs(15), || {
            status = self.children.borrow_mut()[index].try_wait().unwrap();
            status.is_some()
        });
        assert!(exited, "launcher did not exit: {}", self.log(index));
        status.unwrap()
    }
    fn pid_file(&self, name: &str) -> u32 {
        let mut pid = None;
        let written = common::poll(Duration::from_secs(15), || {
            pid = fs::read_to_string(self.root.join(name))
                .ok()
                .and_then(|raw| raw.trim().parse().ok());
            pid.is_some()
        });
        let logs: Vec<_> = (0..self.children.borrow().len())
            .map(|i| self.log(i))
            .collect();
        assert!(written, "{name} was not written; logs: {logs:?}");
        pid.unwrap()
    }
    fn track_group(&self, pid: u32) {
        self.groups.borrow_mut().insert(pid);
    }
    fn status(&self, host: &str) -> u16 {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        write!(
            stream,
            "GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut output = String::new();
        stream.read_to_string(&mut output).unwrap();
        output.split_whitespace().nth(1).unwrap().parse().unwrap()
    }
    /// The first and last port of the sandbox's private app port pool.
    fn pool(&self) -> (u16, u16) {
        let pool = common::app_ports(self.port);
        let (first, last) = pool.split_once('-').unwrap();
        (first.parse().unwrap(), last.parse().unwrap())
    }
    /// A port of the sandbox's own, other than the proxy's.
    fn other_port(&self) -> u16 {
        loop {
            let p = free_port();
            if p != self.port {
                return p;
            }
        }
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        // Read both fixture pid files and route ownership during failure cleanup:
        // an assertion may fire before the test registered its app group.
        let mut pids = self.groups.borrow().clone();
        if let Some(state) = fs::read(self.root.join("state/state.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        {
            let owners = state["owners"].as_object().cloned().unwrap_or_default();
            pids.extend(
                owners
                    .values()
                    .filter_map(|o| o["child"].as_u64())
                    .map(|p| p as u32),
            );
        }
        for entry in fs::read_dir(&self.root).into_iter().flatten().flatten() {
            if entry.path().extension().is_some_and(|e| e == "pid") {
                let pid = fs::read_to_string(entry.path()).ok();
                pids.extend(pid.and_then(|s| s.trim().parse::<u32>().ok()));
            }
        }
        for pid in pids {
            kill(-(pid as i32), libc::SIGKILL);
            kill(pid as i32, libc::SIGKILL);
        }
        for child in self.children.borrow_mut().iter_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = self.run("proxy stop");
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn alive(pid: u32) -> bool {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "stat="])
        .output()
        .unwrap();
    let state = stdout(&output);
    let state = state.trim();
    !state.is_empty() && !state.starts_with('Z')
}
fn wait_dead(pid: u32) {
    let what = format!("process {pid} to go away after cleanup");
    common::wait_for(what, Duration::from_secs(8), || !alive(pid));
}

#[test]
fn force_reuses_fixed_port_after_delayed_and_ignored_termination() {
    for mode in ["delayed", "ignore"] {
        let sandbox = Sandbox::new();
        fs::write(sandbox.root.join("takeover.py"), r#"import os,sys,socket,time,signal,pathlib
name,mode=sys.argv[1:]
s=socket.socket();s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
s.bind(('127.0.0.1',int(os.environ['PORT'])));s.listen()
def delayed(*a):
 time.sleep(1);sys.exit(0)
if mode=='delayed':signal.signal(signal.SIGTERM,delayed)
if mode=='ignore':signal.signal(signal.SIGTERM,signal.SIG_IGN)
pathlib.Path(name+'.pid').write_text(str(os.getpid()))
if name=='old':
 while True:time.sleep(.05)
while True:
 c,a=s.accept();c.recv(65536)
 body=name.encode();c.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: '+str(len(body)).encode()+b'\r\nConnection: close\r\n\r\n'+body);c.close()
"#).unwrap();
        let port = sandbox.other_port();
        let first = sandbox.spawn(format!(
            "demo --app-port {port} python3 takeover.py old {mode}"
        ));
        let old = sandbox.pid_file("old.pid");
        sandbox.track_group(old);
        let replacement = sandbox.spawn(format!(
            "demo --app-port {port} --force python3 takeover.py new normal"
        ));
        let new = sandbox.pid_file("new.pid");
        sandbox.track_group(new);
        wait_dead(old);
        sandbox.wait_launcher(first);
        assert_eq!(
            sandbox.status("demo.localhost"),
            200,
            "replacement unavailable after {mode} termination"
        );
        kill(sandbox.launcher_pid(replacement), libc::SIGTERM);
        sandbox.wait_launcher(replacement);
        wait_dead(new);
    }
}

#[test]
fn prune_kills_surviving_grandchild_after_launcher_and_group_leader_exit() {
    let sandbox = Sandbox::new();
    fs::write(
        sandbox.root.join("tree.py"),
        r#"import os,time,pathlib
worker=os.fork()
if worker==0:
 pathlib.Path('worker.pid').write_text(str(os.getpid()))
 while True:time.sleep(.05)
else:
 pathlib.Path('leader.pid').write_text(str(os.getpid()))
 while True:time.sleep(.05)
"#,
    )
    .unwrap();
    let launcher = sandbox.spawn("tree python3 tree.py");
    let leader = sandbox.pid_file("leader.pid");
    sandbox.track_group(leader);
    let worker = sandbox.pid_file("worker.pid");
    // Simulate abrupt loss only after the launcher recorded the child it owns;
    // prune finds the surviving tree through that record.
    let mut state = serde_json::Value::Null;
    common::wait_for(
        "launcher to record its child",
        Duration::from_secs(15),
        || {
            state = fs::read(sandbox.root.join("state/state.json"))
                .ok()
                .and_then(|raw| serde_json::from_slice(&raw).ok())
                .unwrap_or_default();
            let owner = &state["owners"]["tree"];
            owner["child"] == leader && owner["child_started"].is_string()
        },
    );
    kill(sandbox.launcher_pid(launcher), libc::SIGKILL);
    sandbox.wait_launcher(launcher);
    kill(leader as i32, libc::SIGTERM);
    wait_dead(leader);
    assert!(alive(worker), "fixture grandchild exited unexpectedly");
    sandbox.ok("prune --force");
    wait_dead(worker);
    let output = sandbox.ok("list --json");
    let routes: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(routes["routes"].as_array().unwrap().is_empty());
}

#[test]
fn automatic_allocator_refuses_blocked_ports_when_the_safe_pool_is_full() {
    let sandbox = Sandbox::new();
    let refused = |range: &str, why: &str| {
        let output = sandbox
            .command([
                "blocked",
                "python3",
                "-c",
                "open('spawned','w').write('unexpected')",
            ])
            .env("PORCH_APP_PORTS", range)
            .output()
            .unwrap();
        let stderr = stderr(&output);
        assert!(!output.status.success(), "{why}: {stderr}");
        assert!(
            stderr.contains(&format!("all app ports {range} are occupied")),
            "{why}: {stderr}"
        );
        assert!(
            !sandbox.root.join("spawned").exists(),
            "{why}: child started"
        );
    };
    // Pools whose only ports are framework-blocked are full, not usable.
    refused("4045-4045", "allocated framework-blocked port 4045");
    refused("4190-4190", "allocated framework-blocked port 4190");
    // Every port of the sandbox's private pool is occupied.
    let (first, last) = sandbox.pool();
    let held: Vec<_> = (first..=last)
        .map(|port| TcpListener::bind(("127.0.0.1", port)).unwrap())
        .collect();
    refused(
        &common::app_ports(sandbox.port),
        "allocated an occupied port",
    );
    drop(held);
}

#[test]
fn dead_routes_do_not_consume_free_app_port_reservations() {
    let sandbox = Sandbox::new();
    let (first, last) = sandbox.pool();
    let dead: Vec<_> = (first..=last)
        .map(|port| serde_json::json!({"name": format!("dead-{port}"), "target": format!("http://127.0.0.1:{port}"), "pid": 2_000_000_000u32}))
        .collect();
    fs::write(
        sandbox.root.join("state/state.json"),
        serde_json::json!({"routes": dead}).to_string(),
    )
    .unwrap();
    let output = sandbox.ok([
        "fresh",
        "python3",
        "-c",
        "import os;print(os.environ['PORT'])",
    ]);
    let port: u16 = stdout(&output).trim().parse().unwrap();
    assert!(
        (first..=last).contains(&port),
        "{port} outside {first}..={last}"
    );
}

#[test]
fn removing_one_tld_from_an_unscoped_alias_preserves_the_other_domain() {
    let sandbox = Sandbox::new();
    sandbox.ok("proxy start --no-tls --tld localhost,test");
    // Unreachable upstream makes 502 prove a route still exists without a separate fixture server.
    sandbox.ok("alias demo 1");
    assert_eq!(sandbox.status("demo.test"), 502);
    assert_eq!(sandbox.status("demo.localhost"), 502);
    sandbox.ok("alias --remove demo --tld test");
    assert_eq!(sandbox.status("demo.test"), 404);
    assert_eq!(sandbox.status("demo.localhost"), 502);
}

/// A command that asks an already-running service manager to serve the app
/// port (`docker run -p`, `pm2 start` with its daemon up) exits 0 while the
/// manager, which Porch did not start, holds the socket. Porch must not adopt
/// that manager, or `porch stop` would signal the manager's whole group.
#[test]
fn handoff_never_adopts_a_listener_porch_did_not_start() {
    let sandbox = Sandbox::new();
    let port = sandbox.other_port();
    // The manager leads its own group with a second member, like a daemon
    // and the containers or apps it supervises.
    fs::write(
        sandbox.root.join("manager.py"),
        r#"import os,sys,socket,time,pathlib
port=int(sys.argv[1])
os.setsid()
member=os.fork()
if member==0:
 pathlib.Path('member.pid').write_text(str(os.getpid()))
 while True:time.sleep(.05)
pathlib.Path('manager.pid').write_text(str(os.getpid()))
while not pathlib.Path('serve').exists():time.sleep(.02)
s=socket.socket();s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1)
s.bind(('127.0.0.1',port));s.listen()
pathlib.Path('listening').write_text('1')
while True:
 c,a=s.accept();c.recv(65536);c.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok');c.close()
"#,
    )
    .unwrap();
    let mut manager = Command::new("python3")
        .arg("manager.py")
        .arg(port.to_string())
        .current_dir(&sandbox.root)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let manager_pid = sandbox.pid_file("manager.pid");
    let member = sandbox.pid_file("member.pid");
    sandbox.track_group(manager_pid);
    // The launched command only asks the manager to listen, then exits 0
    // once it does.
    let output = sandbox.run([
        "managed",
        "--app-port",
        &port.to_string(),
        "python3",
        "-c",
        "import pathlib,time\npathlib.Path('serve').write_text('1')\nwhile not pathlib.Path('listening').exists():time.sleep(.02)",
    ]);
    let stop = sandbox.run("stop managed");
    std::thread::sleep(Duration::from_millis(300));
    let survived = alive(manager_pid) && alive(member);
    kill(-(manager_pid as i32), libc::SIGKILL);
    let _ = manager.wait();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        survived,
        "porch stop killed a service manager it never started; stop said: {}",
        stderr(&stop)
    );
}

/// Looking for a free app port happens while every other porch command waits
/// for the state lock, so busy ports are skipped with a plain bind: no `lsof`
/// or `ss` process and no connection probes per port.
#[test]
fn busy_app_ports_are_skipped_without_owner_lookups() {
    let sandbox = Sandbox::new();
    let bin = sandbox.root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let calls = sandbox.root.join("lookups.log");
    for tool in ["lsof", "ss"] {
        let script = format!(
            "#!/bin/sh\necho {tool} >> \"{}\"\nexit 1\n",
            calls.display()
        );
        common::write_executable(&bin.join(tool), &script);
    }
    // All but the last port of the private pool are busy.
    let (first, last) = sandbox.pool();
    let held: Vec<_> = (first..last)
        .map(|port| TcpListener::bind(("127.0.0.1", port)).unwrap())
        .collect();
    sandbox.ok("proxy start");
    let output = sandbox
        .command([
            "busy",
            "python3",
            "-c",
            "import os;print(os.environ['PORT'])",
        ])
        .env("PATH", common::path_with(&bin))
        .output()
        .unwrap();
    drop(held);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output).trim(), last.to_string());
    let lookups = fs::read_to_string(&calls).unwrap_or_default();
    assert!(
        lookups.is_empty(),
        "owner lookups while allocating: {lookups}"
    );
}
