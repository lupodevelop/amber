//! The amberd control protocol: length-prefixed frames over a unix socket.
//!
//! A frame is `[tag: u8][len: u32 LE][payload: len bytes]`. Control frames carry
//! JSON ([`Request`]/[`Reply`]); the `Stdout` frame carries raw guest output so
//! binary console data passes through untouched. One request per connection;
//! a `RunOneShot` then streams `Stdout` frames followed by a terminal `Reply`.

use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::net::Ipv4Addr;
use std::path::PathBuf;

pub const TAG_REQUEST: u8 = 1;
pub const TAG_REPLY: u8 = 2;
pub const TAG_STDOUT: u8 = 3;
pub const TAG_STDIN: u8 = 4;
/// Guest stderr, kept distinct from stdout (the vsock exec path carries both).
pub const TAG_STDERR: u8 = 5;

/// Reject frames larger than this. Control frames are small and stdout chunks are
/// 8 KiB; the cap stops a malformed length from forcing a huge allocation.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Default control-socket path. macOS rarely sets `XDG_RUNTIME_DIR`, so fall back
/// to a per-uid subdirectory of the temp dir (created 0700 by the daemon) so the
/// socket is not world-accessible.
pub fn socket_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        PathBuf::from(dir).join("amber.sock")
    } else {
        let uid = unsafe { libc::getuid() };
        std::env::temp_dir().join(format!("amber-{uid}")).join("amber.sock")
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "op")]
pub enum Request {
    /// Cast a VM, run argv, stream I/O, discard.
    RunOneShot {
        reference: String,
        argv: Vec<String>,
        #[serde(default)]
        opts: RunOpts,
    },
    /// Cast a VM that keeps running in the background; output goes to its log.
    RunDetached {
        reference: String,
        argv: Vec<String>,
        #[serde(default)]
        opts: RunOpts,
    },
    /// Send a VM's captured log so far, then close. One-shot, for `amber logs`.
    Logs { id: String },
    /// Attach to a detached VM's console: the backlog, then every byte as it is
    /// printed, until the VM exits or the client leaves. `TAG_STDIN` frames from
    /// the client are typed into the guest.
    Attach { id: String },
    /// List live VMs.
    List,
    /// Report the fleet RAM budget and usage.
    Budget,
    /// Ask a VM's balloon to reclaim toward `mib` MiB (active reclaim).
    Balloon { id: String, mib: u64 },
    /// Freeze a running VM in place (vcpu parks; RAM/registers intact).
    Pause { id: String },
    /// Resume a paused VM.
    Resume { id: String },
    /// Fork a VM from a warm template (a snapshot directory): hand off a
    /// pre-staged paused worker if the pool has one, else stage one now.
    /// `interactive` streams the resumed guest's console I/O to the client (like
    /// `RunOneShot`); otherwise the fork is detached and only its id is returned.
    Fork { template: String, interactive: bool },
    /// Run one command in a fork of a template over the vsock exec channel: the
    /// in-guest agent runs it under `sh -c`, and its stdout/stderr/exit-code come
    /// back as distinct frames (no in-band marker). Non-interactive, one-shot. The
    /// client sends the command's stdin as `TAG_STDIN` frames, an empty one at the end.
    Exec { template: String, cmd: String },
    /// Kill a VM by id.
    Kill { id: String },
    /// Stop the daemon.
    Shutdown,
    /// What it takes to start the daemon again as it is, and the machines it would end.
    Origin,
    /// The daemon's RSS samples for every live VM: one series each, oldest first,
    /// at `HISTORY_INTERVAL_SECS` apart. The daemon samples whether or not anyone
    /// is watching, so a client that starts late still gets the backlog.
    History,
    /// Templates from the manifest and the warm-pool state behind them.
    Templates,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "kind")]
