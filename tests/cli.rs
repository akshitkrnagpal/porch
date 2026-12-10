mod common;
use common::{block_on, client, read_json, spawn_quiet, stderr, stdout, wait_for, Args};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};
struct Sandbox {
    root: PathBuf,
    port: u16,
}
impl Sandbox {
    fn new() -> Self {
        Self {
            root: common::temp_dir("cli"),
            port: common::free_port(),
        }
    }
    fn command(&self, args: impl Args) -> Command {
        let mut c = common::porch_on(self.root.join("state"), self.port);
        c.args(args.args())
            .current_dir(&self.root)
            .env("PORCH_SKIP_TRUST", "1")
            .env("CI", "1");
        c
    }
    fn run(&self, args: impl Args) -> Output {
        self.command(args).output().unwrap()
    }
    fn spawn(&self, args: impl Args) -> Child {
        spawn_quiet(&mut self.command(args))
    }
    /// Asserts the exit code and reports porch's own output on mismatch, so a
    /// startup failure is distinguishable from lost child exit status.
    fn exits(&self, args: impl Args, code: i32) {
        let o = self.run(args.args());
        assert_eq!(
            o.status.code(),
            Some(code),
            "{:?} in {}\nstdout: {}\nstderr: {}",
            args.args(),
            self.root.display(),
            stdout(&o),
            stderr(&o)
        );
    }
    fn ok(&self, args: impl Args) -> String {
        let o = self.run(args.args());
        let root = self.root.display();
        assert!(
            o.status.success(),
            "{:?} in {root}: {}",
            args.args(),
            stderr(&o)
        );
        String::from_utf8(o.stdout).unwrap()
    }
    fn json(&self, args: impl Args) -> Value {
        serde_json::from_str(&self.ok(args)).unwrap()
    }
    fn state(&self) -> Value {
        std::fs::read(self.root.join("state/state.json")).map_or_else(
            |_| json!({"routes": []}),
            |b| serde_json::from_slice(&b).unwrap(),
        )
    }
    fn routes(&self) -> Vec<Value> {
        self.state()["routes"].as_array().unwrap().clone()
    }
    fn wait_route(&self, name: &str) {
        wait_for(format!("route {name}"), Duration::from_secs(15), || {
            self.routes().iter().any(|r| r["name"] == name)
        });
    }
    fn write(&self, name: &str, contents: impl AsRef<[u8]>) {
        std::fs::write(self.root.join(name), contents).unwrap();
    }
    fn settings(&self) -> Value {
        read_json(self.root.join("state/proxy.json"))
    }
    /// A request through the proxy for `host`.
    fn get(&self, host: &str, path: &str) -> reqwest::RequestBuilder {
        client()
            .get(format!("http://127.0.0.1:{}{path}", self.port))
            .header("host", host)
    }
    fn write_server(&self) {
        self.write(
            "server.py",
            r#"import os,json,http.server,socket
# HTTPServer resolves its server name during bind; keep this fixture independent of runner DNS.
socket.getfqdn=lambda name: "localhost"
open('child-env.json','w').write(json.dumps(dict(os.environ)))
class Server(http.server.BaseHTTPRequestHandler):
 def do_GET(self):
  self.send_response(200);self.end_headers();self.wfile.write(os.environ['PORTLESS_URL'].encode())
 def log_message(self,*args):pass
http.server.HTTPServer(('127.0.0.1',int(os.environ['PORT'])),Server).serve_forever()
"#,
        );
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.run("proxy stop");
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
#[test]
fn aliases_public_urls_scoping_force_and_json() {
    let s = Sandbox::new();
    s.ok("alias api.demo 43121");
    assert_eq!(
        s.ok("get api.demo --no-worktree").trim(),
        format!("http://api.demo.localhost:{}", s.port)
    );
    assert!(!s.run("alias api.demo 43122").status.success());
    s.ok("alias api.demo 43122 --force");
    assert_eq!(
        s.json("list --json")["routes"][0]["target"],
        "http://localhost:43122"
    );
    assert!(s.ok("list").contains("api.demo.localhost"));
    s.ok("alias --remove api.demo");
    assert_eq!(s.routes().len(), 0);
    assert!(s
        .ok("get unregistered --no-worktree")
        .contains("unregistered.localhost"));
}
#[test]
fn malformed_flags_and_names_fail_without_mutation() {
    let s = Sandbox::new();
    for a in [
        "run --app-port 0 echo",
        "run --unknown echo",
        "alias bad/name 1234",
        "alias -bad 1234",
        "alias good ftp://x",
        "proxy start --port 0",
        "proxy start --cert missing",
    ] {
        assert!(!s.run(a).status.success(), "{a:?}");
    }
    assert_eq!(s.routes().len(), 0);
}
#[test]
fn concurrent_writers_preserve_every_route() {
    let s = Sandbox::new();
    let children: Vec<_> = (0..24)
        .map(|i| s.spawn(format!("alias route{i} 1234")))
        .collect();
    for mut c in children {
        assert!(c.wait().unwrap().success());
    }
    assert_eq!(s.routes().len(), 24);
}
#[test]
fn real_autostart_launch_forward_env_signal_and_readiness() {
    let s = Sandbox::new();
    s.write_server();
    let app_port = common::free_port().to_string();
    let mut child = s.spawn(format!("demo --app-port {app_port} -- python3 server.py"));
    s.wait_route("demo");
    assert!(s.root.join("state/proxy.ready").is_file());
    block_on(async {
        let d = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(r) = s.get("demo.localhost", "/").send().await {
                if r.status().is_success() {
                    let body = r.text().await.unwrap();
                    assert_eq!(body, format!("http://demo.localhost:{}", s.port));
                    break;
                }
            }
            assert!(Instant::now() < d);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });
    let env = read_json(s.root.join("child-env.json"));
    assert_eq!(env["PORT"], app_port);
    assert_eq!(env["HOST"], "127.0.0.1");
    #[cfg(unix)]
    common::kill(child.id() as i32, libc::SIGTERM);
    #[cfg(windows)]
    {
        assert!(
            porch::shutdown::request(child.id()),
            "launcher must accept a graceful stop request"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("launcher did not exit after a graceful stop request");
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    assert_eq!(child.wait().unwrap().code(), Some(143));
    assert!(s.routes().is_empty());
}
#[test]
fn bare_script_named_run_reserved_name_and_exit_code() {
    let s = Sandbox::new();
    s.write("package.json", r#"{"name":"fixture","scripts":{"dev":"node -e \"process.exit(23)\"","start":"node -e \"process.exit(17)\""},"portless":{"name":"configured"}}"#);
    s.exits("", 23);
    s.exits("--script start", 17);
    s.exits("run --name explicit node -e process.exit(31)", 31);
    s.exits("--name proxy node -e process.exit(19)", 19);
    assert!(s.routes().is_empty());
}
#[test]
fn bypass_does_not_start_proxy_or_inject_port() {
    let s = Sandbox::new();
    let o = s
        .command("run node -e console.log(process.env.PORTLESS_URL||'bypassed')")
        .env("PORTLESS", "0")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(stdout(&o).trim(), "bypassed");
    assert!(!s.root.join("state/proxy.pid").exists());
}
#[test]
fn daemon_remembers_settings_and_rejects_bind_failure() {
    let s = Sandbox::new();
    s.ok("proxy start --no-tls --tld localhost,test --wildcard");
    s.ok("proxy stop");
    assert_eq!(s.ok("proxy status").trim(), "stopped");
    s.ok("run node -e process.exit(0)");
    let v = s.settings();
    assert_eq!(v["tlds"], json!(["localhost", "test"]));
    assert_eq!(v["wildcard"], true);
    s.ok("proxy stop");
    // Occupy the port with a live listener. The stopped proxy's connections can
    // leave the port in TIME_WAIT, which blocks a plain bind but is not what
    // this test is about.
    use socket2::{Domain, Protocol, Socket, Type};
    let listener = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
    let address: socket2::SockAddr = std::net::SocketAddr::from(([127, 0, 0, 1], s.port)).into();
    // Unix: SO_REUSEADDR binds over TIME_WAIT, never over a live listener.
    #[cfg(unix)]
    {
        listener.set_reuse_address(true).unwrap();
        listener.bind(&address).unwrap();
    }
    // Windows: SO_REUSEADDR would also bind over a live listener, so wait for
    // the port to be free instead. The bound is a watchdog (Windows keeps
    // TIME_WAIT for at most 240s); a passing run binds at once or soon after.
    #[cfg(windows)]
    {
        let deadline = Instant::now() + Duration::from_secs(240);
        while let Err(e) = listener.bind(&address) {
            // Only "in use" is worth waiting out.
            assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse, "{e}");
            let port = s.port;
            assert!(Instant::now() < deadline, "port {port} never freed: {e}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    listener.listen(16).unwrap();
    assert!(!s.run("proxy start").status.success());
    assert!(!s.root.join("state/proxy.ready").exists());
    drop(listener);
}
#[cfg(unix)]
#[test]
fn orphan_prune_kills_child_group_and_preserves_static_alias() {
    let s = Sandbox::new();
    s.write_server();
    s.ok("alias static 12345");
    let mut child = s.spawn("orphan python3 server.py");
    s.wait_route("orphan");
    let mut pid = 0;
    wait_for("orphan's child", Duration::from_secs(5), || {
        pid = s.state()["owners"]["orphan"]["child"].as_u64().unwrap_or(0) as u32;
        pid != 0
    });
    common::kill(child.id() as i32, libc::SIGKILL);
    child.wait().unwrap();
    s.ok("prune --force");
    let routes = s.routes();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0]["name"], "static");
    wait_for("orphan child exit", Duration::from_secs(5), || {
        !porch::state::alive(pid)
    });
}

#[cfg(unix)]
#[test]
fn https_opt_in_ca_environment_allows_node_to_call_another_app() {
    let s = Sandbox::new();
    let mut server = spawn_quiet(s.command(["secure","node","-e","const fs=require('fs');require('http').createServer((q,r)=>r.end('from-secure')).listen(process.env.PORT,'127.0.0.1',()=>{fs.writeFileSync('secure.tmp','');fs.renameSync('secure.tmp','secure.ready')})"]).env("PORCH_HTTPS", "1"));
    s.wait_route("secure");
    // A registered route only means the app was started; the client must not
    // reach it (and get a 502) before it listens.
    wait_for("secure app listening", Duration::from_secs(30), || {
        s.root.join("secure.ready").exists()
    });
    assert_eq!(s.settings()["tls"], true);
    // One request: the proxy and the app are both ready, so any failure is real.
    let script=format!("const https=require('https');https.get({{hostname:'127.0.0.1',port:{},servername:'secure.localhost',headers:{{host:'secure.localhost'}}}},r=>{{let b='';r.on('data',c=>b+=c);r.on('end',()=>{{console.log(b);if(b!=='from-secure')console.error('status '+r.statusCode+': '+b);process.exit(b==='from-secure'?0:1)}})}}).on('error',e=>{{console.error(e);process.exit(1)}})",s.port);
    let output = s
        .command(["client", "node", "-e", &script])
        .env("PORCH_HTTPS", "1")
        .output()
        .unwrap();
    common::kill(server.id() as i32, libc::SIGTERM);
    let _ = server.wait();
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output).trim(), "from-secure");
    let state = s.state();
    assert!(state["routes"].as_array().unwrap().is_empty(), "{state:#}");
}

#[cfg(unix)]
#[test]
fn concurrent_autostarts_reserve_distinct_ports_and_one_ready_daemon() {
    let s = Sandbox::new();
    let names = ["one", "two", "three"];
    let children = names.map(|name| s.spawn([name, "node", "-e", "setInterval(()=>{},1000)"]));
    for name in names {
        s.wait_route(name);
    }
    let routes = s.routes();
    let mut ports: Vec<_> = routes
        .iter()
        .map(|r| r["target"].as_str().unwrap())
        .collect();
    ports.sort();
    ports.dedup();
    for mut child in children {
        common::kill(child.id() as i32, libc::SIGTERM);
        let _ = child.wait();
    }
    assert_eq!(ports.len(), 3);
    assert!(s.routes().is_empty());
    assert_eq!(s.ok("proxy status").trim(), "running");
}
#[test]
fn global_reserved_name_bypass_and_unregistered_get_work() {
    let s = Sandbox::new();
    let out = s.run("--prefix review --name list node -e console.log(process.env.PORTLESS_URL)");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("review.list.localhost"));
    assert_eq!(
        s.ok("get backend --no-worktree").trim(),
        format!("http://backend.localhost:{}", s.port)
    );
}

#[cfg(unix)]
#[test]
fn self_daemonized_server_inherits_route_until_explicit_takeover() {
    let s = Sandbox::new();
    s.write(
        "daemon.py",
        r#"import os,http.server,socket
socket.getfqdn=lambda name: "localhost"
pid=os.fork()
if pid:os._exit(0)
os.setsid()
fd=os.open(os.devnull,os.O_RDWR)
for target in (0,1,2):os.dup2(fd,target)
open('daemon.pid','w').write(str(os.getpid()))
class Server(http.server.BaseHTTPRequestHandler):
 def do_GET(self):self.send_response(200);self.end_headers();self.wfile.write(b'daemon survived')
 def log_message(self,*args):pass
http.server.HTTPServer(('127.0.0.1',int(os.environ['PORT'])),Server).serve_forever()
"#,
    );
    let out = s.run("daemon python3 daemon.py");
    let pid: u32 = std::fs::read_to_string(s.root.join("daemon.pid"))
        .unwrap()
        .parse()
        .unwrap();
    // Explicit takeover is responsible for stopping the retained detached server.
    let retained = s
        .routes()
        .iter()
        .any(|r| r["name"] == "daemon" && r["pid"] == pid);
    // The daemon left the launched command's group (setsid): only its own pid
    // is recorded, so stopping the route never signals a group.
    let single_process = s.state()["owners"]["daemon"]["child"].is_null();
    let body = block_on(async {
        let r = s.get("daemon.localhost", "").send().await.unwrap();
        r.text().await.unwrap()
    });
    let takeover = s.run("alias daemon 12345 --force");
    if porch::state::alive(pid) {
        common::kill(pid as i32, libc::SIGKILL);
    }
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(retained);
    assert!(single_process, "{}", s.state());
    assert_eq!(body, "daemon survived");
    assert!(takeover.status.success(), "{}", stderr(&takeover));
}

#[test]
fn proxy_and_app_refuse_wildcard_port_collisions() {
    use socket2::{Domain, Protocol, Socket, Type};
    for ipv6 in [false, true] {
        let domain = if ipv6 { Domain::IPV6 } else { Domain::IPV4 };
        let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP)).unwrap();
        // Match real servers that enable reuse on macOS, including dual-stack [::].
        socket.set_reuse_address(true).unwrap();
        if ipv6 {
            socket.set_only_v6(false).unwrap();
        }
        let addr: std::net::SocketAddr = if ipv6 { "[::]:0" } else { "0.0.0.0:0" }.parse().unwrap();
        socket.bind(&addr.into()).unwrap();
        socket.listen(16).unwrap();
        let port = socket.local_addr().unwrap().as_socket().unwrap().port();
        let s = Sandbox::new();
        let out = s.run(format!(
            "proxy start --no-tls --bind 127.0.0.1 --port {port}"
        ));
        let family = if ipv6 { "dualstack" } else { "IPv4" };
        assert!(
            !out.status.success(),
            "proxy silently shared {family} wildcard port {port}"
        );
        assert!(stderr(&out).contains("unavailable"));
        s.ok("proxy start --no-tls");
        let out = s.run(format!("collision --app-port {port} -- true"));
        assert!(
            !out.status.success(),
            "app silently shared wildcard port {port}"
        );
        assert!(stderr(&out).contains("unavailable"));
    }
}

