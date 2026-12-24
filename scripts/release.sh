#!/usr/bin/env bash
# Deterministic multi-repo release preparation, verification, and tagging script for DTN Postmaster.
# Usage:
#   ./scripts/release.sh <version> [--dry-run] [--no-build] [--tag] [--force-tag]
#   ./scripts/release.sh --verify <version> [--check-tags]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

REPOS=(
  dtnpm-core
  dtnpm-cscl
  dtnpm-web-core
  dtnpm-cla-ltp-kiss
  dtnpm-cla-hqfbp-kiss
  dtnpm-cla-mercury-arq
  dtnpm-cla-cscl-bluetooth
  dtnpm-cla-aprs-kiss
  dtnpm-mod-chat
  dtnpm-mod-files
  dtnpm-mod-senml
  dtnpm-mod-rego-routing
  dtnpm-app-basket
  dtnpm-skills
  dtnpm-skills-dev
  template-dtnpm-app
  template-dtnpm-cla
  template-dtnpm-mod
  dtnpm
)

SEMVER_RE='^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$'

usage() {
  cat <<'EOF'
Usage:
  release.sh <version> [--dry-run] [--no-build] [--tag] [--force-tag]
  release.sh --verify <version> [--check-tags]

Arguments:
  <version>      SemVer version without leading 'v' (e.g. 0.3.0-rc.2 or 0.3.0).

Options:
  --dry-run      Print planned edits and checks without modifying files or tags.
  --no-build     Skip WebUI build and offline Cargo.lock refresh.
  --tag          Verify all 19 repos are clean and create annotated tag v<version>.
  --force-tag    Replace existing local tag v<version> (requires --tag).
  --verify       Verify manifests, lockfiles, and changelog match <version>.
  --check-tags   With --verify, also assert all 19 repos are clean and tagged v<version> at HEAD.
  -h, --help     Show this help message.
EOF
}

MODE="prepare"
DRY_RUN=false
NO_BUILD=false
DO_TAG=false
FORCE_TAG=false
CHECK_TAGS=false
VERSION=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --verify)
      MODE="verify"
      shift
      ;;
    --dry-run)
      DRY_RUN=true
      shift
      ;;
    --no-build)
      NO_BUILD=true
      shift
      ;;
    --tag)
      DO_TAG=true
      shift
      ;;
    --force-tag)
      FORCE_TAG=true
      shift
      ;;
    --check-tags)
      CHECK_TAGS=true
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      echo "Error: unknown option '$1'" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [[ -n "$VERSION" ]]; then
        echo "Error: unexpected extra argument '$1'" >&2
        usage >&2
        exit 2
      fi
      VERSION="$1"
      shift
      ;;
  esac
done

if [[ -z "$VERSION" ]]; then
  echo "Error: <version> is required" >&2
  usage >&2
  exit 2
fi

if ! [[ "$VERSION" =~ $SEMVER_RE ]]; then
  echo "Error: invalid SemVer '$VERSION' (expected e.g. 0.3.0-rc.2 without leading 'v')" >&2
  exit 2
fi

if [[ "$FORCE_TAG" == "true" && "$DO_TAG" != "true" ]]; then
  echo "Error: --force-tag requires --tag" >&2
  exit 2
fi

TAG_NAME="v$VERSION"

DTNPM_CARGO="$WORKSPACE_ROOT/dtnpm/Cargo.toml"
DTNPM_LOCK="$WORKSPACE_ROOT/dtnpm/Cargo.lock"
DTNPM_CHANGELOG="$WORKSPACE_ROOT/dtnpm/CHANGELOG.md"
WEB_CARGO="$WORKSPACE_ROOT/dtnpm-web-core/Cargo.toml"
WEB_LOCK="$WORKSPACE_ROOT/dtnpm-web-core/Cargo.lock"
WEB_PKG="$WORKSPACE_ROOT/dtnpm-web-core/ui/package.json"
WEB_UI_DIR="$WORKSPACE_ROOT/dtnpm-web-core/ui"

update_cargo_version() {
  local cargo_toml="$1"
  local target_version="$2"
  local dry_run="$3"
  python3 - "$cargo_toml" "$target_version" "$dry_run" <<'PY'
import pathlib, re, sys

path = pathlib.Path(sys.argv[1])
target = sys.argv[2]
dry_run = sys.argv[3] == "true"
text = path.read_text(encoding="utf-8")

pkg_match = re.search(r'(?ms)^\[package\]\s*\n(.*?)(?=^\[|\Z)', text)
if not pkg_match:
    raise SystemExit(f"Could not find [package] section in {path}")

section = pkg_match.group(1)
ver_match = re.search(r'(?m)^version\s*=\s*"([^"]+)"', section)
if not ver_match:
    raise SystemExit(f"Could not find version key in [package] of {path}")

current = ver_match.group(1)
if current == target:
    print(f"  [ok] {path}: already {target}")
    sys.exit(0)

new_section = (
    section[:ver_match.start(1)] + target + section[ver_match.end(1):]
)
new_text = text[:pkg_match.start(1)] + new_section + text[pkg_match.end(1):]
if dry_run:
    print(f"  [dry-run] {path}: {current} -> {target}")
else:
    path.write_text(new_text, encoding="utf-8")
    print(f"  [updated] {path}: {current} -> {target}")
PY
}

