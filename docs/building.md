# Building

You need [rustup](https://rustup.rs), which installs the pinned Rust version by
itself, plus `mksquashfs` and Docker. Docker builds the guest kernel and the
agent that runs commands in the guest.

## Guest files

Build these once. They end up in `assets/`:

```sh
make kernel
./scripts/build-agent.sh
./scripts/fetch-assets.sh
```

The kernel is upstream Linux with a small configuration made for amber, called
resin. `fetch-assets.sh` downloads busybox and musl from Alpine.

## macOS

```sh
make
make install
```

Use `make`, not `cargo build` alone: macOS only lets a signed program start
virtual machines, and every build removes the signature. `make install` copies
everything to `~/.local`; set `PREFIX` to change that.

## Linux

```sh
cargo build --release -p ambervm -p amber-tui
./target/release/amber run alpine:3 -- echo hello
```

Your user needs access to `/dev/kvm`, usually through the `kvm` group. Run it from
the repository, or set `AMBER_HOME` to it.

## Checks

| Command | What it checks |
| --- | --- |
| `make lint`, `make test` | Lints and unit tests |
| `make check-linux` | The same on Linux, in Docker, plus the process lockdown |
| `make test-int` | Boot, snapshot, fork and exec with real machines, on macOS |
| `make fuzz` | The parsers that read data from the guest |
| `cargo kani -p amber-core -p amber-hvf` | Proofs of the bounds checks on guest input |

The `scripts/kvm-*.sh` scripts test the Linux backend without KVM hardware, by
running a Linux host inside QEMU. They are slow.
