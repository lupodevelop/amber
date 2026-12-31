//! `amberd`: the control-plane supervisor and its clients.
//!
//! HVF allows one VM per process, so amberd does not host VMs itself — it owns
//! the control socket and a registry, and spawns one child `amber __vm` process
//! per VM (which also gives each VM its own restricted host process, the security
//! model amber wants). `RunOneShot` spawns a child and relays its stdin/stdout to
//! the client; `List`/`Kill`/`Shutdown` manage the fleet.

use amber_proto::{
    self as proto, read_frame, write_frame, write_reply, Reply, Request, RunOpts, VmInfo,
    TAG_REPLY, TAG_REQUEST, TAG_STDERR, TAG_STDIN, TAG_STDOUT,
};
use std::collections::{BTreeSet, HashMap};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

/// A live VM's registry entry: its public info plus a flag the owning supervisor
/// thread watches so `Kill` never has to touch a raw pid (no PID-reuse race).
struct VmEntry {
    info: VmInfo,
    kill: Arc<AtomicBool>,
    /// amberd's end of the control channel to the VM (balloon targets, etc.).
    control: Option<UnixStream>,
    /// For a pooled (paused) worker: its guest-console pipes, held until the fork
    /// that releases it either relays them to a client (interactive) or drains
    /// stdout to the log (detached). Paused workers emit nothing, so the pipe is
    /// idle until the go byte.
    stdout: Option<std::process::ChildStdout>,
    stdin: Option<std::process::ChildStdin>,
    /// Host-side vsock UDS base for this worker, if it has one (all restored
    /// forks do). A host peer connects it and sends `CONNECT <port>\n`.
    vsock: Option<String>,
    /// The template build a fork was restored from.
    stamp: Option<Stamp>,
    /// The console of a detached VM, which clients can attach to. `None` for VMs
    /// whose output goes straight to one client or to a file.
    console: Option<Arc<Console>>,
    /// RSS samples, oldest first.
    rss_history: std::collections::VecDeque<u64>,
}

/// A detached VM's console, shared between the thread that reads it and the
/// clients attached to it.
struct Console {
    log: std::path::PathBuf,
    /// Attached clients; `None` once the VM has closed its console. The lock also
    /// covers writes to the log, so a client gets each byte exactly once, either
    /// in the backlog or live.
    watchers: Mutex<Option<Vec<Arc<UnixStream>>>>,
    /// The guest's input. Concurrent typists interleave.
    keys: Mutex<std::process::ChildStdin>,
}

/// Longest an attached client may leave its socket full. Past that it is dropped,
/// because the guest's console waits while the write does.
const WATCHER_TIMEOUT: Duration = Duration::from_secs(1);

/// Largest a VM's log grows before it rolls over to `<id>.log.1`, so one VM keeps
/// at most two of these on disk.
const LOG_MAX_BYTES: u64 = 8 * 1024 * 1024;

impl Console {
    /// Copy the guest's output to the log and to every attached client until the
    /// VM closes it, then hang up on the clients.
    fn pump(&self, mut out: impl Read, mut log: std::fs::File, log_max: u64) {
        let mut written = 0u64;
        let mut buf = [0u8; 8192];
        loop {
            let n = match out.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let mut watchers = self.watchers.locked();
            if written + n as u64 > log_max {
                let fresh = std::fs::rename(&self.log, self.log.with_extension("log.1"))
                    .and_then(|()| std::fs::File::create(&self.log));
                match fresh {
                    Ok(f) => {
                        log = f;
                        written = 0;
                    }
                    Err(e) => log::warn!("{}: log rotation failed: {e}", self.log.display()),
                }
            }
            if let Err(e) = log.write_all(&buf[..n]) {
                log::warn!("{}: log write failed: {e}", self.log.display());
            }
            written += n as u64;
            if let Some(live) = watchers.as_mut() {
                live.retain(|w| {
                    let sent = write_frame(&mut &**w, TAG_STDOUT, &buf[..n]).is_ok();
                    if !sent {
                        let _ = w.shutdown(Shutdown::Both);
                    }
                    sent
                });
            }
        }
        for w in self.watchers.locked().take().into_iter().flatten() {
            let _ = w.shutdown(Shutdown::Both);
        }
    }

    /// Serve one attached client until it leaves or the VM closes its console.
    fn attach(&self, client: UnixStream) -> io::Result<()> {
        let client = Arc::new(client);
        client.set_write_timeout(Some(WATCHER_TIMEOUT))?;
        {
            let mut watchers = self.watchers.locked();
            let backlog = std::fs::read(&self.log).unwrap_or_default();
            if !backlog.is_empty() {
                write_frame(&mut &*client, TAG_STDOUT, &backlog)?;
            }
            match watchers.as_mut() {
                Some(live) => live.push(client.clone()),
                None => return Ok(()),
            }
        }
        let typed = self.relay_keys(&client);
        if let Some(live) = self.watchers.locked().as_mut() {
            live.retain(|w| !Arc::ptr_eq(w, &client));
        }
        typed
    }

    fn relay_keys(&self, mut client: &UnixStream) -> io::Result<()> {
        while let Some((tag, payload)) = read_frame(&mut client)? {
            if tag == TAG_STDIN {
                let mut keys = self.keys.locked();
                keys.write_all(&payload).and_then(|()| keys.flush())?;
            }
        }
        Ok(())
    }
}

