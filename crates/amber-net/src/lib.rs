//! Host-side network backends behind amber-core's `NetBackend` seam.
//!
//! Each strategy is feature-gated so its dependencies stay opt-in. The default is
//! a userspace netstack (smoltcp): amber is the gateway (10.0.0.1) and the guest a
//! static 10.0.0.2; smoltcp answers ARP and ICMP for the gateway and proxies the
//! guest's TCP to host sockets via destination NAT. gvproxy/vmnet/tap slot in
//! behind the same seam.

use amber_core::NetBackend;

/// Build the named backend, or None if unknown / its feature is off.
pub fn backend(kind: &str) -> Option<Box<dyn NetBackend>> {
    match kind {
        #[cfg(feature = "smoltcp-backend")]
        "smoltcp" => Some(Box::new(smoltcp_backend::SmoltcpBackend::new())),
        _ => None,
    }
}

#[cfg(feature = "smoltcp-backend")]
mod smoltcp_backend {
    use amber_core::NetBackend;
    use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
    use smoltcp::phy::{Device, DeviceCapabilities, Medium};
    use smoltcp::socket::{tcp, udp};
    use smoltcp::time::Instant;
    use smoltcp::wire::{
        EthernetAddress, EthernetFrame, EthernetProtocol, HardwareAddress, IpAddress, IpCidr,
        IpEndpoint, IpListenEndpoint, IpProtocol, Ipv4Address, Ipv4Packet, TcpPacket,
    };
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;


    const GATEWAY: Ipv4Address = Ipv4Address::new(10, 0, 0, 1);
    const GUEST: Ipv4Address = Ipv4Address::new(10, 0, 0, 2);
    const MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    const MTU: usize = 1500;
    /// Caps on guest-driven growth: each flow holds 128 KiB of smoltcp buffers, each
    /// in-flight DNS query a host UDP socket. Past the cap new ones are dropped, so a
    /// hostile guest can't exhaust host RAM/fds.
    const MAX_FLOWS: usize = 256;
    const MAX_PENDING_DNS: usize = 256;
    /// How long a DNS query waits for its reply, as long as the usual guest resolver
    /// does before it asks again.
    const DNS_TIMEOUT: Duration = Duration::from_secs(5);
    /// Frames held in each direction. A guest that sends without posting receive
    /// buffers fills the outgoing side first, then its own frames are dropped.
    const MAX_FRAMES: usize = 1024;

    /// Whether the guest is forbidden from dialing `ip`. Loopback, link-local
    /// (cloud metadata), and the unspecified/broadcast/documentation ranges are
    /// always refused; private/LAN ranges are refused unless the operator opts in
    /// with AMBER_NET_ALLOW_PRIVATE=1.
    fn egress_blocked(ip: Ipv4Addr) -> bool {
        if ip.is_loopback()
            || ip.is_link_local()
            || ip.is_broadcast()
            || ip.is_unspecified()
            || ip.is_documentation()
        {
            return true;
        }
        if ip.is_private() {
            return std::env::var("AMBER_NET_ALLOW_PRIVATE").as_deref() != Ok("1");
        }
        false
    }

    type Frames = Arc<Mutex<VecDeque<Vec<u8>>>>;

    struct Bridge {
        rx: Frames,
        tx: Frames,
    }
    struct RxTok(Vec<u8>);
    struct TxTok(Frames);

