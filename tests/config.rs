mod common;
use porch::config::*;
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};
struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        Self(common::temp_dir("config"))
    }
    fn write(&self, path: &str, v: Value) {
        let p = self.0.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, serde_json::to_vec(&v).unwrap()).unwrap();
    }
    /// Launch plans for `dir` ("" for the fixture itself) with no command,
    /// name or script, and no prefix.
    fn plans(&self, dir: &str) -> anyhow::Result<Vec<LaunchPlan>> {
        let dir = match dir {
            "" => self.0.clone(),
            dir => self.0.join(dir),
        };
        launch_plans(&dir, None, None, None, Some(""))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
/// A command line, split on whitespace.
fn args(a: &str) -> Vec<String> {
    a.split_whitespace().map(str::to_owned).collect()
}
/// `a` adapted for app port 4567, and the host it binds.
fn adapt(a: &str, dir: &Path) -> (Vec<String>, Option<String>) {
    adapt_command(&args(a), dir, 4567, false).unwrap()
}
fn adapted(a: &str) -> Vec<String> {
    adapt(a, Path::new("/tmp")).0
}
fn names(plans: &[LaunchPlan]) -> Vec<&str> {
    plans.iter().map(|p| p.name.as_str()).collect()
}
#[test]
fn native_configuration_wins_and_legacy_remains_a_fallback() {
    let f = Fixture::new();
    f.write("package.json", json!({"portless":"legacy-package"}));
    assert_eq!(load(&f.0).unwrap()["name"], "legacy-package");
    f.write("portless.json", json!({"name":"legacy-file"}));
    assert_eq!(load(&f.0).unwrap()["name"], "legacy-file");
    f.write(
        "package.json",
        json!({"porch":"native-package", "portless":"legacy-package"}),
    );
    assert_eq!(effective_config(&f.0).unwrap()["name"], "native-package");
    f.write(
        "porch.json",
        json!({"name":"native-file", "script":"start"}),
    );
    assert_eq!(load(&f.0).unwrap()["name"], "native-file");
    f.write("package.json", json!({"portless":"legacy-package"}));
    assert_eq!(effective_config(&f.0).unwrap()["name"], "native-file");
    fs::write(f.0.join("porch.json"), "{").unwrap();
    assert!(load(&f.0).unwrap_err().to_string().contains("porch.json"));
}

#[test]
fn bare_launch_runs_selected_package_script_and_config_precedence() {
    let f = Fixture::new();
    f.write("package.json",json!({"name":"@scope/site","scripts":{"dev":"vite","start":"node index.js"},"porch":{"name":"leaf","script":"start","appPort":4901}}));
    let p = f.plans("").unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].name, "leaf");
    assert_eq!(p[0].command, args("npm run start"));
    assert_eq!(p[0].app_port, Some(4901));
    let command = Some(args("node x.js"));
    let p = launch_plans(&f.0, command, Some("explicit"), Some("dev"), Some("pr-42")).unwrap();
    assert_eq!(p[0].name, "pr-42.explicit");
    assert_eq!(p[0].command, args("node x.js"));
}
#[test]
fn workspace_launches_servers_and_build_tasks_with_leaf_overrides() {
    let f = Fixture::new();
    f.write(
        "package.json",
        json!({"workspaces":["apps/*","tools/*","!apps/excluded"],"packageManager":"pnpm@10.0.0"}),
    );
    f.write("porch.json",json!({"apps":{"apps/api":{"name":"backend","appPort":4900}},"worktree":{"hostnameTemplate":"{worktree}-{name}"}}));
    f.write(
        "apps/web/package.json",
        json!({"name":"@org/web","scripts":{"dev":"vite"}}),
    );
    f.write("apps/api/package.json",json!({"name":"@org/api","scripts":{"serve":"node server.js"},"porch":{"name":"leaf-api","script":"serve","appPort":4902}}));
    f.write(
        "apps/excluded/package.json",
        json!({"name":"@org/excluded","scripts":{"dev":"node x"}}),
    );
    f.write(
        "tools/types/package.json",
        json!({"name":"@org/types","scripts":{"dev":"tsc --watch"}}),
    );
    let plans = f.plans("").unwrap();
    assert_eq!(plans.len(), 3);
    let plan = |name: &str| plans.iter().find(|p| p.name == name).unwrap();
    assert_eq!(plan("leaf-api").app_port, Some(4902));
    assert_eq!(plan("leaf-api").command, args("pnpm run serve"));
    assert!(plan("web.org").proxy);
    assert!(!plan("types.org").proxy);
    assert_eq!(names(&f.plans("apps/web").unwrap()), ["web.org"]);
}
#[test]
fn workspace_collisions_fail_before_launch() {
    let f = Fixture::new();
    f.write("package.json", json!({"workspaces":["apps/*"]}));
    for p in ["a", "b"] {
        f.write(
            &format!("apps/{p}/package.json"),
            json!({"name":p,"scripts":{"dev":"node x"},"portless":"duplicate"}),
        );
    }
    let error = f.plans("").unwrap_err().to_string();
    assert!(error.contains("duplicate"));
}
#[test]
fn all_supported_frameworks_receive_only_server_flags() {
    for (a, strict, host) in [
        ("vite", true, "--host"),
        ("vite preview", true, "--host"),
        ("vitepress dev", true, "--host"),
        ("vp dev", true, "--host"),
        ("react-router dev", true, "--host"),
        ("rsbuild dev", false, "--host"),
        ("astro dev", false, "--host"),
        ("ng serve", false, "--host"),
        ("react-native start", false, "--host"),
        ("expo start", false, "--host"),
        ("wrangler dev", false, "--ip"),
    ] {
        let (out, bind) = adapt(a, Path::new("/tmp"));
        assert!(
            out.windows(2).any(|w| w == args("--port 4567")),
            "{a:?}: {out:?}"
        );
        assert_eq!(out.iter().any(|s| s == "--strictPort"), strict);
        assert!(out.iter().any(|s| s == host));
        assert_eq!(bind.as_deref(), Some("127.0.0.1"));
    }
    for a in [
        "vite build",
        "vite --mode dev build",
        "astro build",
        "vp build",
        "ng build",
        "react-router typegen",
        "react-native run-ios",
        "expo export",
        "wrangler deploy",
        "next dev",
    ] {
        assert_eq!(adapted(a), args(a));
    }
}
#[test]
fn non_javascript_dev_servers_get_port_and_host() {
    for (a, added) in [
        ("python3 -m http.server", "--bind 127.0.0.1 4567"),
        ("python manage.py runserver", "127.0.0.1:4567"),
        ("uv run flask run", "--port 4567 --host 127.0.0.1"),
        ("uvicorn main:app --reload", "--port 4567 --host 127.0.0.1"),
        ("fastapi dev main.py", "--port 4567 --host 127.0.0.1"),
        ("gunicorn app:app", "--bind 127.0.0.1:4567"),
        ("poetry run mkdocs serve", "--dev-addr 127.0.0.1:4567"),
        (
            "streamlit run app.py",
            "--server.port 4567 --server.address 127.0.0.1 --server.headless true",
        ),
        ("hugo server -D", "--port 4567 --bind 127.0.0.1"),
        ("bundle exec jekyll serve", "--port 4567 --host 127.0.0.1"),
        (
            "jupyter lab",
            "--port=4567 --ServerApp.port_retries=0 --no-browser",
        ),
        // The user's own port is kept; the address is still added.
        ("flask run --port=5001", "--host 127.0.0.1"),
    ] {
        assert_eq!(adapted(a), args(&format!("{a} {added}")), "{a:?}");
    }
    // The user's own port, address and subcommands are left alone.
    for a in [
        "python3 -m http.server 8000",
        "python manage.py runserver 0.0.0.0:8000",
        "python manage.py migrate",
        "flask routes",
        "gunicorn -b 0.0.0.0:9000 app:app",
        "mkdocs build",
        "hugo",
        "python3 script.py",
        "rails server",
    ] {
        assert_eq!(adapted(a), args(a));
    }
}
#[test]
fn package_runner_flags_and_child_separator_are_preserved() {
    for a in [
        "npx -y vite dev",
        "npx --package vite vite dev",
        "pnpm exec vite dev",
        "yarn dlx vite dev",
        "bunx --bun vite dev",
        "npm exec -- vite dev",
    ] {
        let out = adapted(a);
        assert!(out.iter().any(|s| s == "4567"), "{a:?} -> {out:?}");
    }
    let out = adapted("vite dev -- child --keep");
    let i = out.iter().position(|s| s == "--").unwrap();
    assert_eq!(&out[i..], args("-- child --keep"));
    assert!(out[..i].iter().any(|s| s == "4567"));
    let out = adapted("vite --port=1234 --host 0.0.0.0");
    assert!(!out.iter().any(|s| s == "4567"));
    assert_eq!(out, args("vite --port=1234 --host 0.0.0.0"));
}
#[test]
fn script_framework_flags_use_npm_separator_and_refuse_shell_compounds() {
    let f = Fixture::new();
    for (raw, safe) in [
        ("vite dev", true),
        ("vite dev --open '/foo&bar'", true),
        ("vite dev 2>&1", true),
        ("vite dev&&node x", false),
        ("vite dev\nnode x", false),
        ("vite dev # comment", false),
        ("vite dev &> out.log", false),
        ("vite dev -- positional", false),
    ] {
        f.write("package.json", json!({"scripts":{"dev":raw}}));
        let (out, _) = adapt("npm run dev", &f.0);
        assert_eq!(out.iter().any(|s| s == "4567"), safe, "{raw}: {out:?}");
        if safe {
            assert_eq!(out[3], "--");
        }
    }
    f.write(
        "package.json",
        json!({"scripts":{"dev":"vite dev --port=1234"}}),
    );
    let (out, _) = adapt("bun run dev --host=0.0.0.0", &f.0);
    assert!(!out.iter().any(|s| s == "4567"));
    assert_eq!(out, args("bun run dev --host=0.0.0.0"));
}
#[test]
fn expo_lan_skips_host_even_when_script_is_unsafe_to_append() {
    let f = Fixture::new();
    f.write(
        "package.json",
        json!({"scripts":{"dev":"expo start && echo done"}}),
    );
    for a in ["expo start", "npm run dev"] {
        let (out, host) = adapt_command(&args(a), &f.0, 4567, true).unwrap();
        assert!(host.is_none());
        assert!(!out.iter().any(|s| s == "--host"));
    }
}
#[test]
fn turbo_keeps_root_graph_and_respects_opt_out() {
    let f = Fixture::new();
    f.write(
        "package.json",
        json!({"workspaces":["apps/*"],"scripts":{"dev":"turbo dev"},"packageManager":"pnpm@10"}),
    );
    f.write("turbo.json", json!({"tasks":{"dev":{"persistent":true}}}));
    let turbo = |task| turbo_command(&f.0, task).unwrap();
    assert_eq!(turbo(None).unwrap(), args("pnpm run dev"));
    assert_eq!(
        turbo(Some("serve")).unwrap(),
        args("pnpm exec turbo run serve")
    );
    f.write("portless.json", json!({"turbo":false}));
    assert!(turbo(None).is_none());
}
/// A Git repository at `dir/repo` with a linked worktree at `dir/linked` on
/// `branch`.
fn linked_worktree(dir: &Path, branch: &str) -> PathBuf {
    let root = dir.join("repo");
    fs::create_dir_all(&root).unwrap();
    let linked = dir.join("linked");
    let git = |a: &[&str]| {
        let o = std::process::Command::new("git")
            .args(a)
            .current_dir(&root)
            .output()
            .unwrap();
        common::check(&o, format!("git {a:?}"));
    };
    git(&["init", "-b", "main"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "--allow-empty",
        "-m",
        "initial",
    ]);
    git(&["worktree", "add", "-b", branch, linked.to_str().unwrap()]);
    linked
}
#[test]
fn worktree_prefix_uses_last_segment_and_template_with_real_git() {
    let f = Fixture::new();
    let linked = linked_worktree(&f.0, "team/new-ui");
    let prefix = |dir: &Path, mode| detect_worktree_prefix(dir, mode);
    assert_eq!(prefix(&linked, "last-segment").as_deref(), Some("new-ui"));
    assert_eq!(prefix(&linked, "branch").as_deref(), Some("team-new-ui"));
    assert!(prefix(&f.0.join("repo"), "branch").is_none());
    fs::write(
        linked.join("portless.json"),
        r#"{"name":"web","worktree":{"hostnameTemplate":"{worktree}-{name}"}}"#,
    )
    .unwrap();
    let p = launch_plans(&linked, Some(args("true")), None, None, None).unwrap();
    assert_eq!(p[0].name, "new-ui-web");
}