pub enum Reply {
    /// Terminal reply for RunOneShot: the guest process exit code.
    Exit { code: i32 },
    /// A detached VM was started, with its id. `vsock` is the host-side Unix
    /// socket base for a forked VM's guest↔host channel (None for other starts):
    /// connect it and send `CONNECT <port>\n` to reach a guest port.
    Started {
        id: String,
        #[serde(default)]
        vsock: Option<String>,
    },
    /// The live VM list.
    Vms { vms: Vec<VmInfo> },
    /// The fleet RAM budget and usage, in bytes (`budget` 0 = unlimited). `used`
    /// is the cap-based reservation (what admission counts); `rss` is the real
    /// resident footprint of the live VMs; `machine` is total host RAM, so the
    /// host headroom outside the fleet ceiling is visible.
    Budget { budget: u64, used: u64, rss: u64, machine: u64 },
    /// Admission refused to protect the budget. All values in bytes.
    BudgetExceeded { budget: u64, used: u64, requested: u64 },
    /// The daemon's directory and environment, and its VMs without the copies of
    /// templates it keeps ready.
    Origin { dir: PathBuf, env: Vec<(String, String)>, vms: Vec<VmInfo> },
    /// Generic acknowledgement.
    Ok,
    /// A structured error.
    Error { message: String },
    /// RSS samples per VM id, in bytes, oldest first.
    History { series: Vec<(String, Vec<u64>)>, interval_secs: u64 },
    /// Manifest templates, and built ones with their warm pools.
    Templates { templates: Vec<TemplateInfo>, pool_target: usize },
}

/// Per-VM options a client may set at launch. They apply to that VM alone;
/// anything unset keeps the default.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct RunOpts {
    /// Guest CPUs (`AMBER_VCPUS`). None leaves the default.
    #[serde(default)]
    pub vcpus: Option<u32>,
    /// RAM cap in MiB (`AMBER_MEM`). None leaves the default.
    #[serde(default)]
    pub ram_mib: Option<u64>,
    /// Host:guest port forwards (`AMBER_PORTS`).
    #[serde(default)]
    pub ports: Vec<PortMap>,
    /// Disable guest networking (`AMBER_NET=none`).
    #[serde(default)]
    pub no_net: bool,
}

impl RunOpts {
    /// The RAM cap in bytes, if one was asked for. Zero counts as unset, which is
    /// how the VM process reads it too.
    pub fn ram_bytes(&self) -> Option<u64> {
        self.ram_mib.filter(|m| *m > 0).map(|m| m.saturating_mul(1 << 20))
    }

    /// The environment variables that carry these options to the VM process.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        let mut env = Vec::new();
        if let Some(v) = self.vcpus {
            env.push(("AMBER_VCPUS", v.to_string()));
        }
        if let Some(b) = self.ram_bytes() {
            env.push(("AMBER_MEM", b.to_string()));
        }
        if self.no_net {
            env.push(("AMBER_NET", "none".to_string()));
        }
        if !self.ports.is_empty() {
            let list: Vec<String> = self.ports.iter().map(PortMap::to_string).collect();
            env.push(("AMBER_PORTS", list.join(",")));
        }
        env
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortMap {
    /// The host address it listens on: this machine only, unless asked otherwise.
    #[serde(default = "this_machine")]
    pub addr: Ipv4Addr,
    pub host: u16,
    pub guest: u16,
}

fn this_machine() -> Ipv4Addr {
    Ipv4Addr::LOCALHOST
}

impl std::fmt::Display for PortMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.addr != this_machine() {
            write!(f, "{}:", self.addr)?;
        }
        write!(f, "{}:{}", self.host, self.guest)
    }
}

impl std::str::FromStr for PortMap {
    type Err = String;

    /// `[address:]host:guest`, or a bare port meaning the same on both sides.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let port = |p: &str| p.trim().parse::<u16>().map_err(|_| format!("bad port {p:?}"));
        let (addr, ports) = match s.trim().split(':').count() {
            3 => {
                let (addr, ports) = s.trim().split_once(':').unwrap();
                (addr.parse().map_err(|_| format!("bad address {addr:?}"))?, ports)
            }
            _ => (this_machine(), s),
        };
        let (host, guest) = ports.split_once(':').unwrap_or((ports, ports));
        Ok(PortMap { addr, host: port(host)?, guest: port(guest)? })
    }
}

