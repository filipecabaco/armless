//! The guest's network: a router at 192.168.86.1 that answers ARP, DHCP,
//! DNS and ping itself, and relays TCP connections to the host as streams.
//!
//! DNS answers every name with an address of its own (10.x.y.z, one per name,
//! kept in snapshots), so the host learns which *name* a connection is for:
//! the browser hands it to fetch() or a WebSocket, a native host resolves it.
//! The link never drops frames (they wait for receive buffers), so TCP
//! towards the guest only has to respect its window; a retransmit timer
//! (`tick`) covers what the guest's stack drops on its own.

use std::collections::{BTreeMap, HashMap, VecDeque};

use super::web::{self, cert::TlsKeys, Rng, Web};
use super::{Event, Outbox};
use crate::ser::{R, W};

mod local;
pub use local::LocalState;
use local::Locals;

pub const ROUTER_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x01, 0x02, 0x03];
pub const ROUTER_IP: [u8; 4] = [192, 168, 86, 1];
pub const GUEST_IP: [u8; 4] = [192, 168, 86, 100];
const NETMASK: [u8; 4] = [255, 255, 255, 0];
const BROADCAST_MAC: [u8; 6] = [0xff; 6];

const ETH_IPV4: u16 = 0x0800;
const ETH_ARP: u16 = 0x0806;
const PROTO_ICMP: u8 = 1;
const PROTO_TCP: u8 = 6;
const PROTO_UDP: u8 = 17;

const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;

const MSS: u16 = 1460;
/// The smallest segment sent whatever the guest's MSS option says: 0 would never get anywhere.
const MIN_MSS: u16 = 64;
/// The most names DNS gives addresses to: the guest chooses them, and they are kept (snapshots
/// included). Past this a new name fails to resolve.
const MAX_NAMES: usize = 1 << 16;
/// The most the web relay's connections may have buffered of the guest's, all together.
const MAX_WEB_BUFFERED: usize = 256 << 20;
/// A connection buffering less than this is not worth adding the others up for.
const WEB_BUFFER_CHECK: usize = 64 << 10;
/// Receive window we advertise (no window scaling).
const OUR_WINDOW: u16 = 65535;
/// Bytes in flight towards the guest at most.
const MAX_IN_FLIGHT: u32 = 256 * 1024;
const RTO_MS: u64 = 1000;
/// Frames queued for the guest at most (it is not reading them).
const MAX_QUEUED: usize = 8192;
/// The most TCP connections the guest may have through the stack at once. Each is a connection
/// the host makes (natively, a thread or two), so a guest opening them without end would exhaust
/// the host; past this a SYN is refused, as a full listen queue would be.
pub const MAX_CONNS: usize = 1024;
/// The web relay's HTTP proxy (`Web::proxy`): HTTPS_PROXY=http://proxy.internal:3128 tunnels a
/// program's HTTPS through the relay, as its own connections to port 443 would go.
pub const PROXY_HOST: &str = "proxy.internal";
pub const PROXY_PORT: u16 = 3128;

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    /// Guest sent SYN; waiting for the host to accept.
    SynReceived,
    /// We sent SYN to the guest (host-initiated connection).
    SynSent,
    Established,
}

struct Conn {
    id: u32,
    guest_port: u16,
    remote_ip: [u8; 4],
    remote_port: u16,
    state: State,
    accepted: bool,
    /// Next sequence number expected from the guest.
    rcv_nxt: u32,
    /// Oldest byte of ours not acknowledged.
    snd_una: u32,
    snd_nxt: u32,
    /// Bytes from `snd_una` on (unacknowledged, then unsent).
    buf: VecDeque<u8>,
    guest_window: u32,
    mss: u16,
    /// Host asked to close: send FIN once `buf` is out.
    closing: bool,
    fin_sent: bool,
    guest_fin: bool,
    /// Ports 80 and 443: relayed as HTTP inside the machine
    web: Option<Box<Web>>,
    /// Bytes of the guest's handed to the host (`TcpData`, or a relayed WebSocket's
    /// `WsMessage`, an empty one counting 1) that it hasn't said it consumed (`consumed`): with
    /// flow control, what the window leaves room for
    unconsumed: u32,
    dup_acks: u32,
    last_progress: u64,
    rto: u64,
    retries: u32,
}

/// The window `c` offers the guest: all of OUR_WINDOW, or with flow control (`Stack::flow_control`)
/// what the host's unconsumed bytes leave of it. A relayed connection's requests are consumed
/// in the machine, and bounded there; only its WebSocket messages wait for the host.
fn room(flow_control: bool, c: &Conn) -> u32 {
    if flow_control {
        (OUR_WINDOW as u32).saturating_sub(c.unconsumed)
    } else {
        OUR_WINDOW as u32
    }
}

impl Conn {
    fn in_flight(&self) -> u32 {
        self.snd_nxt.wrapping_sub(self.snd_una)
    }
    fn unsent(&self) -> usize {
        // Once our FIN is acknowledged nothing is in flight, the FIN included
        let sent = (self.in_flight() as usize).saturating_sub(self.fin_sent as usize);
        self.buf.len().saturating_sub(sent)
    }
    fn fin_acked(&self) -> bool {
        self.fin_sent && self.snd_una == self.snd_nxt
    }
}

