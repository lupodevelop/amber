#!/bin/sh
# Cargo runner for tests that start a VM on macOS: Hypervisor.framework only works
# in a binary signed with the entitlement.
set -eu
codesign -f --entitlements "$(dirname "$0")/../amber.entitlements" -s - "$1" 2>/dev/null
exec "$@"