#[cfg(unix)]
#[test]
fn proxy_stays_within_its_descriptor_limit() {
    // Two daemons with a soft limit of 64 descriptors and 110 clients that
    // never finish a request head. With a hard limit of 64 the proxy can't
    // raise its limit: it serves what fits, sheds the rest without running
    // out of descriptors, and recovers. With room to raise it, it serves all
    // of them and still answers a new client.
    let script = r#"
import os,resource,socket,subprocess,sys,tempfile,time
exe=sys.argv[1]
_,parent_hard=resource.getrlimit(resource.RLIMIT_NOFILE)
def run(hard,port):
 with tempfile.TemporaryDirectory(prefix='porch-fds-') as root:
  env=os.environ.copy();env.update(PORCH_STATE_DIR=root,PORCH_SYNC_HOSTS='0',PORCH_SKIP_TRUST='1',PORCH_CLEAN_URLS='0')
  def limit():resource.setrlimit(resource.RLIMIT_NOFILE,(64,hard))
  def fresh(timeout):
   with socket.create_connection(('127.0.0.1',port),timeout=timeout) as c:
    c.sendall(b'GET / HTTP/1.1\r\nHost: unknown.localhost\r\nConnection: close\r\n\r\n')
    c.settimeout(timeout);return c.recv(4096)
  with open(root+'/log','w+') as log:
   child=subprocess.Popen([exe,'proxy','start','--foreground','--no-tls','--bind','127.0.0.1','--port',str(port)],env=env,stdout=log,stderr=log,preexec_fn=limit)
   sockets=[]
   try:
    deadline=time.monotonic()+10
    while not os.path.exists(root+'/proxy.ready'):
     assert child.poll() is None,'proxy exited before ready: '+open(root+'/log').read()
     assert time.monotonic()<deadline,'proxy never ready'
     time.sleep(.02)
    for i in range(110):
     c=socket.create_connection(('127.0.0.1',port),timeout=2)
     c.sendall(b'GET / HTTP/1.1\r\n');sockets.append(c)
    if hard==64:
     # Connections are accepted in order: once the last one is shed, the
     # proxy has handled every one.
     sockets[-1].settimeout(10)
     try:assert sockets[-1].recv(1)==b'','connection beyond the cap was served'
     except ConnectionResetError:pass
    else:
     assert b'404' in fresh(5),'no room for a new client'
    # A separate handle: seeking `log` would move the daemon's write offset.
    assert 'accept failed' not in open(root+'/log').read(),'proxy ran out of descriptors'
    assert child.poll() is None,'connection flood terminated daemon'
    for c in sockets:c.close()
    sockets=[]
    deadline=time.monotonic()+5
    while True:
     try:
      if b'404' in fresh(1):break
     except (OSError,TimeoutError):pass
     assert time.monotonic()<deadline,'proxy did not recover after the flood'
   finally:
    for c in sockets:c.close()
    if child.poll() is None:child.terminate()
    try:child.wait(timeout=5)
    except subprocess.TimeoutExpired:child.kill();child.wait()
# A port each: on Linux the first daemon's closed connections can keep its
# port from being bound again for a while.
run(64,int(sys.argv[2]))
if parent_hard==resource.RLIM_INFINITY or parent_hard>=4096:run(4096,int(sys.argv[3]))
"#;
    // Private ports: one freed by Python could be reassigned before the
    // daemon binds it.
    let ports = [common::free_port(), common::free_port()].map(|p| p.to_string());
    let out = Command::new("python3")
        .args(["-c", script, common::porch_bin(), &ports[0], &ports[1]])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
}