update_package_json_version() {
  local pkg_json="$1"
  local target_version="$2"
  local dry_run="$3"
  python3 - "$pkg_json" "$target_version" "$dry_run" <<'PY'
import json, pathlib, sys

path = pathlib.Path(sys.argv[1])
target = sys.argv[2]
dry_run = sys.argv[3] == "true"
raw = path.read_text(encoding="utf-8")
data = json.loads(raw)
current = data.get("version")
if current == target:
    print(f"  [ok] {path}: already {target}")
    sys.exit(0)

data["version"] = target
if dry_run:
    print(f"  [dry-run] {path}: {current} -> {target}")
else:
    trailing = "\n" if raw.endswith("\n") else ""
    path.write_text(json.dumps(data, indent=2) + trailing, encoding="utf-8")
    print(f"  [updated] {path}: {current} -> {target}")
PY
}

verify_versions() {
  python3 - "$VERSION" "$DTNPM_CARGO" "$WEB_CARGO" "$WEB_PKG" "$DTNPM_CHANGELOG" "$DTNPM_LOCK" "$WEB_LOCK" <<'PY'
import json, pathlib, re, sys

target, dtnpm_cargo, web_cargo, web_pkg, changelog, dtnpm_lock, web_lock = sys.argv[1:]
errors = []

def check_cargo_toml(path_str: str):
    p = pathlib.Path(path_str)
    text = p.read_text(encoding="utf-8")
    m = re.search(r'(?ms)^\[package\]\s*\n(.*?)(?=^\[|\Z)', text)
    vm = re.search(r'(?m)^version\s*=\s*"([^"]+)"', m.group(1)) if m else None
    got = vm.group(1) if vm else None
    if got != target:
        errors.append(f"{p}: expected version '{target}', found '{got}'")
    else:
        print(f"  [ok] {p} == {got}")

def check_lock_pkg(lock_str: str, pkg_name: str):
    p = pathlib.Path(lock_str)
    text = p.read_text(encoding="utf-8")
    pattern = rf'(?ms)^\[\[package\]\]\s*\nname = "{re.escape(pkg_name)}"\s*\nversion = "([^"]+)"'
    m = re.search(pattern, text)
    got = m.group(1) if m else None
    if got != target:
        errors.append(f"{p} ({pkg_name}): expected version '{target}', found '{got}'")
    else:
        print(f"  [ok] {p} ({pkg_name}) == {got}")

check_cargo_toml(dtnpm_cargo)
check_cargo_toml(web_cargo)

pkg_data = json.loads(pathlib.Path(web_pkg).read_text(encoding="utf-8"))
if pkg_data.get("version") != target:
    errors.append(f"{web_pkg}: expected version '{target}', found '{pkg_data.get('version')}'")
else:
    print(f"  [ok] {web_pkg} == {target}")

cl_text = pathlib.Path(changelog).read_text(encoding="utf-8")
if f"## [{target}]" not in cl_text:
    errors.append(f"{changelog}: missing '## [{target}]' heading")
else:
    print(f"  [ok] {changelog} contains '## [{target}]'")

check_lock_pkg(dtnpm_lock, "dtnpm")
check_lock_pkg(dtnpm_lock, "dtnpm-web-core")
check_lock_pkg(web_lock, "dtnpm-web-core")

if errors:
    print("Verification failed:", file=sys.stderr)
    for err in errors:
        print(f"  - {err}", file=sys.stderr)
    sys.exit(1)
PY
}

check_all_repos_clean_and_tagged() {
  local expect_tag="$1"
  local failed=0
  for repo in "${REPOS[@]}"; do
    local repo_dir="$WORKSPACE_ROOT/$repo"
    if [[ ! -d "$repo_dir/.git" ]]; then
      echo "  [err] missing git repository: $repo_dir" >&2
      failed=1
      continue
    fi
    if [[ -n "$(git -C "$repo_dir" status --porcelain)" ]]; then
      echo "  [err] repository is dirty: $repo" >&2
      failed=1
      continue
    fi
    if [[ "$expect_tag" == "true" ]]; then
      local head_sha tag_sha
      head_sha="$(git -C "$repo_dir" rev-parse HEAD)"
      if ! tag_sha="$(git -C "$repo_dir" rev-parse "$TAG_NAME^{commit}" 2>/dev/null)"; then
        echo "  [err] missing tag '$TAG_NAME' in $repo" >&2
        failed=1
        continue
      fi
      if [[ "$head_sha" != "$tag_sha" ]]; then
        echo "  [err] tag '$TAG_NAME' in $repo points to ${tag_sha:0:7}, expected HEAD ${head_sha:0:7}" >&2
        failed=1
        continue
      fi
      echo "  [ok] $repo (${head_sha:0:7}) == $TAG_NAME"
    fi
  done
  return "$failed"
}

