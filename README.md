# amber

<!-- markdownlint-disable MD033 -->
<p>
  <a href="https://github.com/lupodevelop/amber/releases"><img src="https://img.shields.io/github/v/release/lupodevelop/amber.svg" alt="Latest release"></a>
  <a href="https://github.com/lupodevelop/amber/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/lupodevelop/amber/ci.yml?branch=main" alt="CI on main"></a>
  <img src="https://img.shields.io/badge/MSRV-1.101-orange.svg" alt="Minimum Rust version 1.101">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache--2.0-blue.svg" alt="Apache-2.0"></a>
</p>
<!-- markdownlint-enable MD033 -->

amber runs a command in its own Linux virtual machine and throws the machine
away afterwards. Use it for code you do not trust, such as scripts written by an
AI agent, or for a clean environment on every run.

It boots any arm64 container image on Apple Silicon or arm64 Linux. A template
keeps a booted machine on disk, and each command then gets a fresh copy of it in
about 30 ms on an M1 Pro. See the [benchmarks](benchmarks/README.md) for how
that is measured.

## Install

You need an arm64 machine and `mksquashfs`, which amber uses to pack images.

| Platform | Requirements |
| --- | --- |
| macOS 15 or later on Apple Silicon | `brew install squashfs` |
| Linux on ARM64 | `squashfs-tools`, and access to `/dev/kvm` |

```sh
curl -fsSL https://raw.githubusercontent.com/lupodevelop/amber/main/scripts/install.sh | sh
```

The script installs the latest release in `~/.local`. Set `PREFIX` to choose
another directory. To build it yourself, see [Building](docs/building.md).

> [!NOTE]
> These pages follow the `main` branch. The [changelog](CHANGELOG.md) lists what
> is not in a release yet.

## Quickstart

Run a command in a new machine. The first run downloads the image.

```sh
amber run alpine:3 -- echo hello
```

To run many commands, start the daemon and build a template once. Each `exec`
starts from the same clean state and returns the command's exit code.

```sh
amber up
amber template alpine:3 ./box
amber exec ./box -- 'echo $((6*7))'
amber down
```

The expected result is `42`. The network is on by default; build the template
with `AMBER_NET=none` to leave it out.

To test a directory without exposing it, send a copy through standard input:

```sh
tar -C ./project -cf - . | amber exec ./box -- 'tar -xf - && ls'
```

## Documentation

- [Command reference](docs/reference.md) for commands, options and environment variables.
- [Configuration](docs/configuration.md) for named templates and the memory budget in `amber.toml`.
- [Snapshots and exec](docs/snapshot-and-exec.md) for templates, forks and copying files in.
- [Networking](docs/networking.md) for port forwarding and what a guest can reach.
- [Dashboard](docs/dashboard.md) for `amber-tui`, the live view of running machines.
- [Architecture](docs/architecture.md) for how the pieces fit together.
- [AI agents](integrations/agents/README.md) and the
  [Claude Code plugin](integrations/claude-plugin/README.md) for sandboxing an assistant's commands.

## Limits

- Only arm64 hosts and arm64 images are supported.
- The Linux backend has been tested under emulation only: boot, snapshot,
  several CPUs and pause. Networking and `exec` are not tested there yet.
- `amber run` does not return the command's exit code. `amber exec` does.
- Guests have TCP and DNS over IPv4. There is no IPv6 and no other UDP.

## Security

Each machine runs in its own process, which gives up the right to start
programs, write files or open unneeded sockets before the guest starts. The
guest is treated as hostile. See
[Lockdown](docs/architecture.md#lockdown) for the details.

A guest can reach the internet unless you turn the network off, and a port
forwarded with `-p` is open to your local network. See
[Networking](docs/networking.md).

## Project

[Changelog](CHANGELOG.md) ·
[Report an issue](https://github.com/lupodevelop/amber/issues) ·
[Apache-2.0 license](LICENSE)
