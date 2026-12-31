# Command reference

## Run and exec

| Command | What it does |
| --- | --- |
| `amber run [options] <image\|name> [-- <argv>...]` | Boot a machine and run a command, or the image's default one |
| `amber template <image\|name> <dir>` | Boot an image once and save it as a template in `<dir>` |
| `amber exec <dir> -- <command>` | Run a command in a fresh copy of a template and return its exit code |
| `amber fork [-i] <dir>` | Start a copy of a template; `-i` attaches your terminal |
| `amber restore <dir>` | Resume a snapshot where it stopped |

`run` and `exec` return the command's exit code, or 128 plus the signal's number if
a signal ended it. If the guest stops before the command ends, they return 1.

`exec` and `fork` need the daemon. A name refers to a template in
[`amber.toml`](configuration.md). An image can also be the path of a file written
by `docker save`.

A single argument to `exec` is run by a shell in the guest, so it can hold pipes and
variables: `amber exec ./box -- 'ls | wc -l'`. Several are a program and its arguments,
passed on as they are: `amber exec ./box -- sh -c "echo a b"`.

### Options for `run`

| Option | Effect |
| --- | --- |
| `-d` | Run in the background and print the machine's id; needs the daemon |
| `-p [addr:]host:guest` | Forward a host port to the guest, from the host only unless `addr` is given; repeat for more |
| `--vcpus N` | Guest CPUs, from 1 to 8 (default 1) |
| `--ram MiB` | Guest memory (default 512) |
| `--no-net` | No network device |

## Daemon and machines

| Command | What it does |
| --- | --- |
| `amber up`, `amber down` | Start or stop the daemon; stopping it ends every machine |
| `amber update [--force]` | Install the latest release and restart the daemon as it was started |
| `amber ps` | List machines with their memory limit (`CAP`) and actual use (`RSS`) |
| `amber logs [-f] <id>` | Print a machine's output; `-f` follows it |
| `amber pause <id>`, `amber resume <id>` | Freeze or continue a machine |
| `amber rm <id>` | Kill a machine |
| `amber budget` | Show the memory budget, what is reserved and what is in use |
| `amber balloon <id> <MiB>` | Ask a guest to give memory back |

With no daemon, `amber run` boots the machine in its own process.

`update` checks the download and tries the new release before it stops the daemon, and
puts the old one back if the new daemon does not start. It refuses to end running
machines unless you pass `--force`. Set `AMBER_RELEASE` to a tag to install that release.
Templates still work after an update; build them again to get the new guest kernel.

## Images and disks

| Command | What it does |
| --- | --- |
| `amber pull <image>` | Download an image, or refresh a tag that moved |
| `amber disk create <path> <size> [--raw]` | Create a data disk, formatted as ext4 unless `--raw` |
| `amber boot <kernel> [initramfs] [disk]` | Boot a kernel directly, without an image |

A machine's root filesystem lives in memory and is lost when it stops. To keep
data, attach a disk. The first one appears at `/data`, the next at `/data2`:

```sh
amber disk create data.img 1GiB
AMBER_DISK=data.img amber run alpine:3 -- sh -c 'date >> /data/log; cat /data/log'
```

Creating a formatted disk needs Docker.

A writable disk belongs to one machine at a time, and a second one that asks for it
does not start. Any number of machines can share a disk attached with `:ro`.
Snapshots and templates can only have `:ro` disks. Do not change those afterwards.

## Environment variables

The process that boots the machine reads these. When the daemon is running, that
is the daemon: set them on `amber up`, or use the options of `run`.
`amber template` always boots in its own process.

| Variable | Effect |
| --- | --- |
| `AMBER_NET` | `none` removes the network device |
| `AMBER_NET_ALLOW_PRIVATE` | `1` lets guests reach private addresses |
| `AMBER_PORTS` | Ports to forward, `[addr:]host:guest,...` |
| `AMBER_VCPUS` | Guest CPUs, from 1 to 8 |
| `AMBER_MEM` | Guest memory, such as `2GiB` |
| `AMBER_DISK` | Data disks, `path[:ro],...` |
| `AMBER_DISK_BPS`, `AMBER_NET_BPS` | Limits in bytes per second, such as `50MiB` |
| `AMBER_VSOCK` | Unix socket path for a [vsock channel](snapshot-and-exec.md#talk-to-a-guest-over-vsock) |
| `AMBER_CPU_TEMPLATE` | `no-crypto` hides the CPU's cryptography instructions |
| `AMBER_SNAPSHOT` | Directory to [save a snapshot](snapshot-and-exec.md#take-a-snapshot) in |
| `AMBER_SNAPSHOT_AFTER_MS` | When to take it (default 2000) |
| `AMBER_GIC` | `hw` uses the macOS interrupt controller: one CPU, no working snapshots |
| `AMBER_VERBOSE` | Show the kernel's boot messages |
| `AMBER_TIME` | Print how long each phase took |

These apply to every command:

| Variable | Effect |
| --- | --- |
| `AMBER_CACHE` | Where images and logs are kept (default `~/.cache/amber`) |
| `AMBER_HOME` | Directory that contains `assets/`, if not next to the program |