#[test]
fn https_urls_keep_the_no_sudo_port_and_saved_proxy_ports() {
    let s = Sandbox::new();
    std::fs::create_dir_all(s.root.join("state")).unwrap();
    // (saved settings, PORCH_HTTPS, PORCH_PORT, URL)
    for (saved, https, port, want) in [
        // HTTPS no longer implies 443 (and sudo); it stays on the default high port.
        (None, "1", None, "https://web.localhost:7462"),
        // The standard port is still available when asked for explicitly.
        (None, "1", Some("443"), "https://web.localhost"),
        // Existing HTTPS-on-443 setups keep their port.
        (Some((443, true)), "1", None, "https://web.localhost"),
        // Switching protocols never lands on the other protocol's privileged port.
        (Some((80, false)), "1", None, "https://web.localhost:7462"),
        (Some((443, true)), "0", None, "http://web.localhost:7462"),
        // A custom high port is kept when HTTPS is turned on.
        (Some((8080, false)), "1", None, "https://web.localhost:8080"),
    ] {
        if let Some((port, tls)) = saved {
            let saved = json!({"port": port, "tls": tls, "tlds": ["localhost"]});
            s.write("state/proxy.json", saved.to_string());
        }
        let mut c = s.command("get web");
        c.env_remove("PORCH_PORT").env("PORCH_HTTPS", https);
        if let Some(port) = port {
            c.env("PORCH_PORT", port);
        }
        let o = c.output().unwrap();
        assert!(o.status.success(), "{}", stderr(&o));
        assert_eq!(stdout(&o).trim(), want, "{saved:?} {https} {port:?}");
    }
}

