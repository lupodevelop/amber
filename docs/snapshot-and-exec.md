# Snapshots, templates and exec

Booting a machine takes about 200 ms. Copying one that has already booted takes
about 30 ms. Templates make use of that: boot once, then start every command from
a copy.

## Build a template and run commands

```sh
amber up
amber template alpine:3 ./box
amber exec ./box -- 'cat /etc/alpine-release'
amber exec ./box -- 'exit 7'; echo $?
```

Every `exec` gets a new copy, which is discarded when the command ends. Standard
output and standard error stay separate, and the exit code is returned.

After the first `exec` or `fork` of a template, the daemon keeps a paused copy of it
ready, so the next one starts sooner. `amber ps` lists it as paused, and it counts in
the memory budget until something else needs the room. To keep more, set `pool_size`
in [`amber.toml`](configuration.md).

Memory, CPUs and network are fixed when the template is built. For heavier work,
build it with more, for example `AMBER_MEM=2GiB amber template ...`.

## Copy files in and out

Whatever you pipe into `exec` becomes the command's standard input, so a `tar`
archive carries a directory into the guest. The original is never touched.

```sh
tar -C ./project -cf - . | amber exec ./box -- 'tar -xf - && sh run-tests.sh'
```

To get a result out, have the command write it to standard output:

```sh
tar -C ./project -cf - . | amber exec ./box -- 'tar -xf - && sh build.sh >&2 && cat out.bin' > out.bin
```

The input is passed on as it arrives, while the command runs, and has no size limit.
Templates made by 0.2.0 or older take at most 16 MB, ready when the command starts:
rebuild them.

## Fork a template

`amber fork ./box` starts a copy without running a command and prints its id,
then the path of its vsock socket.

A copy made this way runs until `amber rm`. Copies of templates made by 0.2.0 or
older stop after about five seconds: rebuild them.

## Talk to a guest over vsock

vsock connects a guest and its host without a network. With `AMBER_VSOCK=/tmp/v.sock`:

- a guest that connects to host port `N` (CID 2) reaches the Unix socket
  `/tmp/v.sock_N`;
- a host program connects to `/tmp/v.sock` and sends `CONNECT N` followed by a
  newline to reach port `N` in the guest (CID 3).

## Take a snapshot

A snapshot saves a running machine, and `restore` continues it from the same
point. Run this without the daemon:

```sh
AMBER_SNAPSHOT=./snap amber run alpine:3 -- \
  sh -c 'i=0; while :; do i=$((i+1)); echo tick $i; sleep 1; done'
amber restore ./snap
```

The snapshot is taken after two seconds, and the machine then stops. Set
`AMBER_SNAPSHOT_AFTER_MS` to change that.

## How it works

A snapshot is a directory: `mem.bin` holds the guest's memory, `cpu.json`,
`gic.bin` and `dev.json` the state of its CPUs, interrupt controller and devices,
and `meta.json` its configuration.

A template is a snapshot taken when a small agent in the guest is ready for its
first command. Restoring it maps `mem.bin` copy-on-write: all copies share the
same pages, and only the pages a copy changes use more memory, about 16 MiB for
an idle one.

After a copy starts, its agent connects to the daemon over vsock, receives the
command and its input, and sends back output and exit code as separate messages.
The snapshot is taken before that connection exists, so no copy shares it.
