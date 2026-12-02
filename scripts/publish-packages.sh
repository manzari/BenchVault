#!/usr/bin/env bash
# Publish the current version's bundles to the Forgejo package registry of the
# `origin` host and link them to the repo. Auth comes from the fj CLI login.
#
#   .deb -> debian, .rpm -> rpm, .AppImage -> generic
#
# Usage: scripts/publish-packages.sh [--no-build | --link-only]
# Env:   FORGEJO_HOST/OWNER/REPO (default: from `origin`),
#        DEB_DISTRIBUTION (stable), DEB_COMPONENT (main), RPM_GROUP (stable)
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUNDLE_DIR="$REPO_ROOT/src-tauri/target/release/bundle"

BUILD=1
UPLOAD=1
case "${1:-}" in
  --no-build)  BUILD=0 ;;
  --link-only) BUILD=0; UPLOAD=0 ;;
esac

# ssh://git@host/owner/repo.git, git@host:owner/repo.git or https://host/owner/repo
remote="$(git -C "$REPO_ROOT" remote get-url origin 2>/dev/null || true)"
rest="${remote#*://}"; rest="${rest#*@}"
slug="${rest#*[:/]}"; slug="${slug%.git}"
HOST="${FORGEJO_HOST:-${rest%%[:/]*}}"
OWNER="${FORGEJO_OWNER:-${slug%%/*}}"
REPO="${FORGEJO_REPO:-${slug##*/}}"
[[ -n "$HOST" && -n "$OWNER" && -n "$REPO" && "$OWNER" != "$REPO" ]] \
  || { echo "!! Cannot derive host/owner/repo from '$remote'; set FORGEJO_HOST, FORGEJO_OWNER and FORGEJO_REPO" >&2; exit 1; }

FJ_KEYS="${XDG_DATA_HOME:-$HOME/.local/share}/forgejo-cli/keys.json"
fj -H "$HOST" user view >/dev/null 2>&1 \
  || { echo "!! fj is not logged in to $HOST; run: fj -H $HOST auth add-key" >&2; exit 1; }
TOKEN="$(node -e '
  const k = require(process.argv[1]).hosts?.[process.argv[2]];
  if (!k?.token) process.exit(1);
  console.log(k.token);' "$FJ_KEYS" "$HOST")" \
  || { echo "!! No fj token for $HOST in $FJ_KEYS" >&2; exit 1; }

DEB_DISTRIBUTION="${DEB_DISTRIBUTION:-stable}"
DEB_COMPONENT="${DEB_COMPONENT:-main}"
RPM_GROUP="${RPM_GROUP:-stable}"

VERSION="$(node -p "require('$REPO_ROOT/src-tauri/tauri.conf.json').version")"
PKG_VERSION="$(node -p "require('$REPO_ROOT/package.json').version")"
CARGO_VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$REPO_ROOT/src-tauri/Cargo.toml" | head -n1)"
if [[ "$VERSION" != "$PKG_VERSION" || "$VERSION" != "$CARGO_VERSION" ]]; then
  echo "!! Version mismatch: tauri.conf.json=$VERSION package.json=$PKG_VERSION Cargo.toml=$CARGO_VERSION" >&2
  exit 1
fi

echo ">> Publishing BenchVault $VERSION to https://$HOST/$OWNER/$REPO"

if [[ $BUILD -eq 1 ]]; then
  echo ">> Building bundles..."
  # Self-extract linuxdeploy instead of FUSE-mounting (fails on this host).
  ( cd "$REPO_ROOT" && APPIMAGE_EXTRACT_AND_RUN=1 npm run tauri build )
fi

# Curl auth via stdin config so the token never lands in the process list.
auth_config() { printf 'user = "%s:%s"\n' "$OWNER" "$TOKEN"; }

RESPONSE="$(mktemp)"
trap 'rm -f "$RESPONSE"' EXIT

# upload <file> <url>
upload() {
  local file="$1" url="$2" code
  echo ">> Uploading $(basename "$file")"
  code="$(auth_config | curl -sS -o "$RESPONSE" -w '%{http_code}' \
    --config - --upload-file "$file" "$url")"
  case "$code" in
    201|202) echo "   ok" ;;
    409)     echo "   already published — skipping" ;;
    *) echo "!! HTTP $code" >&2; sed -e 's/^/   /' "$RESPONSE" >&2; exit 1 ;;
  esac
}

# registry_name <type> — name the registry stored for this version (rpm appends a
# release to the version, so match on the prefix).
registry_name() {
  local type="$1"
  auth_config | curl -sS --config - "https://$HOST/api/v1/packages/$OWNER?type=$type" \
    | node -e '
      let s = ""; process.stdin.on("data", d => s += d).on("end", () => {
        const hit = JSON.parse(s).find(p => p.version.startsWith(process.argv[1]));
        if (!hit) { process.exit(1); }
        console.log(hit.name);
      });' "$VERSION"
}

linked_repo() {
  local type="$1" name="$2"
  auth_config | curl -sS --config - "https://$HOST/api/v1/packages/$OWNER?type=$type" \
    | node -e '
      let s = ""; process.stdin.on("data", d => s += d).on("end", () => {
        const hit = JSON.parse(s).find(p => p.name === process.argv[1]
          && p.version.startsWith(process.argv[2]));
        console.log(hit && hit.repository ? hit.repository.name : "");
      });' "$name" "$VERSION"
}

link() {
  local type="$1" name="$2" code current
  current="$(linked_repo "$type" "$name")"
  if [[ "${current,,}" == "${REPO,,}" ]]; then
    echo ">> $type/$name already linked to $OWNER/$current"
    return
  fi
  code="$(auth_config | curl -sS -o /dev/null -w '%{http_code}' --config - -X POST \
    "https://$HOST/api/v1/packages/$OWNER/$type/$name/-/link/$REPO")"
  case "$code" in
    201|204) echo ">> Linked $type/$name to $OWNER/$REPO" ;;
    *)       echo "!! Link $type/$name failed: HTTP $code" >&2; exit 1 ;;
  esac
}

# find_bundle <subdir> <glob>
find_bundle() {
  local hit
  hit="$(ls -t "$BUNDLE_DIR/$1"/$2 2>/dev/null | head -n1 || true)"
  [[ -n "$hit" ]] || { echo "!! No $2 found in $BUNDLE_DIR/$1 — run without --no-build" >&2; exit 1; }
  echo "$hit"
}

GENERIC_NAME="benchvault"

if [[ $UPLOAD -eq 1 ]]; then
  DEB="$(find_bundle deb "*_${VERSION}_*.deb")"
  RPM="$(find_bundle rpm "*-${VERSION}-*.rpm")"
  APPIMAGE="$(find_bundle appimage "*_${VERSION}_*.AppImage")"

  upload "$DEB" "https://$HOST/api/packages/$OWNER/debian/pool/$DEB_DISTRIBUTION/$DEB_COMPONENT/upload"
  upload "$RPM" "https://$HOST/api/packages/$OWNER/rpm/$RPM_GROUP/upload"
  upload "$APPIMAGE" "https://$HOST/api/packages/$OWNER/generic/$GENERIC_NAME/$VERSION/$(basename "$APPIMAGE")"
fi

# The deb/rpm names are set by the package metadata — ask the registry rather
# than guessing them from the file names.
link debian "$(registry_name debian)"
link rpm "$(registry_name rpm)"
link generic "$GENERIC_NAME"

echo ">> Done. Packages: https://$HOST/$OWNER/-/packages"