/// A template from `amber.toml`, or a built one that `fork` has used.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TemplateInfo {
    pub name: String,
    pub image: String,
    /// Per-VM RAM ceiling in bytes, as the template declares it.
    pub ram_bytes: u64,
    pub vcpus: u32,
    /// Warm forks staged in the pool. None for an `amber.toml` entry: only a built
    /// template has a pool.
    pub warm: Option<usize>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct VmInfo {
    pub id: String,
    pub reference: String,
    pub pid: u32,
    /// Unix epoch seconds when the VM was started, for `ps` age.
    pub started: u64,
    /// RAM this VM is accounted at against the fleet budget, in bytes.
    pub ram_bytes: u64,
    /// Real resident memory of the VM process, sampled when listed (0 otherwise).
    pub rss_bytes: u64,
    /// Whether the VM is currently paused (frozen via `pause`).
    #[serde(default)]
    pub paused: bool,
    /// Port forwards this VM was started with, so a client can say how to reach it.
    #[serde(default)]
    pub ports: Vec<PortMap>,
}

/// How often the daemon samples each VM's RSS for [`Request::History`].
pub const HISTORY_INTERVAL_SECS: u64 = 1;

/// Current Unix time in whole seconds.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn write_frame(w: &mut impl Write, tag: u8, payload: &[u8]) -> io::Result<()> {
    w.write_all(&[tag])?;
    w.write_all(&(payload.len() as u32).to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

/// Read one frame. Returns None on a clean EOF at a frame boundary.
pub fn read_frame(r: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut tag = [0u8; 1];
    match r.read_exact(&mut tag) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some((tag[0], payload)))
}

pub fn write_request(w: &mut impl Write, req: &Request) -> io::Result<()> {
    let json = serde_json::to_vec(req)?;
    write_frame(w, TAG_REQUEST, &json)
}