#[cfg(unix)]
#[test]
fn framework_script_forwarding_reaches_real_package_manager_children() {
    let f = Fixture::new();
    fs::create_dir_all(f.0.join("node_modules/.bin")).unwrap();
    let shim = f.0.join("node_modules/.bin/vite");
    common::write_executable(
        &shim,
        "#!/bin/sh\nexec node \"$PORCH_CAPTURE_SCRIPT\" \"$@\"\n",
    );
    let capture = f.0.join("capture.cjs");
    fs::write(&capture,"require('fs').writeFileSync(process.env.PORCH_CAPTURE_FILE, JSON.stringify(process.argv.slice(2)))").unwrap();
    let record = f.0.join("record.json");
    for raw in [
        "vite dev",
        "vite dev --open '/foo&bar'",
        "vite dev --open \"/foo;bar\"",
        "vite dev --open /foo\\ bar",
        "vite dev --tag v1#2",
        "vite dev --open /foo\\ #bar",
        "vite dev --tag \\#literal",
        "vite dev \"x\"#y",
        "vite dev 2>&1",
        "vite dev > out.log",
        "vite dev >> out.log",
        "vite dev < /dev/null",
        "vite dev --define SHA=$(printf abc)",
        "vite dev \\\n --open",
        "vite dev # comment",
        "vite dev&&echo done",
        "vite dev;echo done",
        "vite dev\necho done",
        "vite dev -- --extra",
        "NODE_ENV=production vite dev",
        "vite build",
        "vite --mode dev build",
    ] {
        f.write("package.json", json!({"scripts":{"dev":raw}}));
        let command = adapt("npm run dev", &f.0).0;
        let inserted = command.iter().any(|s| s == "4567");
        let _ = fs::remove_file(&record);
        let output = std::process::Command::new(&command[0])
            .args(&command[1..])
            .current_dir(&f.0)
            .env("PATH", augmented_path(&f.0))
            .env("PORCH_CAPTURE_SCRIPT", &capture)
            .env("PORCH_CAPTURE_FILE", &record)
            .output()
            .unwrap();
        common::check(&output, raw);
        let received: Vec<String> = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        if inserted {
            assert!(
                received.windows(2).any(|w| w == args("--port 4567")),
                "lost flags: {raw}: {received:?}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn cli_turbo_workspace_preserves_graph_and_supplies_distinct_framework_environments() {
    turbo_workspace_flow(false);
}
#[cfg(unix)]
#[test]
fn cli_turbo_workspace_handles_package_porch_wrappers_without_recursion() {
    turbo_workspace_flow(true);
}
/// Stops the proxy of a state directory when the test ends.
#[cfg(unix)]
struct ProxyCleanup(PathBuf);
#[cfg(unix)]
impl Drop for ProxyCleanup {
    fn drop(&mut self) {
        let _ = common::porch(&self.0).args(["proxy", "stop"]).output();
    }
}
/// Bare `porch` in a project with plain HTTP on proxy `port`, no worktree
/// prefix, and no prompts.
#[cfg(unix)]
fn launch(state: &Path, port: u16, dir: &Path) -> std::process::Command {
    let mut c = common::porch_on(state, port);
    c.current_dir(dir).env("PORCH_PREFIX", "").env("CI", "1");
    c
}
#[cfg(unix)]
fn turbo_workspace_flow(wrapper: bool) {
    let binary = common::porch_bin();
    let f = Fixture::new();
    let state = f.0.join("state");
    let _cleanup = ProxyCleanup(state.clone());
    f.write(
        "package.json",
        json!({"workspaces":["apps/*"],"scripts":{"dev":"node graph.cjs"}}),
    );
    f.write("turbo.json", json!({"tasks":{"dev":{"persistent":true}}}));
    fs::write(f.0.join("graph.cjs"),r#"require('fs').writeFileSync('root-argv.json',JSON.stringify(process.argv.slice(2)));const cp=require('child_process');for(const app of ['web','api']){const r=cp.spawnSync('npm',['run','dev'],{cwd:require('path').join(__dirname,'apps',app),stdio:'inherit',env:process.env});if(r.status)process.exit(r.status)}"#).unwrap();
    for app in ["web", "api"] {
        let p = f.0.join(format!("apps/{app}/node_modules/vite/bin"));
        fs::create_dir_all(&p).unwrap();
        // Use the actual Vite CLI shape so its per-process preload recognizes it.
        let scripts = if wrapper {
            json!({"dev":format!("\"{binary}\""),"dev:app":"vite dev"})
        } else {
            json!({"dev":"vite dev"})
        };
        let mut package = json!({"name":format!("@org/{app}"),"scripts":scripts});
        if wrapper {
            package["portless"] = json!({"script":"dev:app"});
        }
        f.write(&format!("apps/{app}/package.json"), package);
        let bin = f.0.join(format!("apps/{app}/node_modules/.bin"));
        fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink("../vite/bin/vite.js", bin.join("vite")).unwrap();
        common::write_executable(&p.join("vite.js"), "#!/usr/bin/env node\nrequire('fs').writeFileSync('captured.json',JSON.stringify({port:process.env.PORT,url:process.env.PORTLESS_URL,args:process.argv.slice(2)}))");
    }
    let port = common::free_port();
    let output = launch(&state, port, &f.0)
        .args(["--", "--filter=@org/web"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        common::stdout(&output),
        common::stderr(&output)
    );
    assert_eq!(
        common::read_json(f.0.join("root-argv.json")),
        json!(["--filter=@org/web"])
    );
    let mut ports = Vec::new();
    for app in ["web", "api"] {
        let captured = common::read_json(f.0.join(format!("apps/{app}/captured.json")));
        assert_eq!(
            captured["url"],
            format!("http://{app}.org.localhost:{port}")
        );
        let app_port = captured["port"].as_str().unwrap();
        ports.push(app_port.to_owned());
        let argv = captured["args"].as_array().unwrap();
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "--port" && w[1] == app_port),
            "{captured}"
        );
    }
    assert_ne!(ports[0], ports[1]);
    let routes = common::read_json(state.join("state.json"));
    assert!(routes["routes"].as_array().unwrap().is_empty());
}

#[test]
fn root_name_sets_workspace_project_domain_without_colliding_packages() {
    let f = Fixture::new();
    f.write("package.json", json!({"workspaces":["apps/*"]}));
    f.write("portless.json", json!({"name":"shop"}));
    for app in ["web", "api"] {
        f.write(
            &format!("apps/{app}/package.json"),
            json!({"name":app,"scripts":{"dev":"node server.js"}}),
        );
    }
    assert_eq!(names(&f.plans("").unwrap()), ["api.shop", "web.shop"]);
}

#[test]
fn leaf_does_not_inherit_workspace_root_app_settings() {
    let f = Fixture::new();
    f.write("package.json", json!({"workspaces":["apps/*"],"porch":{"name":"shop","appPort":4901,"script":"start","worktree":{"prefix":"branch"}}}));
    for app in ["web", "api"] {
        f.write(
            &format!("apps/{app}/package.json"),
            json!({"name":app,"scripts":{"dev":"node server.js","start":"node wrong.js"}}),
        );
        let config = effective_config(&f.0.join(format!("apps/{app}"))).unwrap();
        for (key, what) in [("name", "name"), ("appPort", "port"), ("script", "script")] {
            assert!(config.get(key).is_none(), "root {what} leaked: {config}");
        }
        assert_eq!(config["worktree"]["prefix"], "branch");
        let plan = f.plans(&format!("apps/{app}")).unwrap();
        assert_eq!(plan[0].name, format!("{app}.shop"));
        assert_eq!(plan[0].command, args("npm run dev"));
        assert!(plan[0].app_port.is_none());
    }
    let root = f.plans("").unwrap();
    assert_eq!(names(&root), ["api.shop", "web.shop"]);
    assert!(root.iter().all(|p| p.app_port.is_none()));
    assert!(root.iter().all(|p| p.command == args("npm run start")));
}

#[test]
fn all_config_callers_follow_the_same_source_precedence() {
    for (file, porch_key, portless_key, expected) in [
        (Some("porch.json"), Some("dev"), Some("legacy"), "start"),
        (None, Some("dev"), Some("legacy"), "dev"),
        (Some("portless.json"), None, Some("legacy"), "start"),
        (None, None, Some("legacy"), "legacy"),
    ] {
        let f = Fixture::new();
        let mut package = json!({"workspaces":["apps/*"],"scripts":{"dev":"turbo dev","start":"turbo start","legacy":"turbo legacy"}});
        if let Some(script) = porch_key {
            package["porch"] = json!({"script":script});
        }
        if let Some(script) = portless_key {
            package["portless"] = json!({"script":script});
        }
        f.write("package.json", package);
        f.write("turbo.json", json!({"tasks":{}}));
        if let Some(file) = file {
            f.write(file, json!({"script":"start"}));
        }
        f.write("apps/web/package.json", json!({"name":"web","scripts":{"dev":"node dev.js","start":"node start.js","legacy":"node legacy.js"}}));
        assert_eq!(load(&f.0).unwrap()["script"], expected);
        assert_eq!(
            effective_config(&f.0).unwrap()["script"],
            expected,
            "{file:?}"
        );
        let npm_run = args(&format!("npm run {expected}"));
        assert_eq!(turbo_command(&f.0, None).unwrap().unwrap(), npm_run);
        assert_eq!(f.plans("").unwrap()[0].command, npm_run);
    }
}

#[test]
fn leaf_sources_override_matching_root_app_with_the_same_precedence() {
    for (file, native, legacy, expected) in [
        (Some("porch.json"), Some("dev"), Some("legacy"), "start"),
        (Some("portless.json"), Some("dev"), Some("legacy"), "dev"),
        (Some("portless.json"), None, Some("legacy"), "start"),
        (None, None, Some("legacy"), "legacy"),
        (None, None, None, "root"),
    ] {
        let f = Fixture::new();
        f.write("package.json", json!({"workspaces":["apps/*"]}));
        f.write("porch.json", json!({"name":"shop","worktree":{"prefix":"branch","hostnameTemplate":"{worktree}-{name}"},"apps":{"apps/web":{"script":"root","name":"root-web","appPort":4901}}}));
        let mut package = json!({"name":"web","scripts":{"root":"node root.js","start":"node start.js","dev":"node dev.js","legacy":"node legacy.js"}});
        let leaf_config = |script: &str| json!({"script":script,"name":script,"appPort":4902,"worktree":{"prefix":"last-segment"}});
        if let Some(script) = native {
            package["porch"] = leaf_config(script);
        }
        if let Some(script) = legacy {
            package["portless"] = leaf_config(script);
        }
        f.write("apps/web/package.json", package);
        if let Some(file) = file {
            f.write(&format!("apps/web/{file}"), leaf_config("start"));
        }
        let leaf = f.0.join("apps/web");
        let local = load(&leaf).unwrap();
        let effective = effective_config(&leaf).unwrap();
        let root = expected == "root";
        if root {
            assert!(local.get("script").is_none());
        } else {
            assert_eq!(local["script"], expected);
        }
        assert_eq!(effective["script"], expected);
        assert_eq!(effective["name"], if root { "root-web" } else { expected });
        assert_eq!(effective["appPort"], if root { 4901 } else { 4902 });
        assert_eq!(
            effective["worktree"]["hostnameTemplate"],
            "{worktree}-{name}"
        );
        let prefix = if root { "branch" } else { "last-segment" };
        assert_eq!(effective["worktree"]["prefix"], prefix);
        for dir in ["apps/web", ""] {
            let plan = f.plans(dir).unwrap();
            assert_eq!(plan[0].command, args(&format!("npm run {expected}")));
            assert_eq!(plan[0].name, effective["name"].as_str().unwrap());
        }
        assert!(turbo_command(&leaf, None).unwrap().is_none());
    }
}

#[test]
fn malformed_native_configuration_is_not_hidden_by_package_or_legacy_fallbacks() {
    let f = Fixture::new();
    f.write(
        "package.json",
        json!({"workspaces":["apps/*"],"porch":{"script":"dev"},"portless":{"script":"start"}}),
    );
    f.write("portless.json", json!({"script":"start"}));
    f.write("turbo.json", json!({"tasks":{}}));
    f.write(
        "apps/web/package.json",
        json!({"name":"web","scripts":{"dev":"node x"}}),
    );
    fs::write(f.0.join("porch.json"), "{").unwrap();
    let errors = [
        load(&f.0).unwrap_err(),
        effective_config(&f.0).unwrap_err(),
        effective_config(&f.0.join("apps/web")).unwrap_err(),
        f.plans("").unwrap_err(),
        turbo_command(&f.0, None).unwrap_err(),
    ];
    for error in errors {
        assert!(error.to_string().contains("porch.json"), "{error}");
    }
}

#[cfg(unix)]
#[test]
fn simultaneous_leaf_launches_keep_distinct_workspace_routes_and_ports() {
    use std::process::Child;
    use std::time::Duration;
    struct Running {
        children: Vec<Child>,
        _proxy: ProxyCleanup,
    }
    impl Drop for Running {
        fn drop(&mut self) {
            for child in &mut self.children {
                common::kill(child.id() as i32, libc::SIGTERM);
                let _ = child.wait();
            }
        }
    }
    let f = Fixture::new();
    let state = f.0.join("state");
    let proxy_port = common::free_port();
    let root_app_port = common::free_port();
    f.write("package.json", json!({"workspaces":["apps/*"],"porch":{"name":"shop","appPort":root_app_port,"script":"wrong"}}));
    let mut running = Running {
        children: Vec::new(),
        _proxy: ProxyCleanup(state.clone()),
    };
    for app in ["web", "api"] {
        f.write(
            &format!("apps/{app}/package.json"),
            json!({"name":app,"scripts":{"dev":"node server.cjs","wrong":"node missing.cjs"}}),
        );
        fs::write(f.0.join(format!("apps/{app}/server.cjs")), r#"const fs=require('fs');require('http').createServer((q,s)=>s.end('ok')).listen(Number(process.env.PORT),'127.0.0.1',()=>{fs.writeFileSync('ready.tmp',JSON.stringify({port:process.env.PORT,url:process.env.PORCH_URL||process.env.PORTLESS_URL}));fs.renameSync('ready.tmp','ready.json')})"#).unwrap();
        let dir = f.0.join(format!("apps/{app}"));
        let mut command = launch(&state, proxy_port, &dir);
        command.stdin(std::process::Stdio::null());
        running.children.push(common::spawn_quiet(&mut command));
    }
    let ready = |app: &str| f.0.join(format!("apps/{app}/ready.json"));
    let both = common::poll(Duration::from_secs(10), || {
        for child in &mut running.children {
            assert!(
                child.try_wait().unwrap().is_none(),
                "leaf launcher exited before its server became ready"
            );
        }
        ["web", "api"].iter().all(|app| ready(app).exists())
    });
    assert!(both, "leaf launches did not both become ready");
    let captures: Vec<Value> = ["web", "api"]
        .iter()
        .map(|app| {
            let capture = common::read_json(ready(app));
            assert_eq!(
                capture["url"],
                format!("http://{app}.shop.localhost:{proxy_port}")
            );
            capture
        })
        .collect();
    assert_ne!(captures[0]["port"], captures[1]["port"]);
    let routes = common::read_json(state.join("state.json"));
    assert_eq!(routes["routes"].as_array().unwrap().len(), 2);
}

#[test]
fn explicit_workspace_graph_commands_reject_a_shared_app_port() {
    let f = Fixture::new();
    f.write(
        "package.json",
        json!({"workspaces":["apps/*"],"scripts":{"dev":"turbo run dev"}}),
    );
    f.write("turbo.json", json!({"tasks":{"dev":{"persistent":true}}}));
    for app in ["web", "api"] {
        f.write(
            &format!("apps/{app}/package.json"),
            json!({"name":app,"scripts":{"dev":"vite"}}),
        );
    }
    let plans =
        |command: &str, name| launch_plans(&f.0, Some(args(command)), Some(name), None, Some(""));
    for command in [
        "pnpm run dev",
        "npm run dev",
        "yarn dev",
        "bun run dev",
        "turbo run dev",
        "pnpm exec turbo run dev",
        "turbo run dev --filter=*",
    ] {
        let error = plans(command, "shop").unwrap_err().to_string();
        assert!(error.contains("bare `porch`"), "{command:?}: {error}");
    }
    assert_eq!(f.plans("").unwrap().len(), 2);
    assert!(plans("node server.js", "single").is_ok());
}
#[test]
fn package_manager_script_shorthands_resolve_framework_flags() {
    let f = Fixture::new();
    for (raw, framework_flags) in [
        ("astro dev", "--port 4567 --host 127.0.0.1"),
        ("vite", "--port 4567 --strictPort --host 127.0.0.1"),
    ] {
        f.write("package.json", json!({"scripts":{"dev":raw,"install":raw}}));
        for invocation in [
            "pnpm dev",
            "pnpm run dev",
            "yarn dev",
            "bun dev",
            "bun run dev",
        ] {
            let (out, host) = adapt(invocation, &f.0);
            let expected = args(&format!("{invocation} {framework_flags}"));
            assert_eq!(out, expected, "{raw}: {invocation:?}");
            assert_eq!(host.as_deref(), Some("127.0.0.1"));
        }
        let expected = args(&format!("npm run dev -- {framework_flags}"));
        assert_eq!(adapt("npm run dev", &f.0).0, expected, "{raw}: npm run dev");
        // npm has no script shorthand; builtins never resolve same-named scripts.
        for untouched in ["npm dev", "pnpm install"] {
            assert_eq!(adapt(untouched, &f.0).0, args(untouched));
        }
        // Forwarded arguments after the shorthand are respected.
        let out = adapt("pnpm dev --port 9999", &f.0).0;
        assert!(!out.iter().any(|s| s == "4567"), "{out:?}");
    }
}
#[test]
fn child_path_takes_bins_from_the_project_only() {
    let f = Fixture::new();
    let bin = |dir: &str| {
        let p = f.0.join(dir).join("node_modules/.bin");
        fs::create_dir_all(&p).unwrap();
        p
    };
    // Someone else's directory above the project, such as /tmp or C:\.
    let planted = bin("outer");
    fs::create_dir_all(f.0.join("outer/repo/.git")).unwrap();
    let root_bin = bin("outer/repo");
    let app_bin = bin("outer/repo/app");
    let cwd = f.0.join("outer/repo/app/src");
    fs::create_dir_all(&cwd).unwrap();
    let path = augmented_path(&cwd);
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    assert_eq!(dirs[..2], [app_bin, root_bin], "{dirs:?}");
    assert!(!dirs.contains(&planted), "{dirs:?}");
    // Outside any project and outside the home directory: this directory only.
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    if !home.is_some_and(|h| f.0.starts_with(h)) {
        let loose = f.0.join("loose");
        let own = bin("loose");
        let above = bin("");
        let dirs: Vec<PathBuf> = std::env::split_paths(&augmented_path(&loose)).collect();
        assert_eq!(dirs.first(), Some(&own), "{dirs:?}");
        assert!(!dirs.contains(&above), "{dirs:?}");
    }
}
#[cfg(unix)]
#[test]
fn child_path_skips_bins_owned_by_another_user() {
    use std::os::unix::fs::MetadataExt;
    // /tmp and similar shared directories are root-owned; a directory there
    // made by this user is fine. A different owner needs root to set up.
    if unsafe { libc::geteuid() } != 0 {
        return;
    }
    let f = Fixture::new();
    fs::create_dir_all(f.0.join(".git")).unwrap();
    let theirs = f.0.join("node_modules/.bin");
    fs::create_dir_all(&theirs).unwrap();
    let nobody = 65534;
    std::os::unix::fs::chown(f.0.join("node_modules"), Some(nobody), None).unwrap();
    assert_eq!(
        fs::metadata(f.0.join("node_modules")).unwrap().uid(),
        nobody
    );
    let dirs: Vec<PathBuf> = std::env::split_paths(&augmented_path(&f.0)).collect();
    assert!(!dirs.contains(&theirs), "{dirs:?}");
}

/// Naming a workspace's packages in a linked worktree asks Git about the
/// worktree once per launch, not once per package.
#[cfg(unix)]
#[test]
fn workspace_names_look_up_the_worktree_once() {
    let f = Fixture::new();
    let linked = linked_worktree(&f.0, "team/ui");
    let write = |path: &str, v: Value| {
        let p = linked.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, serde_json::to_vec(&v).unwrap()).unwrap();
    };
    write(
        "package.json",
        json!({"name":"mono","private":true,"workspaces":["apps/*"]}),
    );
    for app in ["web", "api", "docs"] {
        write(
            &format!("apps/{app}/package.json"),
            json!({"name":app,"scripts":{"dev":"node server.js"}}),
        );
    }
    // Every git call is logged, then runs the real git.
    let real = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let bin = f.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let calls = f.0.join("git.log");
    common::write_executable(
        &bin.join("git"),
        &format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\nexec \"{}\" \"$@\"\n",
            calls.display(),
            common::stdout(&real).trim()
        ),
    );
    let o = common::porch(f.0.join("state"))
        .arg("workspace")
        .current_dir(&linked)
        .env_remove("PORCH_PREFIX")
        .env_remove("PORTLESS_PREFIX")
        .env("PATH", common::path_with(&bin))
        .output()
        .unwrap();
    let out = common::stdout(&o);
    assert!(o.status.success(), "{out}{}", common::stderr(&o));
    for app in ["web", "api", "docs"] {
        assert!(out.contains(&format!("ui.{app}.mono")), "{out}");
    }
    let log = fs::read_to_string(&calls).unwrap_or_default();
    let lookups = log.lines().filter(|l| l.starts_with("worktree list"));
    assert!(lookups.count() <= 1, "{log}");
}
