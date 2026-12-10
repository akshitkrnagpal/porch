#!/usr/bin/env python3
"""Cut a Porch release in three commands (see AGENTS.md, "Releasing").

  scripts/release.py prepare X.Y.Z   open the `Release X.Y.Z` pull request
  scripts/release.py tag X.Y.Z       after it merges: check CI passed on main,
                                     then push the vX.Y.Z tag
  scripts/release.py status [X.Y.Z]  where the release run is, including
                                     whether it is waiting for your approval

`tag --move` moves an existing tag to the current main, for when a release run
failed before publishing. It refuses if a GitHub Release already exists.

Needs git and an authenticated gh.
"""

import argparse
import datetime
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VERSION = re.compile(r"^\d+\.\d+\.\d+$")


def run(*args, capture=True, check=True):
    result = subprocess.run(args, cwd=ROOT, text=True, capture_output=capture)
    if check and result.returncode != 0:
        detail = (result.stderr or result.stdout or "").strip() if capture else ""
        sys.exit(f"`{' '.join(args)}` failed{': ' + detail if detail else ''}")
    return result.stdout.strip() if capture else ""


def gh_json(*args):
    return json.loads(run("gh", *args) or "null")


def fail(message):
    sys.exit(f"error: {message}")


def repo():
    return run("gh", "repo", "view", "--json", "nameWithOwner", "-q", ".nameWithOwner")


def cargo_version(text):
    package = text.split("[package]", 1)[1]
    return re.search(r'^version\s*=\s*"([^"]+)"', package, re.M).group(1)


def prepare(version):
    if run("git", "status", "--porcelain"):
        fail("the working tree has changes; commit or stash them first")
    run("git", "fetch", "--quiet", "origin", "main", "--tags")
    branch = f"release/{version}"
    if run("git", "tag", "--list", f"v{version}"):
        fail(f"v{version} already exists")
    if run("git", "ls-remote", "--heads", "origin", branch):
        fail(f"{branch} already exists on origin")

    cargo = (ROOT / "Cargo.toml").read_text()
    current = cargo_version(cargo)
    if tuple(map(int, version.split("."))) <= tuple(map(int, current.split("."))):
        fail(f"{version} is not newer than the current version {current}")
    changelog = (ROOT / "CHANGELOG.md").read_text()
    if "\n## Unreleased\n" not in changelog:
        fail("CHANGELOG.md has no `## Unreleased` section to release")
    readme = (ROOT / "README.md").read_text()
    readme_line = re.compile(r"(push a matching tag such as `)v\d+\.\d+\.\d+(`)")
    if not readme_line.search(readme):
        fail("README.md no longer has the line `push a matching tag such as `vX.Y.Z``")

    run("git", "switch", "--quiet", "-c", branch, "origin/main")
    head, rest = cargo.split("[package]", 1)
    rest = re.sub(r'^(version\s*=\s*")[^"]+(")', rf"\g<1>{version}\g<2>", rest, count=1, flags=re.M)
    (ROOT / "Cargo.toml").write_text(head + "[package]" + rest)
    run("cargo", "update", "--quiet", "-w")
    (ROOT / "README.md").write_text(readme_line.sub(rf"\g<1>v{version}\g<2>", readme, count=1))
    today = datetime.date.today().isoformat()
    (ROOT / "CHANGELOG.md").write_text(
        changelog.replace("\n## Unreleased\n", f"\n## {version} ({today})\n", 1)
    )

    changed = set(run("git", "diff", "--name-only").split())
    expected = {"Cargo.toml", "Cargo.lock", "README.md", "CHANGELOG.md"}
    if not changed <= expected:
        fail(f"unexpected changes: {', '.join(sorted(changed - expected))}")
    run("git", "commit", "--quiet", "-am", f"Release {version}")
    run("git", "push", "--quiet", "-u", "origin", branch)
    url = run(
        "gh", "pr", "create", "--base", "main", "--head", branch,
        "--title", f"Release {version}",
        "--body", f"Bumps the version to {version} and dates its changelog section.\n\n"
        f"After this merges, run `scripts/release.py tag {version}`.",
    )
    print(f"Opened {url}")
    print(f"After it merges: scripts/release.py tag {version}")


