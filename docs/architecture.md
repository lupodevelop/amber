# Architecture

amber is a virtual machine monitor: it asks the operating system for a virtual
CPU and provides everything else the guest sees, such as memory, disk and network.

## One core, two backends

`amber-core` contains the boot code, the devices, the snapshot format and the
loop that runs the CPUs. It reaches the hardware through two traits, `Hypervisor`
and `Vcpu`, so all of this is written once.

| Crate | Purpose |
| --- | --- |
| `amber-core` | The monitor, independent of the operating system |
| `amber-hvf` | macOS backend, on Hypervisor.framework |
| `amber-kvm` | Linux backend, on KVM |
| `amber-net` | The host side of the guest's network |
| `amber-image` | Downloads images and packs them for the guest |
| `amber-proto` | Messages between the daemon and its clients |
| `amber-tui` | The dashboard |
| `ambervm` | The `amber` command and the daemon |

On Linux the kernel provides the interrupt controller and the timer. On macOS the
built-in interrupt controller cannot be saved and restored with a working timer,
so `amber-hvf` implements its own, a GICv2. Snapshots on macOS depend on it.

## From image to machine

1. The image's layers are downloaded, checked against their digests and merged
   into one directory.
2. The result is packed into a read-only squashfs file, cached by image id.
3. The guest boots amber's own kernel, mounts that file under a writable layer
   kept in memory, and runs the command.

## The daemon

macOS allows one virtual machine per process, and a process is also a good
isolation boundary. So the daemon does not run machines itself: it starts one
child process for each, and clients talk to it over a Unix socket. It keeps the
memory budget and a pool of copies ready for `amber exec` and `amber fork`.

## Lockdown

Before the guest runs its first instruction, its process gives up what it no
longer needs. It cannot start programs. It cannot write files, except in the
directory of a requested snapshot. It cannot use the network unless the guest has
a network device. macOS enforces this with a seatbelt profile, Linux with seccomp
and Landlock.

A guest that breaks out of its virtual machine still finds itself in that process.

## Untrusted input

Everything a guest sends is treated as hostile. Lengths and addresses are checked
against the guest's memory before use, and queues have a fixed limit. The parsers
are fuzzed, and [Kani](https://github.com/model-checking/kani) proves the bounds
checks for every input within a small model of memory and queues.