pub struct Stack {
    pub guest_mac: [u8; 6],
    names: Vec<String>,
    by_name: HashMap<String, u32>,
    conns: BTreeMap<u32, Conn>,
    /// Streams of a process with no kernel, which have no frames
    locals: Locals,
    next_id: u32,
    isn: u32,
    ip_id: u16,
    now: u64,
    /// Ethernet frames for the guest.
    pub frames: VecDeque<Vec<u8>>,
    /// The site's CA: with it, port 443 is HTTPS terminated here
    pub tls: Option<TlsKeys>,
    pub rng: Rng,
    /// The host says what it consumed of each connection's data (`consumed`), and the window the
    /// guest is offered is what is left of OUR_WINDOW: data it sends faster than the host takes
    /// it waits in the guest, instead of piling up in the host. Off, the window stays open, for
    /// hosts that never say.
    pub flow_control: bool,
    /// MAX_WEB_BUFFERED (tests lower it)
    web_budget: usize,
}

fn checksum(parts: &[&[u8]]) -> u16 {
    let mut sum = 0u32;
    for p in parts {
        let (pairs, rest) = p.as_chunks::<2>();
        for &c in pairs {
            sum += u16::from_be_bytes(c) as u32;
        }
        if let [b] = rest {
            sum += (*b as u32) << 8;
        }
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

fn be16(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn dotted(ip: [u8; 4]) -> String {
    format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
}

impl Stack {
    pub fn new(guest_mac: [u8; 6]) -> Stack {
        Stack {
            guest_mac,
            names: Vec::new(),
            by_name: HashMap::new(),
            conns: BTreeMap::new(),
            locals: Locals::default(),
            next_id: 1,
            isn: 0x1000_0000,
            ip_id: 1,
            now: 0,
            frames: VecDeque::new(),
            tls: None,
            rng: Rng::default(),
            flow_control: false,
            web_budget: MAX_WEB_BUFFERED,
        }
    }

    // ------------------------------------------------------------ frames out

    fn ethernet(&mut self, dst: [u8; 6], ty: u16, payload: &[u8]) {
        if self.frames.len() >= MAX_QUEUED {
            return;
        }
        let mut f = Vec::with_capacity(14 + payload.len());
        f.extend_from_slice(&dst);
        f.extend_from_slice(&ROUTER_MAC);
        f.extend_from_slice(&ty.to_be_bytes());
        f.extend_from_slice(payload);
        self.frames.push_back(f);
    }

    fn ipv4(&mut self, src: [u8; 4], dst: [u8; 4], proto: u8, payload: &[u8]) {
        let mut h = [0u8; 20];
        h[0] = 0x45;
        h[2..4].copy_from_slice(&((20 + payload.len()) as u16).to_be_bytes());
        h[4..6].copy_from_slice(&self.ip_id.to_be_bytes());
        self.ip_id = self.ip_id.wrapping_add(1);
        h[6] = 0x40; // don't fragment
        h[8] = 64;
        h[9] = proto;
        h[12..16].copy_from_slice(&src);
        h[16..20].copy_from_slice(&dst);
        let c = checksum(&[&h]);
        h[10..12].copy_from_slice(&c.to_be_bytes());
        let mut p = h.to_vec();
        p.extend_from_slice(payload);
        let mac = if dst == [255; 4] { BROADCAST_MAC } else { self.guest_mac };
        self.ethernet(mac, ETH_IPV4, &p);
    }

    fn udp(&mut self, src: [u8; 4], sport: u16, dst: [u8; 4], dport: u16, payload: &[u8]) {
        let mut u = Vec::with_capacity(8 + payload.len());
        u.extend_from_slice(&sport.to_be_bytes());
        u.extend_from_slice(&dport.to_be_bytes());
        u.extend_from_slice(&((8 + payload.len()) as u16).to_be_bytes());
        u.extend_from_slice(&[0, 0]);
        u.extend_from_slice(payload);
        let len = (u.len() as u16).to_be_bytes();
        let c = checksum(&[&src, &dst, &[0, PROTO_UDP], &len, &u]);
        u[6..8].copy_from_slice(&(if c == 0 { 0xffff } else { c }).to_be_bytes());
        self.ipv4(src, dst, PROTO_UDP, &u);
    }

    #[allow(clippy::too_many_arguments)]
    fn tcp_raw(
        &mut self,
        src: [u8; 4],
        sport: u16,
        dport: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        window: u16,
        options: &[u8],
        payload: &[u8],
    ) {
        let hl = 20 + options.len();
        let mut t = Vec::with_capacity(hl + payload.len());
        t.extend_from_slice(&sport.to_be_bytes());
        t.extend_from_slice(&dport.to_be_bytes());
        t.extend_from_slice(&seq.to_be_bytes());
        t.extend_from_slice(&ack.to_be_bytes());
        t.push(((hl / 4) as u8) << 4);
        t.push(flags);
        t.extend_from_slice(&window.to_be_bytes());
        t.extend_from_slice(&[0, 0, 0, 0]);
        t.extend_from_slice(options);
        t.extend_from_slice(payload);
        let len = (t.len() as u16).to_be_bytes();
        let c = checksum(&[&src, &GUEST_IP, &[0, PROTO_TCP], &len, &t]);
        t[16..18].copy_from_slice(&c.to_be_bytes());
        self.ipv4(src, GUEST_IP, PROTO_TCP, &t);
    }

    fn send_syn(&mut self, id: u32, isn: u32) {
        self.segment(id, SYN, isn, &[], &[2, 4, (MSS >> 8) as u8, MSS as u8]);
    }

    fn segment(&mut self, id: u32, flags: u8, seq: u32, payload: &[u8], options: &[u8]) {
        let Some(c) = self.conns.get(&id) else { return };
        let (ip, sport, dport, ack) = (c.remote_ip, c.remote_port, c.guest_port, c.rcv_nxt);
        let ack_flag = if c.state == State::SynSent { 0 } else { ACK };
        let window = room(self.flow_control, c) as u16;
        self.tcp_raw(
            ip,
            sport,
            dport,
            seq,
            ack,
            flags | ack_flag,
            window,
            options,
            payload,
        );
    }



    fn send_ack(&mut self, id: u32) {
        if let Some(c) = self.conns.get(&id) {
            let seq = c.snd_nxt;
            self.segment(id, 0, seq, &[], &[]);
        }
    }

    /// Send what the guest's window allows, then a FIN if the host closed.
    fn pump(&mut self, id: u32) {
        loop {
            let Some(c) = self.conns.get(&id) else { return };
            if c.state != State::Established {
                return;
            }
            let window = c.guest_window.min(MAX_IN_FLIGHT);
            let in_flight = c.in_flight();
            let unsent = c.unsent();
            if unsent > 0 && in_flight < window {
                let n = (unsent as u32).min(window - in_flight).min(c.mss as u32) as usize;
                let off = in_flight as usize;
                let data: Vec<u8> = c.buf.range(off..off + n).copied().collect();
                let seq = c.snd_nxt;
                let push = if n == unsent { PSH } else { 0 };
                self.segment(id, push, seq, &data, &[]);
                let c = self.conns.get_mut(&id).unwrap();
                if c.in_flight() == 0 {
                    c.last_progress = self.now;
                }
                c.snd_nxt = c.snd_nxt.wrapping_add(n as u32);
                continue;
            }
            if unsent == 0 && c.closing && !c.fin_sent {
                let seq = c.snd_nxt;
                self.segment(id, FIN, seq, &[], &[]);
                let c = self.conns.get_mut(&id).unwrap();
                if c.in_flight() == 0 {
                    c.last_progress = self.now;
                }
                c.fin_sent = true;
                c.snd_nxt = c.snd_nxt.wrapping_add(1);
            }
            return;
        }
    }

    fn finish_if_done(&mut self, id: u32, out: &Outbox) {
        if let Some(c) = self.conns.get(&id) {
            if c.guest_fin && c.fin_acked() {
                self.conns.remove(&id);
                out.push(Event::TcpClosed { id });
            }
        }
    }

    // ------------------------------------------------------------ web relay

    /// The web relay for a connection to `host`:`port`, if it answers that one itself (the
    /// proxy's CONNECT first, for it).
    fn relay(&self, id: u32, host: &str, port: u16) -> Option<Box<Web>> {
        let tls = self.tls.is_some();
        let web = if port == PROXY_PORT && host == PROXY_HOST {
            Web::proxy(id, tls)
        } else if port == 80 || (port == 443 && tls) {
            Web::new(id, port == 443, host.into())
        } else {
            return None;
        };
        Some(Box::new(web))
    }

    /// Run `f` on a relayed connection and carry out what it asks.
    pub fn with_web(
        &mut self,
        id: u32,
        out: &Outbox,
        f: impl FnOnce(&mut Web, Option<&mut TlsKeys>, &mut Rng) -> web::Out,
    ) {
        let local = self.local_web(id).and_then(|w| w.take());
        let Some(mut w) = local.or_else(|| self.conns.get_mut(&id)?.web.take()) else {
            return;
        };
        if let Some(t) = self.tls.as_mut() {
            t.now_ms = self.now;
        }
        w.backlog = self.buffered(id);
        let o = f(&mut w, self.tls.as_mut(), &mut self.rng);
        let buffered = w.buffered();
        if let Some(web) = self.local_web(id) {
            *web = Some(w);
        } else if let Some(c) = self.conns.get_mut(&id) {
            c.web = Some(w);
            if self.flow_control {
                for e in &o.events {
                    if let Event::WsMessage { data, .. } = e {
                        let n = data.len().clamp(1, u32::MAX as usize) as u32;
                        c.unconsumed = c.unconsumed.saturating_add(n);
                    }
                }
            }
        }
        for e in o.events {
            out.push(e);
        }
        if !o.to_guest.is_empty() {
            self.send(id, &o.to_guest);
        }
        if o.close {
            self.close(id, out);
        }
        // Each connection's buffers are bounded, but there are MAX_CONNS of them
        if buffered > WEB_BUFFER_CHECK && (self.conns.contains_key(&id) || self.is_local(id)) {
            let webs = self.conns.values().filter_map(|c| c.web.as_ref());
            let all = webs.chain(self.local_webs()).map(|w| w.buffered());
            if all.sum::<usize>() > self.web_budget {
                self.abort(id);
                out.push(Event::TcpClosed { id });
            }
        }
    }

    // ------------------------------------------------------------ host API

    pub fn accept(&mut self, id: u32) {
        if self.is_local(id) {
            return self.local_accepted(id);
        }
        let isn = self.next_isn();
        let Some(c) = self.conns.get_mut(&id) else {
            return;
        };
        if c.state != State::SynReceived || c.accepted {
            return;
        }
        c.accepted = true;
        c.snd_una = isn;
        c.snd_nxt = isn.wrapping_add(1);
        c.last_progress = self.now;
        self.send_syn(id, isn);
    }

    /// Refuse a connection the guest opened (TcpClosed follows, like for every TcpOpen).
    pub fn refuse(&mut self, id: u32, out: &Outbox) {
        if self.is_local(id) {
            return self.local_refused(id, out);
        }
        if let Some(c) = self.conns.get(&id) {
            let ack = c.rcv_nxt;
            let (ip, sport, dport) = (c.remote_ip, c.remote_port, c.guest_port);
            self.tcp_raw(ip, sport, dport, 0, ack, RST | ACK, OUR_WINDOW, &[], &[]);
            self.conns.remove(&id);
            out.push(Event::TcpClosed { id });
        }
    }

    pub fn send(&mut self, id: u32, data: &[u8]) {
        if self.is_local(id) {
            return self.local_sent(id, data);
        }
        if let Some(c) = self.conns.get_mut(&id) {
            if !c.closing {
                c.buf.extend(data);
            }
        }
        self.pump(id);
    }

    pub fn close(&mut self, id: u32, out: &Outbox) {
        if self.is_local(id) {
            return self.local_closed(id, out);
        }
        if let Some(c) = self.conns.get_mut(&id) {
            c.closing = true;
        }
        self.pump(id);
        self.finish_if_done(id, out);
    }

    /// Reset a connection (no TcpClosed: the host knows).
    pub fn abort(&mut self, id: u32) {
        if self.is_local(id) {
            return self.local_aborted(id);
        }
        if let Some(c) = self.conns.get(&id) {
            let seq = c.snd_nxt;
            self.segment(id, RST, seq, &[], &[]);
            self.conns.remove(&id);
        }
    }

    /// Open a connection from the router to the guest's `port`.
    pub fn connect(&mut self, port: u16) -> u32 {
        let id = self.new_id();
        let rport = router_port(id);
        let isn = self.next_isn();
        self.conns.insert(
            id,
            self.new_conn(id, port, ROUTER_IP, rport, State::SynSent, isn),
        );
        let c = self.conns.get_mut(&id).unwrap();
        c.snd_nxt = isn.wrapping_add(1);
        self.send_syn(id, isn);
        id
    }

    /// The host consumed `n` bytes of `id`'s data (wrote them out, or dropped them): with flow
    /// control, that much more room in the window, and a window update for the guest once there
    /// is room for a segment again (it waits for one, or probes).
    pub fn consumed(&mut self, id: u32, n: usize) {
        let flow = self.flow_control;
        let Some(c) = self.conns.get_mut(&id) else { return };
        let before = room(flow, c);
        c.unconsumed = c.unconsumed.saturating_sub(n.min(u32::MAX as usize) as u32);
        if flow && before < c.mss as u32 && room(flow, c) >= c.mss as u32 {
            self.send_ack(id);
        }
    }

    /// Bytes the host gave a connection that the guest has not acknowledged.
    pub fn buffered(&self, id: u32) -> usize {
        if self.is_local(id) {
            return self.local_buffered(id);
        }
        self.conns.get(&id).map_or(0, |c| c.buf.len())
    }

    /// Whether `id`'s connection is open (tests).
    #[cfg(test)]
    fn remote_port(&self, id: u32) -> Option<u16> {
        self.conns.get(&id).map(|c| c.remote_port)
    }

    fn new_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn next_isn(&mut self) -> u32 {
        self.isn = self.isn.wrapping_add(0x0101_0101);
        self.isn
    }

    fn new_conn(
        &self,
        id: u32,
        guest_port: u16,
        ip: [u8; 4],
        port: u16,
        state: State,
        isn: u32,
    ) -> Conn {
        Conn {
            id,
            guest_port,
            remote_ip: ip,
            remote_port: port,
            state,
            accepted: false,
            rcv_nxt: 0,
            snd_una: isn,
            snd_nxt: isn,
            buf: VecDeque::new(),
            guest_window: 0,
            mss: 536,
            closing: false,
            fin_sent: false,
            guest_fin: false,
            dup_acks: 0,
            last_progress: self.now,
            rto: RTO_MS,
            retries: 0,
            web: None,
            unconsumed: 0,
        }
    }

    /// Retransmissions; call every few hundred milliseconds.
    pub fn tick(&mut self, now_ms: u64, out: &Outbox) {
        self.now = now_ms;
        let ids: Vec<u32> = self.conns.keys().copied().collect();
        for id in ids {
            let Some(c) = self.conns.get_mut(&id) else {
                continue;
            };
            let waiting = match c.state {
                State::SynReceived => c.accepted,
                State::SynSent => true,
                State::Established => c.in_flight() > 0 || (c.unsent() > 0 && c.guest_window == 0),
            };
            if !waiting || now_ms.saturating_sub(c.last_progress) < c.rto {
                continue;
            }
            c.last_progress = now_ms;
            c.rto = (c.rto * 2).min(16_000);
            c.retries += 1;
            if c.retries > 12 {
                self.abort(id);
                out.push(Event::TcpClosed { id });
                continue;
            }
            match c.state {
                State::SynReceived | State::SynSent => {
                    let isn = c.snd_una;
                    self.send_syn(id, isn);
                },
                State::Established => {
                    if c.in_flight() == 0 {
                        // Zero window: probe with one byte.
                        if let Some(&b) = c.buf.front() {
                            let seq = c.snd_una;
                            self.segment(id, 0, seq, &[b], &[]);
                        }
                    } else {
                        // Go back to the oldest unacknowledged byte.
                        c.snd_nxt = c.snd_una;
                        c.fin_sent = false;
                        self.pump(id);
                    }
                },
            }
        }
    }

    // ------------------------------------------------------------ frames in

    /// An Ethernet frame from the guest.
    pub fn receive(&mut self, f: &[u8], out: &Outbox) {
        if f.len() < 14 {
            return;
        }
        let src_mac: [u8; 6] = f[6..12].try_into().unwrap();
        let ty = be16(f, 12);
        let p = &f[14..];
        match ty {
            ETH_ARP => self.arp(p, src_mac),
            ETH_IPV4 => self.ip(p, src_mac, out),
            _ => {},
        }
    }

    fn arp(&mut self, p: &[u8], src_mac: [u8; 6]) {
        if p.len() < 28 || be16(p, 6) != 1 {
            return;
        }
        let sender_ip: [u8; 4] = p[14..18].try_into().unwrap();
        let target_ip: [u8; 4] = p[24..28].try_into().unwrap();
        if target_ip == sender_ip || target_ip == GUEST_IP {
            return; // gratuitous ARP, or probing for duplicates
        }
        self.guest_mac = src_mac;
        let mut r = Vec::with_capacity(28);
        r.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 2]);
        r.extend_from_slice(&ROUTER_MAC);
        r.extend_from_slice(&target_ip);
        r.extend_from_slice(&src_mac);
        r.extend_from_slice(&sender_ip);
        self.ethernet(src_mac, ETH_ARP, &r);
    }

    fn ip(&mut self, p: &[u8], src_mac: [u8; 6], out: &Outbox) {
        if p.len() < 20 || p[0] >> 4 != 4 {
            return;
        }
        let ihl = (p[0] & 15) as usize * 4;
        let total = (be16(p, 2) as usize).min(p.len());
        if ihl < 20 || total < ihl {
            return;
        }
        let src: [u8; 4] = p[12..16].try_into().unwrap();
        let dst: [u8; 4] = p[16..20].try_into().unwrap();
        let proto = p[9];
        let body = &p[ihl..total];
        self.guest_mac = src_mac;
        match proto {
            PROTO_ICMP => self.icmp(src, dst, body),
            PROTO_UDP => self.udp_in(src, dst, body),
            PROTO_TCP if src == GUEST_IP => self.tcp_in(dst, body, out),
            _ => {},
        }
    }

    fn icmp(&mut self, src: [u8; 4], dst: [u8; 4], b: &[u8]) {
        if b.len() < 8 || b[0] != 8 || dst != ROUTER_IP {
            return;
        }
        let mut r = b.to_vec();
        r[0] = 0;
        r[2] = 0;
        r[3] = 0;
        let c = checksum(&[&r]);
        r[2..4].copy_from_slice(&c.to_be_bytes());
        self.ipv4(dst, src, PROTO_ICMP, &r);
    }

    fn udp_in(&mut self, src: [u8; 4], dst: [u8; 4], b: &[u8]) {
        if b.len() < 8 {
            return;
        }
        let sport = be16(b, 0);
        let dport = be16(b, 2);
        let len = (be16(b, 4) as usize).clamp(8, b.len());
        let data = &b[8..len];
        match dport {
            67 => self.dhcp(data),
            53 => {
                if let Some(answer) = self.dns(data) {
                    self.udp(dst, 53, src, sport, &answer);
                }
            },
            _ => {},
        }
    }

    fn dhcp(&mut self, d: &[u8]) {
        if d.len() < 240 || d[0] != 1 || d[236..240] != [99, 130, 83, 99] {
            return;
        }
        let mut kind = 0;
        let mut i = 240;
        while i + 1 < d.len() && d[i] != 255 {
            if d[i] == 0 {
                i += 1;
                continue;
            }
            let len = d[i + 1] as usize;
            if d[i] == 53 && len >= 1 && i + 2 < d.len() {
                kind = d[i + 2];
            }
            i += 2 + len;
        }
        let reply = match kind {
            1 => 2, // DISCOVER -> OFFER
            3 => 5, // REQUEST -> ACK
            _ => return,
        };
        let chaddr: [u8; 6] = d[28..34].try_into().unwrap();
        self.guest_mac = chaddr;
        let mut r = vec![0u8; 240];
        r[0] = 2;
        r[1] = 1;
        r[2] = 6;
        r[4..8].copy_from_slice(&d[4..8]); // xid
        r[10..12].copy_from_slice(&d[10..12]); // flags
        r[16..20].copy_from_slice(&GUEST_IP);
        r[20..24].copy_from_slice(&ROUTER_IP);
        r[28..44].copy_from_slice(&d[28..44]);
        r[236..240].copy_from_slice(&[99, 130, 83, 99]);
        let mut opt = |code: u8, v: &[u8]| {
            r.push(code);
            r.push(v.len() as u8);
            r.extend_from_slice(v);
        };
        opt(53, &[reply]);
        opt(54, &ROUTER_IP);
        opt(51, &86400u32.to_be_bytes());
        opt(1, &NETMASK);
        opt(3, &ROUTER_IP);
        opt(6, &ROUTER_IP);
        opt(28, &[192, 168, 86, 255]);
        opt(26, &1500u16.to_be_bytes());
        r.push(255);
        self.udp(ROUTER_IP, 67, [255; 4], 68, &r);
    }

    /// The address DNS gives `name`: None for a new one when there are MAX_NAMES.
    fn address_of(&mut self, name: &str) -> Option<[u8; 4]> {
        if name == "localhost" {
            return Some([127, 0, 0, 1]);
        }
        let i = match self.by_name.get(name) {
            Some(&i) => i,
            None if self.names.len() >= MAX_NAMES => return None,
            None => {
                let i = self.names.len() as u32 + 2;
                self.names.push(name.to_string());
                self.by_name.insert(name.to_string(), i);
                i
            },
        };
        Some([10, (i >> 16) as u8, (i >> 8) as u8, i as u8])
    }

    /// The name behind an address DNS gave out, or the address itself.
    fn host_of(&self, ip: [u8; 4]) -> String {
        if ip[0] == 10 {
            let i = (ip[1] as u32) << 16 | (ip[2] as u32) << 8 | ip[3] as u32;
            if let Some(n) = i.checked_sub(2).and_then(|k| self.names.get(k as usize)) {
                return n.clone();
            }
        }
        dotted(ip)
    }

    fn dns(&mut self, q: &[u8]) -> Option<Vec<u8>> {
        if q.len() < 12 || q[2] & 0x80 != 0 || be16(q, 4) != 1 {
            return None;
        }
        // The question
        let mut i = 12;
        let mut labels = Vec::new();
        loop {
            let n = *q.get(i)? as usize;
            i += 1;
            if n == 0 {
                break;
            }
            if n > 63 {
                return None;
            }
            labels.push(String::from_utf8_lossy(q.get(i..i + n)?).to_ascii_lowercase());
            i += n;
        }
        let qtype = be16(q.get(i..i + 2)?, 0);
        let question_end = i + 4;
        if question_end > q.len() {
            return None;
        }
        let name = labels.join(".");
        let mut r = Vec::with_capacity(question_end + 16);
        r.extend_from_slice(&q[0..2]);
        let opcode = q[2] & 0x78;
        let rd = q[2] & 1;
        r.push(0x80 | opcode | rd);
        // Only what may be a host's name gets an address: the name goes into URLs and requests
        let answer = qtype == 1 && opcode == 0 && web::host_name(&name);
        let ip = if answer { self.address_of(&name) } else { None };
        r.push(match () {
            _ if opcode != 0 => 0x84,            // RA; NOTIMP for other opcodes
            _ if answer && ip.is_none() => 0x82, // SERVFAIL: no more names
            _ => 0x80,
        });
        r.extend_from_slice(&[0, 1, 0, ip.is_some() as u8, 0, 0, 0, 0]);
        r.extend_from_slice(&q[12..question_end]);
        if let Some(ip) = ip {
            r.extend_from_slice(&[0xc0, 0x0c, 0, 1, 0, 1, 0, 0, 0x02, 0x58, 0, 4]);
            r.extend_from_slice(&ip);
        }
        Some(r)
    }

    /// A segment of no connection we know: one the guest opens, or one to reset.
    fn tcp_unknown(&mut self, dst: [u8; 4], t: &[u8], out: &Outbox) {
        let sport = be16(t, 0);
        let dport = be16(t, 2);
        let seq = be32(t, 4);
        let ack = be32(t, 8);
        let off = tcp_header(t);
        let flags = t[13];
        if flags & RST != 0 {
            return;
        }
        let opens = flags & (SYN | ACK) == SYN;
        if !opens || self.conns.len() >= MAX_CONNS {
            // No room for it, or not a connection we know (e.g. from before a restore): reset it.
            let (rseq, rack, rflags) = if flags & ACK != 0 {
                (ack, 0, RST)
            } else {
                let len = (t.len() - off) as u32 + (flags & (SYN | FIN) != 0) as u32;
                (0, seq.wrapping_add(len), RST | ACK)
            };
            self.tcp_raw(dst, dport, sport, rseq, rack, rflags, OUR_WINDOW, &[], &[]);
            return;
        }
        let id = self.new_id();
        let mut c = self.new_conn(id, sport, dst, dport, State::SynReceived, 0);
        c.rcv_nxt = seq.wrapping_add(1);
        c.guest_window = be16(t, 14) as u32;
        c.mss = segment_size(&t[20..off]);
        let host = self.host_of(dst);
        if let Some(web) = self.relay(id, &host, dport) {
            c.web = Some(web);
            self.conns.insert(id, c);
            self.accept(id);
            return;
        }
        self.conns.insert(id, c);
        out.push(Event::TcpOpen {
            id,
            host,
            port: dport,
        });
    }

    fn tcp_in(&mut self, dst: [u8; 4], t: &[u8], out: &Outbox) {
        if t.len() < 20 {
            return;
        }
        let sport = be16(t, 0);
        let dport = be16(t, 2);
        let seq = be32(t, 4);
        let ack = be32(t, 8);
        let off = tcp_header(t);
        let flags = t[13];
        let window = be16(t, 14) as u32;
        let payload = &t[off..];

        let id = self
            .conns
            .values()
            .find(|c| c.guest_port == sport && c.remote_ip == dst && c.remote_port == dport)
            .map(|c| c.id);

        let Some(id) = id else {
            return self.tcp_unknown(dst, t, out);
        };

        if flags & RST != 0 {
            self.conns.remove(&id);
            out.push(Event::TcpClosed { id });
            return;
        }

        let c = self.conns.get_mut(&id).unwrap();
        match c.state {
            State::SynReceived => {
                if flags & SYN != 0 {
                    // The guest retransmitted its SYN.
                    if c.accepted {
                        let isn = c.snd_una;
                        self.send_syn(id, isn);
                    }
                    return;
                }
                if !(c.accepted && flags & ACK != 0 && ack == c.snd_nxt) {
                    return;
                }
                c.state = State::Established;
                c.snd_una = ack;
                c.retries = 0;
                c.rto = RTO_MS;
            },
            State::SynSent => {
                if flags & SYN != 0 && flags & ACK != 0 && ack == c.snd_nxt {
                    c.state = State::Established;
                    c.rcv_nxt = seq.wrapping_add(1);
                    c.snd_una = ack;
                    c.guest_window = window;
                    c.mss = segment_size(&t[20..off]);
                    c.retries = 0;
                    c.rto = RTO_MS;
                    self.send_ack(id);
                    out.push(Event::TcpConnected { id });
                    self.pump(id);
                }
                return;
            },
            State::Established => {},
        }

        // ACK processing
        let c = self.conns.get_mut(&id).unwrap();
        c.guest_window = window;
        if flags & ACK != 0 {
            // A shut window the guest still answers for is a slow reader, not a lost one (RFC
            // 9293 3.8.6.1): the probes go on for as long as it takes
            if window == 0 {
                c.retries = 0;
            }
            let acked = ack.wrapping_sub(c.snd_una);
            if acked > 0 && acked <= c.in_flight() {
                let fin_now_acked = c.fin_sent && ack == c.snd_nxt;
                let data_acked = acked as usize - fin_now_acked as usize;
                c.buf.drain(..data_acked.min(c.buf.len()));
                c.snd_una = ack;
                c.dup_acks = 0;
                c.retries = 0;
                c.rto = RTO_MS;
                c.last_progress = self.now;
            } else if acked == 0
                && payload.is_empty()
                && c.in_flight() > 0
                && flags & (SYN | FIN) == 0
            {
                c.dup_acks += 1;
                if c.dup_acks == 3 {
                    c.snd_nxt = c.snd_una;
                    c.fin_sent = false;
                }
            }
        }

        // Data and FIN
        let mut need_ack = false;
        if !payload.is_empty() || flags & FIN != 0 {
            need_ack = true;
            let c = self.conns.get_mut(&id).unwrap();
            let skip = c.rcv_nxt.wrapping_sub(seq) as usize;
            if skip <= payload.len() && !c.guest_fin {
                // Only what the window offered is taken (a guest that sends past it, as its stack
                // never would, has the rest dropped unacknowledged, to send again)
                let room = room(self.flow_control, c) as usize;
                let fresh = &payload[skip..(skip + room).min(payload.len())];
                let is_web = c.web.is_some();
                if self.flow_control && !is_web {
                    c.unconsumed += fresh.len() as u32;
                }
                if !fresh.is_empty() {
                    c.rcv_nxt = c.rcv_nxt.wrapping_add(fresh.len() as u32);
                    if is_web {
                        let fresh = fresh.to_vec();
                        self.with_web(id, out, |w, tls, rng| w.from_guest(&fresh, tls, rng));
                    } else {
                        out.push(Event::TcpData {
                            id,
                            data: fresh.to_vec(),
                        });
                    }
                }
                if let Some(c) = self.conns.get_mut(&id) {
                    if flags & FIN != 0 && seq.wrapping_add(payload.len() as u32) == c.rcv_nxt {
                        c.rcv_nxt = c.rcv_nxt.wrapping_add(1);
                        c.guest_fin = true;
                        if is_web {
                            self.with_web(id, out, |w, _, _| w.guest_eof());
                        } else {
                            out.push(Event::TcpEof { id });
                        }
                    }
                }
            }
        }

        let before = self.conns.get(&id).map(|c| c.snd_nxt);
        self.pump(id);
        let sent = self.conns.get(&id).map(|c| c.snd_nxt) != before;
        if need_ack && !sent {
            self.send_ack(id);
        }
        self.finish_if_done(id, out);
    }

    pub fn save(&self, w: &mut W) {
        w.0.extend_from_slice(&self.guest_mac);
        w.u32(self.names.len() as u32);
        for n in &self.names {
            w.str(n);
        }
        w.u32(self.next_id);
        w.u32(self.isn);
        w.u16(self.ip_id);
    }

    pub fn load(&mut self, r: &mut R) -> Option<()> {
        self.guest_mac = r.take(6)?.try_into().ok()?;
        self.names.clear();
        self.by_name.clear();
        for i in 0..r.u32()? {
            let n = r.str()?;
            self.by_name.insert(n.clone(), i + 2);
            self.names.push(n);
        }
        self.next_id = r.u32()?;
        self.isn = r.u32()?;
        self.ip_id = r.u16()?;
        // Connections belonged to the host that saved the state.
        self.conns.clear();
        self.local_forget();
        self.frames.clear();
        Some(())
    }
}

/// The router's port for the connection `id` it opens into the guest. Derived from the id, which a
/// snapshot keeps: a restored guest still has the connections the saved machine had open, and a
/// new one from the same port would collide with one of them.
fn router_port(id: u32) -> u16 {
    40000 + (id % 21000) as u16
}

/// The length of a segment's header, options included.
fn tcp_header(t: &[u8]) -> usize {
    ((t[12] >> 4) as usize * 4).clamp(20, t.len())
}

/// The most to put in a segment for a guest whose SYN carried `opts`.
fn segment_size(opts: &[u8]) -> u16 {
    let mss = parse_mss(opts).filter(|&m| m > 0).unwrap_or(536);
    mss.clamp(MIN_MSS, MSS)
}

fn parse_mss(opts: &[u8]) -> Option<u16> {
    let mut i = 0;
    while i < opts.len() {
        match opts[i] {
            0 => return None,
            1 => i += 1,
            kind => {
                let len = *opts.get(i + 1)? as usize;
                if len < 2 {
                    return None;
                }
                if kind == 2 && len == 4 {
                    // The option may claim more bytes than the header has
                    let mss = opts.get(i + 2..i + 4)?;
                    return Some(u16::from_be_bytes([mss[0], mss[1]]));
                }
                i += len;
            },
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod restore_tests {
    use super::*;

    #[test]
    fn tcp_options_that_overrun_the_header_are_ignored() {
        // A SYN's options are the guest's (any raw socket): they must never index past the end
        assert_eq!(parse_mss(&[2, 4, 0x05, 0xb4]), Some(1460));
        assert_eq!(parse_mss(&[1, 1, 2, 4, 0x05, 0xb4]), Some(1460));
        for opts in [
            &[2u8, 4][..],
            &[2, 4, 5],
            &[1, 1, 2, 4],
            &[1, 2, 4, 0],
            &[3, 3, 7, 2, 4],
        ] {
            assert_eq!(parse_mss(opts), None, "{opts:?}");
        }
        // A length that skips past the end, or loops in place
        assert_eq!(parse_mss(&[8, 200, 2, 4, 0, 1]), None);
        assert_eq!(parse_mss(&[8, 0, 2, 4, 0, 1]), None);
        assert_eq!(parse_mss(&[8, 1]), None);
        assert_eq!(parse_mss(&[8]), None);
        assert_eq!(parse_mss(&[]), None);
    }

    #[test]
    fn nothing_is_unsent_once_our_fin_is_acknowledged() {
        let mut s = Stack::new([2, 0, 0, 0, 0, 1]);
        let id = s.connect(5000);
        let c = s.conns.get_mut(&id).unwrap();
        c.fin_sent = true;
        c.snd_una = c.snd_nxt;
        assert!(c.fin_acked());
        assert_eq!(c.unsent(), 0);
    }

    #[test]
    fn connections_after_a_restore_use_ports_the_saved_machine_did_not() {
        let mut before = Stack::new([2, 0, 0, 0, 0, 1]);
        let ports: Vec<u16> = (0..3)
            .map(|_| {
                let id = before.connect(5000);
                before.remote_port(id).unwrap()
            })
            .collect();
        let mut w = W::new();
        before.save(&mut w);
        let mut after = Stack::new([2, 0, 0, 0, 0, 1]);
        after.load(&mut R(&w.0)).unwrap();
        let id = after.connect(5000);
        let port = after.remote_port(id).unwrap();
        assert!(
            !ports.contains(&port),
            "{port} was in use before the save: {ports:?}"
        );
    }
}