if [[ "$MODE" == "verify" ]]; then
  echo "=== Verifying release $VERSION ==="
  verify_versions
  if [[ "$CHECK_TAGS" == "true" ]]; then
    echo "=== Verifying clean state and tags ($TAG_NAME) across ${#REPOS[@]} repos ==="
    check_all_repos_clean_and_tagged true
  fi
  echo "=== Release $VERSION verified ==="
  exit 0
fi

echo "=== Preparing release $VERSION (dry_run=$DRY_RUN) ==="
update_cargo_version "$DTNPM_CARGO" "$VERSION" "$DRY_RUN"
update_cargo_version "$WEB_CARGO" "$VERSION" "$DRY_RUN"
update_package_json_version "$WEB_PKG" "$VERSION" "$DRY_RUN"

if ! grep -qF "## [$VERSION]" "$DTNPM_CHANGELOG"; then
  echo "  [warn] $DTNPM_CHANGELOG does not contain '## [$VERSION]' yet"
else
  echo "  [ok] $DTNPM_CHANGELOG contains '## [$VERSION]'"
fi

if [[ "$NO_BUILD" == "true" ]]; then
  echo "=== Skipping WebUI build and Cargo.lock refresh (--no-build) ==="
elif [[ "$DRY_RUN" == "true" ]]; then
  echo "  [dry-run] would build WebUI in $WEB_UI_DIR"
  echo "  [dry-run] would run cargo check --offline on dtnpm-web-core, dtnpm-mod-rego-routing, dtnpm"
else
  echo "=== Building embedded Preact WebUI ==="
  if command -v pnpm >/dev/null 2>&1; then
    (cd "$WEB_UI_DIR" && pnpm build)
  else
    (cd "$WEB_UI_DIR" && npm run build)
  fi

  echo "=== Refreshing Cargo.lock files (offline) ==="
  cargo check --offline --manifest-path "$WEB_CARGO"
  cargo check --offline --manifest-path "$WORKSPACE_ROOT/dtnpm-mod-rego-routing/Cargo.toml"
  cargo check --offline --manifest-path "$DTNPM_CARGO"
fi

if [[ "$DO_TAG" == "true" ]]; then
  if [[ "$DRY_RUN" == "true" ]]; then
    echo "  [dry-run] would verify all ${#REPOS[@]} repos are clean and create tag $TAG_NAME"
    exit 0
  fi

  echo "=== Checking clean working trees across ${#REPOS[@]} repos ==="
  check_all_repos_clean_and_tagged false

  echo "=== Creating annotated tag $TAG_NAME across ${#REPOS[@]} repos ==="
  for repo in "${REPOS[@]}"; do
    local_dir="$WORKSPACE_ROOT/$repo"
    if [[ "$FORCE_TAG" == "true" ]]; then
      git -C "$local_dir" tag -fa "$TAG_NAME" -m "Release $TAG_NAME" >/dev/null
    else
      git -C "$local_dir" tag -a "$TAG_NAME" -m "Release $TAG_NAME"
    fi
    short_sha="$(git -C "$local_dir" rev-parse --short HEAD)"
    echo "  $repo | $short_sha | $TAG_NAME"
  done

  cat <<EOF

=== Next steps (manual push) ===
1. Push branches first and verify CI:
   git -C "$WORKSPACE_ROOT/dtnpm-web-core" push origin main
   git -C "$WORKSPACE_ROOT/dtnpm-mod-rego-routing" push origin main
   git -C "$WORKSPACE_ROOT/dtnpm" push origin main
2. Push tags on sibling repos:
   for d in dtnpm-core dtnpm-cscl dtnpm-web-core dtnpm-cla-ltp-kiss dtnpm-cla-hqfbp-kiss dtnpm-cla-mercury-arq dtnpm-cla-cscl-bluetooth dtnpm-cla-aprs-kiss dtnpm-mod-chat dtnpm-mod-files dtnpm-mod-senml dtnpm-mod-rego-routing dtnpm-app-basket dtnpm-skills dtnpm-skills-dev template-dtnpm-app template-dtnpm-cla template-dtnpm-mod; do
     git -C "$WORKSPACE_ROOT/\$d" push origin $TAG_NAME
   done
3. Push $TAG_NAME on dtnpm last to trigger release.yml:
   git -C "$WORKSPACE_ROOT/dtnpm" push origin $TAG_NAME
EOF
fi