pub fn write_reply(w: &mut impl Write, reply: &Reply) -> io::Result<()> {
    let json = serde_json::to_vec(reply)?;
    write_frame(w, TAG_REPLY, &json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn read_frame_round_trips() {
        let mut buf = Vec::new();
        write_frame(&mut buf, TAG_STDOUT, b"hello").unwrap();
        let (tag, payload) = read_frame(&mut Cursor::new(buf)).unwrap().unwrap();
        assert_eq!(tag, TAG_STDOUT);
        assert_eq!(payload, b"hello");
    }

    #[test]
    fn started_reply_round_trips_vsock() {
        for v in [None, Some("/tmp/amber-fork-9-vm1.sock".to_string())] {
            let r = Reply::Started { id: "vm1".to_string(), vsock: v.clone() };
            let back: Reply = serde_json::from_slice(&serde_json::to_vec(&r).unwrap()).unwrap();
            match back {
                Reply::Started { id, vsock } => {
                    assert_eq!(id, "vm1");
                    assert_eq!(vsock, v);
                }
                _ => panic!("wrong variant"),
            }
        }
    }

    #[test]
    fn started_reply_without_vsock_field_defaults_to_none() {
        // A pre-upgrade daemon omits the field; it must still decode.
        let back: Reply = serde_json::from_str(r#"{"kind":"Started","id":"vm1"}"#).unwrap();
        assert!(matches!(back, Reply::Started { vsock: None, .. }));
    }

    #[test]
    fn read_frame_clean_eof_is_none() {
        assert!(read_frame(&mut Cursor::new(Vec::new())).unwrap().is_none());
    }

    #[test]
    fn read_frame_truncated_header_errors() {
        // A tag byte with no length following is a torn frame, not a clean EOF.
        assert!(read_frame(&mut Cursor::new(vec![TAG_REQUEST])).is_err());
    }

    #[test]
    fn read_frame_oversized_len_is_rejected() {
        let mut buf = vec![TAG_REQUEST];
        buf.extend_from_slice(&((MAX_FRAME as u32) + 1).to_le_bytes());
        assert!(read_frame(&mut Cursor::new(buf)).is_err());
    }

    #[test]
    fn read_frame_partial_payload_errors() {
        let mut buf = vec![TAG_REQUEST];
        buf.extend_from_slice(&10u32.to_le_bytes());
        buf.extend_from_slice(b"abc"); // only 3 of the promised 10 bytes
        assert!(read_frame(&mut Cursor::new(buf)).is_err());
    }

    #[test]
    fn port_maps_round_trip_through_their_text_form() {
        use std::str::FromStr;
        let local = Ipv4Addr::LOCALHOST;
        let every = Ipv4Addr::UNSPECIFIED;
        for (text, map, back) in [
            ("8080:80", PortMap { addr: local, host: 8080, guest: 80 }, "8080:80"),
            ("22", PortMap { addr: local, host: 22, guest: 22 }, "22:22"),
            ("0.0.0.0:8080:80", PortMap { addr: every, host: 8080, guest: 80 }, "0.0.0.0:8080:80"),
        ] {
            assert_eq!(PortMap::from_str(text).unwrap(), map);
            assert_eq!(map.to_string(), back);
        }
        for bad in ["8080:", "99999:80", "lan:8080:80", ":8080:80", "0.0.0.0:80", "1.2.3.4:1:2:3"] {
            assert!(PortMap::from_str(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_port_map_without_an_address_is_local() {
        // As written by a client that predates the address.
        let map: PortMap = serde_json::from_str(r#"{"host":8080,"guest":80}"#).unwrap();
        assert_eq!(map.addr, Ipv4Addr::LOCALHOST);
    }

    #[test]
    fn a_run_request_without_opts_still_decodes() {
        // Frames written by a pre-upgrade client carry no `opts` field.
        let json = r#"{"op":"RunDetached","reference":"alpine:3","argv":[]}"#;
        let back: Request = serde_json::from_str(json).unwrap();
        match back {
            Request::RunDetached { opts, .. } => {
                assert!(opts.ports.is_empty() && opts.vcpus.is_none() && !opts.no_net)
            }
            _ => panic!("wrong variant"),
        }
    }

    #[test]
    fn only_the_options_that_were_set_reach_the_vm() {
        assert!(RunOpts::default().env().is_empty());
        let opts = RunOpts {
            vcpus: Some(2),
            ram_mib: Some(256),
            ports: vec!["8080:80".parse().unwrap(), "0.0.0.0:22:22".parse().unwrap()],
            no_net: true,
        };
        let env: std::collections::HashMap<_, _> = opts.env().into_iter().collect();
        assert_eq!(env["AMBER_VCPUS"], "2");
        assert_eq!(env["AMBER_MEM"], (256u64 << 20).to_string());
        assert_eq!(env["AMBER_NET"], "none");
        assert_eq!(env["AMBER_PORTS"], "8080:80,0.0.0.0:22:22");
    }

    #[test]
    fn a_ram_cap_never_wraps_to_a_small_one() {
        let cap = |m| RunOpts { ram_mib: Some(m), ..Default::default() }.ram_bytes();
        assert_eq!(cap(u64::MAX), Some(u64::MAX));
        assert_eq!(cap(0), None);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// Whatever arrives and wherever the stream ends, a frame is read as it was sent
    /// or not at all.
    #[kani::proof]
    #[kani::unwind(10)]
    fn a_frame_is_read_whole_or_not_at_all() {
        let bytes: [u8; 8] = kani::any();
        let end: usize = kani::any_where(|n| *n <= bytes.len());
        let sent = &bytes[..end];
        match read_frame(&mut &*sent) {
            Ok(Some((tag, payload))) => {
                let len = u32::from_le_bytes([sent[1], sent[2], sent[3], sent[4]]) as usize;
                assert!(tag == sent[0] && payload.len() == len);
                assert!(payload == sent[5..5 + len]);
            }
            Ok(None) => assert!(end == 0),
            Err(_) => assert!(end > 0),
        }
        kani::cover!(end == 8 && sent[1] == 3);
    }
}
