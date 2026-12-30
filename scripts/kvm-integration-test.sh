#!/usr/bin/env bash
# Run the integration suite on the KVM backend without KVM hardware: a stock Debian
# boots under QEMU with EL2 emulated, and amber runs in it from the release bundle.
#
#   kvm-integration-test.sh [bundle]      # default dist/amber-linux-arm64.tar.gz
#
# Needs qemu-system-aarch64 with its UEFI firmware, and curl. DEBIAN_IMAGE is the
# path or the URL of the disk image; it is not modified.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BUNDLE="${1:-$ROOT/dist/amber-linux-arm64.tar.gz}"
DEBIAN_IMAGE="${DEBIAN_IMAGE:-https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-nocloud-arm64-20261217-2695.qcow2}"
WORK="$(mktemp -d)"
qemu=
trap '[ -z "$qemu" ] || kill "$qemu" 2>/dev/null || true; rm -rf "$WORK"' EXIT

[ -f "$BUNDLE" ] || { echo "no bundle at $BUNDLE (scripts/package-release.sh linux)"; exit 1; }
for f in /usr/share/AAVMF/AAVMF_CODE.fd /opt/homebrew/share/qemu/edk2-aarch64-code.fd; do
  [ -f "$f" ] && UEFI="$f"
done
[ -n "${UEFI:-}" ] || { echo "no UEFI firmware for arm64 (qemu-efi-aarch64)"; exit 1; }

if [ ! -f "$DEBIAN_IMAGE" ]; then
  curl -fsSL --retry 3 -o "$WORK/debian.qcow2" "$DEBIAN_IMAGE"
  want="$(curl -fsSL --retry 3 "${DEBIAN_IMAGE%/*}/SHA512SUMS" | awk -v f="${DEBIAN_IMAGE##*/}" '$2 == f { print $1 }')"
  got="$( (sha512sum "$WORK/debian.qcow2" 2>/dev/null || shasum -a 512 "$WORK/debian.qcow2") | cut -d' ' -f1)"
  [ -n "$want" ] && [ "$want" = "$got" ] || { echo "the Debian image does not match its checksum"; exit 1; }
  DEBIAN_IMAGE="$WORK/debian.qcow2"
fi

# The guest finds these on its second disk.
mkdir "$WORK/in"
cp "$BUNDLE" "$WORK/in/bundle.tar.gz"
cp "$ROOT/scripts/integration-test.sh" "$WORK/in/"
cat > "$WORK/in/run.sh" <<'RUN'
export HOME=/root XDG_RUNTIME_DIR=/run/amber-test
mkdir -m 700 "$XDG_RUNTIME_DIR"
apt-get -qq update && apt-get -qq install -y squashfs-tools >/dev/null
tar xf /in/bundle.tar.gz -C /root && cd /root/amber && mkdir -p target/release && ln -s ../../amber target/release/amber
bash /in/integration-test.sh
echo "integration-rc=$?"
RUN
COPYFILE_DISABLE=1 tar cf "$WORK/in.tar" -C "$WORK/in" .

# In place of a login prompt, the console runs the suite and powers off.
# The first-boot questions would wait for a key.
drop=io.systemd.credential.binary:systemd.unit-dropin
skip="$(printf '[Unit]\nConditionPathExists=!/\n' | base64)"
unit="$(base64 <<'UNIT' | tr -d '\n'
[Unit]
Wants=network-online.target
After=network-online.target
[Service]
ExecStart=
ExecStart=/bin/bash -c 'mkdir -p /in && tar xf /dev/vdb -C /in && bash /in/run.sh; systemctl poweroff'
StandardOutput=tty
StandardError=tty
UNIT
)"

echo "==> booting Debian (QEMU TCG, EL2-emulated; slow)"
log="$WORK/console.log"
truncate -s 64M "$WORK/vars.fd"
qemu-system-aarch64 -M virt,virtualization=on,gic-version=3 -cpu neoverse-n1 -accel tcg,thread=multi -smp 4 -m 4G \
  -drive if=pflash,format=raw,readonly=on,file="$UEFI" -drive if=pflash,format=raw,file="$WORK/vars.fd" \
  -drive if=virtio,format=qcow2,snapshot=on,file="$DEBIAN_IMAGE" -drive if=virtio,format=raw,readonly=on,file="$WORK/in.tar" \
  -netdev user,id=n -device virtio-net-pci,netdev=n \
  -smbios "type=11,value=$drop.serial-getty@ttyAMA0.service=$unit" \
  -smbios "type=11,value=$drop.systemd-firstboot.service=$skip" \
  -display none -monitor none -serial "file:$log" -no-reboot &
qemu=$!
for _ in $(seq 1 "${TIMEOUT:-1800}"); do
  grep -qa 'integration-rc=' "$log" 2>/dev/null && break
  kill -0 "$qemu" 2>/dev/null || break
  sleep 1
done

grep -aE '^== |PASS|FAIL' "$log" || true
grep -qa 'integration-rc=0' "$log" || { echo "--- console (last 60 lines)"; tail -60 "$log"; exit 1; }
