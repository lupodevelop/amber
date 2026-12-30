# amber-sandbox: plugin for Claude Code, Codex and Gemini CLI

Give an AI coding assistant a real, disposable **arm64 Linux microVM** to run
untrusted or destructive code in, instead of running it on your machine. Backed
by [amber](../../README.md): boots in tens of milliseconds, the guest cannot reach
the host filesystem or processes, and the network is off by default.

## What's in it

- **`amber-sandbox` skill**: the assistant reaches for this on its own when it is
  about to run risky or untrusted code. It runs the command in a throwaway microVM and
  reads back clean stdout, stderr, and exit code.
- **`amber-install` skill**: requirements and troubleshooting (setup is automatic).
- **`/amber-sandbox:run <command>`** (Claude Code): run a command in the sandbox on
  demand.
- **`amber-exec.sh`**, in `skills/amber-sandbox/scripts`: the helper both use, usable standalone. It downloads
  a prebuilt amber on first use (`amber-fetch.sh`).
- **`amber-sandbox-repo.sh <dir> '<cmd>'`**: copy a directory into the
  sandbox and run a command (build or test) against the copy; the host is untouched.

## Install

**Claude Code**

```text
/plugin marketplace add lupodevelop/amber
/plugin install amber-sandbox@amber
```

**Codex**

```sh
codex plugin marketplace add lupodevelop/amber
codex plugin add amber-sandbox@amber
```

**Gemini CLI**

```sh
gemini skills install https://github.com/lupodevelop/amber.git \
  --path integrations/claude-plugin/skills
```

Codex and Gemini may run commands in a sandbox of their own, where a virtual machine
cannot start. Approve the helper when they ask to run it outside.

No build needed: the first sandbox run downloads a prebuilt amber (binary, resin
kernel, agent, userland) for this platform into `~/.cache/amber/`, and later runs keep
it up to date. Set `AMBER_RELEASE` to a tag to stay on one release. You need an
**arm64 host** (Apple Silicon, or arm64 Linux with `/dev/kvm`). To use your own
source build instead, set `AMBER_HOME` to a checkout; see the `amber-install`
skill.

### Coming from version 0.1.0

That version was added to Claude Code from a checkout, as `./integrations`, and never
updates amber. Replace it once; from then on amber stays up to date:

```text
/plugin marketplace remove amber
/plugin marketplace add lupodevelop/amber
/plugin install amber-sandbox@amber
```

It also left amber in `~/.cache/amber/macos-arm64` (`linux-arm64` on Linux), which can
be deleted.

### Development

From a checkout: `claude --plugin-dir integrations/claude-plugin`.

## Use

Ask the assistant to run something risky and it routes it through the sandbox, or call it
directly:

```text
/amber-sandbox:run rm -rf / --no-preserve-root ; echo "survived: $?"
```

```bash
AMBER_SANDBOX_IMAGE=python:3-alpine \
  integrations/claude-plugin/skills/amber-sandbox/scripts/amber-exec.sh 'python3 -c "print(6*7)"'
```

| Env var | Default | Meaning |
|---|---|---|
| `AMBER_SANDBOX_IMAGE` | `alpine:3` | OCI image for the guest userland |
| `AMBER_SANDBOX_NET` | `0` | `1` to allow guest networking |
| `AMBER_SANDBOX_MEM` | ~512 MiB | guest RAM, e.g. `2GiB` for a heavier build |
| `AMBER_HOME` | derived | amber checkout, if not auto-detected |

Each call is a fresh VM; no state persists between runs.

## Requirements

- An **arm64 host**: macOS (Apple Silicon, Hypervisor.framework) or Linux arm64
  with `/dev/kvm` (user in the `kvm` group). x86 is not supported.
- **`mksquashfs`**: `brew install squashfs`, or `squashfs-tools` on Linux.

Nothing else: the first run downloads a prebuilt, ready-to-run amber bundle. To
build from source instead (needs Docker for the kernel and agent, and `make` on
macOS to codesign), see the `amber-install` skill.
