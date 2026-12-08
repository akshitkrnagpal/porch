//! Real-framework acceptance: real dev servers (Vite, Next.js, Python's
//! http.server) run under `porch run`, and their pages and HMR sockets are
//! checked through the proxy the way a browser uses them. The npm-based tests
//! need network access, so they run only with `PORCH_E2E=1` (CI sets it).
mod common;
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, handshake::client::Request};

struct Launch {
    child: Child,
    root: PathBuf,
    state: PathBuf,
}
impl Drop for Launch {
    fn drop(&mut self) {
        // Let Porch stop its app (Vite) the way Ctrl+C would, then insist.
        #[cfg(unix)]
        common::kill(self.child.id() as i32, libc::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = common::porch(&self.state).args(["proxy", "stop"]).output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Whether the npm-based tests run; says how to run `what` otherwise.
fn e2e(what: &str) -> bool {
    let on = std::env::var("PORCH_E2E").as_deref() == Ok("1");
    if !on {
        eprintln!("skipping: set PORCH_E2E=1 to install {what} from npm and run it");
    }
    on
}

/// A new project directory `root/app` holding `files`.
fn project(name: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let root = common::temp_dir(name);
    let app = root.join("app");
    for (path, contents) in files {
        let path = app.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
    (root, app)
}

fn npm_install(app: &Path, packages: &str, what: &str) {
    let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let install = Command::new(npm)
        .args(["install", "--no-audit", "--no-fund", "--silent"])
        .args(packages.split(' '))
        .current_dir(app)
        .status()
        .expect("npm is required for PORCH_E2E");
    assert!(install.success(), "npm install {what} failed");
}

/// Start `porch run --name name --prefix "" command` in `dir` with isolated
/// state on its own proxy port.
fn porch_run(root: &Path, dir: &Path, port: u16, name: &str, command: &str) -> Launch {
    let state = root.join("state");
    let mut porch = common::porch_on(&state, port);
    porch
        .args(["run", "--name", name, "--prefix", ""])
        .args(command.split(' '))
        .current_dir(dir)
        .env("PORCH_SKIP_TRUST", "1")
        .env("NEXT_TELEMETRY_DISABLED", "1")
        .env("CI", "1")
        .stdin(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        porch.process_group(0);
    }
    Launch {
        child: porch.spawn().unwrap(),
        root: root.to_path_buf(),
        state,
    }
}

/// GET `/` on `host` through the proxy until the body contains `needle`.
async fn wait_for_page(port: u16, host: &str, needle: &str, within: Duration) -> String {
    let client = common::client();
    let deadline = Instant::now() + within;
    loop {
        if let Ok(r) = client
            .get(format!("http://127.0.0.1:{port}/"))
            .header("host", host)
            .header("accept", "text/html")
            .send()
            .await
        {
            if r.status().is_success() {
                let text = r.text().await.unwrap_or_default();
                if text.contains(needle) {
                    return text;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "{host} never served {needle:?} through Porch"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// A WebSocket request for `path` on `host` through the proxy, from a page
/// on that host.
fn ws_request(port: u16, host: &str, path: &str) -> Request {
    let mut request = format!("ws://127.0.0.1:{port}{path}")
        .into_client_request()
        .unwrap();
    let headers = request.headers_mut();
    headers.insert("host", host.parse().unwrap());
    let origin = format!("http://{host}:{port}");
    headers.insert("origin", origin.parse().unwrap());
    request
}

#[test]
fn vite_page_and_hmr_websocket_work_through_porch() {
    if !e2e("Vite") {
        return;
    }
    let (root, app) = project(
        "e2e-vite",
        &[
            (
                "package.json",
                r#"{"name":"e2e-vite","private":true,"type":"module","scripts":{"dev":"vite"}}"#,
            ),
            (
                "index.html",
                "<!doctype html><title>porch e2e</title><script type=\"module\" src=\"/main.js\"></script>",
            ),
            ("main.js", "document.title = 'porch e2e ready';\n"),
        ],
    );
    npm_install(&app, "vite@6", "vite");
    let port = common::free_port();
    let launch = porch_run(&root, &app, port, "e2e", "npm run dev");
    common::block_on(async {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message;
        let client = common::client();
        // The page, served by Vite through the proxy under its Porch name.
        let page = wait_for_page(
            port,
            "e2e.localhost",
            "/@vite/client",
            Duration::from_secs(60),
        )
        .await;
        assert!(page.contains("porch e2e"), "{page}");
        let get = |path: &str| {
            let url = format!("http://127.0.0.1:{port}{path}");
            client.get(url).header("host", "e2e.localhost").send()
        };
        // Vite only serves its client module when the Host is allowed, which
        // Porch arranges through __VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS.
        let module = get("/main.js").await.unwrap();
        assert!(module.status().is_success(), "{}", module.status());
        // HMR: Vite's WebSocket upgrade through the proxy answers "connected".
        // Like the browser, take the HMR token from Vite's client module.
        let vite_client = get("/@vite/client").await.unwrap().text().await.unwrap();
        let token = vite_client
            .split("wsToken = \"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_default()
            .to_owned();
        let mut request = ws_request(port, "e2e.localhost", &format!("/?token={token}"));
        request
            .headers_mut()
            .insert("sec-websocket-protocol", "vite-hmr".parse().unwrap());
        let (mut socket, response) = tokio_tungstenite::connect_async(request).await.unwrap();
        assert_eq!(response.status(), 101);
        let first = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("no HMR message")
            .unwrap()
            .unwrap();
        let Message::Text(text) = first else {
            panic!("unexpected HMR frame {first:?}")
        };
        assert!(text.contains("\"connected\""), "{text}");
        // An edit reaches the browser as an HMR update over the same socket.
        std::fs::write(
            app.join("main.js"),
            "document.title = 'porch e2e edited';\n",
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let frame = tokio::time::timeout(remaining, socket.next())
                .await
                .expect("no HMR update after editing main.js")
                .unwrap()
                .unwrap();
            if let Message::Text(text) = frame {
                if text.contains("update") || text.contains("full-reload") {
                    break;
                }
            }
        }
    });
    drop(launch);
}

/// A non-JavaScript server that ignores PORT: Porch adds the port and bind
/// address to `python3 -m http.server` itself. Needs only Python, so it
/// always runs.
#[test]
fn python_http_server_gets_its_port_from_porch() {
    let (root, site) = project(
        "e2e-py",
        &[("index.html", "<h1>served by python through porch</h1>")],
    );
    let port = common::free_port();
    let launch = porch_run(&root, &site, port, "py", "python3 -m http.server");
    common::block_on(wait_for_page(
        port,
        "py.localhost",
        "served by python through porch",
        Duration::from_secs(120), // http.server calls getfqdn(), slow where reverse DNS times out (CI)
    ));
    drop(launch);
}

/// Next.js reads PORT on its own; its dev server and HMR socket must work
/// under the Porch name.
#[test]
fn nextjs_page_and_hmr_socket_work_through_porch() {
    if !e2e("Next.js") {
        return;
    }
    let (root, app) = project(
        "e2e-next",
        &[
            (
                "package.json",
                r#"{"name":"e2e-next","private":true,"scripts":{"dev":"next dev"}}"#,
            ),
            (
                "app/layout.js",
                "export default function Layout({ children }) { return <html><body>{children}</body></html>; }\n",
            ),
            (
                "app/page.js",
                "export default function Page() { return <h1>next through porch</h1>; }\n",
            ),
        ],
    );
    npm_install(&app, "next@15 react@19 react-dom@19", "next");
    let port = common::free_port();
    let launch = porch_run(&root, &app, port, "next", "npm run dev");
    common::block_on(async {
        // The first compile can be slow on a cold CI runner.
        let page = wait_for_page(
            port,
            "next.localhost",
            "next through porch",
            Duration::from_secs(180),
        )
        .await;
        assert!(page.contains("/_next/"), "{page}");
        let request = ws_request(port, "next.localhost", "/_next/webpack-hmr");
        let (_socket, response) = tokio_tungstenite::connect_async(request).await.unwrap();
        assert_eq!(response.status(), 101);
    });
    drop(launch);
}

/// Astro ignores PORT: Porch must add `--port` and `--host` to `astro dev`.
#[test]
fn astro_gets_its_port_flags_from_porch() {
    if !e2e("Astro") {
        return;
    }
    let (root, app) = project(
        "e2e-astro",
        &[
            (
                "package.json",
                r#"{"name":"e2e-astro","private":true,"type":"module","scripts":{"dev":"astro dev"}}"#,
            ),
            (
                "src/pages/index.astro",
                "---\n---\n<html><body><h1>astro through porch</h1></body></html>\n",
            ),
        ],
    );
    npm_install(&app, "astro@5", "astro");
    let port = common::free_port();
    let launch = porch_run(&root, &app, port, "astro", "npm run dev");
    common::block_on(wait_for_page(
        port,
        "astro.localhost",
        "astro through porch",
        Duration::from_secs(120),
    ));
    drop(launch);
}