def tag(version, move):
    run("git", "fetch", "--quiet", "--force", "origin", "main", "--tags")
    sha = run("git", "rev-parse", "origin/main")
    main_cargo = run("git", "show", "origin/main:Cargo.toml")
    if cargo_version(main_cargo) != version:
        fail(
            f"main's Cargo.toml is {cargo_version(main_cargo)}, not {version}. "
            f"Has the `Release {version}` pull request merged?"
        )

    name = f"v{version}"
    existing = run("git", "ls-remote", "--tags", "origin", f"refs/tags/{name}")
    if existing and not move:
        fail(f"{name} already exists. Use --move to move it to main (only before it is published)")
    if existing and move:
        published = subprocess.run(
            ["gh", "release", "view", name], cwd=ROOT, capture_output=True, text=True
        )
        if published.returncode == 0:
            fail(f"{name} is already published as a GitHub Release; release a new version instead")

    runs = gh_json(
        "run", "list", "--workflow", "CI", "--commit", sha, "--event", "push",
        "--json", "status,conclusion,url", "-L", "1",
    )
    if not runs:
        fail(f"CI hasn't started on main ({sha[:7]}) yet; try again in a minute")
    ci = runs[0]
    if ci["status"] != "completed":
        fail(f"CI on main ({sha[:7]}) is still {ci['status']}: {ci['url']}")
    if ci["conclusion"] != "success":
        fail(f"CI on main ({sha[:7]}) ended {ci['conclusion']}: {ci['url']}")

    if existing:
        run("git", "tag", "-d", name, check=False)
        run("git", "push", "--quiet", "origin", f":refs/tags/{name}", capture=False)
    run("git", "tag", "-a", name, "-m", name, sha)
    run("git", "push", "--quiet", "origin", name, capture=False)
    print(f"Pushed {name} at {sha[:7]}. The release workflow is starting.")
    print(f"Check on it with: scripts/release.py status {version}")


def status(version):
    args = ["run", "list", "--workflow", "Release", "-L", "1",
            "--json", "databaseId,status,conclusion,url,headBranch,createdAt"]
    if version:
        args += ["--branch", f"v{version}"]
    runs = gh_json(*args)
    if not runs:
        fail(f"no release run{' for v' + version if version else ''} yet")
    rel = runs[0]
    print(f"{rel['headBranch']}: {rel['conclusion'] or rel['status']}  {rel['url']}")

    jobs = gh_json("run", "view", str(rel["databaseId"]), "--json", "jobs")["jobs"]
    queued = [job["name"] for job in jobs if job["status"] in ("queued", "waiting", "pending")]
    failed = [job["name"] for job in jobs if job["conclusion"] in ("failure", "timed_out")]
    pending = gh_json(
        "api", f"repos/{repo()}/actions/runs/{rel['databaseId']}/pending_deployments"
    ) or []

    if pending:
        envs = ", ".join(item["environment"]["name"] for item in pending)
        print(f"WAITING FOR YOUR APPROVAL ({envs}): open {rel['url']} and review deployments.")
    elif failed:
        print("Failed: " + ", ".join(failed))
        print(f"Rerun failed jobs: gh run rerun {rel['databaseId']} --failed")
    elif queued:
        print("Waiting for runners: " + ", ".join(queued))
        print("macOS runners often take 15+ minutes. Queued isn't failed.")
    elif rel["status"] == "completed" and rel["conclusion"] == "success":
        print("Published.")
    elif rel["status"] == "completed":
        print(f"Ended {rel['conclusion']} without publishing.")
        print(f"Rerun it: gh run rerun {rel['databaseId']}")
    else:
        print("Running; nothing needs you right now.")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("prepare").add_argument("version")
    tag_parser = sub.add_parser("tag")
    tag_parser.add_argument("version")
    tag_parser.add_argument("--move", action="store_true")
    sub.add_parser("status").add_argument("version", nargs="?")
    args = parser.parse_args()
    version = getattr(args, "version", None)
    if version:
        version = version.removeprefix("v")
        if not VERSION.match(version):
            fail(f"{version} isn't X.Y.Z")
    if args.command == "prepare":
        prepare(version)
    elif args.command == "tag":
        tag(version, args.move)
    else:
        status(version)


if __name__ == "__main__":
    main()