    impl Device for Bridge {
        type RxToken<'a> = RxTok;
        type TxToken<'a> = TxTok;
        fn receive(&mut self, t: Instant) -> Option<(RxTok, TxTok)> {
            // Handling a frame may produce a reply, so it waits until there is room.
            let tx = self.transmit(t)?;
            let frame = self.rx.lock().unwrap().pop_front()?;
            Some((RxTok(frame), tx))
        }
        fn transmit(&mut self, _t: Instant) -> Option<TxTok> {
            // None makes smoltcp hold its data back, so nothing is lost when full.
            let room = self.tx.lock().unwrap().len() < MAX_FRAMES;
            room.then(|| TxTok(self.tx.clone()))
        }
        fn capabilities(&self) -> DeviceCapabilities {
            let mut c = DeviceCapabilities::default();
            c.medium = Medium::Ethernet;
            c.max_transmission_unit = MTU;
            c
        }
    }
    impl smoltcp::phy::RxToken for RxTok {
        fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
            f(&self.0)
        }
    }
    impl smoltcp::phy::TxToken for TxTok {
        fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
            let mut buf = vec![0u8; len];
            let r = f(&mut buf);
            self.0.lock().unwrap().push_back(buf);
            r
        }
    }

    /// The outcome of a host connection attempt running on its own thread.
    type Dial = std::sync::mpsc::Receiver<std::io::Result<TcpStream>>;

    /// One proxied TCP connection. The guest connects to `ext_ip:ext_port`; we NAT
    /// the destination to the gateway's own IP and a unique `eph` port so smoltcp
    /// accepts it on a socket it owns, and bridge that socket to the host stream.
    struct Flow {
        guest_port: u16,
        ext_ip: Ipv4Addr,
        ext_port: u16,
        eph: u16,
        handle: SocketHandle,
        /// The host connection, once it completes. `connecting` carries it from the
        /// connect thread so the vcpu never blocks on a slow or dead destination.
        host: Option<Host>,
        connecting: Option<Dial>,
    }

    /// A DNS query the gateway forwarded to the host resolver, awaiting its reply
    /// to relay back to the guest endpoint that asked.
    struct DnsQuery {
        host: UdpSocket,
        guest: IpEndpoint,
        sent: std::time::Instant,
    }

    pub struct SmoltcpBackend {
        iface: Interface,
        device: Bridge,
        sockets: SocketSet<'static>,
        flows: Vec<Flow>,
        dns: SocketHandle,
        pending_dns: Vec<DnsQuery>,
        /// Inbound (host->guest) port-forwards: host listeners hand accepted
        /// connections here; the netstack dials the guest and we bridge them.
        accepted: Arc<Mutex<VecDeque<(TcpStream, u16)>>>,
        inbound: Vec<(SocketHandle, Host)>,
        has_listeners: bool,
        next_eph: u16,
        start: std::time::Instant,
        /// Upstream DNS the gateway forwards guest queries to. The host's own
        /// resolver (from /etc/resolv.conf) when available — a fixed public DNS
        /// is wrong on networks that block it — else 1.1.1.1.
        resolver: SocketAddr,
    }

    /// Parse `[address:]host:guest` into where to listen and the guest port. Without
    /// an address only this machine can connect.
    fn parse_forward(s: &str) -> Option<(SocketAddr, u16)> {
        let (host, guest) = s.trim().rsplit_once(':')?;
        let addr = match host.split_once(':') {
            Some(_) => host.parse().ok()?,
            None => SocketAddr::from((Ipv4Addr::LOCALHOST, host.parse().ok()?)),
        };
        Some((addr, guest.parse().ok()?))
    }

    /// The host's first usable nameserver (`/etc/resolv.conf`), else `1.1.1.1`.
    /// Loopback entries are skipped: the gateway's forwarding socket lives on the
    /// host, so 127.0.0.1 would hit the host's own (often absent) :53 listener.
    fn host_resolver() -> SocketAddr {
        std::fs::read_to_string("/etc/resolv.conf")
            .ok()
            .and_then(|s| {
                s.lines()
                    .filter_map(|l| l.strip_prefix("nameserver "))
                    .filter_map(|a| a.trim().parse::<Ipv4Addr>().ok())
                    .find(|ip| !ip.is_loopback())
                    .map(|ip| SocketAddr::from((ip, 53)))
            })
            .unwrap_or_else(|| SocketAddr::from(([1, 1, 1, 1], 53)))
    }

    /// The host end of a proxied connection, and which directions are over.
    struct Host {
        stream: TcpStream,
        read_done: bool,
        write_done: bool,
    }

    impl Host {
        fn new(stream: TcpStream) -> Self {
            let _ = stream.set_nonblocking(true);
            Host { stream, read_done: false, write_done: false }
        }
    }

    /// Bridge bytes between a smoltcp socket and its host stream (shared by
    /// outbound and inbound flows), and pass each side's close on to the other.
    fn bridge(sock: &mut tcp::Socket, host: &mut Host) {
        if sock.can_recv() {
            let written = sock.recv(|data| match host.stream.write(data) {
                Ok(n) => (n, Ok(())),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (0, Ok(())),
                Err(e) => (0, Err(e)),
            });
            if let Ok(Err(_)) = written {
                // Nobody will take the guest's data any more: reset its connection.
                sock.abort();
                return;
            }
        }
        use tcp::State::{CloseWait, Closing, LastAck, TimeWait};
        let guest_closed = matches!(sock.state(), CloseWait | Closing | LastAck | TimeWait);
        if guest_closed && !sock.can_recv() && !host.write_done {
            host.write_done = true;
            let _ = host.stream.shutdown(Shutdown::Write);
        }
        if sock.can_send() && !host.read_done {
            // Read no more than the send buffer can take: bytes already read from the
            // host have nowhere else to wait. can_send() means there is room, so an
            // empty read is always EOF.
            let mut buf = [0u8; 32 * 1024];
            let room = (sock.send_capacity() - sock.send_queue()).min(buf.len());
            match host.stream.read(&mut buf[..room]) {
                Ok(n) if n > 0 => {
                    let _ = sock.send_slice(&buf[..n]);
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                _ => {
                    host.read_done = true;
                    sock.close();
                }
            }
        }
    }

    /// Remove a closed socket. One that was aborted keeps its remote endpoint until its
    /// reset has been sent, and stays until then.
    fn remove_finished(sockets: &mut SocketSet, handle: SocketHandle) -> bool {
        let sock = sockets.get::<tcp::Socket>(handle);
        let finished = sock.state() == tcp::State::Closed && sock.remote_endpoint().is_none();
        if finished {
            sockets.remove(handle);
        }
        finished
    }

    /// (src, dst, src_port, dst_port, syn, ack) of an Ethernet/IPv4/TCP frame.
    fn tcp_tuple(frame: &[u8]) -> Option<(Ipv4Addr, Ipv4Addr, u16, u16, bool, bool)> {
        let eth = EthernetFrame::new_checked(frame).ok()?;
        if eth.ethertype() != EthernetProtocol::Ipv4 {
            return None;
        }
        let ip = Ipv4Packet::new_checked(eth.payload()).ok()?;
        if ip.next_header() != IpProtocol::Tcp {
            return None;
        }
        let src = Ipv4Addr::from(ip.src_addr().octets());
        let dst = Ipv4Addr::from(ip.dst_addr().octets());
        let tcp = TcpPacket::new_checked(ip.payload()).ok()?;
        Some((src, dst, tcp.src_port(), tcp.dst_port(), tcp.syn(), tcp.ack()))
    }

    /// Rewrite the IPv4 src/dst address and the TCP src/dst port in place, fixing
    /// both checksums. `None` leaves a field unchanged.
    fn rewrite(frame: &mut [u8], new_src: Option<Ipv4Address>, new_dst: Option<Ipv4Address>, new_sport: Option<u16>, new_dport: Option<u16>) {
        if frame.len() < 14 {
            return;
        }
        let (_, l3) = frame.split_at_mut(14);
        let ihl = match Ipv4Packet::new_checked(&l3[..]) {
            Ok(p) => p.header_len() as usize,
            Err(_) => return,
        };
        let (ip_bytes, tcp_bytes) = l3.split_at_mut(ihl);
        let mut ip = Ipv4Packet::new_unchecked(ip_bytes);
        if let Some(s) = new_src {
            ip.set_src_addr(s);
        }
        if let Some(d) = new_dst {
            ip.set_dst_addr(d);
        }
        let src_ip = IpAddress::Ipv4(ip.src_addr());
        let dst_ip = IpAddress::Ipv4(ip.dst_addr());
        ip.fill_checksum();

        let mut tcp = TcpPacket::new_unchecked(tcp_bytes);
        if let Some(p) = new_sport {
            tcp.set_src_port(p);
        }
        if let Some(p) = new_dport {
            tcp.set_dst_port(p);
        }
        tcp.fill_checksum(&src_ip, &dst_ip);
    }

    impl SmoltcpBackend {
        pub fn new() -> Self {
            let rx: Frames = Arc::new(Mutex::new(VecDeque::new()));
            let tx: Frames = Arc::new(Mutex::new(VecDeque::new()));
            let mut device = Bridge { rx, tx };
            let config = Config::new(HardwareAddress::Ethernet(EthernetAddress(MAC)));
            let mut iface = Interface::new(config, &mut device, Instant::from_millis(0));
            iface.update_ip_addrs(|addrs| {
                let _ = addrs.push(IpCidr::new(IpAddress::Ipv4(GATEWAY), 24));
            });

            // A UDP socket on the gateway's own :53 — the guest's nameserver. No NAT
            // needed: the destination is the gateway's address, so smoltcp accepts.
            let mut sockets = SocketSet::new(Vec::new());
            let mut dns_sock = udp::Socket::new(
                udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 16], vec![0u8; 16 * 1024]),
                udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 16], vec![0u8; 16 * 1024]),
            );
            let _ = dns_sock.bind(IpListenEndpoint { addr: Some(IpAddress::Ipv4(GATEWAY)), port: 53 });
            let dns = sockets.add(dns_sock);

            // Inbound port-forwards from AMBER_PORTS="[addr:]host:guest,...": one
            // host listener per mapping, accepted connections queued for the netstack.
            let accepted: Arc<Mutex<VecDeque<(TcpStream, u16)>>> = Arc::new(Mutex::new(VecDeque::new()));
            let mut has_listeners = false;
            for m in std::env::var("AMBER_PORTS").unwrap_or_default().split(',').filter(|s| !s.is_empty()) {
                let Some((addr, gp)) = parse_forward(m) else {
                    log::warn!("net: ignoring the port forward {m:?}");
                    continue;
                };
                match TcpListener::bind(addr) {
                    Ok(listener) => {
                        has_listeners = true;
                        let q = accepted.clone();
                        std::thread::spawn(move || {
                            for stream in listener.incoming().flatten() {
                                q.lock().unwrap().push_back((stream, gp));
                            }
                        });
                        log::info!("net: forwarding {addr} -> guest :{gp}");
                    }
                    Err(e) => log::warn!("net: cannot listen on {addr}: {e}"),
                }
            }

            SmoltcpBackend {
                iface,
                device,
                sockets,
                flows: Vec::new(),
                dns,
                pending_dns: Vec::new(),
                accepted,
                inbound: Vec::new(),
                has_listeners,
                next_eph: 40000,
                start: std::time::Instant::now(),
                resolver: host_resolver(),
            }
        }

        /// Dial the guest for each freshly accepted host connection, then bridge.
        fn accept_inbound(&mut self) {
            let pending: Vec<(TcpStream, u16)> = self.accepted.lock().unwrap().drain(..).collect();
            for (stream, gport) in pending {
                self.next_eph = self.next_eph.wrapping_add(1).max(40000);
                let eph = self.next_eph;
                let mut sock = tcp::Socket::new(
                    tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
                    tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
                );
                let r = sock.connect(self.iface.context(), (IpAddress::Ipv4(GUEST), gport), (IpAddress::Ipv4(GATEWAY), eph));
                if r.is_ok() {
                    let handle = self.sockets.add(sock);
                    self.inbound.push((handle, Host::new(stream)));
                } else {
                    log::debug!("net: inbound dial to guest:{gport} failed: {r:?}");
                }
            }
        }

        fn pump_inbound(&mut self) {
            for (handle, host) in &mut self.inbound {
                let sock = self.sockets.get_mut::<tcp::Socket>(*handle);
                bridge(sock, host);
            }
            let sockets = &mut self.sockets;
            self.inbound.retain(|(h, _)| !remove_finished(sockets, *h));
        }

        /// Forward DNS queries the guest sent to the gateway out to the host
        /// resolver, and relay replies back. UDP, stateless, one host socket per
        /// in-flight query (matched back to its guest endpoint).
        fn pump_dns(&mut self) {
            // guest -> resolver
            loop {
                let sock = self.sockets.get_mut::<udp::Socket>(self.dns);
                let (payload, guest) = match sock.recv() {
                    Ok((data, meta)) => (data.to_vec(), meta.endpoint),
                    Err(_) => break,
                };
                if self.pending_dns.len() >= MAX_PENDING_DNS {
                    continue; // too many queries in flight: drop (the guest retries)
                }
                if let Ok(h) = UdpSocket::bind("0.0.0.0:0") {
                    let _ = h.set_nonblocking(true);
                    if h.connect(self.resolver).is_ok() && h.send(&payload).is_ok() {
                        self.pending_dns.push(DnsQuery { host: h, guest, sent: std::time::Instant::now() });
                    }
                }
            }
            // resolver -> guest
            let sock = self.sockets.get_mut::<udp::Socket>(self.dns);
            self.pending_dns.retain_mut(|q| {
                let mut buf = [0u8; 2048];
                match q.host.recv(&mut buf) {
                    Ok(n) => {
                        let _ = sock.send_slice(&buf[..n], q.guest);
                        false
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        q.sent.elapsed() < DNS_TIMEOUT
                    }
                    Err(_) => false,
                }
            });
        }

        fn now(&self) -> Instant {
            Instant::from_micros(self.start.elapsed().as_micros() as i64)
        }
        fn poll_iface(&mut self) {
            let now = self.now();
            self.iface.poll(now, &mut self.device, &mut self.sockets);
        }

        /// On a fresh SYN to a new destination, connect the host and open a smoltcp
        /// socket on the gateway IP + a fresh ephemeral port to terminate the
        /// guest's (NAT-rewritten) connection.
        fn maybe_open_flow(&mut self, frame: &[u8]) {
            let Some((src, dst, sport, dport, syn, ack)) = tcp_tuple(frame) else { return };
            if !syn || ack || src != Ipv4Addr::from(GUEST.octets()) {
                return;
            }
            if self.flows.iter().any(|f| f.guest_port == sport && f.ext_ip == dst && f.ext_port == dport) {
                return;
            }
            if self.flows.len() >= MAX_FLOWS {
                log::warn!("net: flow cap ({MAX_FLOWS}) reached, dropping SYN to {dst}:{dport}");
                return;
            }
            // Egress policy: a sandboxed guest must not be able to dial the host's
            // own services or internal network. Block loopback / link-local (cloud
            // metadata at 169.254.169.254) / private ranges by default; private is
            // opt-in via AMBER_NET_ALLOW_PRIVATE=1 for users who want LAN access.
            if egress_blocked(dst) {
                log::warn!("net: blocked egress to {dst}:{dport}");
                return;
            }
            // Connect on a thread so the vcpu is never blocked; the stream arrives
            // over the channel and the flow starts forwarding once it lands.
            let (tx, rx) = std::sync::mpsc::channel();
            let addr = SocketAddr::from((dst, dport));
            std::thread::spawn(move || {
                let _ = tx.send(TcpStream::connect_timeout(&addr, Duration::from_secs(5)));
            });
            self.open_flow(sport, dst, dport, rx);
        }

        fn open_flow(&mut self, sport: u16, dst: Ipv4Addr, dport: u16, dial: Dial) {
            self.next_eph = self.next_eph.wrapping_add(1).max(40000);
            let eph = self.next_eph;
            let mut sock = tcp::Socket::new(
                tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
                tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
            );
            if sock.listen((IpAddress::Ipv4(GATEWAY), eph)).is_err() {
                return;
            }
            let handle = self.sockets.add(sock);
            self.flows.push(Flow {
                guest_port: sport,
                ext_ip: dst,
                ext_port: dport,
                eph,
                handle,
                host: None,
                connecting: Some(dial),
            });
        }

        fn pump_flows(&mut self) {
            for flow in &mut self.flows {
                let sock = self.sockets.get_mut::<tcp::Socket>(flow.handle);

                // Resolve a still-connecting host (non-blocking).
                if flow.host.is_none() {
                    match flow.connecting.as_ref().map(|rx| rx.try_recv()) {
                        Some(Ok(Ok(s))) => {
                            flow.host = Some(Host::new(s));
                            flow.connecting = None;
                        }
                        Some(Ok(Err(_))) | Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                            // Connect failed: tear the guest side down.
                            flow.connecting = None;
                            sock.abort();
                        }
                        _ => {} // still connecting; leave guest data buffered in smoltcp
                    }
                }
                let Some(host) = flow.host.as_mut() else { continue };
                bridge(sock, host);
            }
            // Frames still queued need their flow to be translated back.
            if !self.device.tx.lock().unwrap().is_empty() {
                return;
            }
            let sockets = &mut self.sockets;
            self.flows.retain(|flow| !remove_finished(sockets, flow.handle));
        }

        /// Rewrite a guest->external TCP frame so its destination is the gateway IP
        /// and the flow's ephemeral port (smoltcp then owns the destination).
        fn dnat_in(&self, frame: &mut [u8]) {
            let Some((src, dst, sport, dport, _, _)) = tcp_tuple(frame) else { return };
            if src != Ipv4Addr::from(GUEST.octets()) {
                return;
            }
            if let Some(f) = self.flows.iter().find(|f| f.guest_port == sport && f.ext_ip == dst && f.ext_port == dport) {
                rewrite(frame, None, Some(GATEWAY), None, Some(f.eph));
            }
        }

        /// Rewrite a gateway->guest reply so its source looks like the external
        /// host the guest connected to (undo the DNAT).
        fn dnat_out(&self, frame: &mut [u8]) {
            let Some((src, dst, sport, dport, _, _)) = tcp_tuple(frame) else { return };
            if src != Ipv4Addr::from(GATEWAY.octets()) || dst != Ipv4Addr::from(GUEST.octets()) {
                return;
            }
            if let Some(f) = self.flows.iter().find(|f| f.eph == sport && f.guest_port == dport) {
                let ext = Ipv4Address::from(f.ext_ip.octets());
                rewrite(frame, Some(ext), None, Some(f.ext_port), None);
            }
        }
    }

    impl NetBackend for SmoltcpBackend {
        fn send(&mut self, frame: &[u8]) {
            // Drop like a full network card would: the guest's TCP retransmits.
            if self.device.rx.lock().unwrap().len() >= MAX_FRAMES {
                return;
            }
            self.maybe_open_flow(frame);
            let mut f = frame.to_vec();
            self.dnat_in(&mut f);
            self.device.rx.lock().unwrap().push_back(f);
            self.poll_iface();
            self.pump_flows();
            self.pump_dns();
            self.poll_iface();
        }
        fn poll(&mut self) -> Option<Vec<u8>> {
            self.poll_iface();
            self.accept_inbound();
            self.pump_flows();
            self.pump_inbound();
            self.pump_dns();
            self.poll_iface();
            let mut f = self.device.tx.lock().unwrap().pop_front()?;
            self.dnat_out(&mut f);
            Some(f)
        }
        fn mac(&self) -> [u8; 6] {
            MAC
        }
        fn wants_poll(&self) -> bool {
            // Keep polling while there is work or any inbound listener (so accepted
            // connections are dialed promptly even when the guest is otherwise idle).
            self.has_listeners
                || !self.flows.is_empty()
                || !self.inbound.is_empty()
                || !self.pending_dns.is_empty()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use smoltcp::phy::ChecksumCapabilities;
        use smoltcp::wire::{
            ArpOperation, ArpPacket, ArpRepr, Ipv4Repr, TcpControl, TcpRepr, TcpSeqNumber,
        };

        #[test]
        fn egress_policy_blocks_host_and_internal_targets() {
            // Always refused: no legitimate sandbox egress to these.
            assert!(egress_blocked(Ipv4Addr::new(127, 0, 0, 1)), "loopback");
            assert!(egress_blocked(Ipv4Addr::new(169, 254, 169, 254)), "cloud metadata");
            assert!(egress_blocked(Ipv4Addr::new(0, 0, 0, 0)), "unspecified");
            // Private/LAN refused by default (AMBER_NET_ALLOW_PRIVATE unset here).
            assert!(egress_blocked(Ipv4Addr::new(192, 168, 1, 10)), "private lan");
            assert!(egress_blocked(Ipv4Addr::new(10, 0, 0, 1)), "nat gateway");
            // Public internet is allowed.
            assert!(!egress_blocked(Ipv4Addr::new(8, 8, 8, 8)), "public dns");
            assert!(!egress_blocked(Ipv4Addr::new(93, 184, 216, 34)), "public host");
        }

        /// Build an Ethernet/IPv4/TCP frame with correct checksums.
        fn build(src: Ipv4Address, dst: Ipv4Address, sport: u16, dport: u16, ctrl: TcpControl) -> Vec<u8> {
            let tcp_repr = TcpRepr {
                src_port: sport,
                dst_port: dport,
                control: ctrl,
                seq_number: TcpSeqNumber(1),
                ack_number: None,
                window_len: 1024,
                window_scale: None,
                max_seg_size: None,
                sack_permitted: false,
                sack_ranges: [None, None, None],
                timestamp: None,
                payload: &[],
            };
            let ip_repr = Ipv4Repr {
                src_addr: src,
                dst_addr: dst,
                next_header: IpProtocol::Tcp,
                payload_len: tcp_repr.buffer_len(),
                hop_limit: 64,
            };
            // buffer_len() is the header only (smoltcp emits no IP options), so the
            // frame is eth(14) + IP header + TCP segment.
            let tcp_off = 14 + ip_repr.buffer_len();
            let mut buf = vec![0u8; tcp_off + tcp_repr.buffer_len()];
            {
                let mut eth = EthernetFrame::new_unchecked(&mut buf);
                eth.set_src_addr(EthernetAddress([2, 2, 2, 2, 2, 2]));
                eth.set_dst_addr(EthernetAddress(MAC));
                eth.set_ethertype(EthernetProtocol::Ipv4);
            }
            let src_ip = IpAddress::Ipv4(src);
            let dst_ip = IpAddress::Ipv4(dst);
            let caps = ChecksumCapabilities::default();
            {
                let mut ip = Ipv4Packet::new_unchecked(&mut buf[14..]);
                ip_repr.emit(&mut ip, &caps);
            }
            {
                let mut tcp = TcpPacket::new_unchecked(&mut buf[tcp_off..]);
                tcp_repr.emit(&mut tcp, &src_ip, &dst_ip, &caps);
            }
            buf
        }

        /// Re-validate both header checksums (new_checked only checks structure).
        fn checksums_ok(frame: &[u8]) -> bool {
            let eth = EthernetFrame::new_checked(frame).unwrap();
            let ip = Ipv4Packet::new_checked(eth.payload()).unwrap();
            if !ip.verify_checksum() {
                return false;
            }
            let src = IpAddress::Ipv4(ip.src_addr());
            let dst = IpAddress::Ipv4(ip.dst_addr());
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            tcp.verify_checksum(&src, &dst)
        }

        fn arp_request() -> Vec<u8> {
            let guest_mac = EthernetAddress([2, 0, 0, 0, 0, 9]);
            let arp = ArpRepr::EthernetIpv4 {
                operation: ArpOperation::Request,
                source_hardware_addr: guest_mac,
                source_protocol_addr: GUEST,
                target_hardware_addr: EthernetAddress([0; 6]),
                target_protocol_addr: GATEWAY,
            };
            let mut buf = vec![0u8; 14 + arp.buffer_len()];
            let mut eth = EthernetFrame::new_unchecked(&mut buf);
            eth.set_src_addr(guest_mac);
            eth.set_dst_addr(EthernetAddress::BROADCAST);
            eth.set_ethertype(EthernetProtocol::Arp);
            arp.emit(&mut ArpPacket::new_unchecked(eth.payload_mut()));
            buf
        }

        /// Every request earns a reply, and the guest reads none of them. Both queues
        /// stop at their cap, and the link works again once the guest reads.
        #[test]
        fn a_guest_that_never_reads_cannot_grow_the_queues() {
            let mut net = SmoltcpBackend::new();
            let queued = |net: &SmoltcpBackend| {
                (net.device.tx.lock().unwrap().len(), net.device.rx.lock().unwrap().len())
            };
            for _ in 0..3 * MAX_FRAMES {
                net.send(&arp_request());
            }
            assert_eq!(queued(&net), (MAX_FRAMES, MAX_FRAMES));

            // Requests already accepted are still answered.
            assert_eq!(std::iter::from_fn(|| net.poll()).count(), 2 * MAX_FRAMES);
            assert_eq!(queued(&net), (0, 0));
            net.send(&arp_request());
            assert!(net.poll().is_some());
        }

        /// A guest with a TCP server on port 80, and a host client connected to it.
        struct Link {
            net: SmoltcpBackend,
            device: Bridge,
            guest: Interface,
            sockets: SocketSet<'static>,
            server: SocketHandle,
            deadline: std::time::Instant,
        }

        impl Link {
            fn new() -> (Self, TcpStream) {
                let net = SmoltcpBackend::new();
                let mut device = Bridge { rx: Arc::default(), tx: Arc::default() };
                let mac = EthernetAddress([2, 0, 0, 0, 0, 9]);
                let config = Config::new(HardwareAddress::Ethernet(mac));
                let mut guest = Interface::new(config, &mut device, net.now());
                guest.update_ip_addrs(|a| a.push(IpCidr::new(IpAddress::Ipv4(GUEST), 24)).unwrap());
                let buffer = || tcp::SocketBuffer::new(vec![0u8; 64 * 1024]);
                let mut server = tcp::Socket::new(buffer(), buffer());
                server.listen(80).unwrap();
                let mut sockets = SocketSet::new(Vec::new());
                let server = sockets.add(server);

                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                net.accepted.lock().unwrap().push_back((listener.accept().unwrap().0, 80));
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                (Link { net, device, guest, sockets, server, deadline }, client)
            }

            /// Carry frames both ways once, and return the guest's server socket.
            fn step(&mut self) -> &mut tcp::Socket<'static> {
                while let Some(frame) = self.net.poll() {
                    self.device.rx.lock().unwrap().push_back(frame);
                }
                self.guest.poll(self.net.now(), &mut self.device, &mut self.sockets);
                while let Some(frame) = self.device.tx.lock().unwrap().pop_front() {
                    self.net.send(&frame);
                }
                assert!(std::time::Instant::now() < self.deadline, "stalled");
                self.sockets.get_mut(self.server)
            }
        }

        /// A guest that reads slower than the host sends keeps the send buffer
        /// nearly full. Every byte must still arrive, in order.
        #[test]
        fn a_slow_guest_receives_every_byte() {
            let (mut link, mut client) = Link::new();
            // Each word holds its own index, so a gap shows up wherever it falls.
            let sent: Vec<u8> = (0..256 * 1024u32).flat_map(u32::to_le_bytes).collect();
            let data = sent.clone();
            let writer = std::thread::spawn(move || client.write_all(&data));

            let mut received = Vec::new();
            loop {
                let sock = link.step();
                if sock.can_recv() {
                    let mut chunk = [0u8; 4000];
                    let n = sock.recv_slice(&mut chunk).unwrap();
                    received.extend_from_slice(&chunk[..n]);
                } else if sock.state() == tcp::State::CloseWait {
                    break;
                }
            }

            writer.join().unwrap().unwrap();
            assert_eq!(received.len(), sent.len());
            assert!(received == sent, "bytes arrived out of order");
        }

        /// The host client keeps its side open and only reads: it must see the end of
        /// the stream when the guest closes, after everything the guest sent.
        #[test]
        fn the_host_sees_the_guest_close() {
            let (mut link, mut client) = Link::new();
            while !link.step().can_send() {}
            let sock = link.step();
            sock.send_slice(b"bye").unwrap();
            sock.close();
            let reader = std::thread::spawn(move || {
                let mut got = Vec::new();
                client.read_to_end(&mut got).map(|_| got)
            });
            while !reader.is_finished() {
                link.step();
            }
            assert_eq!(reader.join().unwrap().unwrap(), b"bye");
            while !link.net.inbound.is_empty() {
                link.step();
            }
        }

        /// The client ends its request by closing one direction, and waits for the
        /// answer on the other.
        #[test]
        fn an_answer_can_follow_a_half_close() {
            let (mut link, mut client) = Link::new();
            client.write_all(b"ping").unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            while link.step().state() != tcp::State::CloseWait {}
            let sock = link.step();
            assert_eq!(sock.recv(|d| (d.len(), d.to_vec())).unwrap(), b"ping");
            sock.send_slice(b"pong").unwrap();
            sock.close();
            let started = std::time::Instant::now();
            let reader = std::thread::spawn(move || {
                let mut got = Vec::new();
                client.read_to_end(&mut got).map(|_| got)
            });
            while !reader.is_finished() {
                link.step();
            }
            assert_eq!(reader.join().unwrap().unwrap(), b"pong");
            assert!(started.elapsed() < Duration::from_secs(3));
        }

        /// The mirror of a slow guest: what the host does not take yet has to wait.
        #[test]
        fn a_slow_host_receives_every_byte() {
            let (mut link, mut client) = Link::new();
            let sent: Vec<u8> = (0..512 * 1024u32).flat_map(u32::to_le_bytes).collect();
            let total = sent.len();
            let reader = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                let mut got = vec![0; total];
                client.read_exact(&mut got).map(|()| (client, got))
            });
            let mut rest = &sent[..];
            while !reader.is_finished() {
                let sock = link.step();
                if sock.can_send() {
                    rest = &rest[sock.send_slice(rest).unwrap()..];
                }
            }
            let (_client, got) = reader.join().unwrap().unwrap();
            assert!(got == sent, "bytes lost or out of order");
            assert_eq!(link.step().state(), tcp::State::Established);
        }

        /// Dropping a client that has unread data resets its connection.
        #[test]
        fn the_guest_sees_the_host_reset() {
            let (mut link, client) = Link::new();
            while !link.step().can_send() {}
            link.step().send_slice(b"unread").unwrap();
            client.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
            while client.peek(&mut [0; 6]).is_err() {
                link.step();
            }
            drop(client);
            while link.step().state() == tcp::State::Established {}
        }

        /// The client is gone while the guest is still sending.
        #[test]
        fn a_guest_sending_to_a_closed_host_is_cut_off() {
            let (mut link, client) = Link::new();
            while !link.step().can_send() {}
            drop(client);
            while link.step().state() != tcp::State::Closed {
                let sock = link.step();
                if sock.can_send() {
                    sock.send_slice(&[7; 4096]).unwrap();
                }
            }
        }

        #[test]
        fn the_guest_is_told_when_the_host_cannot_connect() {
            let (mut link, _client) = Link::new();
            let (tx, dial) = std::sync::mpsc::channel();
            let there = Ipv4Addr::new(93, 184, 216, 34);
            link.net.open_flow(50000, there, 80, dial);
            link.guest.routes_mut().add_default_ipv4_route(GATEWAY).unwrap();
            let buffer = || tcp::SocketBuffer::new(vec![0u8; 4096]);
            let mut sock = tcp::Socket::new(buffer(), buffer());
            sock.connect(link.guest.context(), (IpAddress::from(there), 80), 50000).unwrap();
            link.server = link.sockets.add(sock);

            while link.step().state() != tcp::State::Established {}
            tx.send(Err(std::io::ErrorKind::ConnectionRefused.into())).unwrap();
            while link.step().state() != tcp::State::Closed {}
            assert!(link.net.flows.is_empty());
        }

        #[test]
        fn a_forward_listens_on_this_machine_unless_told_otherwise() {
            let parsed = |s| parse_forward(s).map(|(a, g)| (a.to_string(), g));
            assert_eq!(parsed("8080:80"), Some(("127.0.0.1:8080".into(), 80)));
            assert_eq!(parsed("0.0.0.0:8080:80"), Some(("0.0.0.0:8080".into(), 80)));
            for bad in ["80", "x:80", "8080:", "lan:8080:80", ":8080:80"] {
                assert_eq!(parsed(bad), None, "{bad}");
            }
        }

        #[test]
        fn unanswered_dns_queries_expire() {
            let mut net = SmoltcpBackend::new();
            let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
            let query = |sent| {
                let host = UdpSocket::bind("127.0.0.1:0").unwrap();
                host.connect(silent.local_addr().unwrap()).unwrap();
                host.set_nonblocking(true).unwrap();
                DnsQuery { host, guest: IpEndpoint::new(IpAddress::Ipv4(GUEST), 5353), sent }
            };
            let now = std::time::Instant::now();
            net.pending_dns = vec![query(now - DNS_TIMEOUT), query(now)];
            net.pump_dns();
            assert_eq!(net.pending_dns.len(), 1, "only the recent query is still waiting");
            assert_eq!(net.pending_dns[0].sent, now);
        }

        #[test]
        fn tcp_tuple_parses_a_valid_syn() {
            let f = build(GUEST, Ipv4Address::new(93, 184, 216, 34), 50000, 80, TcpControl::Syn);
            assert!(checksums_ok(&f));
            let (src, dst, sp, dp, syn, ack) = tcp_tuple(&f).unwrap();
            assert_eq!(src, Ipv4Addr::new(10, 0, 0, 2));
            assert_eq!(dst, Ipv4Addr::new(93, 184, 216, 34));
            assert_eq!((sp, dp, syn, ack), (50000, 80, true, false));
        }

        #[test]
        fn tcp_tuple_rejects_non_tcp_and_short() {
            assert!(tcp_tuple(&[0u8; 10]).is_none()); // shorter than an Ethernet header
            let mut arp = vec![0u8; 60];
            arp[12] = 0x08;
            arp[13] = 0x06; // ARP ethertype, not IPv4
            assert!(tcp_tuple(&arp).is_none());
        }

        #[test]
        fn rewrite_dnat_in_changes_dst_and_fixes_checksums() {
            let mut f = build(GUEST, Ipv4Address::new(1, 2, 3, 4), 50000, 80, TcpControl::Syn);
            rewrite(&mut f, None, Some(GATEWAY), None, Some(40001));
            assert!(checksums_ok(&f)); // checksums stay valid after the edit
            let (src, dst, sp, dp, ..) = tcp_tuple(&f).unwrap();
            assert_eq!(dst, Ipv4Addr::new(10, 0, 0, 1)); // dst -> gateway
            assert_eq!(dp, 40001); // dport -> ephemeral
            assert_eq!((src, sp), (Ipv4Addr::new(10, 0, 0, 2), 50000)); // src untouched
        }

        #[test]
        fn rewrite_dnat_out_restores_source() {
            // A reply gateway:40001 -> guest, rewritten to look like the external host.
            let mut f = build(GATEWAY, GUEST, 40001, 50000, TcpControl::Syn);
            let ext = Ipv4Address::new(1, 2, 3, 4);
            rewrite(&mut f, Some(ext), None, Some(80), None);
            assert!(checksums_ok(&f));
            let (src, _, sp, ..) = tcp_tuple(&f).unwrap();
            assert_eq!(src, Ipv4Addr::new(1, 2, 3, 4));
            assert_eq!(sp, 80);
        }

        #[test]
        fn rewrite_on_garbage_does_not_panic() {
            let mut tiny = vec![0u8; 10];
            rewrite(&mut tiny, Some(GATEWAY), None, None, None); // < 14 bytes: early out
            let mut junk = vec![0xffu8; 14]; // Ethernet header, garbage L3
            rewrite(&mut junk, None, Some(GATEWAY), None, None); // new_checked fails: no-op
        }
    }
}
