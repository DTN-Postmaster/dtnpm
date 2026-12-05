#!/usr/bin/env bash
# Recursively parse Cargo.toml `path` dependencies and clone/checkout all required
# repositories for recompiling dtnpm (excluding dtnpm itself).
#
# Usage:
#   ./scripts/fetch-deps.sh [--tag <tag>] [--ssh | --https] [--update] [--dry-run]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DTNPM_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

usage() {
  cat <<'EOF'
Usage:
  fetch-deps.sh [--tag <tag>] [--ssh | --https] [--update] [--dry-run]

Options:
  --tag <tag>   Checkout the given Git tag on all dependency repositories.
                Fails if the tag is missing on any dtn-postmaster/* repository;
                on external repositories (hardy, hqfbp-rs), falls back to their
                configured branch with a warning if the tag does not exist.
  --ssh         Clone using SSH URLs (git@github.com:<org>/<repo>.git).
  --https       Clone using HTTPS URLs (default).
  --update      For already-cloned clean repos without --tag, run git pull --ff-only.
  --dry-run     Print discovered dependencies and planned git actions without modifying disk.
  -h, --help    Show this help message.

Note: dtnpm itself is never modified by this script.
EOF
}

TAG=""
PROTO="https"
UPDATE=false
DRY_RUN=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --tag)
      if [[ $# -lt 2 ]]; then
        echo "Error: --tag requires a value" >&2
        exit 2
      fi
      TAG="$2"
      shift 2
      ;;
    --ssh)
      PROTO="ssh"
      shift
      ;;
    --https)
      PROTO="https"
      shift
      ;;
    --update)
      UPDATE=true
      shift
      ;;
    --dry-run)
      DRY_RUN=true
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "Error: unknown option '$1'" >&2
      usage >&2
      exit 2
      ;;
  esac
done

python3 - "$DTNPM_DIR" "$TAG" "$PROTO" "$UPDATE" "$DRY_RUN" <<'PY'
import os
import pathlib
import subprocess
import sys
import tomllib
from collections import deque
from dataclasses import dataclass

dtnpm_dir = pathlib.Path(sys.argv[1]).resolve()
tag = sys.argv[2]
proto = sys.argv[3]
update = sys.argv[4] == "true"
dry_run = sys.argv[5] == "true"

dtnpm_parent = dtnpm_dir.parent
grandparent = dtnpm_parent.parent

EXTERNAL_REPOS = {
    "hardy": ("loic-fejoz", "main-dtnpm"),
    "hqfbp-rs": ("loic-fejoz", "feat/remove-max-payload-size"),
}


@dataclass(frozen=True)
class RepoSpec:
    name: str
    root: pathlib.Path
    org: str
    default_branch: str
    strict_tag: bool

    def url(self) -> str:
        if proto == "ssh":
            return f"git@github.com:{self.org}/{self.name}.git"
        return f"https://github.com/{self.org}/{self.name}.git"


def map_dep_to_repo(dep_dir: pathlib.Path) -> RepoSpec | None:
    if dep_dir == dtnpm_dir or dtnpm_dir in dep_dir.parents:
        return None

    try:
        rel_parent = dep_dir.relative_to(dtnpm_parent)
        repo_name = rel_parent.parts[0]
        if repo_name == dtnpm_dir.name:
            return None
        return RepoSpec(
            name=repo_name,
            root=dtnpm_parent / repo_name,
            org="DTN-Postmaster",
            default_branch="main",
            strict_tag=True,
        )
    except ValueError:
        pass

    try:
        rel_grand = dep_dir.relative_to(grandparent)
        repo_name = rel_grand.parts[0]
        if repo_name in EXTERNAL_REPOS:
            org, branch = EXTERNAL_REPOS[repo_name]
            return RepoSpec(
                name=repo_name,
                root=grandparent / repo_name,
                org=org,
                default_branch=branch,
                strict_tag=False,
            )
    except ValueError:
        pass

    raise SystemExit(
        f"Error: path dependency '{dep_dir}' is outside '{dtnpm_parent}' and known external repos"
    )


def extract_path_deps(manifest: pathlib.Path) -> list[pathlib.Path]:
    data = tomllib.loads(manifest.read_text(encoding="utf-8"))
    dep_tables: list[dict] = []
    for key in ("dependencies", "dev-dependencies", "build-dependencies"):
        if isinstance(data.get(key), dict):
            dep_tables.append(data[key])
    for target_cfg in data.get("target", {}).values():
        if isinstance(target_cfg, dict):
            for key in ("dependencies", "dev-dependencies", "build-dependencies"):
                if isinstance(target_cfg.get(key), dict):
                    dep_tables.append(target_cfg[key])
    for patch_tbl in data.get("patch", {}).values():
        if isinstance(patch_tbl, dict):
            dep_tables.append(patch_tbl)

    paths: list[pathlib.Path] = []
    for tbl in dep_tables:
        for spec in tbl.values():
            if isinstance(spec, dict) and isinstance(spec.get("path"), str):
                resolved = (manifest.parent / spec["path"]).resolve()
                paths.append(resolved)
    return paths


def run_git(repo_root: pathlib.Path | None, args: list[str], check: bool = True) -> subprocess.CompletedProcess[str]:
    cmd = ["git"]
    if repo_root is not None:
        cmd.extend(["-C", str(repo_root)])
    cmd.extend(args)
    return subprocess.run(cmd, text=True, capture_output=True, check=check)


def ensure_repo(repo: RepoSpec) -> str:
    if repo.root.exists() and not (repo.root / ".git").exists():
        raise SystemExit(f"Error: '{repo.root}' exists and is not a git repository")

    if not repo.root.exists():
        if dry_run:
            action = f"clone {repo.url()} (branch {repo.default_branch})"
            if tag:
                action += f", then checkout tag '{tag}'"
                if not repo.strict_tag:
                    action += f" (or fallback '{repo.default_branch}')"
            print(f"  [dry-run] {repo.name}: {action} -> {repo.root}")
            return f"dry-run ({tag or repo.default_branch})"

        print(f"  [clone] {repo.name} <- {repo.url()} ({repo.default_branch})")
        res = run_git(
            None,
            ["clone", "--branch", repo.default_branch, repo.url(), str(repo.root)],
            check=False,
        )
        if res.returncode != 0:
            raise SystemExit(f"Error cloning {repo.name}: {res.stderr.strip()}")
    else:
        dirty = run_git(repo.root, ["status", "--porcelain"]).stdout.strip()
        if dirty:
            if tag:
                raise SystemExit(
                    f"Error: '{repo.name}' ({repo.root}) has local modifications; cannot checkout tag '{tag}'"
                )
            print(f"  [warn] {repo.name}: local modifications present; skipping git update")
            return "dirty (skipped)"

        if dry_run:
            action = "fetch --tags origin"
            if tag:
                action += f", checkout tag '{tag}'"
                if not repo.strict_tag:
                    action += f" (or fallback '{repo.default_branch}')"
            elif update:
                action += ", pull --ff-only"
            print(f"  [dry-run] {repo.name}: {action} ({repo.root})")
            return f"dry-run ({tag or 'existing'})"

        run_git(repo.root, ["fetch", "--tags", "origin"])

    if not tag:
        if update:
            res = run_git(repo.root, ["pull", "--ff-only"], check=False)
            if res.returncode != 0:
                print(f"  [warn] {repo.name}: pull --ff-only skipped ({res.stderr.strip()})")
        head = run_git(repo.root, ["rev-parse", "--short", "HEAD"]).stdout.strip()
        return f"branch ({head})"

    has_tag = run_git(repo.root, ["rev-parse", "-q", "--verify", f"refs/tags/{tag}"], check=False)
    if has_tag.returncode == 0:
        run_git(repo.root, ["checkout", "--detach", f"refs/tags/{tag}"])
        head = run_git(repo.root, ["rev-parse", "--short", "HEAD"]).stdout.strip()
        print(f"  [tag] {repo.name} -> {tag} ({head})")
        return f"tag {tag} ({head})"

    if repo.strict_tag:
        raise SystemExit(f"Error: required tag '{tag}' not found in repository '{repo.name}'")

    print(
        f"  [warn] {repo.name}: tag '{tag}' not found; falling back to branch '{repo.default_branch}'"
    )
    run_git(repo.root, ["checkout", repo.default_branch])
    head = run_git(repo.root, ["rev-parse", "--short", "HEAD"]).stdout.strip()
    return f"fallback {repo.default_branch} ({head})"


print(f"=== Resolving Cargo.toml path dependencies from {dtnpm_dir / 'Cargo.toml'} ===")

scanned_manifests: set[pathlib.Path] = set()
manifest_queue: deque[pathlib.Path] = deque([dtnpm_dir / "Cargo.toml"])
repos_seen: dict[pathlib.Path, RepoSpec] = {}
repo_status: dict[str, str] = {}

while manifest_queue:
    manifest = manifest_queue.popleft()
    if manifest in scanned_manifests or not manifest.is_file():
        continue
    scanned_manifests.add(manifest)

    for dep_dir in extract_path_deps(manifest):
        repo = map_dep_to_repo(dep_dir)
        if repo is not None and repo.root not in repos_seen:
            repos_seen[repo.root] = repo
            repo_status[repo.name] = ensure_repo(repo)
            root_manifest = repo.root / "Cargo.toml"
            if root_manifest.is_file():
                manifest_queue.append(root_manifest)

        dep_manifest = dep_dir / "Cargo.toml"
        if dep_manifest.is_file() and dep_manifest not in scanned_manifests:
            manifest_queue.append(dep_manifest)

print("\n=== Dependency repository summary ===")
for name in sorted(repo_status):
    print(f"  - {name}: {repo_status[name]}")
PY