#[test]
fn bare_domain_serves_a_dashboard_and_app_list() {
    let s = Sandbox::new();
    let up = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let up_port = up.local_addr().unwrap().port();
    s.ok(format!("alias web {up_port}"));
    s.ok("alias --private secret 1");
    s.ok("proxy start");
    block_on(async {
        let get =
            |path: &str, accept: &str| s.get("localhost", path).header("accept", accept).send();
        let page = get("/", "text/html").await.unwrap();
        assert_eq!(page.status(), 200);
        let html = page.text().await.unwrap();
        assert!(
            html.contains("Your apps") && html.contains("web.localhost"),
            "{html}"
        );
        let json: Value = get("/_porch/apps.json", "*/*")
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let apps = json["apps"].as_array().unwrap();
        let app = |name: &str| apps.iter().find(|a| a["name"] == name).unwrap();
        assert_eq!(app("web")["health"], "ok");
        assert_eq!(app("secret")["private"], true);
        assert_eq!(app("secret")["health"], "not listening");
        // An unknown name is still a 404, not the dashboard.
        let missing = s.get("nope.localhost", "/").header("accept", "text/html");
        assert_eq!(missing.send().await.unwrap().status(), 404);
    });
    drop(up);
}

#[test]
fn dashboard_keeps_its_address_with_a_custom_tld() {
    let s = Sandbox::new();
    let up = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    s.ok("proxy start --tld test");
    s.ok(format!("alias web {}", up.local_addr().unwrap().port()));
    block_on(async {
        let port = s.port;
        // The documented address (and porch.localhost, and the bare TLD).
        for host in ["localhost", "porch.localhost", "test"] {
            for host in [host.to_owned(), format!("{host}:{port}")] {
                let page = s.get(&host, "/").header("accept", "text/html");
                let page = page.send().await.unwrap();
                assert_eq!(page.status(), 200, "{host}");
                let html = page.text().await.unwrap();
                assert!(
                    html.contains("Your apps") && html.contains("web.test"),
                    "{host}: {html}"
                );
                // Its live catalog, at the same origin as the page.
                let same_origin = s
                    .get(&host, "/_porch/apps.json")
                    .header("sec-fetch-site", "same-origin")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(same_origin.status(), 200, "{host}");
                let json: Value = same_origin.json().await.unwrap();
                assert_eq!(json["apps"][0]["host"], "web.test", "{json}");
                // Another site's page still can't read it.
                for site in ["cross-site", "same-site"] {
                    let other = s
                        .get(&host, "/_porch/apps.json")
                        .header("sec-fetch-site", site)
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(other.status(), 403, "{host} {site}");
                }
            }
        }
        // Other names outside the TLD are still refused, not the dashboard.
        for host in ["web.localhost", "example.com"] {
            let r = s.get(host, "/").header("accept", "text/html");
            assert_eq!(r.send().await.unwrap().status(), 421, "{host}");
        }
    });
    drop(up);
}

