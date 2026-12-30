#!/usr/bin/env bash
# Print the directory of a prebuilt amber (binary, resin kernel, agent, userland)
# for this platform, downloading it from the GitHub releases when needed. Looks for
# a newer release at most once a day, and keeps the cached one if that fails.
#
# Env: AMBER_REPO (default lupodevelop/amber), AMBER_RELEASE (default latest; a tag
# such as v0.3.1 pins that release and turns updates off).
set -euo pipefail

releases="https://github.com/${AMBER_REPO:-lupodevelop/amber}/releases"
case "$(uname -s)" in Darwin) os=macos;; Linux) os=linux;; *) echo "unsupported OS" >&2; exit 1;; esac
case "$(uname -m)" in arm64|aarch64) arch=arm64;; *) echo "amber needs an arm64 host" >&2; exit 1;; esac

asset="amber-${os}-${arch}.tar.gz"
cache="${XDG_CACHE_HOME:-$HOME/.cache}/amber"
bundle="$cache/${os}-${arch}"   # each release is in $bundle-<tag>
mkdir -p "$cache"

ready() { [ -n "$1" ] && [ -x "$bundle-$1/amber" ] && [ -e "$bundle-$1/assets/Image" ]; }

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

tmp=""
trap '[ -z "$tmp" ] || rm -rf "$tmp"' EXIT
download() {
  case "$1" in ''|.*|*[!A-Za-z0-9._-]*) echo "amber: no release found at $releases" >&2; return 1;; esac
  echo "amber: downloading $asset $1..." >&2
  tmp="$(mktemp -d "$cache/tmp.XXXXXX")" || return 1
  curl -fSL --retry 3 "$releases/download/$1/$asset" -o "$tmp/$asset" >&2 || return 1
  curl -fSL --retry 3 "$releases/download/$1/SHA256SUMS" -o "$tmp/SHA256SUMS" >&2 || return 1
  local want got
  want="$(grep " $asset\$" "$tmp/SHA256SUMS" | cut -d' ' -f1)" || true
  [ -n "$want" ] || { echo "amber: $asset not listed in SHA256SUMS" >&2; return 1; }
  got="$(sha256 "$tmp/$asset")"
  [ "$got" = "$want" ] || { echo "amber: checksum mismatch (want $want, got $got)" >&2; return 1; }
  tar -C "$tmp" -xzf "$tmp/$asset" || return 1
  [ -x "$tmp/amber/amber" ] || { echo "amber: bad bundle: no amber binary" >&2; return 1; }
  # macOS: clear the download quarantine so HVF runs the ad-hoc-signed binary.
  [ "$os" != macos ] || xattr -dr com.apple.quarantine "$tmp/amber" 2>/dev/null || true
  # Another run may have put the same release there in the meantime.
  mv "$tmp/amber" "$bundle-$1" 2>/dev/null || ready "$1"
}

tag="${AMBER_RELEASE:-latest}"
if [ "$tag" != latest ]; then
  ready "$tag" || download "$tag"
  echo "$bundle-$tag"
  exit 0
fi

# This file holds the tag in use; its age says when a newer one was last looked for.
latest="$bundle.latest"
current="$(cat "$latest" 2>/dev/null || true)"
if ready "$current"; then
  if [ -n "$(find "$latest" -mtime -1)" ]; then echo "$bundle-$current"; exit 0; fi
  touch "$latest"
fi

tag="$(curl -fsSI --max-time 10 -o /dev/null -w '%{redirect_url}' "$releases/latest")" || true
tag="${tag##*/}"
if ! ready "$tag" && ! download "$tag"; then
  ready "$current" || exit 1
  echo "amber: could not update, still using $current" >&2
  tag="$current"
fi
echo "$tag" > "$latest"

# The release used until now stays another day: a command may still be running in it.
for old in "$bundle"-*; do
  case "$old" in "$bundle-$tag"|"$bundle-$current") continue;; esac
  XDG_RUNTIME_DIR="$old/run" "$old/amber" down >/dev/null 2>&1 </dev/null || true
  rm -rf "$old"
done
echo "$bundle-$tag"
