# Changelog

## Unreleased

- `amber update` installs the latest release and restarts the daemon with the same directory and
  environment. It stops if machines are running, unless you pass `--force`, and goes back to the
  old release if the new daemon does not start.

## 0.3.3

- Templates and snapshots take far less disk space: only the memory in use is stored. An
  `alpine:3` template goes from 512 MB to about 30. Rebuild templates to get this.
- On macOS, an `alpine:3` machine started with `amber run` takes about 55 MB instead of 109.
- The guest kernel is Linux 6.12.124; it was 6.12.93.
- The guest kernel no longer carries drivers and debugging features that a machine cannot use.
  It no longer has kprobes, ftrace, disk quotas or AppArmor. Rebuild templates to get it.
- `/dev/shm`, `/dev/pts` and `/dev/fd` exist in a machine. Without them Python's
  `multiprocessing` and programs that open a terminal failed. Rebuild templates to get this.
- `amber down` returns once the daemon has stopped. A command run right after it could be lost.
- Machines started at the same time from an image not yet downloaded no longer fail with
  `No such file or directory`.

## 0.3.2

- The Claude Code plugin also installs in Codex and, as a skill, in Gemini CLI. It can be added
  straight from GitHub with `lupodevelop/amber`. If you added it from `./integrations`, remove
  that marketplace first.
- The plugin updates amber when a new release comes out; it kept the first one it downloaded
  forever. `~/.cache/amber/macos-arm64` or `linux-arm64`, left by older versions, can be deleted.
- The plugin no longer hangs when the assistant leaves the command's input open.
- `amber exec` and `amber fork` look a relative template path up from your directory. They used
  the directory `amber up` was run in, so `./box` could be another template.
- `amber exec` uses the copy of the template that the daemon keeps ready, as `amber fork` does,
  and takes about a third less time. The copy shows as paused in `amber ps`.
- Rebuilding a template no longer leaves `amber fork` a copy of the old one, and many forks at
  once no longer leave more than `pool_size` copies behind.
- On macOS, machines started from a template with `exec` or `fork` give the memory they free back
  to the Mac. They never did.
- A machine gives freed memory back within seconds even when it is little; up to an eighth of its
  RAM could stay behind for a while. Rebuild templates to get this.
- On a busy computer `amber exec` could lose input that came late and refuse more than 16 MB,
  because it took a slow machine for one with an old template.

## 0.3.1

- The Claude plugin checks the release's checksums.
- `disk_bps` slows down only the machine's disk access. It froze all its devices while it
  waited. Both `disk_bps` and `net_bps` now hold when many requests arrive together.
- The run form of `amber-tui` understands quotes in the command, as in `sh -c "echo a b"`.
- The templates tab of `amber-tui` lists the built templates and the copies ready for
  `amber fork`; it always showed none.
- `exec` no longer loses the end of a large output when whoever reads it is slow. It failed with
  "failed to fill whole buffer".
- An idle machine made by `fork` or `exec` uses less than half the CPU on macOS: as much as
  one without a vsock device.

## 0.3.0

- `amber run` takes `-p`, `--vcpus`, `--ram` and `--no-net` for each VM.
- `AMBER_NET=none amber template` builds a template with no network. It was ignored
  before, so rebuild templates that relied on it.
- `amber run` returns the command's exit code; it was always 0. `amber exec` no longer
  returns 0 for a command that was killed or cut short. Rebuild templates to get the
  signal's number instead of 255.
- `amber exec` passes its input to the command as it arrives, with no size limit. Input
  over 16 MB, or that started late, was lost before. The command also stops if `exec` is
  interrupted. Rebuild templates and restart the daemon to get this.
- `amber-tui` is a live dashboard for the running VMs.
- `amber logs -f` follows a VM's output.
- `amber --version` prints the version.
- Downloads in the guest are no longer corrupted when it reads slowly.
- Restored and forked VMs on macOS keep their SIMD registers. A computation in
  progress could give wrong results before.
- Images are checked against their digests, and a layer without one is refused.
- An image can no longer pass its layers off as those of another image in the cache.
  Delete `~/.cache/amber/bases` if you ran images you do not trust.
- An image can no longer change the mode of a host directory, and images with
  read-only directories work.
- Guests can no longer reach private networks unless `AMBER_NET_ALLOW_PRIVATE=1`
  is set. The host itself and cloud metadata addresses are always refused.
- A guest can no longer make the host queue unlimited network or vsock data.
- A guest now sees when the host closes a vsock connection, and either side can stop
  sending and still get the answer. A machine can have 256 connections open at a time.
- `amber balloon` no longer discards memory the guest still uses on macOS, and it now
  gives memory back on Linux.
- A VM on macOS gives memory back to the host by itself after the guest frees it, and
  the guest sees its root disk as read-only. Both were lost because a zero written by
  the guest to a device could arrive as another value.
- A data disk in use by a VM can no longer be attached to another one, unless both
  attach it with `:ro`. Sharing it corrupted the filesystem.
- Snapshots and templates keep their `:ro` data disks; restoring one failed before. With
  a writable disk they are refused.
- `fsync` on a data disk now reaches the host's storage, so it takes longer.
- A guest can no longer grow a data disk's file by writing past its end.
- A VM that fails to start no longer leaves a zombie process or keeps its share of
  the RAM budget.
- `exec` and `fork` count the RAM of the template in the budget, instead of always
  512 MiB, and stop an idle pooled copy when they need its share.
- `amber fork` keeps running; it stopped after about five seconds. Rebuild templates
  to get this.
- The daemon no longer changes the mode of an existing `XDG_RUNTIME_DIR`. With `/run`, it
  locked other users out of name lookups.
- DNS in the guest no longer stops working after many unanswered queries.
- Closed and refused connections are reported to the other side. A client of a forwarded
  port, or a program in the guest, could wait forever.
- Forwarded ports accept connections from the host only. Use `-p 0.0.0.0:8080:80` to
  let other machines connect, as before.
- `amber exec` passes several arguments on as they are, so `-- sh -c "echo a b"` works.
  Put pipes and other shell syntax in a single argument.
- Piping a command into one that stops reading, such as `amber fork ./box | head -1`, no
  longer prints a panic.
- The install script checks the release's checksums.
- The Claude plugin downloads amber on macOS again. With the system's bash it stopped
  before the download.
- Building needs Rust 1.101, and the package is now called `ambervm`.

## 0.2.0

- `amber fork` now assigns each forked VM a host-side vsock UDS base and returns
  it (a second stdout line; `Reply::Started.vsock`). A host peer reaches a guest
  port by connecting that socket and sending `CONNECT <port>\n`. This also fixes
  the device-set mismatch when restoring a snapshot that carries a vsock device.
- `amber pull` and `amber run` accept a local `docker save` tar path, not only a
  registry reference: amber resolves, flattens, and packs it offline with no
  registry. The layer reader sniffs gzip, so uncompressed tar layers work too.
- vsock host-to-guest connections use monotonic ephemeral ports instead of
  restarting at 1024 every time. Immediate reuse collided with the just-closed
  connection the guest was still tearing down, which made every other sequential
  connect to a fork fail.
