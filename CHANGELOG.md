# Changelog

All notable changes to Porch. Versions follow [semantic versioning](https://semver.org/).

## 0.13.0 (2026-12-13)

### Added
- On macOS, the **Pair a device** submenu lets you show or enter a pairing code without opening Terminal. Type one digit per box or paste all six at once. Use **Unpair a device** to remove access.
- `porch pair nearby` lists machines currently showing a code on your LAN or tailnet.

### Changed
- Pages on paired machines load faster over slow links when both machines are updated. Porch compresses assets as they stream and spreads simultaneous requests across up to six connections and fetches linked modules ahead of the browser.
- Showing a code starts discovery and keeps your existing app sharing setting until a device pairs. Cancelling a code or letting it expire no longer turns on app access for other paired devices.

## 0.12.1 (2026-12-13)

### Fixed
- The macOS menu bar icon is the same size as the system's icons again. It was drawn at 22pt instead of 18pt, a little bigger than its neighbours.

## 0.12.0 (2026-12-12)

### Changed
- `porch self-update` and the menu's update check no longer use the GitHub API, so they can't fail with "GitHub API returned 403 Forbidden" when GitHub's hourly limit for requests without a login runs out (on shared networks this happens often). They read a signed `latest.json` from the release's downloads instead, and need no token, GitHub CLI or login.
- Updates are now checked against a signature, not only a checksum: each release's `latest.json` is signed with Porch's release key, and `porch self-update` installs an archive only when that signature verifies and the archive matches the SHA-256 the manifest lists. Before, the build attestation was checked only when the GitHub CLI was installed and logged in.

### Removed
- `PORCH_UPDATE_REPO` and `PORCH_UPDATE_API` are replaced by `PORCH_UPDATE_URL`. `GITHUB_TOKEN`, `GH_TOKEN` and `PORCH_UPDATE_VERIFY` no longer affect `porch self-update` (the install scripts still use them).

## 0.11.1 (2026-12-10)

### Changed
- `porch clean` now lists what it will remove and asks before removing anything. `--force` skips the question; when it isn't run in a terminal (scripts, CI, agents), `porch clean` refuses without `--force` and removes nothing.

### Fixed
- `porch setup` no longer says "Porch is ready" while the proxy is stopped. If turning on start at login fails after the running proxy was stopped for it (for example, launchctl refuses the login item), the proxy is started again; if it can't be, setup fails and says to run `porch proxy start`. `porch service install` does the same.
- `porch clean` waits for the apps it stops to exit before removing the state directory, so an app shutting down can no longer leave a fresh `state.json` behind.
- `porch self-update` and the install scripts no longer skip the build attestation check when `gh attestation verify` fails and a separate request to GitHub's API also fails. Whether gh couldn't reach GitHub is now decided from gh's own output; any other failure stops the update.
- Opening a paired machine's app no longer lands on an app on this computer that uses the same name (such as `web.mac-mini`). The local app keeps its URL, and `porch open --peer`, the menu and the dashboard open the paired app through its own relay instead.
- The menu's proxy switch no longer waits for paired machines. A slow or unreachable machine could hold up starting or stopping the proxy and leave the switch on "Starting…" or "Stopping…" after the proxy had already changed; now the switch settles as soon as the proxy on this computer starts or stops, and shows its error if it can't, while paired machines keep refreshing in the background.
- `porch setup` with start at login on now updates the login service when you change the proxy's settings (such as `--port`), so the next login starts Porch with them. Rerunning setup with the same settings leaves the service alone instead of restarting it.
- `porch setup` says "Sharing with your machines: on" only when paired machines can open your apps. When discovery shares only its list of apps (enabled without `--share-apps`), setup says "catalog only" and `--yes` keeps it that way; answering yes to sharing turns on app access.
- A running `porch <name> <command>` now restarts the proxy when it crashes in the first moments after the app starts. Before, a proxy that died before the launch first checked on it stayed down until you ran `porch proxy start`.
- After `porch` updates a running proxy to a newer version, running apps restart that proxy again if it crashes. Before, the update left the proxy marked as deliberately stopped, so it stayed down.
- The dashboard no longer moves keyboard focus back to the top of the page every few seconds; the app link or Copy button you're on stays focused while the list updates.
- Copy on the dashboard now works for apps that appear after the page opened with no apps, and says "Copied" (or "Copy failed") when you click it, including on plain-HTTP custom domains where the browser's clipboard API isn't available.
- The dashboard's filter box now appears when the list grows past five apps while the page is open, and keeps what you typed as the list updates.
- Long app names on the dashboard wrap instead of running into the Copy button, which stays readable and clickable on narrow screens (down to 320 px). Short names look as before, and no longer wrap at 320 px next to "not listening".
- With a custom TLD (such as `--tld test`), the dashboard now opens at `localhost` and `porch.localhost` on the proxy's port instead of showing "This is not the real site", over HTTP and HTTPS. See [Dashboard](docs/reference.md#proxy-and-routes).

## 0.11.0 (2026-12-10)

### Added
- A Settings window in the macOS menu (Settings…, ⌘,) with Launch at Login, automatic daily update checks, Check for Updates… / Update Now, and links to GitHub, the docs, X and email. Launch at Login uses the same login item as `porch-login`.
- The menu shows "Update to Porch X.Y.Z" when a new release is out; one click installs it, and "Restart Menu to Finish Updating" starts the new build. On Linux and Windows the menu has Check for Updates….
- `porch self-update --check --json` prints the check as JSON.

### Fixed
- Hardened privilege boundaries, trust store installation, log rotation, workspace path resolution, and self-updates against symlink, path traversal, and environment-override issues.
- Fixed proxy security and reliability bugs: HTTP-to-HTTPS redirect now validates the `Host` header, LAN HTML error/dashboard pages no longer list local routes to other devices, HTTP/2 WebSockets stay alive past the LAN idle timeout, and cookies named `domain` are preserved.
- Fixed IPv6-only local apps over discovery relay, prevented mDNS floods from crowding out Tailscale/paired peers, and fixed macOS status checks for root-owned proxies.
- Fixed menu bar FFI safety on macOS/Windows/Linux and a pipe-buffer deadlock when invoking the CLI from the menu bar.

## 0.10.1 (2026-12-04)

### Improved
- On macOS, the menu header's switch shows your accent color (blue by default) when the proxy is on, as Tailscale's does. Before, it was grey and white either way because a menu's window is never the active one.

## 0.10.0 (2026-12-04)

### Improved
- On macOS, the menu header looks like Tailscale's: **Porch** in the menu's own font instead of the lowercase monospace "porch", a full-size switch lined up with the rows' right edge, and a shorter row. The status line under it is one word, "Running" or "Stopped" (on every platform), instead of "Proxy running" or "Proxy stopped · turn on to open apps".
- On macOS, the header row highlights like the rows below it when you point at it, with the system's selection color and white text.

## 0.9.0 (2026-11-30)

### Improved
- On Windows the menu follows your light or dark app theme (Settings › Personalization › Colors) instead of always being light, and switches the next time it opens after you change it.
- On Windows and Linux the menu's header reads **Porch** (bold on Windows) with its check mark, and the status line under it ("Proxy running", "Proxy stopped · turn on to open apps", "Starting…", "Stopping…") is always shown, as on macOS. Before, the header said "Porch proxy" and the status line appeared only while the proxy was off.

## 0.8.0 (2026-11-30)

### Improved
- The "Waiting for the app to start" page is headed "Porch · starting", not "502 Bad Gateway". Scripts still get the 502 status.
- Porch's pages (the dashboard, the waiting page and error pages) carry Porch's mark and a tab icon.
- The dashboard no longer shows each app's internal address (`http://127.0.0.1:4807`) beside its name; an app that isn't answering says "not listening" there. `porch list` and `/_porch/apps.json` still give the address.
- `porch peers` lines its columns up, and names a paired machine by the short name `--peer` takes (`mac-mini`) and how it is reached ("via Tailscale") instead of a 64-character id and `[Explicit, Tailscale]`. The id is still in `porch peers --json`.
- `porch list` puts the hint for an app that isn't listening under that app's URL, and no longer prints `(pid N)` on every row (`porch list --json` has it).
- `porch doctor` lines up the labels in each section and puts each issue's fix on its own line, so it no longer runs off the terminal.
- Errors start with a red `porch:` in a terminal.
- On macOS, the menu's section headings ("On this device", "On Mac-mini") are smaller and sit closer to the apps under them, and the header has a little space between "porch" and the status line and less under it.
- `porch open NAME` for a name no app has says "no app named NAME; see `porch list`", not "app must identify exactly one local app".

### Fixed
- `porch lan` printed nothing and never returned: it started a second copy of the proxy's LAN announcer, even with LAN mode off. It now prints whether LAN mode is on, the address, and each app's URL, as its help says.
- Rows on the dashboard had the app's name and the text beside it at different heights.

## 0.7.0 (2026-11-29)

### Improved
- The menu has no **Refresh apps** or **Reconnect discovery** any more, because it no longer needs them. It refreshes as it opens, and while a paired machine is out of reach it looks for it again every 15 seconds instead of every five minutes. On Linux, where the tray can't tell that the menu is opening, it refreshes every 15 seconds instead of once a minute.
- The menu header says what its switch controls and the state it is in: "Proxy running", "Proxy stopped · turn on to open apps", or "Starting…" and "Stopping…" while it changes.
- On macOS, flipping the switch dims or restores the app rows straight away. Before, they kept their old state until you closed and reopened the menu.
- A pairing code gets its own section in the menu with the command to run, `porch pair CODE`; click it to copy. It says how long the code is still valid and goes away once a machine has paired.
- The menu lists only apps you can open. An app whose process has stopped, and a paired machine's app that isn't shared with you, used to sit there dimmed as "— stopped" or "— sharing off"; they are left out now, and no row carries a "— reason" suffix any more. A local app that isn't listening yet is a normal row: it opens the proxy's "Waiting for the app to start" page. A paired machine's app in that state appears once it is up.
- A paired machine that can't be reached shows one line, "Can't reach it (…); retrying", instead of two.
- On macOS, hovering over an app row says that holding Option copies its URL.
- **Pair a device** lost its ellipsis: it opens a submenu, not a dialog.

### Fixed
- A paired machine's stopped app was labelled "sharing off" in the menu.
- A pairing code could vanish from the menu while it was still valid: copying a URL, opening an app or flipping the proxy switch replaced it. The same switch flip also cleared an error message before you could read it.
- The pairing code always said "valid 5 minutes", whatever its real lifetime.
- The pairing code no longer sits on one long line that stretched the menu.

## 0.6.0 (2026-11-14)

### Security
- `--private` now works wherever you put it. After the subcommand or app name (`porch run --private …`, `porch web --private …`, `porch --name web --private …`) and from the MCP `run` tool, it used to be ignored, so the app was offered to paired machines.
- An app launched with `--lan` no longer leaves the proxy in LAN mode for good. LAN mode from an app lasts until the proxy next restarts; `porch proxy start --lan` (or a startup service with `--lan`) still saves it. `porch proxy start --no-lan` turns it off, and `porch list` and `porch doctor` warn while the proxy accepts connections from other devices, including LAN mode saved by an earlier version.
- `porch clean` now unpairs from every paired machine (telling each one that answers), stops the discovery agent and its relays, removes discovery's start-at-login entry, and deletes the pairing keys and credentials, `--detach` logs, `trust.json`, Compose port records and leftover temporary files. Files in the state directory that Porch didn't create are kept and listed.
- Apps get `node_modules/.bin` directories on their PATH only from inside the project (up to the workspace or Git root, or your home directory), no longer from every directory up to `/` or `C:\`, where another user could plant a `node`. On macOS and Linux, directories owned by another user are skipped.
- With `HOME` unset, Porch finds your home directory in the user database instead of using `.porch` in the current directory, and stops with an error if it can't.
- `porch workspace` and the "no dev script" error escape control characters in script names and commands from `package.json` and `porch.json`, so a repository can't send terminal escape sequences.
- The startup service (`porch service install`, or "Start at login" in `porch setup`) runs the proxy as you, not as root: a LaunchAgent on macOS, a systemd user unit on Linux, a logon task on Windows. It needs no sudo. Before, it ran as root a `porch` binary your account could overwrite, so anything running as you could gain root at the next boot. On Linux, a port below 1024 that needs privileges uses a system unit that still runs as you, with only the right to bind that port, from a root-owned copy of porch. `porch service status` and `porch doctor` point out a service from an older version, and `porch service install` or `porch setup` replaces it.
- New local CAs can sign TLS server certificates only, and `porch trust` trusts the CA for TLS only on macOS. Before, someone who stole the CA key could also sign email or code-signing certificates your account trusted. Your existing CA is kept so its trust stays in place; `porch doctor` explains how to replace it, and on macOS running `porch trust` again limits its trust to TLS.
- Porch no longer keeps the private key of a CA it has replaced, and deletes ones older versions kept.
- A web page that requests made-up `*.localhost` HTTPS names can no longer use up the certificate budget your apps need: names that serve something (routes, the dashboard, apps on paired machines) have their own budget and stay cached.
- Made-up names under a paired machine (`r0.mini.localhost`, `r1.mini.localhost`, …) no longer use up that budget either. Porch doesn't ask the paired machine which apps it has, so any such name used to count as a real app and could block first-time HTTPS connections to your local apps and the dashboard. Names under paired machines now have a budget of their own.
- The Tailscale sharing lock no longer sits under a guessable name in a shared `/tmp`, where another user on a Linux machine could create it first and make `--tailscale` fail.
- Other devices (LAN mode) can no longer set any forwarding header your app might trust: every `X-Forwarded-*` header (including `X-Forwarded-Prefix` and `X-Forwarded-Ssl`), `Forwarded`, `X-Real-IP`, `X-Client-IP`, `True-Client-IP`, `X-Original-*` and `X-Rewrite-URL` are removed.
- One device on your network can no longer tie up the proxy (LAN mode). Each device gets a share of the connections, connections doing nothing are closed after a minute, a request body that stalls for a minute is cut off, and connections from devices that left the network are detected and closed. Event streams and WebSockets keep working.
- An alias to a URL with a path (`http://host/base`) could turn a backend redirect to `/base//other.site` into a redirect to another site. Such redirects now stay on the Porch URL.
- A plain-HTTP request with an `Upgrade` header other than `websocket` (such as `h2c`) no longer skips the redirect to HTTPS.
- Web pages on other sites can no longer make the dashboard's app list ask every paired machine for its apps.
- A port below 1024 without sudo is bound on loopback where the OS allows it (Linux, Windows), not on every network interface.
- `porch unpair` now revokes a machine's access when the two machines were enrolled with `porch peers add` and a pair token. Before, only code-paired machines were revoked, even though `unpair` reported success. Machines enrolled by Porch 0.5.2 or earlier aren't recorded against their credential, so `porch unpair` now says it can't tell which credential is theirs and points to `porch discovery revoke`, instead of claiming their access is revoked.
- A machine pairing with this one can no longer take over the identity, URL and browser cookies of a machine that is already paired by claiming its ID. Pairing is refused unless it's the same machine (the same certificate), with a message to run `porch unpair` first if that machine was reinstalled. The joining machine also refuses a machine that claims to be itself.
- The five-wrong-codes limit now holds when many guesses arrive at once. Before, a device on the network that started several pairing attempts in parallel could test up to sixteen codes instead of five.
- Devices on your network can no longer lock paired machines out of the discovery agent by holding its connections open. Each address gets only a few connections until it authenticates, connections that never authenticate are closed when idle, and addresses of paired machines keep their headroom. The agent also accepts more connections (256).
- Apps opened from a paired machine no longer receive `X-Forwarded-For`, `Forwarded`, `X-Real-IP`, `X-Original-*` or similar headers that the other machine supplied. The agent sets `X-Forwarded-For`, `-Host`, `-Proto` and `-Port` itself.
- Names and status messages from a paired machine can't carry terminal escape sequences or invisible right-to-left and zero-width characters, and machine and app IDs can't start with `-`.
- A paired machine can no longer rename itself to another paired machine's name. `--peer` and `porch unpair` look a machine up by its ID first, then its URL name, then its name.
- Abandoned pairing attempts can no longer fill the agent's table and block pairing: each address keeps only its newest two, and the oldest gives way when the table is full. Devices from more than 4,096 addresses no longer lock everyone out of pairing.
- `porch pair CODE` reads at most 4 KB of an error reply, so a machine answering on the network can't stream a large body into it.
- LAN discovery hints can't crowd out real machines: each advertised address and machine ID is limited to a few entries, a paired machine's hints displace others when the cache is full, and a paired machine's possible addresses are tried in parallel rather than one after another.
- The default MCP profile can no longer stop your apps. `alias_add` with `force` used to end the app holding the name, although only the `apps` profile is meant to stop processes. Without `apps`, `alias_add` now refuses a name that belongs to an app Porch started, and `force` only replaces another alias.
- Aliases an agent creates over MCP stay off paired machines unless it passes `private: false`.
- The MCP `logs` and `machines` tools describe their output as untrusted, since it comes from apps and paired machines.
- `porch self-update` and the install scripts say exactly what they checked. When the GitHub CLI can't verify the build attestation (not installed, too old, not logged in, offline), they print why, show `gh`'s error and continue, rather than skipping silently (the install scripts) or failing with "did not verify" (an installed but unusable `gh`). A real attestation mismatch still stops the install. SECURITY.md no longer says the attestation is always verified.
- The attestation check now also requires that the archive was built from the release's own tag (`--source-ref`, with gh versions that support it), and releases are published only from commits on `main`.
- `PORCH_UPDATE_VERIFY=require` is enforced in every case, including with `PORCH_UPDATE_API` set, where it used to install unverified. Values other than `require` or `auto` are rejected instead of meaning "not required".
- `GITHUB_TOKEN`/`GH_TOKEN` (and `gh auth token`) are sent only to `api.github.com`, never to a `PORCH_UPDATE_API` host or an asset URL it names, and `PORCH_UPDATE_API` must use https. The daily update check sends no token. A token GitHub rejects (expired, or for GitHub Enterprise) no longer breaks updates of a public repository: the request is retried without it.
- Release builds no longer restore caches, pin every GitHub Action to a commit, and build with `--locked`.

### Fixed
- `porch clean` with an isolated state directory (`PORCH_STATE_DIR=/tmp/x porch clean`) no longer stops your real proxy or removes its start-at-login entry. On macOS and Linux that entry is shared by every state directory, so `clean` now removes it only when it serves the state directory being cleaned, and otherwise says it left it in place. `porch service uninstall` is unchanged.
- `porch clean` with an isolated state directory also leaves the machine-wide startup service alone (the Linux system unit, or the root LaunchDaemon of Porch 0.5.2 and earlier) when it starts Porch for another state directory, instead of stopping and deleting it. A system unit that names no state directory is left in place too, with a note; `porch service uninstall` still removes it.
- Launch options before `--name` (`-d`, `--detach`, `--private`, `--prefix=…`, `--app-port=…`, `--framework`, `--state-dir`) no longer make Porch treat the command as the app's name, and `porch --private -- --filter=web` passes `--filter=web` to the dev script. `porch web --name api …` is refused instead of quietly ignoring `--name`.
- On/off environment variables (`PORCH_PRIVATE`, `PORCH_HTTPS`, `PORCH_LAN`, `PORCH_CLEAN_URLS` and the rest) all accept `1`, `true`, `yes`, `on` and `0`, `false`, `no`, `off` in any case. Anything else is an error; `PORCH_PRIVATE=yes` used to mean off.
- Fields that a newer Porch adds to `state.json` and `proxy.json` are kept when this version rewrites them. Versions up to 0.5.2 drop them, which turned private apps shared and `--upstream https` aliases back into plain HTTP when an older `porch` was still running.
- `porch stop`, `--force` and `porch prune` could stop a server Porch never started. When a command exits successfully, Porch hands its route to a daemon on the app's port only if the command started it. A server that was already running and only asked to listen, such as Docker Desktop for `docker run -p` or a running PM2 daemon for `pm2 start`, is left alone. A daemon outside the command's process group is stopped on its own, never with its whole group, and a handover that can't complete no longer kills anything.
- A route left over from before a reboot, or whose process ids were reused, no longer matches someone else's processes, so `porch prune --force`, `porch doctor --fix` and relaunching the same name can't stop them.
- Processes an app leaves behind (for example a dev server behind `npm run`) get SIGTERM and up to 3 seconds to clean up before SIGKILL, instead of SIGKILL a moment later.
- Background app logs: replacing an app with `--force` no longer fills the new log with NUL bytes or the old app's output. The previous run's log is kept as `NAME.log.1`, logs over 10 MB move to `NAME.log.1`, and logs of apps stopped more than 14 days ago are deleted. `porch logs --lines N` reads only the end of the log, and a log with invalid UTF-8 shows with `�` instead of failing with "no log for NAME". `proxy.log` is capped the same way.
- With HTTPS on, an app's existing `NODE_EXTRA_CA_CERTS` (a corporate CA, say) is kept: Porch points the app at a bundle of that file and the local CA instead of replacing it.
- Two commands starting together after an update no longer both restart the proxy. A command waiting for another one that is asking for your password (sudo or CA trust) waits for it instead of failing with "another proxy startup did not finish", and an exited proxy's error shows the last 20 lines of `proxy.log` rather than all of it.
- `porch setup` defaults "Start Porch automatically at login?" to whether the startup service is installed. After `porch discovery autostart enable`, `porch setup --yes` no longer tries to install the system service with sudo, and keeping the default no longer removes sharing's login item.
- Requests to an app whose port is reserved but which hasn't started yet (while a sharing tunnel starts, say) show the "waiting for the app" page at once instead of hanging, and `porch run --detach` waits until the app has actually started.
- On Linux, a running app that saw the proxy stop after `porch self-update` couldn't restart it. It now uses the updated binary, and says so if the restart fails.
- `porch service install` can be run again: it replaces and restarts the service with the new options instead of failing because the old one is loaded. `porch service uninstall` and `porch clean` no longer stop when the service isn't loaded, and always remove its files.
- macOS and Windows trust prompts are no longer cancelled after 30 seconds; Porch waits up to 10 minutes for your password, Touch ID or confirmation.
- `porch clean` and `porch trust` no longer fail when the CA was already removed by hand (in Keychain Access or the Windows certificate manager), or when Porch's copy of it is gone. Removing system-wide trust on macOS now also removes its trust setting, not only the certificate.
- Updating the hosts file can no longer leave it empty or cut short if Porch is interrupted or the disk is full, and an unchanged file is never rewritten. On Windows, `porch hosts sync` and `porch hosts clean` failed with a sharing violation and now work.
- Changing `--tld` back and forth no longer makes a new CA, and a new trust prompt, every time: a new CA keeps the domains of the one it replaces. An interrupted CA creation no longer stops the proxy from ever starting with a bare "No such file"; Porch makes a new CA, or says how to recover a damaged one.
- A proxy that runs for a year or more renews its certificates before they expire instead of serving expired ones until restarted. Issuing a certificate no longer re-reads the CA each time.
- Linux system-wide trust installs the CA readable by every user, so tools that read the system certificate directory as a normal user can use it.
- In the foreground, `porch compose up` checks Docker every two seconds instead of twice a second, no longer rewrites Porch's state when nothing changed, and responds to Ctrl-C at once even when Docker is slow. Ctrl-C now gives Compose time to stop containers gracefully (Porch used to kill it after 5 seconds, leaving slow containers running), and a second Ctrl-C forces it.
- `porch compose down` releases the project's ports and deletes the resolved Compose model Porch kept, which could contain values from `.env` files. Projects whose directory is gone are forgotten.
- One unreadable sharing record no longer stops `porch prune` and `porch clean`, and a missing `tailscale` command no longer blocks them. Sharing records are written atomically.
- Ending a shared app gives ngrok and cloudflared a moment to close their tunnels before they are killed, without blocking the app's other work.
- LAN mode keeps announcing your apps when one route can't be announced or the mDNS service hiccups, instead of stopping until the proxy restarts.
- `porch-login enable` no longer turns off an already enabled menu bar login item when launchd is slow to unload the old one.
- The proxy no longer runs out of file descriptors after a few hundred connections, which showed up as "Waiting for the app to start" pages and failed requests under load. It raises its open-file limit at start and sizes its connection limit to fit, shared by all its listeners and WebSockets.
- Stopping or restarting the proxy lets requests in flight finish (for up to three seconds) instead of cutting them off.
- In LAN mode, a failure in network announcements (mDNS) no longer stops the whole proxy; announcements restart on their own.
- Browsers that send cookies over HTTP/2 in several fields now reach HTTP/1.1 apps with all their cookies in one `Cookie` header.
- "Waiting for the app to start" now appears only when an app on this computer isn't listening. A remote alias that can't be reached, a timeout, or an app that crashes mid-request gets an accurate error page that doesn't reload every two seconds, and a remote alias with an untrusted certificate says so.
- Proxy loops are detected when only one of the two hop-count headers is valid.
- Checking whether port 80 or 443 is free without sudo no longer opens a listener on it.
- The first page load after a paired machine restarts, your laptop wakes or the connection sits idle opens one connection to that machine instead of one per request. Pages with many requests no longer fail some of them with "Remote Porch app is unavailable" on that first load.
- A paused video or download from a paired machine no longer stalls every other request to it, and an app that doesn't read an upload no longer blocks other uploads to that machine (both machines need this version for uploads).
- When a paired machine is unreachable, a page's requests all report it after one attempt instead of each waiting out its own timeout.
- Paired machines' requests cost the discovery agent much less: it reuses its app list for up to a second instead of running `ps` and probing every app for each request, and rereads its state files only when they change. Revoking access, turning sharing off and starting an app still apply to the next request.
- The proxy reads the list of paired machines only when it changes, instead of on every request with no local app, including 404s.
- Long-polls, slow page renders and slow uploads through a paired machine no longer fail with 502 after 15 or 30 seconds. A response may now take up to 5 minutes from the end of the upload, then gets 504.
- Uploads over 16 MB to an app on a paired machine get a 413 that says so, instead of 502 "registered app is unavailable". A route that points to another host gets 403 instead of 500.
- Redirects and cookies containing non-ASCII characters are relayed correctly. Such redirects are now checked like any other (redirects to other loopback services were passed through), and cookies with UTF-8 values are no longer dropped.
- A paired machine whose address was stored without a trailing slash (`https://10.0.0.5:7463`) works for opening apps, not just for listing them.
- An app on a paired machine can call another app on the same machine, such as `web.mac-mini.localhost` calling `api.mac-mini.localhost`. Pages from other machines and other sites are still refused.
- `porch discovery relay` keeps running after a transient error accepting a connection.
- A connection left over from a refused WebSocket upgrade no longer holds one of the paired machine's connection slots.
- Start at login (`porch discovery autostart`) records the link you run Porch through (a Nix profile, `~/.local/bin`) rather than the versioned file behind it, so upgrades don't break it. `autostart status` reports when the recorded program is gone. On Linux a state directory containing `$` is passed correctly. On macOS, enabling again waits for the old agent to unload instead of failing; a failed enable no longer leaves a startup file that says it's on; the LaunchAgent is always written with mode 0644.
- The discovery agent kept running when accepting a connection failed (for example when it ran out of file descriptors). Before, one failed accept stopped it. It also raises its open-file limit on macOS and Linux.
- On Windows, pairing attempts in the first minute after boot could make the agent refuse every later pairing attempt until it restarted.
- The discovery agent no longer rewrites and syncs a state file each time it reads the machine's identity, which every app list did twice.
- Apps started through the MCP `run` tool get the same environment as from a terminal. MCP used to set `CI=1` and `NO_COLOR=1` for every command it ran, and the app and proxy inherited them.
- The MCP server answers `ping` and other requests while a slow call is running, honours `notifications/cancelled`, and no longer exits on a line that isn't UTF-8. Lines over 1 MiB are refused with a parse error.
- An MCP `run` that runs out of `timeoutMs` stops the app it was starting, so a retry no longer reports "already running". If the app's launcher outlives the timeout, the error says the app may still be starting and to check `list`, and the tool's description now says so too instead of promising the app is always stopped.
- MCP `logs` returns the last 200 lines unless asked for more (at most 5000), instead of the whole log.
- `extraArgs: ["--json"]` on `list`, and `--no-worktree` with `noWorktree: true` on `get`, no longer fail with a duplicate-flag error. `run` refuses an empty `command` instead of running the package's default script.
- `tools_profiles` and `porch mcp --help` list every profile, including `apps`.
- The menu bar and tray app no longer wakes several times a second while idle. It refreshes apps once a minute and looks for nearby machines every five minutes on its own, and refreshes as soon as the pointer reaches the icon.
- A click on the proxy switch could be undone if the app list refreshed at the same moment.
- Opening or copying a paired machine's app from the menu works when its id starts with "-".
- Menu messages go away after a few seconds, and a pairing code leaves the menu when it expires.
- **Pair a device…** in the menu now opens a submenu that says pairing turns on sharing, and the code needs a second click.
- Running `porch tray` again while the menu is open no longer adds a second icon.
- `porch self-update` replaces `porch` last, so an update that fails partway (the tray, `porch-login` or `Porch.app`) is redone by running it again instead of reporting "up to date". It refuses a foreign `Porch.app` before replacing anything, and notes companions the new archive doesn't include.
- A static Linux `porch` with a tray beside it (from an earlier `PORCH_TRAY=1` install) updates to the build that includes the tray, through `porch self-update` and `install.sh` alike. `PORCH_TRAY=0` switches back and removes the tray. `PORCH_TRAY=1` on ARM64 Linux says it is ignored.
- `--force` no longer installs a release older than the running `porch` (except over a source build), and says it has no effect on a Homebrew install.
- Versions such as `1.0.0-rc.10` sort after `1.0.0-rc.2`, and versions with build metadata (`1.0.0+build.1`) are understood.
- Homebrew on x86_64 Linux installs the static build, which runs on Ubuntu 22.04, Debian 12 and RHEL 9 (the previous build needed glibc 2.39). The update notice for Homebrew installs suggests `brew upgrade` and waits until the tap has the new version.
- The daily update check no longer delays commands while it loads the system's certificates. A slow answer is saved if the command is still running when it arrives, rather than discarded. The check no longer creates `~/.porch` itself, and `sudo porch self-update` no longer leaves a root-owned `~/.porch`.
- `install.sh` finds the latest release without the GitHub API's hourly limit, installs the Apple Silicon build from a Rosetta shell, refuses to run under `sudo`, checks `Porch.app` is Porch's before replacing it (and swaps it in one step), uses HTTPS only, and does nothing if the download is cut short.
- `install.ps1` fails clearly when extraction fails or `porch.exe` is missing instead of reporting success, uses Windows' own `tar`, keeps `%VAR%` entries in your PATH, works when the user PATH is empty, replaces a running `porch.exe` safely, no longer changes your PowerShell session's settings, and downloads faster on Windows PowerShell 5.1.

### Improved
- The proxy no longer reads the process table every 5 seconds when no app is running, nor connects to every app each time.
- Stopping, replacing and pruning apps check processes without running `ps` for each check, and look for a free app port without blocking other porch commands on `lsof`.
- Launching in a workspace looks up the Git worktree and the workspace's packages once instead of once per package, and `porch run --detach` doesn't repeat it in the background launcher. A command that exits without handing its port to a daemon no longer runs `lsof` for a second.
- Requests no longer wait on each other while the proxy re-reads routes or checks whether apps are alive, and route matching does less work per request.
- An app Porch launched that listens only on IPv6 loopback is reached without a blocking check on every request. An `--upstream` alias moves to IPv6 loopback only when nothing listens on IPv4, never because the app was slow.

## 0.5.2 (2026-11-14)

### Fixed
- Apps on a paired machine load much faster through their `APP.MACHINE` URLs, especially pages with many requests such as Vite dev servers. The relay sends requests over one HTTP/2 connection to the other machine instead of opening a TLS connection for each, so over HTTPS (`porch setup`) a page's modules are fetched in parallel; they no longer fail with "Remote Porch app is unavailable" once more than 64 are in flight. The app catalog is refreshed in the background rather than while a request waits, and relay sockets disable Nagle's algorithm.
- Opening an app from the menu bar, the dashboard or `porch open --peer` no longer starts by connecting to the other machine: listing its apps goes through the proxy, which keeps that connection and catalog ready for the browser.
- `porch open --peer` and `porch copy --peer` suggest `porch setup --https` once when the URL is plain HTTP, where the browser can only fetch six files at a time.

## 0.5.1 (2026-11-13)

### Fixed
- On macOS, the menu bar icon's "Porch — your dev apps" tooltip could stay on screen after the menu closed. The icon no longer has a tooltip on macOS.
- `porch tray` on Windows couldn't find `porch-tray.exe` beside it.

## 0.5.0 (2026-11-08)

### Security
- Requests from other devices (LAN mode) can no longer set `X-Forwarded-*` headers, so they can't change the scheme or host your app sees.
- Paired machines can only open apps that run on this machine. An alias to another host is never relayed to a peer.
- The 404 page shows other devices app names only, not the ports and URLs behind them.

### New
- `porch run --detach` starts an app in the background and returns once it answers; `porch logs NAME` and `porch stop NAME` manage it. MCP gains matching `run`, `stop` and `logs` tools (the `apps` profile), so agents can start dev servers themselves.
- **URLs without a port, without sudo.** New installs serve `http://web.localhost` when the OS lets this user bind port 80 (macOS, Windows, Linux with a lowered `ip_unprivileged_port_start`), and fall back to 7462 otherwise. `porch setup` asks; `PORCH_CLEAN_URLS=0` opts out.
- Port and host flags for Django, Flask, FastAPI, uvicorn, gunicorn, Streamlit, MkDocs, Jupyter, Hugo, Jekyll and `python -m http.server`, including through `uv run`, `poetry run` and `bundle exec`.
- `--private` keeps an app or alias off paired machines.
- `http://localhost` is a dashboard of every running app.
- Remote aliases (`porch alias staging https://staging.example.com`) send the target's own `Host`, verify its certificate and rewrite its redirects to the Porch URL.
- Install with one command and no Python: `scripts/install.sh` (macOS, Linux) and `scripts/install.ps1` (Windows) verify the checksum and build attestation.
- Static, CLI-only Linux builds for x86_64 and ARM64 that run on any distribution.
- Release archives carry signed build-provenance attestations, and `porch self-update` verifies them when the GitHub CLI is installed (`PORCH_UPDATE_VERIFY=require` makes it mandatory).
- Agent skills (`skills/porch`, `skills/oauth`), docs for coding agents, troubleshooting and recipes, examples, and a JSON Schema for `porch.json`.
- `porch.name`, `porch.ports` and `porch.enable` Compose labels.
- `porch alias NAME PORT --upstream https|https://HOST|http://HOST` talks TLS or a custom Host to a loopback service, verifying its certificate (`--insecure` to opt out per alias).
- The proxy caps open connections and times out clients that don't send a request head.

### Fixed
- An app listening only on IPv6 loopback showed as "not listening" even though the proxy reached it.
- `porch --name NAME --state-dir DIR ...` failed with "unexpected argument".
- Alias targets with a query string silently lost it; they're now rejected with an explanation.
- `porch doctor` could print listener failures and then "No problems found". It now counts every failure and exits 1 while a problem remains.
- The MCP `doctor` tool, marked read-only, accepted `--fix --yes`. Read-only tools now accept only read-only arguments, and repairs moved to a separate `doctor_fix` tool.
- `porch workspace` printed raw package names; it now shows each package's real URL, folder and command.

### Improved
- The proxy keeps routes in memory between requests and re-reads them only when they change. With many routes it handles noticeably more requests per second.
- Every command and flag has help text, and `porch --help` includes examples. MCP tools have real descriptions.
- `porch list` and `porch doctor` use color and check marks (respecting `NO_COLOR`), and URLs are clickable in terminals that support it.
- A redesigned 404 page in light and dark mode lists running apps, with a filter when there are more than five. When an app isn't listening yet, its tab shows a "waiting for the app" page and reloads by itself as soon as the app answers.
- `porch alias` prints the URL it registered, `porch proxy stop` confirms what it did, and `porch workspace` prints a readable table.
- An out-of-range alias port (`porch alias db 99999`) explains the problem instead of failing with a URL parse error.

## 0.4.2 (2026-11-07)
- The tray menu groups apps under a header for each machine.
- Clicking an app in the menu opens it right away, at the URL its row shows.
- App URLs show at the top level of the tray menu.

## 0.4.1 (2026-11-07)
- The test suite is deterministic. Fixed the product races behind its flakes.
- Release archives are 64% smaller: Porch.app executables are deduplicated, the build profile favors size, and native-tls is gone.

## 0.4.0 (2026-11-07)
- Windows support for the CLI, the tray and releases.
- Fixed CA cleanup and Windows trust.
- Code pairing authenticates with SPAKE2 before any credentials are exchanged.
- Every loopback spelling is blocked in proxied redirects.
- `**` works as a recursive glob in workspace patterns.
- HTTPS without sudo: the proxy keeps its high port and trusts its CA for your user only.
- The proxy toggle in the menu header is a switch.

## 0.3.2 (2026-11-07)
- Launch preparation: README, MIT license and security policy.
- The menu bar app and peer catalogs show each app's real health.

## 0.3.1 (2026-11-07)
- Discovery can start at login, and each paired machine is listed once.

## 0.3.0 (2026-11-06)
- New tray and app icon.
- One-command code pairing, with readable URLs for apps on other machines.
- The first run needs no sudo and uses port 7462. Adds a listen check, stale-route cleanup, `porch setup` and `porch doctor --fix`.
- Tagged releases, a Homebrew formula and `porch self-update`.