/// Lock a Mutex, recovering from poison instead of propagating the panic. A
/// connection thread panicking under the registry lock must not brick the whole
/// daemon (every later List/Kill/Fork would `unwrap()`-panic on the poison); the
/// map's own operations are self-contained, so the recovered state is usable.
trait LockRecover<T> {
    fn locked(&self) -> MutexGuard<'_, T>;
}
impl<T> LockRecover<T> for Mutex<T> {
    fn locked(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

type Registry = Arc<Mutex<HashMap<String, VmEntry>>>;

/// Warm pool: template directory -> its pre-staged paused workers. A fork or an exec
/// takes one (a ~ms handoff) instead of spawning (~tens of ms).
type Pool = Arc<Mutex<HashMap<String, Staged>>>;

#[derive(Default)]
struct Staged {
    ready: Vec<String>,
    /// A thread is topping `ready` up. Only one at a time, or a burst of forks would
    /// stage one copy each.
    refilling: bool,
}

/// Identifies one build of a template: inode and modification time of the files a
/// fork is restored from. None if there is no template.
type Stamp = Vec<(u64, i64, i64)>;

fn template_stamp(template: &str) -> Option<Stamp> {
    ["mem.bin", "cpu.json"]
        .iter()
        .map(|f| {
            let m = std::fs::metadata(std::path::Path::new(template).join(f)).ok()?;
            Some((m.ino(), m.mtime(), m.mtime_nsec()))
        })
        .collect()
}

/// Default per-VM RAM when no template `ram_cap` applies (matches `VmConfig`).
const DEFAULT_MEM_BYTES: u64 = 512 * 1024 * 1024;

// ---- budget (M5 admission control) ----

/// RAM a VM is accounted at: its template's `ram_cap`, else the default.
fn vm_ram_bytes(target: &str) -> u64 {
    crate::manifest::Manifest::load()
        .as_ref()
        .and_then(|m| m.template(target))
        .and_then(|t| t.ram_cap.as_deref())
        .and_then(crate::manifest::parse_size)
        .map(|b| b as u64)
        .unwrap_or(DEFAULT_MEM_BYTES)
}

/// What the dashboard lists: the images named in the manifest, then the template
/// directories in the pool with their number of `staged` forks.
fn list_templates(
    manifest: &crate::manifest::Manifest,
    staged: std::collections::BTreeMap<String, usize>,
) -> Vec<proto::TemplateInfo> {
    let mut named: Vec<_> = manifest
        .template
        .iter()
        .map(|(name, t)| proto::TemplateInfo {
            name: name.clone(),
            image: t.image.clone(),
            ram_bytes: t
                .ram_cap
                .as_deref()
                .and_then(crate::manifest::parse_size)
                .map_or(DEFAULT_MEM_BYTES, |b| b as u64),
            vcpus: t.vcpus.unwrap_or(1),
            warm: None,
        })
        .collect();
    named.sort_by(|a, b| a.name.cmp(&b.name));
    named.extend(staged.into_iter().map(|(dir, warm)| {
        let meta = snapshot_meta(&dir);
        proto::TemplateInfo {
            ram_bytes: meta.as_ref().map_or(DEFAULT_MEM_BYTES, |m| m.mem_size),
            vcpus: meta.map_or(1, |m| m.vcpus as u32),
            name: dir,
            image: String::new(),
            warm: Some(warm),
        }
    }));
    named
}

fn snapshot_meta(template: &str) -> Option<amber_core::snapshot::Meta> {
    let meta = std::fs::read(std::path::Path::new(template).join("meta.json")).ok()?;
    serde_json::from_slice(&meta).ok()
}

/// The options of a fork of `template`: its RAM is the size of the snapshot.
fn fork_opts(template: &str) -> RunOpts {
    RunOpts { ram_mib: snapshot_meta(template).map(|m| m.mem_size.div_ceil(1 << 20)), ..Default::default() }
}

/// The fleet RAM ceiling from `[fleet].ram_budget`, if set.
fn ram_budget() -> Option<u64> {
    crate::manifest::Manifest::load()
        .and_then(|m| m.fleet.ram_budget)
        .as_deref()
        .and_then(crate::manifest::parse_size)
        .map(|b| b as u64)
}

/// Total host RAM in bytes (0 if unavailable).
#[cfg(target_os = "macos")]
fn machine_ram() -> u64 {
    Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
fn machine_ram() -> u64 {
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
    let psize = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if pages > 0 && psize > 0 {
        pages as u64 * psize as u64
    } else {
        0
    }
}

/// Real resident memory of a process, in bytes (0 if unavailable).
#[cfg(target_os = "macos")]
fn rss_bytes(pid: u32) -> u64 {
    if pid == 0 {
        return 0;
    }
    let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    let got = unsafe {
        let buf = (&mut info as *mut libc::proc_taskinfo).cast();
        libc::proc_pidinfo(pid as i32, libc::PROC_PIDTASKINFO, 0, buf, size)
    };
    if got == size {
        info.pti_resident_size
    } else {
        0
    }
}

// On Linux, read `/proc/<pid>/statm` directly instead of forking `ps` per VM —
// listing a 1000-VM fleet otherwise spawns 1000 processes per `amber budget`/`ps`.
#[cfg(target_os = "linux")]
fn rss_bytes(pid: u32) -> u64 {
    if pid == 0 {
        return 0;
    }
    // statm fields are in pages; the second is the resident set size.
    let resident_pages: u64 = std::fs::read_to_string(format!("/proc/{pid}/statm"))
        .ok()
        .and_then(|s| s.split_whitespace().nth(1).and_then(|f| f.parse().ok()))
        .unwrap_or(0);
    let psize = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if psize > 0 {
        resident_pages * psize as u64
    } else {
        0
    }
}

/// A VM's place in the registry, and so its share of the budget. Dropping it gives
/// both back; whoever supervises the VM holds it until the process is reaped.
struct Slot {
    reg: Registry,
    id: String,
    kill: Arc<AtomicBool>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.reg.locked().remove(&self.id);
    }
}

/// Atomically admit and reserve a slot for a new VM, or refuse to protect the
/// budget. The check and the registry insert happen under one lock so concurrent
/// admissions can't both pass and overcommit. The entry's pid is 0 until the child
/// is spawned. A refusal returns `(budget, used, requested)`.
fn reserve(
    reg: &Registry,
    counter: &AtomicU64,
    reference: &str,
    opts: &RunOpts,
) -> std::result::Result<Slot, (u64, u64, u64)> {
    // File I/O for the manifest stays outside the lock. An explicit cap from the
    // client wins over the template's, and is what admission counts.
    let requested = opts.ram_bytes().unwrap_or_else(|| vm_ram_bytes(reference));
    let budget = ram_budget();

    let mut g = reg.locked();
    if let Some(budget) = budget {
        let used: u64 = g.values().map(|e| e.info.ram_bytes).sum();
        if used.saturating_add(requested) > budget {
            return Err((budget, used, requested));
        }
    }
    let id = format!("vm{}", counter.fetch_add(1, Ordering::Relaxed) + 1);
    let kill = Arc::new(AtomicBool::new(false));
    g.insert(
        id.clone(),
        VmEntry {
            info: VmInfo {
                id: id.clone(),
                reference: reference.to_string(),
                pid: 0,
                started: proto::now_secs(),
                ram_bytes: requested,
                rss_bytes: 0,
                paused: false,
                ports: opts.ports.clone(),
            },
            kill: kill.clone(),
            control: None,
            stdout: None,
            stdin: None,
            vsock: None,
            stamp: None,
            console: None,
            rss_history: Default::default(),
        },
    );
    Ok(Slot { reg: reg.clone(), id, kill })
}

/// Evict one warm-pool worker to free its budget reservation: pull an id from the
/// pool, kill its process, and drop it from the registry (freeing the RAM it was
/// accounted at). Returns true if one was evicted. Pooled VMs are idle and
/// reconstructible, so they yield to a real admission under budget pressure.
fn evict_one_pooled(reg: &Registry, pool: &Pool) -> bool {
    let id = {
        let mut p = pool.locked();
        p.values_mut().find_map(|s| s.ready.pop())
    };
    let Some(id) = id else { return false };
    if let Some(e) = reg.locked().remove(&id) {
        e.kill.store(true, Ordering::Relaxed); // the supervisor reaps the process
    }
    log::info!("evicted pooled VM {id} to free budget");
    true
}

/// The VMs that someone started, without the copies kept ready for templates.
fn started_vms(reg: &Registry, pool: &Pool) -> Vec<VmInfo> {
    // A copy still being prepared is in the registry but not in the pool yet.
    let end = std::time::Instant::now() + Duration::from_secs(2);
    while pool.locked().values().any(|s| s.refilling) && std::time::Instant::now() < end {
        thread::sleep(Duration::from_millis(10));
    }
    let ready: Vec<String> = pool.locked().values().flat_map(|s| s.ready.clone()).collect();
    reg.locked().values().map(|e| e.info.clone()).filter(|v| !ready.contains(&v.id)).collect()
}

fn utf8_env() -> Vec<(String, String)> {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect()
}

/// Take a ready copy of `template` out of the pool. Copies of an earlier build of
/// the template are stopped: rebuilding rewrites the file their memory is mapped from.
fn take_pooled(reg: &Registry, pool: &Pool, template: &str) -> Option<String> {
    let current = template_stamp(template);
    loop {
        let id = pool.locked().get_mut(template)?.ready.pop()?;
        let mut g = reg.locked();
        match g.get(&id) {
            Some(e) if current.is_some() && e.stamp == current => return Some(id),
            Some(e) => {
                e.kill.store(true, Ordering::Relaxed);
                g.remove(&id);
            }
            None => {}
        }
    }
}

/// A paused fork of `template`: a ready one, or a new one if there is none.
fn take_fork(
    reg: &Registry,
    counter: &AtomicU64,
    pool: &Pool,
    template: &str,
) -> std::result::Result<String, Reply> {
    if let Some(id) = take_pooled(reg, pool, template) {
        return Ok(id);
    }
    let slot = reserve_with_evict(reg, counter, pool, template, &fork_opts(template))
        .map_err(|(budget, used, requested)| Reply::BudgetExceeded { budget, used, requested })?;
    spawn_paused(slot, pool, template).map_err(|e| Reply::Error { message: e.to_string() })
}

/// Reserve admission for a real VM, evicting warm-pool workers as needed to fit
/// under the budget. Gives up (returning the budget error) only when nothing
/// poolable is left to reclaim.
fn reserve_with_evict(
    reg: &Registry,
    counter: &AtomicU64,
    pool: &Pool,
    reference: &str,
    opts: &RunOpts,
) -> std::result::Result<Slot, (u64, u64, u64)> {
    loop {
        match reserve(reg, counter, reference, opts) {
            Ok(ok) => return Ok(ok),
            Err(budget) => {
                if !evict_one_pooled(reg, pool) {
                    return Err(budget);
                }
            }
        }
    }
}

/// Record a reserved VM's pid and control channel once its worker has spawned.
fn set_runtime(reg: &Registry, id: &str, pid: u32, control: UnixStream) {
    if let Some(e) = reg.locked().get_mut(id) {
        e.info.pid = pid;
        e.control = Some(control);
    }
}

/// Wire a control channel into a child command: a socketpair whose child end is
/// dup'd to fd 3 (named via `AMBER_CONTROL_FD`). Returns amberd's end and the
/// child's end (drop the child's end after spawning).
fn attach_control(cmd: &mut Command) -> io::Result<(UnixStream, UnixStream)> {
    let (host, child) = UnixStream::pair()?;
    let child_fd = child.as_raw_fd();
    unsafe {
        cmd.pre_exec(move || {
            if libc::dup2(child_fd, 3) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.env("AMBER_CONTROL_FD", "3");
    Ok((host, child))
}

// ---- warm pool (M4 fork) ----

/// Spawn a paused fork of `template`: a detached `restore` worker that does all
/// the costly work (CoW map + GIC + register restore), signals ready on the
/// control channel, and blocks for a go byte. Returns once it is warmed and
/// registered. The caller decides whether to pool the id or release it now.
/// Host-side vsock UDS base path for a minted fork. Unique per (daemon, vm id).
fn fork_vsock_base(pid: u32, id: &str) -> String {
    std::env::temp_dir()
        .join(format!("amber-fork-{pid}-{id}.sock"))
        .to_string_lossy()
        .into_owned()
}

fn spawn_paused(slot: Slot, pool: &Pool, template: &str) -> io::Result<String> {
    let (reg, id) = (slot.reg.clone(), slot.id.clone());
    // Read before the restore starts, so that a rebuild during it shows.
    let stamp = template_stamp(template);

    let dir = logs_dir();
    std::fs::create_dir_all(&dir)?;
    // Worker logs (stderr) go to the file; the guest console (stdout) is a pipe we
    // hold, so the fork can relay it interactively or drain it to the log.
    let err = std::fs::File::create(dir.join(format!("{id}.log")))?;

    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    // The template only restores correctly on the software GIC (the timer survives
    // there), so the worker runs in swgic mode regardless of the daemon's env.
    cmd.arg("restore").arg(template);
    cmd.env("AMBER_PAUSED", "1").env("AMBER_GIC", "sw");
    // Every restored fork gets a vsock base: the in-guest agent dials `<base>_1`,
    // where exec listens, and a host peer can reach the guest with `CONNECT <port>`.
    // Always set — templates carry a vsock device, so a restore without a base would
    // mismatch the device set.
    let base = fork_vsock_base(std::process::id(), &id);
    cmd.env("AMBER_VSOCK", &base);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(err);
    let (mut ctl_host, ctl_child) = attach_control(&mut cmd)?;
    let mut child = cmd.spawn()?;
    drop(ctl_child);
    let pid = child.id();
    let cout = child.stdout.take();
    let cin = child.stdin.take();

    // Record the real pid now, before the (potentially slow) warm wait below. A
    // Shutdown that lands during warming would otherwise see pid 0 and skip this
    // child as an unspawned reservation, orphaning it.
    if let Some(e) = reg.locked().get_mut(&id) {
        e.info.pid = pid;
    }

    // Block until the worker finishes the restore and signals ready (one byte).
    // This is the warming cost, paid ahead of any fork request.
    let mut ready = [0u8; 1];
    if io::Read::read_exact(&mut ctl_host, &mut ready).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&base);
        return Err(io::Error::other("worker failed to warm"));
    }
    if let Some(e) = reg.locked().get_mut(&id) {
        e.info.pid = pid;
        e.control = Some(ctl_host);
        e.stdout = cout;
        e.stdin = cin;
        e.vsock = Some(base.clone());
        e.stamp = stamp;
        e.info.paused = true;
    }

    let pool2 = pool.clone();
    let tmpl2 = template.to_string();
    thread::spawn(move || {
        let never = AtomicBool::new(false);
        let _ = supervise(&mut child, &slot.kill, &never);
        if let Some(s) = pool2.locked().get_mut(&tmpl2) {
            s.ready.retain(|x| x != &slot.id);
        }
        // SIGKILL skips the guest's Drop, so drop the host-side socket ourselves.
        let _ = std::fs::remove_file(&base);
    });
    Ok(id)
}

/// Release a paused worker by writing the go byte to its control channel.
fn release(reg: &Registry, id: &str) -> bool {
    let mut g = reg.locked();
    let Some(e) = g.get_mut(id) else { return false };
    let Some(mut ctl) = e.control.as_ref() else { return false };
    e.info.paused = false;
    ctl.write_all(&[1u8]).is_ok()
}

/// Send one control frame to a VM by id and optionally record its paused state.
/// The reply is an `Ok`, or an error if the VM is unknown / has no channel.
fn control_op(reg: &Registry, id: &str, frame: &[u8], set_paused: Option<bool>) -> Reply {
    let mut g = reg.locked();
    let Some(e) = g.get_mut(id) else {
        return Reply::Error { message: format!("no such vm: {id}") };
    };
    let wrote = match e.control.as_ref() {
        Some(ctl) => {
            let mut w: &UnixStream = ctl;
            w.write_all(frame).and_then(|_| w.flush())
        }
        None => return Reply::Error { message: format!("vm {id} has no control channel") },
    };
    match wrote {
        Ok(()) => {
            if let Some(p) = set_paused {
                e.info.paused = p;
            }
            Reply::Ok
        }
        Err(err) => Reply::Error { message: format!("control write: {err}") },
    }
}

fn handle_fork(
    mut stream: UnixStream,
    reg: Registry,
    counter: Arc<AtomicU64>,
    pool: Pool,
    template: String,
    interactive: bool,
) -> io::Result<()> {
    let id = match take_fork(&reg, &counter, &pool, &template) {
        Ok(id) => id,
        Err(refusal) => return write_reply(&mut stream, &refusal),
    };

    // Grab the worker's console pipes before releasing it (paused, so silent until
    // the go byte — nothing is lost) and start the refill so the next fork is warm.
    let (cout, cin, kill) = {
        let mut g = reg.locked();
        match g.get_mut(&id) {
            Some(e) => (e.stdout.take(), e.stdin.take(), Some(e.kill.clone())),
            None => (None, None, None),
        }
    };
    if !release(&reg, &id) {
        write_reply(&mut stream, &Reply::Error { message: format!("failed to release {id}") })?;
        return Ok(());
    }
    refill_pool(reg.clone(), counter, pool, template);

    if interactive {
        relay_interactive(stream, cout, cin, kill)
    } else {
        // Detached: drain the guest console to the log so `amber logs` shows it.
        if let Some(mut out) = cout
            && let Ok(mut log) =
                std::fs::OpenOptions::new().append(true).open(logs_dir().join(format!("{id}.log")))

        {
            thread::spawn(move || {
                let _ = io::copy(&mut out, &mut log);
            });
        }
        let vsock = reg.locked().get(&id).and_then(|e| e.vsock.clone());
        write_reply(&mut stream, &Reply::Started { id, vsock })
    }
}

/// Run one command in a fork of `template` over the vsock exec channel. Listen for
/// the in-guest agent's dial, release the fork, then relay the agent's
/// stdout/stderr/exit frames to the client. One-shot and non-interactive; the worker
/// is torn down at the end.
fn handle_exec(
    mut stream: UnixStream,
    reg: Registry,
    counter: Arc<AtomicU64>,
    pool: Pool,
    template: String,
    cmd: String,
) -> io::Result<()> {
    let id = match take_fork(&reg, &counter, &pool, &template) {
        Ok(id) => id,
        Err(refusal) => {
            write_reply(&mut stream, &refusal)?;
            let _ = io::copy(&mut stream, &mut io::sink());
            return Ok(());
        }
    };
    let stamp = template_stamp(&template);
    let listen_path = format!("{}_1", fork_vsock_base(std::process::id(), &id));
    let _ = std::fs::remove_file(&listen_path);
    let result = UnixListener::bind(&listen_path).and_then(|listener| {
        listener.set_nonblocking(true)?;
        // Resume the fork; its agent now dials our listener.
        let released = release(&reg, &id);
        log::debug!("exec: worker {id} released={released}, waiting for agent on {listen_path}");
        refill_pool(reg.clone(), counter, pool, template);

        let mut conn = accept_timeout(&listener, Duration::from_secs(15)).ok_or_else(|| {
            log::warn!("exec: agent did not connect within timeout");
            io::Error::other("exec agent did not connect")
        })?;
        log::debug!("exec: agent connected");
        let takes_chunks = agent_takes_chunks(&mut conn, stamp)?;
        exec_relay(&mut conn, &mut stream, &cmd, takes_chunks)
    });

    // Tear the worker down and clean up the sockets.
    if let Some(flag) = reg.locked().get(&id).map(|e| e.kill.clone()) {
        flag.store(true, Ordering::Relaxed);
    }
    let _ = std::fs::remove_file(&listen_path);

    match result {
        Ok(code) => write_reply(&mut stream, &Reply::Exit { code })?,
        Err(e) => write_reply(&mut stream, &Reply::Error { message: e.to_string() })?,
    }
    // Closing with input still unread could reset the connection before the client
    // has seen the reply.
    let _ = io::copy(&mut stream, &mut io::sink());
    Ok(())
}

/// Accept one connection within `timeout`, polling the nonblocking listener.
fn accept_timeout(listener: &UnixListener, timeout: Duration) -> Option<UnixStream> {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        match listener.accept() {
            Ok((s, _)) => {
                // The connection inherits the listener's nonblocking flag; the
                // relay does blocking reads, so clear it.
                let _ = s.set_nonblocking(false);
                return Some(s);
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
    None
}

/// In place of the input's length, tells the agent that the input follows in chunks.
const INPUT_IN_CHUNKS: u32 = u32::MAX;

/// Pass the client's input to the agent as `[len u32-le][bytes]` chunks; an empty one
/// ends it. A client that leaves before the command ends closes the agent's connection.
fn relay_input(mut client: UnixStream, mut conn: UnixStream) {
    while let Ok(Some((TAG_STDIN, bytes))) = read_frame(&mut client) {
        let len = (bytes.len() as u32).to_le_bytes();
        if conn.write_all(&len).and_then(|()| conn.write_all(&bytes)).is_err() {
            return;
        }
    }
    let _ = conn.shutdown(Shutdown::Both);
}

/// The client's whole input, for an agent that takes it only in one piece. Input that
/// does not start soon counts as none: the client may have inherited an idle stdin.
fn collect_input(client: &mut UnixStream) -> io::Result<Vec<u8>> {
    client.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut next = read_frame(client);
    client.set_read_timeout(None)?;
    let mut input = Vec::new();
    while let Ok(Some((TAG_STDIN, bytes))) = next {
        if bytes.is_empty() {
            break;
        }
        input.extend(bytes);
        if input.len() > proto::MAX_FRAME {
            return Err(io::Error::other("too much input for this old template, rebuild it"));
        }
        next = read_frame(client);
    }
    Ok(input)
}

/// How long a guest may take to say that its agent takes input in chunks. On a busy
/// host that can be far longer than usual.
const AGENT_HELLO: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// Templates whose agent said nothing: an older one, which never does.
static SILENT_AGENTS: Mutex<BTreeSet<Stamp>> = Mutex::new(BTreeSet::new());

/// Whether the agent takes input in chunks. Only the first command on an old template
/// pays the whole wait; the later ones wait a little, in case that guest was just slow.
fn agent_takes_chunks(conn: &mut UnixStream, template: Option<Stamp>) -> io::Result<bool> {
    let silent = template.as_ref().is_some_and(|t| SILENT_AGENTS.locked().contains(t));
    conn.set_read_timeout(Some(if silent { Duration::from_millis(100) } else { AGENT_HELLO }))?;
    let takes_chunks = conn.read_exact(&mut [0u8; 5]).is_ok();
    conn.set_read_timeout(None)?;
    if let Some(t) = template {
        let mut known = SILENT_AGENTS.locked();
        if takes_chunks { known.remove(&t) } else { known.insert(t) };
    }
    Ok(takes_chunks)
}

/// Send the command and its input to the agent, relay its framed output to the
/// client, and return the exit code. Agent frames: `[tag u8][len u32-le][payload]`
/// with tag 0 = ready for input in chunks, 1 = stdout, 2 = stderr, 3 = exit
/// (payload = rc i32-le). Agents in older templates never send tag 0.
fn exec_relay(
    conn: &mut UnixStream,
    client: &mut UnixStream,
    cmd: &str,
    takes_chunks: bool,
) -> io::Result<i32> {
    conn.write_all(&(cmd.len() as u32).to_le_bytes())?;
    conn.write_all(cmd.as_bytes())?;
    if takes_chunks {
        conn.write_all(&INPUT_IN_CHUNKS.to_le_bytes())?;
        let (client, conn) = (client.try_clone()?, conn.try_clone()?);
        thread::spawn(move || relay_input(client, conn));
    } else {
        let input = collect_input(client)?;
        conn.write_all(&(input.len() as u32).to_le_bytes())?;
        conn.write_all(&input)?;
    }
    log::debug!("exec_relay: sent cmd ({} bytes), input in chunks: {takes_chunks}", cmd.len());

    loop {
        let mut hdr = [0u8; 5];
        if let Err(e) = conn.read_exact(&mut hdr) {
            log::warn!("exec_relay: header read ended: {e}");
            return Err(io::Error::other("the guest stopped before the command finished"));
        }
        let len = u32::from_le_bytes(hdr[1..5].try_into().unwrap()) as usize;
        log::debug!("exec_relay: frame tag={} len={len}", hdr[0]);
        if len > proto::MAX_FRAME {
            return Err(io::Error::other("agent frame too large"));
        }
        let mut payload = vec![0u8; len];
        conn.read_exact(&mut payload)?;
        match hdr[0] {
            1 => write_frame(client, TAG_STDOUT, &payload)?,
            2 => write_frame(client, TAG_STDERR, &payload)?,
            3 => {
                let rc = payload.get(..4).and_then(|s| s.try_into().ok()).unwrap_or([0; 4]);
                return Ok(i32::from_le_bytes(rc));
            }
            _ => {}
        }
    }
}

/// Full-duplex relay between the client and a just-released fork's console: the
/// guest's stdout streams to the client, the client's `TAG_STDIN` frames go to the
/// guest. Returns when the guest's stdout closes (it exited) or the client leaves
/// (then the worker is killed so it does not orphan).
fn relay_interactive(
    mut stream: UnixStream,
    cout: Option<std::process::ChildStdout>,
    cin: Option<std::process::ChildStdin>,
    kill: Option<Arc<AtomicBool>>,
) -> io::Result<()> {
    let client_gone = Arc::new(AtomicBool::new(false));

    let mut wout = stream.try_clone()?;
    let gone1 = client_gone.clone();
    let h_out = thread::spawn(move || {
        let Some(mut out) = cout else { return };
        let mut buf = [0u8; 8192];
        loop {
            match out.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if write_frame(&mut wout, TAG_STDOUT, &buf[..n]).is_err() {
                        gone1.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }
    });

    let mut rin = stream.try_clone()?;
    let gone2 = client_gone.clone();
    let h_in = thread::spawn(move || {
        let Some(mut cin) = cin else { return };
        loop {
            match read_frame(&mut rin) {
                Ok(Some((TAG_STDIN, payload))) => {
                    if cin.write_all(&payload).and_then(|_| cin.flush()).is_err() {
                        break;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    gone2.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
    });

    // The guest closing stdout means it exited; a write failure means the client
    // left. Either way, stop.
    let _ = h_out.join();
    if client_gone.load(Ordering::Relaxed)
        && let Some(k) = &kill
    {
        k.store(true, Ordering::Relaxed); // the supervisor reaps the orphan
    }
    let _ = write_reply(&mut stream, &Reply::Exit { code: 0 });
    let _ = stream.shutdown(std::net::Shutdown::Both); // unblock the stdin reader
    let _ = h_in.join();
    Ok(())
}

/// Refill a template's warm pool to its target in the background. Stops early if
/// staging fails (e.g. the RAM budget is full), so the pool self-sizes to budget.
fn refill_pool(reg: Registry, counter: Arc<AtomicU64>, pool: Pool, template: String) {
    let target = pool_target();
    if std::mem::replace(&mut pool.locked().entry(template.clone()).or_default().refilling, true) {
        return;
    }
    thread::spawn(move || {
        while !is_full(&pool, &template, target) {
            let staged = reserve(&reg, &counter, &template, &fork_opts(&template))
                .ok()
                .and_then(|slot| spawn_paused(slot, &pool, &template).ok());
            let mut p = pool.locked();
            let entry = p.entry(template.clone()).or_default();
            match staged {
                Some(id) => entry.ready.push(id),
                None => {
                    entry.refilling = false;
                    break;
                }
            }
        }
    });
}

/// Whether `target` copies are ready. If so the refill is over, under the same lock:
/// whoever takes a copy next starts another.
fn is_full(pool: &Pool, template: &str, target: usize) -> bool {
    let mut p = pool.locked();
    let entry = p.entry(template.to_string()).or_default();
    let full = entry.ready.len() >= target;
    if full {
        entry.refilling = false;
    }
    full
}

/// How many warm forks to keep per template: `[fleet].pool_size`, default 1.
fn pool_target() -> usize {
    crate::manifest::Manifest::load()
        .and_then(|m| m.fleet.pool_size)
        .unwrap_or(1)
        .max(1)
}

// ---- daemon ----

/// Raise the open-file soft limit toward the hard cap. The daemon holds a control
/// socket (and transiently pipes) per live VM, so the default 1024 soft limit caps
/// the fleet around a few hundred VMs — well below where RAM binds. Best-effort:
/// failure just leaves the inherited limit.
fn raise_fd_limit() {
    // When the hard cap is "unlimited", pick a high concrete target instead — the
    // kernel rejects an infinite soft limit (and macOS caps it at maxfilesperproc).
    #[cfg(target_os = "macos")]
    const UNCAPPED_TARGET: libc::rlim_t = 24_576;
    #[cfg(target_os = "linux")]
    const UNCAPPED_TARGET: libc::rlim_t = 1 << 20;

    unsafe {
        let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
            return;
        }
        let target = if lim.rlim_max == libc::RLIM_INFINITY {
            UNCAPPED_TARGET
        } else {
            lim.rlim_max
        };
        if target <= lim.rlim_cur {
            return;
        }
        let newlim = libc::rlimit { rlim_cur: target, rlim_max: lim.rlim_max };
        if libc::setrlimit(libc::RLIMIT_NOFILE, &newlim) == 0 {
            log::info!("amberd: RLIMIT_NOFILE soft limit raised to {target}");
        }
    }
}

/// Samples kept per VM: twenty minutes at one a second.
const RSS_SAMPLES: usize = 1200;

/// Take one RSS sample of every live VM.
fn sample_rss(reg: &Registry) {
    for e in reg.locked().values_mut().filter(|e| e.info.pid != 0) {
        if e.rss_history.len() == RSS_SAMPLES {
            e.rss_history.pop_front();
        }
        e.rss_history.push_back(rss_bytes(e.info.pid));
    }
}

/// Create the socket's directory, open to its owner only. One that already exists is
/// left alone unless it is `ours`: `XDG_RUNTIME_DIR` can be a directory that other users
/// need, such as `/run`.
fn prepare_socket_dir(dir: &std::path::Path, ours: bool) -> io::Result<()> {
    if !dir.is_dir() || ours {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn serve() -> io::Result<()> {
    raise_fd_limit();
    let sock = proto::socket_path();
    if let Some(parent) = sock.parent() {
        prepare_socket_dir(parent, std::env::var_os("XDG_RUNTIME_DIR").is_none())?;
    }
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)?;
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    log::info!("amberd listening on {}", sock.display());

    let reg: Registry = Arc::new(Mutex::new(HashMap::new()));
    let counter = Arc::new(AtomicU64::new(0));
    let pool: Pool = Arc::new(Mutex::new(HashMap::new()));

    thread::spawn({
        let reg = reg.clone();
        move || loop {
            sample_rss(&reg);
            thread::sleep(Duration::from_secs(proto::HISTORY_INTERVAL_SECS));
        }
    });

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let reg = reg.clone();
        let counter = counter.clone();
        let pool = pool.clone();
        let sock = sock.clone();
        thread::spawn(move || {
            if let Err(e) = handle(stream, reg, counter, pool, &sock) {
                log::warn!("connection error: {e}");
            }
        });
    }
    Ok(())
}

/// Reject any peer whose effective uid is not ours: the socket runs arbitrary
/// images, so only the owner may drive it. The peer-uid syscall differs per OS
/// (macOS `getpeereid`, Linux `SO_PEERCRED`).
#[cfg(target_os = "macos")]
fn authorized(stream: &UnixStream) -> bool {
    let (mut uid, mut gid) = (0u32, 0u32);
    let ok = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0;
    ok && uid == unsafe { libc::geteuid() }
}

#[cfg(target_os = "linux")]
fn authorized(stream: &UnixStream) -> bool {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    } == 0;
    ok && cred.uid == unsafe { libc::geteuid() }
}

fn handle(
    mut stream: UnixStream,
    reg: Registry,
    counter: Arc<AtomicU64>,
    pool: Pool,
    sock: &std::path::Path,
) -> io::Result<()> {
    if !authorized(&stream) {
        let _ = write_reply(&mut stream, &Reply::Error { message: "unauthorized".into() });
        return Ok(());
    }
    let Some((tag, payload)) = read_frame(&mut stream)? else {
        return Ok(());
    };
    if tag != TAG_REQUEST {
        let _ = write_reply(&mut stream, &Reply::Error { message: "expected a request".into() });
        return Ok(());
    }
    let req: Request = match serde_json::from_slice(&payload) {
        Ok(r) => r,
        Err(e) => {
            let _ = write_reply(&mut stream, &Reply::Error { message: format!("bad request: {e}") });
            return Ok(());
        }
    };

    match req {
        Request::Templates => {
            let manifest = crate::manifest::Manifest::load().unwrap_or_default();
            let staged = pool.locked().iter().map(|(t, s)| (t.clone(), s.ready.len())).collect();
            let templates = list_templates(&manifest, staged);
            write_reply(
                &mut stream,
                &Reply::Templates { templates, pool_target: pool_target() },
            )?;
        }
        Request::History => {
            let series: Vec<(String, Vec<u64>)> = reg
                .locked()
                .values()
                .map(|e| (e.info.id.clone(), e.rss_history.iter().copied().collect()))
                .collect();
            write_reply(
                &mut stream,
                &Reply::History { series, interval_secs: proto::HISTORY_INTERVAL_SECS },
            )?;
        }
        Request::List => {
            // Snapshot under the lock, then sample RSS (a subprocess) unlocked.
            let mut vms: Vec<VmInfo> = reg.locked().values().map(|e| e.info.clone()).collect();
            for v in &mut vms {
                v.rss_bytes = rss_bytes(v.pid);
            }
            write_reply(&mut stream, &Reply::Vms { vms })?;
        }
        Request::Budget => {
            let pids: Vec<(u64, u32)> = {
                let g = reg.locked();
                g.values().map(|e| (e.info.ram_bytes, e.info.pid)).collect()
            };
            let used: u64 = pids.iter().map(|(ram, _)| ram).sum();
            let rss: u64 = pids.iter().map(|(_, pid)| rss_bytes(*pid)).sum();
            write_reply(
                &mut stream,
                &Reply::Budget { budget: ram_budget().unwrap_or(0), used, rss, machine: machine_ram() },
            )?;
        }
        Request::Balloon { id, mib } => {
            let mut frame = vec![amber_core::control::BALLOON];
            frame.extend_from_slice(&mib.to_le_bytes());
            let reply = control_op(&reg, &id, &frame, None);
            write_reply(&mut stream, &reply)?;
        }
        Request::Pause { id } => {
            let reply = control_op(&reg, &id, &[amber_core::control::PAUSE], Some(true));
            write_reply(&mut stream, &reply)?;
        }
        Request::Resume { id } => {
            let reply = control_op(&reg, &id, &[amber_core::control::RESUME], Some(false));
            write_reply(&mut stream, &reply)?;
        }
        Request::Fork { template, interactive } => {
            return handle_fork(stream, reg, counter, pool, template, interactive);
        }
        Request::Exec { template, cmd } => {
            return handle_exec(stream, reg, counter, pool, template, cmd);
        }
        Request::Kill { id } => {
            // Signal the owner thread; it kills and reaps the child it owns.
            let found = reg.locked().get(&id).map(|e| e.kill.clone());
            match found {
                Some(flag) => {
                    flag.store(true, Ordering::Relaxed);
                    write_reply(&mut stream, &Reply::Ok)?;
                }
                None => write_reply(&mut stream, &Reply::Error { message: format!("no such vm: {id}") })?,
            }
        }
        Request::Origin => {
            let reply = match std::env::current_dir() {
                Ok(dir) => Reply::Origin { dir, env: utf8_env(), vms: started_vms(&reg, &pool) },
                Err(e) => Reply::Error { message: format!("its directory is gone: {e}") },
            };
            write_reply(&mut stream, &reply)?;
        }
        Request::Shutdown => {
            write_reply(&mut stream, &Reply::Ok)?;
            // Kill every VM before exiting so detached ones aren't orphaned. Skip
            // pid 0 (reserved but not yet spawned): kill(0, …) would signal amberd's
            // whole process group, including amberd itself.
            for e in reg.locked().values() {
                if e.info.pid != 0 {
                    unsafe { libc::kill(e.info.pid as i32, libc::SIGKILL) };
                }
                // exit(0) below skips the per-worker supervisor cleanup, so unlink
                // each host-side vsock socket here or it leaks in /tmp.
                if let Some(v) = &e.vsock {
                    let _ = std::fs::remove_file(v);
                }
            }
            let _ = std::fs::remove_file(sock);
            log::info!("amberd shutting down");
            std::process::exit(0);
        }
        Request::RunOneShot { reference, argv, opts } => {
            run_one_shot(stream, reg, counter, pool, reference, argv, opts)?;
        }
        Request::RunDetached { reference, argv, opts } => {
            start_detached(stream, reg, counter, pool, reference, argv, opts)?;
        }
        Request::Logs { id } => {
            stream_logs(stream, &id)?;
        }
        Request::Attach { id } => {
            let console = reg.locked().get(&id).map(|e| e.console.clone());
            let message = match console {
                Some(Some(console)) => return console.attach(stream),
                Some(None) => format!("{id} was not started with 'run -d', so it has no console to attach to"),
                None => format!("no such vm: {id}"),
            };
            write_reply(&mut stream, &Reply::Error { message })?;
        }
    }
    Ok(())
}

fn logs_dir() -> std::path::PathBuf {
    crate::cache_dir().join("logs")
}

/// The first requested host port that cannot be bound, if any.
///
/// The VM binds these itself, and a failure there only reaches its log, after the
/// client has been told the VM started. This check is advisory: another process
/// can still take the port before the VM does.
pub fn busy_port(opts: &RunOpts) -> Option<String> {
    opts.ports.iter().find_map(|p| {
        // macOS lets a listener on one address share the port with one on every
        // address, so a holder of either kind shows up only when its own is tried.
        let e = [p.addr, Ipv4Addr::UNSPECIFIED, Ipv4Addr::LOCALHOST]
            .iter()
            .find_map(|addr| std::net::TcpListener::bind((*addr, p.host)).err())?;
        Some(format!("host port {} is not available: {e}", p.host))
    })
}

/// Like [`busy_port`], but also refuses a port promised to a VM that is still
/// booting and has not bound it yet.
fn port_conflict(reg: &Registry, opts: &RunOpts) -> Option<String> {
    let promised = opts.ports.iter().find_map(|p| {
        let g = reg.locked();
        let owner = g.values().find(|e| e.info.ports.iter().any(|q| q.host == p.host))?;
        Some(format!("host port {} is in use by {}", p.host, owner.info.id))
    });
    promised.or_else(|| busy_port(opts))
}

/// The worker process for one VM: this binary's internal subcommand, with the
/// VM's own options on top of the daemon's environment.
fn vm_command(reference: &str, argv: &[String], opts: &RunOpts) -> io::Result<Command> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("__vm").arg(reference);
    if !argv.is_empty() {
        cmd.arg("--").args(argv);
    }
    cmd.envs(opts.env());
    Ok(cmd)
}

/// Start a VM that keeps running after the client leaves; its stdout/stderr go to
/// `amber-cache/logs/<id>.log`. Replies with the id immediately.
fn start_detached(
    mut stream: UnixStream,
    reg: Registry,
    counter: Arc<AtomicU64>,
    pool: Pool,
    reference: String,
    argv: Vec<String>,
    opts: RunOpts,
) -> io::Result<()> {
    if let Some(message) = port_conflict(&reg, &opts) {
        return write_reply(&mut stream, &Reply::Error { message });
    }
    let slot = match reserve_with_evict(&reg, &counter, &pool, &reference, &opts) {
        Ok(x) => x,
        Err((budget, used, requested)) => {
            write_reply(&mut stream, &Reply::BudgetExceeded { budget, used, requested })?;
            return Ok(());
        }
    };

    let id = slot.id.clone();

    let dir = logs_dir();
    std::fs::create_dir_all(&dir)?;
    let log_path = dir.join(format!("{id}.log"));
    let log = std::fs::File::create(&log_path)?;
    let err = log.try_clone()?;

    let mut cmd = vm_command(&reference, &argv, &opts)?;
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(err);
    let (ctl_host, ctl_child) = attach_control(&mut cmd)?;
    let mut child = cmd.spawn()?;
    drop(ctl_child); // only the child holds its end now
    set_runtime(&reg, &id, child.id(), ctl_host);
    if let (Some(out), Some(keys)) = (child.stdout.take(), child.stdin.take()) {
        let console = Arc::new(Console {
            log: log_path,
            watchers: Mutex::new(Some(Vec::new())),
            keys: Mutex::new(keys),
        });
        if let Some(e) = reg.locked().get_mut(&id) {
            e.console = Some(console.clone());
        }
        thread::spawn(move || console.pump(out, log, LOG_MAX_BYTES));
    }

    // Background supervisor: reap on exit or kill, then deregister.
    thread::spawn(move || {
        let never = AtomicBool::new(false);
        let _ = supervise(&mut child, &slot.kill, &never);
    });

    write_reply(&mut stream, &Reply::Started { id, vsock: None })?;
    Ok(())
}

fn stream_logs(mut stream: UnixStream, id: &str) -> io::Result<()> {
    let path = logs_dir().join(format!("{id}.log"));
    match std::fs::read(&path) {
        Ok(bytes) => {
            write_frame(&mut stream, TAG_STDOUT, &bytes)?;
            write_reply(&mut stream, &Reply::Ok)?;
        }
        Err(_) => write_reply(&mut stream, &Reply::Error { message: format!("no logs for {id}") })?,
    }
    Ok(())
}

fn run_one_shot(
    mut stream: UnixStream,
    reg: Registry,
    counter: Arc<AtomicU64>,
    pool: Pool,
    reference: String,
    argv: Vec<String>,
    opts: RunOpts,
) -> io::Result<()> {
    if let Some(message) = port_conflict(&reg, &opts) {
        return write_reply(&mut stream, &Reply::Error { message });
    }
    let slot = match reserve_with_evict(&reg, &counter, &pool, &reference, &opts) {
        Ok(x) => x,
        Err((budget, used, requested)) => {
            write_reply(&mut stream, &Reply::BudgetExceeded { budget, used, requested })?;
            return Ok(());
        }
    };

    // Before the spawn: failing after it would leave the process unsupervised.
    let (mut to_client, mut from_client) = (stream.try_clone()?, stream.try_clone()?);

    // Spawn the per-VM worker process (same binary, internal subcommand).
    let mut cmd = vm_command(&reference, &argv, &opts)?;
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    let (ctl_host, ctl_child) = attach_control(&mut cmd)?;
    let mut child = cmd.spawn()?;
    drop(ctl_child); // only the child holds its end now
    set_runtime(&reg, &slot.id, child.id(), ctl_host);

    // `client_gone` is set when either relay sees the client disconnect, so the
    // supervisor below kills an otherwise-orphaned VM.
    let client_gone = Arc::new(AtomicBool::new(false));
    let cout = child.stdout.take();
    let cin = child.stdin.take();

    // stdout: child -> client.
    let h_out = {
        let gone = client_gone.clone();
        thread::spawn(move || {
            let Some(mut out) = cout else { return };
            let mut buf = [0u8; 8192];
            loop {
                match out.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if write_frame(&mut to_client, TAG_STDOUT, &buf[..n]).is_err() {
                            gone.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
            }
        })
    };

    // stdin: client -> child. EOF/error here means the client is gone.
    let h_in = {
        let gone = client_gone.clone();
        thread::spawn(move || {
            let Some(mut cin) = cin else { return };
            loop {
                match read_frame(&mut from_client) {
                    Ok(Some((TAG_STDIN, payload))) => {
                        if cin.write_all(&payload).and_then(|_| cin.flush()).is_err() {
                            break;
                        }
                    }
                    Ok(Some(_)) => {}
                    _ => {
                        gone.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        })
    };

    // Supervise: exit on guest shutdown, or kill the child if asked (rm) or if the
    // client disconnected.
    let code = supervise(&mut child, &slot.kill, &client_gone);
    drop(slot);

    // Tell the client, then close the socket so the relay threads unblock and join.
    let _ = write_reply(&mut stream, &Reply::Exit { code });
    let _ = stream.shutdown(Shutdown::Both);
    let _ = h_out.join();
    let _ = h_in.join();
    Ok(())
}

fn supervise(child: &mut Child, kill: &AtomicBool, client_gone: &AtomicBool) -> i32 {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code().unwrap_or(-1),
            Ok(None) => {}
            Err(_) => return -1,
        }
        if kill.load(Ordering::Relaxed) || client_gone.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return -1;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

// ---- clients ----

fn connect() -> Option<UnixStream> {
    UnixStream::connect(proto::socket_path()).ok()
}

/// Is a daemon reachable?
pub fn running() -> bool {
    connect().is_some()
}

/// Send a request and read one terminal reply (no streaming).
fn request(req: &Request) -> io::Result<Reply> {
    let mut s = connect().ok_or_else(|| io::Error::other("no amberd (run 'amber up')"))?;
    proto::write_request(&mut s, req)?;
    match read_frame(&mut s)? {
        Some((TAG_REPLY, payload)) => Ok(serde_json::from_slice(&payload)?),
        _ => Err(io::Error::other("unexpected reply")),
    }
}

/// Run via the daemon: forward our stdin, stream the guest's stdout to ours,
/// return the exit code.
pub fn run_client(reference: &str, argv: &[String], opts: RunOpts) -> io::Result<i32> {
    stream_client(&Request::RunOneShot {
        reference: reference.to_string(),
        argv: argv.to_vec(),
        opts,
    })
}

/// The full path of a template: the daemon runs in a directory of its own.
fn template_path(template: &str) -> io::Result<String> {
    let path = std::fs::canonicalize(template)
        .map_err(|e| io::Error::new(e.kind(), format!("template {template}: {e}")))?;
    Ok(path.to_string_lossy().into_owned())
}

/// Fork interactively from a template: stream the resumed guest's console.
pub fn fork_interactive(template: &str) -> io::Result<i32> {
    stream_client(&Request::Fork { template: template_path(template)?, interactive: true })
}

/// Run a fresh command in a fork of a ready-to-exec template: send `Exec`, then
/// stream the in-guest agent's stdout and stderr (kept distinct) to ours and
/// return the structured exit code. No in-band marker — the code arrives in the
/// terminal `Exit` reply. Our stdin follows as `TAG_STDIN` frames, an empty one at
/// its end, while the command runs: it is not waited for, since a program that
/// spawns us may leave us an idle stdin. A terminal is not read at all.
pub fn exec(template: &str, cmd: &str) -> io::Result<i32> {
    let template = template_path(template)?;
    let mut s = connect().ok_or_else(|| io::Error::other("no amberd (run 'amber up')"))?;
    proto::write_request(
        &mut s,
        &Request::Exec { template, cmd: cmd.to_string() },
    )?;
    let mut wr = s.try_clone()?;
    thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        let terminal = unsafe { libc::isatty(0) } == 1;
        loop {
            let n = if terminal { 0 } else { io::stdin().read(&mut buf).unwrap_or(0) };
            if write_frame(&mut wr, TAG_STDIN, &buf[..n]).is_err() || n == 0 {
                break;
            }
        }
    });

    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    loop {
        match read_frame(&mut s)? {
            Some((TAG_STDOUT, bytes)) => {
                stdout.write_all(&bytes)?;
                stdout.flush()?;
            }
            Some((TAG_STDERR, bytes)) => {
                stderr.write_all(&bytes)?;
                stderr.flush()?;
            }
            last => return final_code(last),
        }
    }
}

/// Send `req`, then relay our stdin to the VM and its stdout to ours until the
/// terminal Exit. Shared by interactive `run` and `fork`.
fn stream_client(req: &Request) -> io::Result<i32> {
    let mut s = connect().ok_or_else(|| io::Error::other("no amberd"))?;
    proto::write_request(&mut s, req)?;

    // Forward our stdin to the VM on a side thread; the process exiting on the
    // terminal Exit reply tears this down.
    if let Ok(mut wr) = s.try_clone() {
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                let n = unsafe { libc::read(0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                if n <= 0 {
                    break;
                }
                if write_frame(&mut wr, TAG_STDIN, &buf[..n as usize]).is_err() {
                    break;
                }
            }
        });
    }

    let mut stdout = io::stdout();
    loop {
        match read_frame(&mut s)? {
            Some((TAG_STDOUT, bytes)) => {
                stdout.write_all(&bytes)?;
                stdout.flush()?;
            }
            last => return final_code(last),
        }
    }
}

/// The exit code carried by the frame that ends a stream.
fn final_code(frame: Option<(u8, Vec<u8>)>) -> io::Result<i32> {
    let Some((TAG_REPLY, payload)) = frame else {
        return Err(io::Error::other("amberd closed the connection"));
    };
    match serde_json::from_slice(&payload)? {
        Reply::Exit { code } => Ok(code),
        Reply::Error { message } => Err(io::Error::other(message)),
        Reply::BudgetExceeded { budget, used, requested } => {
            Err(io::Error::other(budget_msg(budget, used, requested)))
        }
        _ => Err(io::Error::other("unexpected reply")),
    }
}

/// Start a detached VM; returns its id.
pub fn run_detached(reference: &str, argv: &[String], opts: RunOpts) -> io::Result<String> {
    match request(&Request::RunDetached {
        reference: reference.to_string(),
        argv: argv.to_vec(),
        opts,
    })? {
        Reply::Started { id, .. } => Ok(id),
        Reply::BudgetExceeded { budget, used, requested } => {
            Err(io::Error::other(budget_msg(budget, used, requested)))
        }
        Reply::Error { message } => Err(io::Error::other(message)),
        _ => Err(io::Error::other("unexpected reply")),
    }
}

/// How the daemon was started, and the VMs that stopping it would end.
pub struct Origin {
    pub dir: std::path::PathBuf,
    pub env: Vec<(String, String)>,
    pub vms: Vec<VmInfo>,
}

pub fn origin() -> io::Result<Origin> {
    match request(&Request::Origin)? {
        Reply::Origin { dir, env, vms } => Ok(Origin { dir, env, vms }),
        Reply::Error { message } => Err(io::Error::other(message)),
        _ => Err(io::Error::other("unexpected reply")),
    }
}

/// Fork a detached VM from a warm template; returns its id and vsock UDS base.
pub fn fork(template: &str) -> io::Result<(String, Option<String>)> {
    match request(&Request::Fork { template: template_path(template)?, interactive: false })? {
        Reply::Started { id, vsock } => Ok((id, vsock)),
        Reply::BudgetExceeded { budget, used, requested } => {
            Err(io::Error::other(budget_msg(budget, used, requested)))
        }
        Reply::Error { message } => Err(io::Error::other(message)),
        _ => Err(io::Error::other("unexpected reply")),
    }
}

/// Fleet RAM budget, cap-based usage, real RSS, and host RAM, in bytes.
pub fn budget() -> io::Result<(u64, u64, u64, u64)> {
    match request(&Request::Budget)? {
        Reply::Budget { budget, used, rss, machine } => Ok((budget, used, rss, machine)),
        Reply::Error { message } => Err(io::Error::other(message)),
        _ => Err(io::Error::other("unexpected reply")),
    }
}

fn budget_msg(budget: u64, used: u64, requested: u64) -> String {
    let mib = |b: u64| b / (1024 * 1024);
    format!(
        "BudgetExceeded: budget {} MiB, in use {} MiB, requested {} MiB",
        mib(budget),
        mib(used),
        mib(requested)
    )
}

/// Follow a VM's console, from its backlog until it exits.
pub fn logs_follow(id: &str) -> io::Result<()> {
    let mut s = connect().ok_or_else(|| io::Error::other("no amberd"))?;
    proto::write_request(&mut s, &Request::Attach { id: id.to_string() })?;
    let mut out = io::stdout();
    while let Some((tag, payload)) = read_frame(&mut s)? {
        match tag {
            TAG_STDOUT => {
                out.write_all(&payload)?;
                out.flush()?;
            }
            TAG_REPLY => {
                if let Ok(Reply::Error { message }) = serde_json::from_slice(&payload) {
                    return Err(io::Error::other(message));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Print a VM's captured log to our stdout.
pub fn logs(id: &str) -> io::Result<()> {
    let mut s = connect().ok_or_else(|| io::Error::other("no amberd"))?;
    proto::write_request(&mut s, &Request::Logs { id: id.to_string() })?;
    let mut stdout = io::stdout();
    loop {
        match read_frame(&mut s)? {
            Some((TAG_STDOUT, bytes)) => stdout.write_all(&bytes)?,
            Some((TAG_REPLY, payload)) => {
                return match serde_json::from_slice::<Reply>(&payload)? {
                    Reply::Error { message } => Err(io::Error::other(message)),
                    _ => Ok(()),
                };
            }
            _ => return Ok(()),
        }
    }
}

pub fn list() -> io::Result<Vec<VmInfo>> {
    match request(&Request::List)? {
        Reply::Vms { vms } => Ok(vms),
        Reply::Error { message } => Err(io::Error::other(message)),
        _ => Ok(Vec::new()),
    }
}

/// Ask a VM's balloon to reclaim toward `mib` MiB.
pub fn balloon(id: &str, mib: u64) -> io::Result<()> {
    match request(&Request::Balloon { id: id.to_string(), mib })? {
        Reply::Ok => Ok(()),
        Reply::Error { message } => Err(io::Error::other(message)),
        _ => Ok(()),
    }
}

pub fn kill(id: &str) -> io::Result<()> {
    match request(&Request::Kill { id: id.to_string() })? {
        Reply::Ok => Ok(()),
        Reply::Error { message } => Err(io::Error::other(message)),
        _ => Ok(()),
    }
}

/// Freeze a running VM in place.
pub fn pause(id: &str) -> io::Result<()> {
    match request(&Request::Pause { id: id.to_string() })? {
        Reply::Ok => Ok(()),
        Reply::Error { message } => Err(io::Error::other(message)),
        _ => Ok(()),
    }
}

/// Resume a paused VM.
pub fn resume(id: &str) -> io::Result<()> {
    match request(&Request::Resume { id: id.to_string() })? {
        Reply::Ok => Ok(()),
        Reply::Error { message } => Err(io::Error::other(message)),
        _ => Ok(()),
    }
}

pub fn shutdown() -> io::Result<()> {
    match connect() {
        Some(daemon) => shut_down(daemon),
        None => Ok(()),
    }
}

/// Ask the daemon to stop and wait until it has. It replies before it is done, and a
/// command that reached it in between would be lost.
fn shut_down(mut daemon: UnixStream) -> io::Result<()> {
    proto::write_request(&mut daemon, &Request::Shutdown)?;
    // Its end of the connection closes when it exits.
    match io::copy(&mut daemon, &mut io::sink()) {
        Err(e) if e.kind() != io::ErrorKind::ConnectionReset => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_entry(id: &str) -> VmEntry {
        VmEntry {
            info: VmInfo {
                id: id.to_string(),
                reference: "test".to_string(),
                pid: 0,
                started: 0,
                ram_bytes: 0,
                rss_bytes: 0,
                paused: false,
                ports: Vec::new(),
            },
            kill: Arc::new(AtomicBool::new(false)),
            control: None,
            stdout: None,
            stdin: None,
            vsock: None,
            stamp: None,
            console: None,
            rss_history: Default::default(),
        }
    }

    #[test]
    fn down_returns_only_once_the_daemon_is_gone() {
        let (client, mut daemon) = UnixStream::pair().unwrap();
        let gone = Arc::new(AtomicBool::new(false));
        let exited = gone.clone();
        let t = std::thread::spawn(move || {
            let (_, request) = read_frame(&mut daemon).unwrap().unwrap();
            assert!(matches!(serde_json::from_slice(&request), Ok(Request::Shutdown)));
            write_reply(&mut daemon, &Reply::Ok).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            exited.store(true, Ordering::SeqCst);
        });
        shut_down(client).unwrap();
        assert!(gone.load(Ordering::SeqCst));
        t.join().unwrap();
    }

    #[test]
    fn a_vm_command_carries_its_options() {
        let opts = RunOpts { no_net: true, ..Default::default() };
        let cmd = vm_command("alpine:3", &["true".to_string()], &opts).unwrap();
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, ["__vm", "alpine:3", "--", "true"]);
        assert!(cmd.get_envs().any(|(k, v)| k == "AMBER_NET" && v == Some("none".as_ref())));
    }

    #[test]
    fn an_explicit_ram_cap_is_what_admission_counts() {
        let reg: Registry = Arc::new(Mutex::new(HashMap::new()));
        let opts = RunOpts { ram_mib: Some(64), ..Default::default() };
        let slot = reserve(&reg, &AtomicU64::new(0), "alpine:3", &opts).unwrap();
        assert_eq!(reg.locked()[&slot.id].info.ram_bytes, 64 << 20);
    }

    #[test]
    fn a_vm_that_fails_to_start_gives_its_ram_back() {
        let reg: Registry = Default::default();
        let start = || -> io::Result<()> {
            let _slot = reserve(&reg, &AtomicU64::new(0), "alpine:3", &RunOpts::default()).unwrap();
            assert_eq!(reg.locked().len(), 1);
            Err(io::Error::other("no space for the log"))
        };
        assert!(start().is_err());
        assert!(reg.locked().is_empty());
    }

    #[test]
    fn a_fork_counts_as_much_ram_as_its_template() {
        let dir = std::env::temp_dir().join(format!("amber-fork-ram-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = 3 * DEFAULT_MEM_BYTES;
        let meta = amber_core::snapshot::Meta { mem_size: bytes, ..Default::default() };
        std::fs::write(dir.join("meta.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
        assert_eq!(fork_opts(dir.to_str().unwrap()).ram_bytes(), Some(bytes));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(fork_opts(dir.to_str().unwrap()).ram_bytes(), None, "not a template");
    }

    #[test]
    fn a_taken_host_port_is_reported() {
        assert_eq!(busy_port(&RunOpts::default()), None);
        for holder in ["0.0.0.0", "127.0.0.1"] {
            let held = std::net::TcpListener::bind((holder, 0)).unwrap();
            let host = held.local_addr().unwrap().port();
            for wanted in [format!("{host}:80"), format!("0.0.0.0:{host}:80")] {
                let opts = RunOpts { ports: vec![wanted.parse().unwrap()], ..Default::default() };
                let refusal = busy_port(&opts).expect("the port is taken");
                assert!(refusal.contains(&host.to_string()));
            }
        }
    }

    #[test]
    fn a_port_promised_to_a_booting_vm_is_taken() {
        let reg: Registry = Arc::new(Mutex::new(HashMap::new()));
        let opts = RunOpts { ports: vec!["8080:80".parse().unwrap()], ..Default::default() };
        let slot = reserve(&reg, &AtomicU64::new(0), "alpine:3", &opts).unwrap();
        let again = RunOpts { ports: vec!["8080:443".parse().unwrap()], ..Default::default() };
        assert!(port_conflict(&reg, &again).unwrap().contains(&slot.id));
    }

    /// A console whose guest is `cat`: it prints back whatever is typed.
    fn echo_console(name: &str) -> (Arc<Console>, std::process::ChildStdout, std::fs::File) {
        let mut cat =
            Command::new("cat").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let log = std::env::temp_dir().join(format!("amber-console-{}-{name}.log", std::process::id()));
        let file = std::fs::File::create(&log).unwrap();
        let console = Arc::new(Console {
            log,
            watchers: Mutex::new(Some(Vec::new())),
            keys: Mutex::new(cat.stdin.take().unwrap()),
        });
        let out = cat.stdout.take().unwrap();
        thread::spawn(move || cat.wait());
        (console, out, file)
    }

    /// Attach a client; the returned end is the client's.
    fn attach_to(console: &Arc<Console>) -> UnixStream {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let console = console.clone();
        thread::spawn(move || console.attach(theirs));
        ours
    }

    fn wait_for_watchers(console: &Console, n: usize) {
        for _ in 0..1000 {
            if console.watchers.locked().as_ref().map(Vec::len) == Some(n) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("never reached {n} watchers");
    }

    /// Everything the client is sent until the daemon hangs up.
    fn read_to_hangup(mut client: UnixStream) -> Vec<u8> {
        let mut all = Vec::new();
        while let Some((tag, payload)) = read_frame(&mut client).unwrap() {
            assert_eq!(tag, TAG_STDOUT);
            all.extend(payload);
        }
        all
    }

    #[test]
    fn attached_clients_type_and_see_the_same_console() {
        let (console, out, log) = echo_console("echo");
        let pump = thread::spawn({
            let console = console.clone();
            move || console.pump(out, log, LOG_MAX_BYTES)
        });
        let mut a = attach_to(&console);
        let b = attach_to(&console);
        wait_for_watchers(&console, 2);
        write_frame(&mut a, TAG_STDIN, b"hello").unwrap();
        for client in [&a, &b] {
            assert_eq!(read_frame(&mut &*client).unwrap(), Some((TAG_STDOUT, b"hello".to_vec())));
        }
        drop(b);
        wait_for_watchers(&console, 1);
        drop(a);
        wait_for_watchers(&console, 0);
        let _ = std::fs::remove_file(&console.log);
        drop(console);
        drop(pump);
    }

    #[test]
    fn a_client_gets_every_byte_once_and_is_hung_up_on_when_the_vm_exits() {
        let (console, _cat, log) = echo_console("once");
        let (mut guest, out) = UnixStream::pair().unwrap();
        let pump = thread::spawn({
            let console = console.clone();
            move || console.pump(out, log, LOG_MAX_BYTES)
        });
        let sent: Vec<u8> = (0..200_000u32).flat_map(u32::to_le_bytes).collect();
        let (early, late) = sent.split_at(sent.len() / 2);
        guest.write_all(early).unwrap();
        // Attach while output is flowing, so the backlog and the live part meet.
        let client = attach_to(&console);
        let reader = thread::spawn(move || read_to_hangup(client));
        wait_for_watchers(&console, 1);
        guest.write_all(late).unwrap();
        drop(guest);
        pump.join().unwrap();
        assert!(reader.join().unwrap() == sent, "bytes were lost, repeated or reordered");
        // Attaching after the exit still shows the log, and does not hang.
        assert!(read_to_hangup(attach_to(&console)) == sent);
        let _ = std::fs::remove_file(&console.log);
    }

    #[test]
    fn a_client_that_stops_reading_does_not_stall_the_guest() {
        let (console, _cat, log) = echo_console("stuck");
        let (mut guest, out) = UnixStream::pair().unwrap();
        let _stuck = attach_to(&console);
        wait_for_watchers(&console, 1);
        let done = {
            let (tx, rx) = std::sync::mpsc::channel();
            let console = console.clone();
            thread::spawn(move || {
                console.pump(out, log, LOG_MAX_BYTES);
                let _ = tx.send(());
            });
            rx
        };
        thread::spawn(move || guest.write_all(&vec![b'x'; 2 << 20]));
        assert!(done.recv_timeout(WATCHER_TIMEOUT * 5).is_ok(), "the guest's console is stuck");
        let _ = std::fs::remove_file(&console.log);
    }

    #[test]
    fn a_vm_log_rolls_over_instead_of_growing() {
        let (console, _cat, log) = echo_console("roll");
        let max = 64 * 1024;
        console.pump(io::repeat(b'x').take(10 * max), log, max);
        let old = console.log.with_extension("log.1");
        for path in [&console.log, &old] {
            let len = std::fs::metadata(path).unwrap().len();
            assert!(len > 0 && len <= max, "{} is {len} bytes", path.display());
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn rss_is_read_for_live_processes_only() {
        assert!(rss_bytes(std::process::id()) > 1 << 20);
        assert_eq!(rss_bytes(0), 0);
        let mut gone = Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        assert_eq!(rss_bytes(gone.id()), 0);
    }

    #[test]
    fn rss_history_is_bounded_and_skips_vms_not_yet_spawned() {
        let reg: Registry = Arc::new(Mutex::new(HashMap::new()));
        reg.locked().insert("booting".into(), fake_entry("booting"));
        let mut live = fake_entry("live");
        live.info.pid = std::process::id();
        live.rss_history = std::iter::repeat_n(1, RSS_SAMPLES).collect();
        reg.locked().insert("live".into(), live);
        sample_rss(&reg);
        let g = reg.locked();
        assert!(g["booting"].rss_history.is_empty());
        assert_eq!(g["live"].rss_history.len(), RSS_SAMPLES);
        assert!(*g["live"].rss_history.back().unwrap() > 1);
    }

    #[test]
    fn fork_vsock_base_is_deterministic_and_unique_per_id() {
        assert_eq!(fork_vsock_base(7, "vm1"), fork_vsock_base(7, "vm1"));
        assert_ne!(fork_vsock_base(7, "vm1"), fork_vsock_base(7, "vm2"));
        assert!(fork_vsock_base(7, "vm1").contains("vm1"));
    }

    #[test]
    fn a_stream_cut_short_is_not_a_success() {
        assert!(final_code(None).is_err());
        let exit = serde_json::to_vec(&Reply::Exit { code: 7 }).unwrap();
        assert_eq!(final_code(Some((TAG_REPLY, exit))).unwrap(), 7);
    }

    #[test]
    fn a_guest_that_stops_before_the_exit_frame_is_an_error() {
        let (mut agent, mut conn) = UnixStream::pair().unwrap();
        let (mut client, _out) = UnixStream::pair().unwrap();
        agent.write_all(&[1, 2, 0, 0, 0, b'h', b'i']).unwrap();
        agent.shutdown(Shutdown::Write).unwrap();
        assert!(exec_relay(&mut conn, &mut client, "true", true).is_err());
    }

    #[test]
    fn a_slow_guest_is_not_taken_for_one_with_an_old_agent() {
        let template: Stamp = vec![(1, 2, 3)];
        let ask = |greet_after: u64| {
            let (mut agent, mut conn) = UnixStream::pair().unwrap();
            let greeting = thread::spawn(move || {
                thread::sleep(Duration::from_millis(greet_after));
                agent.write_all(&[0; 5]).unwrap();
                agent
            });
            let takes_chunks = agent_takes_chunks(&mut conn, Some(template.clone())).unwrap();
            drop(greeting.join());
            takes_chunks
        };
        assert!(ask(400));
        // silent once: from then on the wait is short
        let (_agent, mut conn) = UnixStream::pair().unwrap();
        assert!(!agent_takes_chunks(&mut conn, Some(template.clone())).unwrap());
        let start = std::time::Instant::now();
        assert!(!agent_takes_chunks(&mut conn, Some(template.clone())).unwrap());
        assert!(start.elapsed() < AGENT_HELLO / 2);
        // a template taken for an old one by mistake recovers
        assert!(ask(0));
        assert!(ask(400));
    }

    fn read_block(r: &mut UnixStream) -> Vec<u8> {
        let mut len = [0u8; 4];
        r.read_exact(&mut len).unwrap();
        let mut bytes = vec![0u8; u32::from_le_bytes(len) as usize];
        r.read_exact(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn input_reaches_the_command_while_it_runs() {
        let (mut agent, mut conn) = UnixStream::pair().unwrap();
        let (mut client, mut out) = UnixStream::pair().unwrap();
        let relay = thread::spawn(move || exec_relay(&mut conn, &mut client, "cat", true));

        assert_eq!(read_block(&mut agent), b"cat");
        let mut marker = [0u8; 4];
        agent.read_exact(&mut marker).unwrap();
        assert_eq!(marker, INPUT_IN_CHUNKS.to_le_bytes());
        // output first: the command does not wait for the input to be complete
        agent.write_all(&[1, 2, 0, 0, 0, b'h', b'i']).unwrap();
        assert_eq!(read_frame(&mut out).unwrap().unwrap(), (TAG_STDOUT, b"hi".to_vec()));
        for chunk in [&b"one"[..], b"two", b""] {
            write_frame(&mut out, TAG_STDIN, chunk).unwrap();
            assert_eq!(read_block(&mut agent), chunk);
        }
        agent.write_all(&[3, 4, 0, 0, 0, 7, 0, 0, 0]).unwrap();
        assert_eq!(relay.join().unwrap().unwrap(), 7);
    }

    #[test]
    fn a_command_is_abandoned_when_its_client_leaves() {
        let (_agent, mut conn) = UnixStream::pair().unwrap();
        let (mut client, mut out) = UnixStream::pair().unwrap();
        write_frame(&mut out, TAG_STDIN, b"").unwrap();
        drop(out);
        assert!(exec_relay(&mut conn, &mut client, "sleep 99", true).is_err());
    }

    #[test]
    fn an_agent_without_chunks_gets_its_input_in_one_piece() {
        let (mut agent, mut conn) = UnixStream::pair().unwrap();
        let (mut client, mut out) = UnixStream::pair().unwrap();
        for chunk in [&b"one"[..], b"two", b""] {
            write_frame(&mut out, TAG_STDIN, chunk).unwrap();
        }
        let relay = thread::spawn(move || exec_relay(&mut conn, &mut client, "cat", false));
        assert_eq!(read_block(&mut agent), b"cat");
        assert_eq!(read_block(&mut agent), b"onetwo");
        agent.write_all(&[3, 4, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(relay.join().unwrap().unwrap(), 0);
    }

    #[test]
    fn too_much_input_for_an_old_agent_is_an_error() {
        let (mut client, mut out) = UnixStream::pair().unwrap();
        let sender = thread::spawn(move || {
            let chunk = vec![0u8; 1 << 20];
            while write_frame(&mut out, TAG_STDIN, &chunk).is_ok() {}
        });
        assert!(collect_input(&mut client).is_err());
        drop(client);
        sender.join().unwrap();
    }

    #[test]
    fn evict_one_pooled_removes_entry_and_signals_kill() {
        let reg: Registry = Arc::new(Mutex::new(HashMap::new()));
        let pool: Pool = Arc::new(Mutex::new(HashMap::new()));
        let e = fake_entry("vm1");
        let kill = e.kill.clone();
        reg.locked().insert("vm1".to_string(), e);
        pool.locked().entry("tmpl".to_string()).or_default().ready.push("vm1".to_string());

        assert!(evict_one_pooled(&reg, &pool));
        assert!(!reg.locked().contains_key("vm1"));
        assert!(kill.load(Ordering::Relaxed), "supervisor must be told to reap");
    }

    /// A template directory and a pool that holds one copy of it, `vm1`.
    fn pooled_template(name: &str) -> (String, Registry, Pool, Arc<AtomicBool>) {
        let dir = std::env::temp_dir().join(format!("amber-pool-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["mem.bin", "cpu.json"] {
            std::fs::write(dir.join(f), f).unwrap();
        }
        let template = dir.to_string_lossy().into_owned();
        let mut entry = fake_entry("vm1");
        entry.stamp = template_stamp(&template);
        let kill = entry.kill.clone();
        let reg: Registry = Arc::new(Mutex::new(HashMap::from([("vm1".to_string(), entry)])));
        let pool: Pool = Default::default();
        pool.locked().entry(template.clone()).or_default().ready.push("vm1".to_string());
        (template, reg, pool, kill)
    }

    #[test]
    fn a_ready_copy_is_taken_once() {
        let (template, reg, pool, kill) = pooled_template("ready");
        assert_eq!(take_pooled(&reg, &pool, &template).as_deref(), Some("vm1"));
        assert_eq!(take_pooled(&reg, &pool, &template), None);
        assert!(!kill.load(Ordering::Relaxed) && reg.locked().contains_key("vm1"));
        std::fs::remove_dir_all(template).unwrap();
    }

    #[test]
    fn a_copy_of_a_replaced_template_is_stopped_not_used() {
        for file in ["mem.bin", "cpu.json"] {
            let (template, reg, pool, kill) = pooled_template(file);
            let path = std::path::Path::new(&template).join(file);
            std::fs::write(path.with_extension("new"), "rebuilt").unwrap();
            std::fs::rename(path.with_extension("new"), &path).unwrap();
            assert_eq!(take_pooled(&reg, &pool, &template), None);
            assert!(kill.load(Ordering::Relaxed) && reg.locked().is_empty());
            std::fs::remove_dir_all(template).unwrap();
        }
    }

    #[test]
    fn a_copy_of_a_deleted_template_is_stopped_not_used() {
        let (template, reg, pool, kill) = pooled_template("deleted");
        std::fs::remove_dir_all(&template).unwrap();
        assert_eq!(take_pooled(&reg, &pool, &template), None);
        assert!(kill.load(Ordering::Relaxed) && reg.locked().is_empty());
    }

    #[test]
    fn a_refill_ends_only_when_the_pool_is_full() {
        let (template, _, pool, _) = pooled_template("full");
        pool.locked().get_mut(&template).unwrap().refilling = true;
        assert!(!is_full(&pool, &template, 2));
        assert!(pool.locked()[&template].refilling);
        assert!(is_full(&pool, &template, 1));
        assert!(!pool.locked()[&template].refilling);
        std::fs::remove_dir_all(template).unwrap();
    }

    #[test]
    fn evict_one_pooled_is_false_when_pool_empty() {
        let reg: Registry = Arc::new(Mutex::new(HashMap::new()));
        let pool: Pool = Arc::new(Mutex::new(HashMap::new()));
        assert!(!evict_one_pooled(&reg, &pool));
    }

    #[test]
    fn poisoned_registry_still_serves() {
        // M3: a thread panicking under the registry lock poisons the Mutex. The
        // daemon must keep managing VMs instead of every later op panicking.
        let reg: Registry = Arc::new(Mutex::new(HashMap::new()));
        reg.locked().insert("vm1".to_string(), fake_entry("vm1"));

        let r2 = reg.clone();
        let _ = std::thread::spawn(move || {
            let _g = r2.lock().unwrap();
            panic!("boom while holding the registry lock");
        })
        .join();

        assert!(reg.lock().is_err(), "mutex should be poisoned by the panic");
        // The recovering accessor still works and preserves prior state.
        assert!(reg.locked().contains_key("vm1"));
        assert!(!release(&reg, "vm1")); // still callable, no panic
    }

    #[test]
    fn release_is_false_without_a_control_channel() {
        let reg: Registry = Arc::new(Mutex::new(HashMap::new()));
        reg.locked().insert("vm1".to_string(), fake_entry("vm1"));
        assert!(!release(&reg, "vm1")); // control is None
        assert!(!release(&reg, "missing"));
    }

    #[test]
    fn socket_dir_is_private_but_a_shared_one_keeps_its_mode() {
        let mode = |d: &std::path::Path| d.metadata().unwrap().permissions().mode() & 0o777;
        let dir = std::env::temp_dir().join(format!("amber-sockdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        prepare_socket_dir(&dir, false).unwrap();
        assert_eq!(mode(&dir), 0o700, "a new directory is private");

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare_socket_dir(&dir, false).unwrap();
        assert_eq!(mode(&dir), 0o755, "someone else's directory is untouched");

        prepare_socket_dir(&dir, true).unwrap();
        assert_eq!(mode(&dir), 0o700, "our own directory is made private again");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn templates_show_the_forks_staged_for_their_directory() {
        let manifest: crate::manifest::Manifest =
            toml::from_str("[template.py]\nimage = \"python:3\"\nvcpus = 2").unwrap();
        let staged = [("/t/box".to_string(), 1), ("/t/cold".to_string(), 0)].into();
        let list = list_templates(&manifest, staged);
        let seen: Vec<_> = list.iter().map(|t| (t.name.as_str(), t.warm, t.vcpus)).collect();
        assert_eq!(seen, [("py", None, 2), ("/t/box", Some(1), 1), ("/t/cold", Some(0), 1)]);
    }
}
