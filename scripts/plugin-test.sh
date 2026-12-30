#!/usr/bin/env bash
# Test how the sandbox plugin downloads, updates and starts amber, against a fake
# release server and a fake amber. Needs no network and no virtual machine.
set -uo pipefail

scripts="$(cd "$(dirname "$0")/.." && pwd)/integrations/claude-plugin/skills/amber-sandbox/scripts"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
fail=0
check() { if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1: want '$3', got '$2'"; fail=1; fi; }

export HOME="$tmp/home" SERVER="$tmp/server" PATH="$tmp/bin:$PATH"
unset XDG_CACHE_HOME XDG_RUNTIME_DIR AMBER_HOME AMBER_REPO AMBER_RELEASE
mkdir -p "$HOME" "$SERVER" "$tmp/bin"

# curl: the last path parts pick a file of the fake server; HEAD answers with the redirect.
cat > "$tmp/bin/curl" <<'C'
#!/bin/sh
echo "$*" >> "$SERVER/requests"
[ -e "$SERVER/offline" ] && exit 6
out=; url=
while [ $# -gt 0 ]; do case "$1" in -o) out=$2; shift;; https://*) url=$1;; esac; shift; done
case "$url" in
  */releases/latest) printf 'https://github.com/x/releases/tag/%s' "$(cat "$SERVER/latest")";;
  */releases/latest/download/*) cp "$SERVER/$(cat "$SERVER/latest")/${url##*/}" "$out";;
  *) rest=${url#*/download/}; cp "$SERVER/$rest" "$out";;
esac
C
chmod +x "$tmp/bin/curl"

sum() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }
release() { # release <tag>: publish a fake amber that reports its tag, and becomes the latest
  mkdir -p "$SERVER/$1" "$tmp/b/amber/assets"
  touch "$tmp/b/amber/assets/Image"
  cat > "$tmp/b/amber/amber" <<A
#!/bin/sh
echo "$1 \$1 \${XDG_RUNTIME_DIR:-shared}" >> "$SERVER/calls"
case "\$1" in
  template) mkdir -p "\$3"; touch "\$3/meta.json";;
  exec) echo "$1"; [ "\$4" = cat ] && exec cat; exit 0;;
esac
A
  chmod +x "$tmp/b/amber/amber"
  for a in macos linux; do tar -C "$tmp/b" -czf "$SERVER/$1/amber-$a-arm64.tar.gz" amber; done
  (cd "$SERVER/$1" && sum amber-*.tar.gz > SHA256SUMS)
  echo "$1" > "$SERVER/latest"
}
run() { "$scripts/amber-exec.sh" "${1:-true}" </dev/null 2>"$tmp/err"; }
a_day_later() { find "$HOME/.cache/amber" -name '*.latest' -exec touch -t 202001010000 {} +; }
requests() { wc -l < "$SERVER/requests" | tr -d ' '; }

release v1
check "the first run downloads the latest release" "$(run)" v1
n=$(requests)
release v2
check "the same day keeps the cached release" "$(run)" v1
check "the same day makes no request" "$(requests)" "$n"

a_day_later
check "a day later the new release is used" "$(run)" v2
check "each release has its own daemon" "$(grep -c 'shared$' "$SERVER/calls")" 0
check "the previous release stays for commands still running" "$(find "$HOME/.cache/amber" -name '*-v1' | wc -l | tr -d ' ')" 1

a_day_later
touch "$SERVER/offline"
check "offline keeps the cached release" "$(run)" v2
rm "$SERVER/offline"

release v3
echo tampered >> "$SERVER/v3/amber-macos-arm64.tar.gz"
echo tampered >> "$SERVER/v3/amber-linux-arm64.tar.gz"
a_day_later
check "a tampered update is not used" "$(run)" v2
check "a tampered update is reported" "$(grep -c 'checksum mismatch' "$tmp/err")" 1
check "a tampered update leaves nothing behind" "$(find "$HOME/.cache/amber" -name '*-v3' -o -name 'tmp.*' | wc -l | tr -d ' ')" 0

check "releases older than the previous one are removed" "$(find "$HOME/.cache/amber" -name '*-v1' | wc -l | tr -d ' ')" 0
check "their daemon is stopped" "$(grep -c '^v1 down' "$SERVER/calls")" 1
check "AMBER_RELEASE pins a release" "$(AMBER_RELEASE=v1 run)" v1

check "input reaches the command" "$(echo hi | "$scripts/amber-exec.sh" cat 2>/dev/null | tail -1)" hi
mkfifo "$tmp/idle"
exec 7<>"$tmp/idle"
"$scripts/amber-exec.sh" true <&7 >"$tmp/out" 2>/dev/null &
pid=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do kill -0 $pid 2>/dev/null || break; sleep 0.3; done
kill $pid 2>/dev/null
wait $pid 2>/dev/null
check "an idle input does not block" "$(cat "$tmp/out")" v2
exec 7>&-

rm -rf "$HOME/.cache"
touch "$SERVER/offline"
check "with nothing cached, a failed download is an error" "$(run || echo error)" error
exit $fail
