#!/usr/bin/env bash
# Test `amber update` against a fake release server: a real daemon is stopped, replaced
# and started again. Needs no network and no virtual machine.
#
#   update-test.sh [amber]        # default target/debug/amber
set -uo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
real="$(cd "$(dirname "${1:-$root/target/debug/amber}")" && pwd)/amber"
tmp="$(cd "$(mktemp -d)" && pwd -P)"
# Short, because a socket path has a small limit.
run="$(mktemp -d /tmp/amber-up.XXXXXX)"
fail=0
check() { if [ "$2" = "$3" ]; then echo "PASS $1"; else echo "FAIL $1: want '$3', got '$2'"; fail=1; fi; }

export HOME="$tmp/home" XDG_RUNTIME_DIR="$run" SERVER="$tmp/server" PATH="$tmp/bin:$PATH" REAL="$real"
unset XDG_CACHE_HOME AMBER_CACHE AMBER_HOME AMBER_REPO AMBER_RELEASE PREFIX
trap '"$real" down >/dev/null 2>&1; rm -rf "$tmp" "$run"' EXIT
mkdir -p "$HOME" "$SERVER" "$tmp/bin" "$tmp/fleet" "$tmp/elsewhere"
printf '[fleet]\nram_budget = "3GiB"\n' > "$tmp/fleet/amber.toml"

# curl: the last path parts pick a file of the fake server; HEAD answers with the redirect.
cat > "$tmp/bin/curl" <<'C'
#!/bin/sh
echo "$*" >> "$SERVER/requests"
[ -e "$SERVER/offline" ] && exit 6
out=; url=
while [ $# -gt 0 ]; do case "$1" in -o) out=$2; shift;; https://*) url=$1;; esac; shift; done
case "$url" in
  */releases/latest) printf 'https://github.com/x/releases/tag/%s' "$(cat "$SERVER/latest")";;
  *) cp "$SERVER/${url#*/download/}" "$out";;
esac
C
# mksquashfs: never ends, so a machine started from a local image stays there.
printf '#!/bin/sh\nexec sleep 100\n' > "$tmp/bin/mksquashfs"
chmod +x "$tmp/bin/curl" "$tmp/bin/mksquashfs"

sum() { if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }
release() { # release <tag> [command that fails]: publish an amber that reports <tag>
  rm -rf "$tmp/b"; mkdir -p "$SERVER/$1" "$tmp/b/amber/assets"
  cp "$root/scripts/install.sh" "$tmp/b/amber/"
  cat > "$tmp/b/amber/amber" <<A
#!/bin/sh
[ "\$1" = "${2:-}" ] && exit 1
[ "\$1" = --version ] && { echo "amber ${1#v}"; exit 0; }
[ "\$1" = up ] && env > "$tmp/up-env"
exec "\$REAL" "\$@"
A
  chmod +x "$tmp/b/amber/amber"
  for a in macos linux; do tar -C "$tmp/b" -czf "$SERVER/$1/amber-$a-arm64.tar.gz" amber; done
  (cd "$SERVER/$1" && sum amber-*.tar.gz > SHA256SUMS)
  echo "$1" > "$SERVER/latest"
}
prefix="$tmp/pre fix"
amber="$prefix/bin/amber"
installed() { # put the real binary in place, with its daemon started from $tmp/fleet
  "$real" down >/dev/null 2>&1
  rm -rf "$prefix"; mkdir -p "$prefix/lib/amber" "$prefix/bin"
  cp "$real" "$root/scripts/install.sh" "$prefix/lib/amber/"
  ln -s "$prefix/lib/amber/amber" "$amber"
  [ "${1:-}" = stopped ] || (cd "$tmp/fleet" && FROM_UP=kept "$amber" up >/dev/null)
}
update() { (cd "$tmp/elsewhere" && AMBER_MEM=1 "$amber" update "$@") >"$tmp/out" 2>&1 </dev/null; echo $?; }
version() { "$amber" --version; }
said() { grep -c "$1" "$tmp/out"; }
budget() { "$real" budget 2>/dev/null | grep -c 3072; }
leftovers() { find "$prefix" -name '*update*' | wc -l | tr -d ' '; }

now="$("$real" --version)"
installed
check "the daemon reads its budget where it was started" "$(budget)" 1

echo "v${now#amber }" > "$SERVER/latest"
check "the latest release is left alone" "$(update)" 0
check "without a download" "$(grep -c /download/ "$SERVER/requests")" 0

touch "$SERVER/offline"
check "offline, it fails" "$(update)" 1
check "offline, the daemon keeps running" "$(budget)" 1
rm "$SERVER/offline"

release v9.0.0
for a in macos linux; do echo tampered >> "$SERVER/v9.0.0/amber-$a-arm64.tar.gz"; done
check "a tampered release is refused" "$(update)" 1
check "a tampered release is reported" "$(said 'checksum mismatch')" 1
check "a tampered release changes nothing" "$(version) $(budget) $(leftovers)" "$now 1 0"

release v9.0.1 --version
check "a release that does not run is refused" "$(update)" 1
check "a release that does not run changes nothing" "$(version) $(budget) $(leftovers)" "$now 1 0"

release v9.0.2 up
check "a daemon that does not start is an error" "$(update)" 1
check "the version before is back, with its daemon" "$(version) $(budget) $(leftovers)" "$now 1 0"

release v9.1.0
check "a new release is installed" "$(update)" 0
check "and runs" "$(version)" "amber 9.1.0"
check "the daemon keeps its directory" "$(budget)" 1
check "the daemon keeps its environment" "$(grep -c '^FROM_UP=kept' "$tmp/up-env")" 1
check "the daemon takes nothing from the caller's" "$(grep -c '^AMBER_MEM=' "$tmp/up-env")" 0
check "nothing is left behind" "$(leftovers)" 0

installed stopped
check "with no daemon, it installs" "$(update) $(version)" "0 amber 9.1.0"
check "with no daemon, it starts none" "$("$real" ps >/dev/null 2>&1; echo $?)" 1

installed stopped
rm "$prefix/lib/amber/install.sh"
check "a build from source is left alone" "$(update) $(version)" "1 $now"

# A small image whose machine never gets past packing its root filesystem.
mkdir -p "$tmp/i/root"; echo hi > "$tmp/i/root/f"
tar -C "$tmp/i/root" -cf "$tmp/i/layer.tar" f
echo "{\"config\":{},\"rootfs\":{\"diff_ids\":[\"sha256:$(sum "$tmp/i/layer.tar" | cut -d' ' -f1)\"]}}" > "$tmp/i/config.json"
echo '[{"Config":"config.json","Layers":["layer.tar"]}]' > "$tmp/i/manifest.json"
tar -C "$tmp/i" -cf "$tmp/image.tar" manifest.json config.json layer.tar
installed
id="$("$amber" run -d "$tmp/image.tar" -- true)"
check "a running machine stops the update" "$(update) $(version)" "1 $now"
check "and is named" "$(said "$id")" 1
check "and is still there" "$("$real" ps | grep -c "$id")" 1
check "--force goes on" "$(update --force) $(version)" "0 amber 9.1.0"
check "--force ends the machine" "$("$real" ps | grep -c "$id")" 0
exit $fail