#[test]
fn private_survives_partial_alias_edits_and_urls_are_stored_canonically() {
    let s = Sandbox::new();
    std::fs::create_dir_all(s.root.join("state")).unwrap();
    let settings =
        json!({"port": s.port, "tls": false, "tlds": ["localhost", "test"], "unprivileged": true});
    s.write("state/proxy.json", settings.to_string());
    s.ok("alias hidden 3000 --private");
    s.ok("remove hidden --tld test");
    let state = s.state();
    let private: Vec<_> = state["private"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let routes: Vec<_> = s
        .routes()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(routes, ["hidden.localhost"]);
    assert_eq!(private, ["hidden.localhost"]);
    // Scoped replacement keeps the untouched domain private too.
    s.ok("alias both 3001 --private");
    s.ok("alias both 3002 --tld test --force");
    let state = s.state();
    assert!(
        state["private"].to_string().contains("both.localhost"),
        "{state}"
    );
    // URLs are stored percent-encoded, credentials refused.
    s.ok(["alias", "spaced", "http://127.0.0.1:3003/hello world"]);
    assert!(s
        .state()
        .to_string()
        .contains("http://127.0.0.1:3003/hello%20world"));
    assert!(!s
        .run("alias creds http://u:p@127.0.0.1:3004")
        .status
        .success());
}

#[test]
fn upstream_alias_dials_loopback_with_its_own_host_and_verifies_tls() {
    let s = Sandbox::new();
    let dir = s.root.join("backend");
    std::fs::create_dir_all(&dir).unwrap();
    let cert = Command::new("openssl")
        .args("req -x509 -newkey rsa:2048 -nodes -keyout k.pem -out c.pem -subj /CN=api.internal -addext subjectAltName=DNS:api.internal -days 1".split(' '))
        .current_dir(&dir)
        .output();
    if !cert.is_ok_and(|o| o.status.success()) {
        eprintln!("skipping: openssl unavailable");
        return;
    }
    let tls_port = common::free_port();
    let plain_port = common::free_port();
    let script = "import http.server,ssl,sys\nclass H(http.server.BaseHTTPRequestHandler):\n def do_GET(self):\n  b=('host='+str(self.headers.get('Host'))).encode();self.send_response(200);self.send_header('Content-Length',str(len(b)));self.end_headers();self.wfile.write(b)\n def log_message(self,*a):pass\ns=http.server.HTTPServer(('127.0.0.1',int(sys.argv[1])),H)\nif sys.argv[2]=='tls':\n c=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER);c.load_cert_chain('c.pem','k.pem');s.socket=c.wrap_socket(s.socket,server_side=True)\nprint('ready',flush=True)\ns.serve_forever()\n";
    let mut servers = common::Children(Vec::new());
    for (port, mode) in [(tls_port, "tls"), (plain_port, "plain")] {
        let mut server = Command::new("python3")
            .args(["-c", script, &port.to_string(), mode])
            .current_dir(&dir)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let mut out = std::io::BufReader::new(server.stdout.as_mut().unwrap());
        std::io::BufRead::read_line(&mut out, &mut line).unwrap();
        servers.0.push(server);
    }
    s.ok(format!(
        "alias verified {tls_port} --upstream https://api.internal"
    ));
    s.ok(format!(
        "alias insecure {tls_port} --upstream https://api.internal --insecure"
    ));
    s.ok(format!(
        "alias plain {plain_port} --upstream http://api.internal:8080"
    ));
    s.ok("proxy start");
    block_on(async {
        let get = |name: &str| s.get(&format!("{name}.localhost"), "/").send();
        // A self-signed backend is refused unless the alias opted out.
        let verified = get("verified").await.unwrap();
        assert_eq!(verified.status(), 502);
        assert!(verified
            .text()
            .await
            .unwrap()
            .contains("upstream_certificate"));
        let body = |name| async move { get(name).await.unwrap().text().await.unwrap() };
        assert_eq!(body("insecure").await, "host=api.internal");
        assert_eq!(body("plain").await, "host=api.internal:8080");
    });
    drop(servers);
}

#[cfg(unix)]
#[test]
fn detached_logs_survive_force_replacement_and_invalid_utf8() {
    let s = Sandbox::new();
    let app = "import os,socket,sys,time\ns=socket.socket()\ns.bind(('127.0.0.1',int(os.environ['PORT'])))\ns.listen()\nfor i in range(5): print('line',i,flush=True)\nsys.stdout.buffer.write(b'bad \\xff byte\\n');sys.stdout.flush()\nwhile True:\n print('tick',flush=True);time.sleep(0.05)";
    s.ok(["run", "--detach", "--name", "bg", "python3", "-c", app]);
    wait_for("output from the first run", Duration::from_secs(15), || {
        stdout(&s.run("logs bg")).contains("tick")
    });
    // One invalid byte no longer makes the whole log unreadable.
    let all = s.run("logs bg");
    assert!(all.status.success(), "{}", stderr(&all));
    let all = String::from_utf8(all.stdout).expect("logs prints valid UTF-8");
    assert!(
        all.contains("line 0") && all.contains("bad \u{FFFD} byte"),
        "{all}"
    );
    let last = s.ok("logs bg --lines 1");
    assert_eq!(last.lines().count(), 1, "{last}");
    // Replacing it: the old run's output moves to bg.log.1, and the new log
    // never gets the old launcher's writes (or a hole of NUL bytes).
    s.ok(["run", "--detach", "--force", "--name", "bg", "python3", "-c", "import os,socket,time\ns=socket.socket()\ns.bind(('127.0.0.1',int(os.environ['PORT'])))\ns.listen()\nprint('second run',flush=True)\nwhile True: time.sleep(1)"]);
    wait_for(
        "output from the second run",
        Duration::from_secs(15),
        || s.ok("logs bg").contains("second run"),
    );
    std::thread::sleep(Duration::from_millis(300));
    let log = std::fs::read(s.root.join("state/logs/bg.log")).unwrap();
    let previous = std::fs::read(s.root.join("state/logs/bg.log.1")).unwrap();
    s.ok("stop bg");
    assert!(!log.contains(&0), "NUL bytes in the new log");
    assert!(
        !String::from_utf8_lossy(&log).contains("tick"),
        "old run wrote into the new log"
    );
    assert!(String::from_utf8_lossy(&previous).contains("line 0"));
}

#[test]
fn detached_runs_answer_log_and_stop() {
    let s = Sandbox::new();
    let o = s.run([
        "run", "--detach", "--name", "bg", "python3", "-c",
        "import os,socket,time\ns=socket.socket()\ns.bind(('127.0.0.1',int(os.environ['PORT'])))\ns.listen()\nprint('hello from bg',flush=True)\nwhile True: time.sleep(1)",
    ]);
    let out = stdout(&o);
    assert!(o.status.success(), "{out}{}", stderr(&o));
    assert_eq!(out.trim(), format!("http://bg.localhost:{}", s.port));
    // The app answers once run returns (allowing a moment for the health
    // probe on slow CI runners); on failure, show what the app printed.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let list = s.json("list --json");
        if list["routes"][0]["health"] == "ok" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{list}\nrun stderr: {}\nlog: {}",
            stderr(&o),
            stdout(&s.run("logs bg"))
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    // The app listens before it prints, so its line can land in the log just
    // after health turns ok.
    wait_for("hello from bg in the log", Duration::from_secs(15), || {
        s.ok("logs bg").contains("hello from bg")
    });
    // A second copy is refused without touching the running one or its log.
    let again = s.run("run --detach --name bg python3 -c pass");
    assert!(!again.status.success());
    assert!(stderr(&again).contains("already running"));
    assert!(s.ok("logs bg").contains("hello from bg"));
    assert!(s.ok("stop bg").contains("Stopped"));
    let list = s.json("list --json");
    assert!(list["routes"].as_array().unwrap().is_empty(), "{list}");
    assert!(!s.run("stop bg").status.success());
    // A command that dies before answering reports it instead of hanging.
    let o = s.run([
        "run",
        "--detach",
        "--name",
        "dies",
        "python3",
        "-c",
        "raise SystemExit(3)",
    ]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("exited"));
}
/// An app that does nothing for a minute; `porch stop` ends it sooner.
const IDLE: [&str; 3] = ["python3", "-c", "import time\ntime.sleep(60)"];
#[test]
fn private_applies_wherever_the_flag_is_given() {
    let s = Sandbox::new();
    // (name, launch, env, private)
    let launches = [
        ("p-run", "run --private --name p-run", None, true),
        ("p-named", "p-named --private", None, true),
        ("p-flag", "--name p-flag --private", None, true),
        ("p-first", "--private --name p-first", None, true),
        ("p-top", "--private p-top", None, true),
        ("shared", "shared", None, false),
        // PORCH_PRIVATE takes the usual spellings of "on".
        ("p-env", "run --name p-env", Some("Yes"), true),
    ];
    let mut children = Vec::new();
    for (name, launch, env, _) in launches {
        let mut command = s.command([launch.args(), IDLE.args()].concat());
        if let Some(value) = env {
            command.env("PORCH_PRIVATE", value);
        }
        children.push(spawn_quiet(&mut command));
        s.wait_route(name);
    }
    let list = s.json("list --json");
    for (name, _, _, expected) in launches {
        let route = list["routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name);
        let route = route.unwrap_or_else(|| panic!("{name} missing: {list}"));
        assert_eq!(route["private"], expected, "{name}: {list}");
        s.ok(["stop", name]);
    }
    for mut c in children {
        c.wait().unwrap();
    }
}
#[test]
fn launch_options_before_name_or_separator_are_options() {
    let s = Sandbox::new();
    // -d before --name: `python3` is the command, not the app name.
    let o = s.run([
        "-d", "--name", "api", "python3", "-c",
        "import os,socket,time\ns=socket.socket()\ns.bind(('127.0.0.1',int(os.environ['PORT'])))\ns.listen()\nwhile True: time.sleep(1)",
    ]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert_eq!(
        stdout(&o).trim(),
        format!("http://api.localhost:{}", s.port)
    );
    let names: Vec<_> = s.routes().iter().map(|r| r["name"].clone()).collect();
    assert_eq!(names, vec![json!("api")]);
    s.ok("stop api");
    // --private before `--`: the rest goes to the dev script, not into a name.
    s.write(
        "package.json",
        r#"{"name":"fixture","scripts":{"dev":"node -e \"process.exit(7)\""}}"#,
    );
    s.exits("--private -- --filter=web", 7);
    s.exits("--prefix= --script=dev -- --filter=web", 7);
    // An app name and --name together are refused rather than one dropped.
    let o = s.run("web --name api node -e 0");
    assert!(!o.status.success());
    assert!(stderr(&o).contains("two app names"), "{}", stderr(&o));
}
#[test]
fn on_off_environment_values_are_strict() {
    let s = Sandbox::new();
    let o = s
        .command("list")
        .env("PORCH_HTTPS", "maybe")
        .output()
        .unwrap();
    assert!(!o.status.success());
    let err = stderr(&o);
    assert!(
        err.contains("PORCH_HTTPS") && err.contains("maybe"),
        "{err}"
    );
    for (value, scheme) in [("on", "https"), ("OFF", "http"), ("no", "http")] {
        let o = s
            .command("get x --no-worktree")
            .env("PORCH_HTTPS", value)
            .output()
            .unwrap();
        let out = stdout(&o);
        assert!(out.starts_with(&format!("{scheme}://")), "{value}: {out}");
    }
}
#[test]
fn lan_from_an_app_launch_is_not_saved_and_lan_mode_warns() {
    let s = Sandbox::new();
    std::fs::create_dir_all(s.root.join("state")).unwrap();
    let local = format!("http://x.local:{}", s.port);
    let localhost = format!("http://x.localhost:{}", s.port);
    // The app's --lan reaches the proxy as PORCH_LAN; nothing is written.
    let o = s
        .command("get x --no-worktree")
        .env("PORCH_LAN", "1")
        .output()
        .unwrap();
    assert_eq!(stdout(&o).trim(), local);
    assert!(!s.root.join("state/proxy.json").exists());
    // A proxy an app put in LAN mode, now stopped: the next start is local again.
    let settings = |extra: Value| {
        let mut v = json!({"port": s.port, "tls": false, "tlds": ["local"], "lan": true, "unprivileged": true});
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        s.write("state/proxy.json", v.to_string());
    };
    settings(json!({"lan_temporary": ["localhost", "test"]}));
    assert_eq!(s.ok("get x --no-worktree").trim(), localhost);
    // LAN mode saved by an older Porch (or `proxy start --lan`) stays on, with a warning.
    settings(json!({}));
    assert_eq!(s.ok("get x --no-worktree").trim(), local);
    let list = s.ok("list");
    assert!(
        list.contains("LAN mode is on") && list.contains("--no-lan"),
        "{list}"
    );
    let doctor = stdout(&s.run("doctor"));
    assert!(doctor.contains("LAN mode is on"), "{doctor}");
    // --no-lan turns it off and saves that.
    s.ok("proxy start --no-lan");
    let saved = s.settings();
    assert_eq!(saved["lan"], false, "{saved}");
    assert_eq!(saved["tlds"], json!(["localhost"]), "{saved}");
    assert!(!s.ok("list").contains("LAN mode"));
    s.ok("proxy stop");
}
#[test]
fn fields_from_a_newer_porch_survive_and_its_marker_is_respected() {
    let s = Sandbox::new();
    std::fs::create_dir_all(s.root.join("state")).unwrap();
    s.write(
        "state/state.json",
        r#"{"routes":[],"future_field":{"keep":["me"]}}"#,
    );
    let settings = json!({"port": s.port, "tls": false, "unprivileged": true, "future_setting": 7});
    s.write("state/proxy.json", settings.to_string());
    s.ok("alias kept 43123");
    assert_eq!(s.state()["future_field"], json!({"keep": ["me"]}));
    s.ok("proxy start");
    s.ok("proxy stop");
    let proxy = s.settings();
    assert_eq!(proxy["future_setting"], 7, "{proxy}");
    // A newer Porch that needs its fields kept marks the file; this one won't write it.
    let mut v = s.state();
    v["min_writer"] = 99.into();
    s.write("state/state.json", v.to_string());
    let o = s.run("alias refused 43124");
    assert!(!o.status.success());
    assert!(stderr(&o).contains("newer Porch"));
    assert_eq!(s.state()["min_writer"], 99);
    assert_eq!(s.routes().len(), 1);
}

/// `porch mcp` over pipes, started the way an agent's client starts it: from
/// an environment without `CI` or `NO_COLOR`.
struct Mcp {
    child: Child,
    stdin: std::process::ChildStdin,
    stdout: std::io::BufReader<std::process::ChildStdout>,
    next: u64,
}
impl Mcp {
    fn start(s: &Sandbox, tools: &str) -> Self {
        let mut child = s
            .command(["mcp", "--tools", tools])
            .env_remove("CI")
            .env_remove("NO_COLOR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut mcp = Self {
            stdin: child.stdin.take().unwrap(),
            stdout: std::io::BufReader::new(child.stdout.take().unwrap()),
            child,
            next: 0,
        };
        mcp.request("initialize", json!({}));
        mcp
    }
    fn request(&mut self, method: &str, params: Value) -> Value {
        use std::io::{BufRead, Write};
        self.next += 1;
        let id = self.next;
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        writeln!(self.stdin, "{request}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id, "{response}");
        response["result"].clone()
    }
    /// A tool's result and its text.
    fn call(&mut self, name: &str, arguments: Value) -> (bool, String) {
        let result = self.request("tools/call", json!({"name":name,"arguments":arguments}));
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        (result["isError"] == true, text.to_owned())
    }
}
impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
/// Stops an app when the test ends, passed or failed, so a failing assertion
/// never leaves it running.
struct StopOnDrop<'a>(&'a Sandbox, &'static str);
impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        let _ = self.0.run(["stop", self.1]);
    }
}
const LISTEN_FOREVER: &str = "import os,socket,time\ns=socket.socket()\ns.bind(('127.0.0.1',int(os.environ['PORT'])))\ns.listen()\nwhile True: time.sleep(1)";

#[test]
fn mcp_run_leaves_the_apps_environment_alone() {
    let s = Sandbox::new();
    s.write_server();
    let mut mcp = Mcp::start(&s, "core,apps");
    let _app = StopOnDrop(&s, "envcheck");
    let root = s.root.display().to_string();
    let (error, text) = mcp.call(
        "run",
        json!({"command":["python3","server.py"],"name":"envcheck","cwd":root}),
    );
    assert!(!error, "{text}");
    let env = read_json(s.root.join("child-env.json"));
    // The MCP server keeps porch non-interactive without changing what the
    // app sees: no CI or NO_COLOR it didn't have in a terminal.
    for key in ["CI", "NO_COLOR", "PORCH_READ_ONLY"] {
        assert!(env.get(key).is_none(), "{key} leaked into the app");
    }
    let (error, text) = mcp.call("stop", json!({"name":"envcheck"}));
    assert!(!error, "{text}");
}

#[test]
fn mcp_alias_cannot_stop_an_app_without_the_apps_profile() {
    let s = Sandbox::new();
    let _app = StopOnDrop(&s, "bg");
    s.ok([
        "run",
        "--detach",
        "--name",
        "bg",
        "python3",
        "-c",
        LISTEN_FOREVER,
    ]);
    let owner = s.state()["owners"]["bg"]["pid"].clone();
    assert!(owner.is_u64(), "{}", s.state());
    let mut core = Mcp::start(&s, "core");
    let (error, text) = core.call("alias_add", json!({"name":"bg","port":9,"force":true}));
    assert!(error, "{text}");
    assert!(text.contains("belongs to an app"), "{text}");
    // The app and its route are untouched.
    assert_eq!(s.state()["owners"]["bg"]["pid"], owner);
    assert!(s.ok("list --json").contains("bg.localhost"));
    // Aliases made over MCP stay off paired machines unless asked.
    assert!(!core.call("alias_add", json!({"name":"db","port":9})).0);
    let shared = json!({"name":"shared","port":9,"private":false});
    assert!(!core.call("alias_add", shared).0);
    let private = s.state()["private"].clone();
    assert_eq!(private, json!(["db"]), "{}", s.state());
    // Replacing another alias with force still works.
    let (error, text) = core.call("alias_add", json!({"name":"db","port":10,"force":true}));
    assert!(!error, "{text}");
    drop(core);
    // With the apps profile, where stop exists, force may take over the name.
    let mut apps = Mcp::start(&s, "core,apps");
    let (error, text) = apps.call("alias_add", json!({"name":"bg","port":9,"force":true}));
    assert!(!error, "{text}");
    assert!(s.state()["owners"].get("bg").is_none(), "{}", s.state());
}

#[test]
fn mcp_run_that_times_out_stops_the_app_it_started() {
    let s = Sandbox::new();
    let mut mcp = Mcp::start(&s, "core,apps");
    let _app = StopOnDrop(&s, "slow");
    let root = s.root.display().to_string();
    // Never listens, so `porch run --detach` would wait its full 15 seconds.
    let (error, text) = mcp.call(
        "run",
        json!({"command":["python3","-c","import time\ntime.sleep(60)"],"name":"slow","cwd":root,"timeoutMs":2000}),
    );
    assert!(error, "{text}");
    assert!(text.contains("slow was stopped"), "{text}");
    assert!(
        !s.routes().iter().any(|r| r["name"] == "slow"),
        "{}",
        s.state()
    );
    // A retry starts clean instead of reporting "already running".
    let (error, text) = mcp.call(
        "run",
        json!({"command":["python3","-c",LISTEN_FOREVER],"name":"slow","cwd":root}),
    );
    assert!(!error, "{text}");
    assert!(!mcp.call("stop", json!({"name":"slow"})).0);
}

/// The menu runs `porch open|copy [--peer=ID] -- APP`, so ids from a paired
/// machine that start with "-" reach the lookup instead of the option parser.
#[test]
fn open_and_copy_take_dash_ids_in_the_form_the_menu_uses() {
    let s = Sandbox::new();
    for verb in ["open", "copy"] {
        let o = s.run([verb, "--peer=-machine", "--", "-app"]);
        let err = stderr(&o);
        assert_eq!(o.status.code(), Some(1), "{verb}: {err}");
        assert!(err.contains("no paired machine named -machine"), "{err}");
        let o = s.run([verb, "--", "-app"]);
        let err = stderr(&o);
        assert_eq!(o.status.code(), Some(1), "{verb}: {err}");
        assert!(!err.contains("unexpected argument"), "{err}");
    }
}
