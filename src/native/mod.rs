//! Host services for native programs: answer the machine's events.
//!
//! * blobs from a directory (`<dir>/<name>`)
//! * the web relay's requests (`HttpRequest`, `WsOpen`) made with a built-in HTTP client
//! * other TCP connections the guest opens, as real connections, or through a WebSocket
//!   tunnel for the destinations [`HostOptions::tunnels`] names, or to the address a link the
//!   host's program set ([`NativeHost::set_links`]) names, or that its dialer
//!   ([`NativeHost::set_link_dialer`]) opens
//! * connections into the guest (port forwarding) from host sockets
//! * the network's retransmit timer
//!
//! Everything that leaves goes through [`Egress`]: direct, or through the proxy the
//! environment names, with private addresses off limits. With the network off the guest's
//! requests fail and its connections are refused.
//!
//! Every event is also shown to an observer first (console output, which blobs were read...).

pub mod egress;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use egress::Egress;

use crate::dev::web::ws;
use crate::dev::Event;
use crate::vm::Board;

/// Where blobs come from besides a directory (an archive, memory): a blob's contents by name.
#[derive(Clone)]
pub struct BlobSource(pub Arc<BlobFn>);

/// A blob's contents by name, if there is such a blob.
pub type BlobFn = dyn Fn(&str) -> Option<Vec<u8>> + Send + Sync;

impl std::fmt::Debug for BlobSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BlobSource")
    }
}

#[derive(Clone, Debug, Default)]
pub struct HostOptions {
    /// Directory holding the filesystem's blobs.
    pub blobs: Option<PathBuf>,
    /// Or where else to get them (instead of `blobs`).
    pub blob_source: Option<BlobSource>,
    /// Let the guest reach the outside world.
    pub network: bool,
    /// How (see [`Egress::from_env`]).
    pub egress: Egress,
    /// Guest TCP destinations carried over a WebSocket instead of a direct connection.
    pub tunnels: Vec<Tunnel>,
}

/// A guest TCP destination reached elsewhere: each connection the guest opens to it becomes one
/// WebSocket to a ws:// or wss:// `url`, its bytes sent and received as binary messages (what
/// websockify, websocat and Neon's wsproxy speak; the browser host does the same), or, natively,
/// one TCP connection to a tcp://HOST:PORT `url` (another machine's forwarded port, say). Either
/// endpoint is reached as the guest's own connections are: a loopback or private one only with
/// `Egress::allow_private`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tunnel {
    /// The name the guest connected to; `None` for any
    pub host: Option<String>,
    pub port: u16,
    /// A ws://, wss:// or tcp:// URL
    pub url: String,
}

impl Tunnel {
    /// `[HOST:]PORT=URL`, e.g. `db.internal:5432=wss://proxy.example.com/db`.
    pub fn parse(spec: &str) -> Option<Tunnel> {
        let (dest, url) = spec.split_once('=')?;
        let tcp_ok = url
            .strip_prefix("tcp://")
            .and_then(|a| a.rsplit_once(':'))
            .is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok_and(|p| p != 0));
        if !(url.starts_with("ws://") || url.starts_with("wss://") || tcp_ok) {
            return None;
        }
        let (host, port) = match dest.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() => (Some(h.to_ascii_lowercase()), p),
            Some(_) => return None,
            None => (None, dest),
        };
        Some(Tunnel {
            host,
            port: port.parse().ok().filter(|p| *p != 0)?,
            url: url.to_string(),
        })
    }

    /// A unix:///PATH url's socket: a link's, to a socket the host's program listens on.
    pub fn unix_path(&self) -> Option<&str> {
        self.url.strip_prefix("unix://").filter(|p| p.starts_with('/'))
    }

    /// The host and port of a tcp:// tunnel.
    pub fn tcp_address(&self) -> Option<(String, u16)> {
        let (h, p) = self.url.strip_prefix("tcp://")?.rsplit_once(':')?;
        Some((h.to_string(), p.parse().ok()?))
    }

    pub fn matches(&self, host: &str, port: u16) -> bool {
        self.port == port
            && self
                .host
                .as_ref()
                .is_none_or(|h| h.eq_ignore_ascii_case(host))
    }
}

pub type Observer = Box<dyn FnMut(&Event) + Send>;

/// Opens a link's connection in the host's place: for a host whose program may not connect to a
/// Unix socket itself (a sandbox that refuses them), which asks whoever made the socket for a
/// connection instead. Called on a thread of its own, once per connection the guest opens to the
/// link; `None` leaves it to the host, which connects to the link's address as without a dialer.
pub type LinkDialer = Arc<dyn Fn(&Tunnel) -> Option<std::io::Result<TcpStream>> + Send + Sync>;

/// The links, and who opens their connections.
#[derive(Default)]
struct Links {
    list: Vec<Tunnel>,
    dialer: Option<LinkDialer>,
}

/// A link's connection: straight to its address, whatever it is. A Unix socket's is carried as a
/// TcpStream (the host pumps it the same way; only TCP options fail, and are ignored).
fn link(l: &Tunnel) -> std::io::Result<TcpStream> {
    use std::net::ToSocketAddrs;
    if let Some(path) = l.unix_path() {
        #[cfg(unix)]
        {
            let s = std::os::unix::net::UnixStream::connect(path)?;
            return Ok(TcpStream::from(std::os::fd::OwnedFd::from(s)));
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "unix:// links need a Unix host"));
        }
    }
    let (host, port) = l.tcp_address().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "a link's url: tcp:// or unix://"))?;
    let host = host.as_str();
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "no address");
    for a in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&a, Duration::from_secs(10)) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            },
            Err(e) => last = e,
        }
    }
    Err(last)
}

enum Msg {
    Wake,
    /// A host socket to connect to the guest's port.
    Forward(TcpStream, u16),
    Quit,
}

pub struct NativeHost {
    tx: Sender<Msg>,
    /// What `set_links` last gave. Shared with the event loop rather than sent to it, so that a
    /// connection the guest opens after the call returns follows the new links (a message could
    /// still be behind the guest's event in the loop).
    links: Arc<Mutex<Links>>,
    thread: Option<std::thread::JoinHandle<()>>,
    #[cfg(test)]
    conns: Shared,
}

/// Bytes the guest has not taken yet before a sender waits.
const BACKLOG: usize = 1 << 20;

/// Bytes from the system's random source.
pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .is_err()
    {
        // No /dev/urandom: the clock and addresses are better than nothing
        let t = Instant::now();
        let seed = format!("{:?}{:?}{:p}", std::time::SystemTime::now(), t, &b);
        for (i, c) in seed.bytes().enumerate() {
            b[i % n] ^= c;
        }
    }
    b
}

/// Where a connection's bytes go (`None`: the guest has finished sending).
type Bytes = Sender<Option<Vec<u8>>>;

/// What the host keeps per connection.
#[derive(Default)]
struct Conns {
    /// Raw TCP: the host side's socket
    sockets: HashMap<u32, (Bytes, TcpStream)>,
    /// WebSockets: frames to send
    websockets: HashMap<u32, Sender<WsOut>>,
    /// Tunnelled TCP: the guest's bytes (`None`: it has finished sending)
    tunnels: HashMap<u32, Bytes>,
    /// A flag per connection with host work (requests, sockets, tunnels), set when the guest
    /// closes it so that work stops. Made by the event loop when the work starts, removed
    /// at the connection's `TcpClosed` (or the host's own abort): bounded by the open connections.
    open: HashMap<u32, Arc<AtomicBool>>,
    /// Sockets a thread may be waiting on for a server's answer (a request's, a WebSocket
    /// handshake's): shut down when the guest closes, which ends the wait
    waiting: HashMap<u32, TcpStream>,
}

impl Conns {
    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.open.len()
            + self.sockets.len()
            + self.websockets.len()
            + self.tunnels.len()
            + self.waiting.len()
    }
}

enum WsOut {
    Message(bool, Vec<u8>),
    Close(u16),
}

type Shared = Arc<Mutex<Conns>>;

/// The close flag of connection `id`. Called by the event loop, before it hands the connection
/// to a thread: the guest's `TcpClosed` is handled after, in the same loop, and finds the flag.
fn watch(conns: &Shared, id: u32) -> Arc<AtomicBool> {
    conns.lock().unwrap().open.entry(id).or_default().clone()
}

/// Reset a connection from the host. No `TcpClosed` follows, so what is kept for it goes now.
fn abort(board: &Board, conns: &Shared, id: u32) {
    board.tcp_abort(id);
    let mut c = conns.lock().unwrap();
    c.open.remove(&id);
    c.tunnels.remove(&id);
}

/// Connection `id`'s thread is about to wait on `s` (see `Conns::waiting`).
fn hold(conns: &Shared, closed: &AtomicBool, id: u32, s: &TcpStream) {
    let mut c = conns.lock().unwrap();
    // Under the lock `TcpClosed` sets the flag under: one of the two shuts it down
    if closed.load(Ordering::Acquire) {
        let _ = s.shutdown(Shutdown::Both);
    } else if let Ok(s) = s.try_clone() {
        c.waiting.insert(id, s);
    }
}

/// The wait is over. Before the guest is told anything that may start the connection's next
/// request, whose socket this would otherwise take for its own.
fn release(conns: &Shared, id: u32) {
    conns.lock().unwrap().waiting.remove(&id);
}

/// The most threads working for connections. Those of closed ones end soon after, but the guest
/// can close connections faster than that.
const MAX_WORKERS: usize = 2 * crate::dev::netstack::MAX_CONNS;
/// How long a server may take nothing more once the guest has closed, before what is left of the
/// guest's for it is dropped.
const LINGER: Duration = Duration::from_secs(30);
/// How often a blocked write looks up
const WRITE_WAIT: Duration = Duration::from_secs(1);

/// `write_all` and `flush` for a socket with a write timeout: a slow reader is waited for as long
/// as it takes, but one taking nothing is given up on `linger` after the guest closed.
fn write_while_open(
    w: &mut impl Write,
    mut data: &[u8],
    closed: &AtomicBool,
    linger: Duration,
) -> std::io::Result<()> {
    use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
    let mut stuck = None;
    loop {
        let progress = if data.is_empty() {
            match w.flush() {
                Ok(()) => return Ok(()),
                Err(e) if matches!(e.kind(), Interrupted | TimedOut | WouldBlock) => false,
                Err(e) => return Err(e),
            }
        } else {
            match w.write(data) {
                // A TLS stream with its buffer full
                Ok(0) => {
                    let _ = w.flush();
                    std::thread::sleep(Duration::from_millis(1));
                    false
                },
                Ok(n) => {
                    data = &data[n..];
                    true
                },
                Err(e) if matches!(e.kind(), Interrupted | TimedOut | WouldBlock) => false,
                Err(e) => return Err(e),
            }
        };
        if progress || !closed.load(Ordering::Acquire) {
            stuck = None;
        } else if stuck.get_or_insert_with(Instant::now).elapsed() >= linger {
            return Err(TimedOut.into());
        }
    }
}

impl NativeHost {
    pub fn spawn(board: Arc<Board>, options: HostOptions, observer: Observer) -> NativeHost {
        board.seed(&random_bytes(32));
        // Every connection's writer says what it sent (`tcp_consumed`)
        board.set_tcp_flow_control(true);
        let (tx, rx) = channel();
        {
            let tx = tx.clone();
            board.set_notify(Box::new(move || {
                let _ = tx.send(Msg::Wake);
            }));
        }
        let links = Arc::new(Mutex::new(Links::default()));
        let conns: Shared = Arc::default();
        let thread = {
            let board = board.clone();
            let tx = tx.clone();
            let links = links.clone();
            let conns = conns.clone();
            std::thread::Builder::new()
                .name("armless-host".into())
                .spawn(move || event_loop(board, options, observer, rx, tx, links, conns))
                .expect("spawn host thread")
        };
        NativeHost {
            tx,
            links,
            thread: Some(thread),
            #[cfg(test)]
            conns,
        }
    }

    /// Connect `stream` to the guest's TCP `port`.
    pub fn forward(&self, stream: TcpStream, port: u16) {
        let _ = self.tx.send(Msg::Forward(stream, port));
    }

    /// Replace the links: destinations whose connections go to a unix:///PATH socket or a
    /// tcp:// address the host's program chose (another machine's port, say), checked before the
    /// tunnels. Unlike a tunnel, which comes with the site, a link is the host's own: it goes
    /// whatever the egress allows (a private address, `Egress::deny_all`). New connections
    /// follow the new links; open ones stay as they are.
    pub fn set_links(&self, links: Vec<Tunnel>) {
        self.links.lock().unwrap().list = links;
    }

    /// Have `dialer` open the links' connections (see [`LinkDialer`]). New connections use it;
    /// open ones stay as they are.
    pub fn set_link_dialer(&self, dialer: LinkDialer) {
        self.links.lock().unwrap().dialer = Some(dialer);
    }

    /// Look at the events again (after something was delivered elsewhere).
    pub fn wake(&self) {
        let _ = self.tx.send(Msg::Wake);
    }
}

impl Drop for NativeHost {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn event_loop(
    board: Arc<Board>,
    options: HostOptions,
    mut observer: Observer,
    rx: Receiver<Msg>,
    tx: Sender<Msg>,
    links: Arc<Mutex<Links>>,
    conns: Shared,
) {
    let egress = Arc::new(options.egress.clone());
    // Host sockets waiting for their guest connection to come up.
    let mut forwarding: HashMap<u32, TcpStream> = HashMap::new();
    let start = Instant::now();
    let mut last_tick = Instant::now();
    // A clone in each thread working for a connection: their count
    let live = Arc::new(());
    let full = |live: &Arc<()>| Arc::strong_count(live) > MAX_WORKERS;
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Msg::Quit) => break,
            Ok(Msg::Forward(stream, port)) => match board.tcp_connect(port) {
                Some(id) => {
                    forwarding.insert(id, stream);
                },
                None => {
                    let _ = stream.shutdown(Shutdown::Both);
                },
            },
            Ok(Msg::Wake) | Err(RecvTimeoutError::Timeout) => {},
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if last_tick.elapsed() >= Duration::from_millis(200) {
            last_tick = Instant::now();
            board.tick(start.elapsed().as_millis() as u64);
        }
        for e in board.events() {
            observer(&e);
            match e {
                Event::Blob(name) => {
                    let safe = !name.contains('/') && !name.contains("..");
                    let data = match &options.blob_source {
                        Some(source) => (source.0)(&name),
                        None => options
                            .blobs
                            .as_ref()
                            .filter(|_| safe)
                            .and_then(|dir| std::fs::read(dir.join(&name)).ok()),
                    };
                    match data {
                        Some(d) => {
                            if board.provide_blob(&name, d).is_err() {
                                board.blob_failed(&name);
                            }
                        },
                        None => board.blob_failed(&name),
                    }
                },
                Event::HttpRequest {
                    id,
                    method,
                    url,
                    headers,
                    body,
                } => {
                    if !options.network {
                        board.http_fail(id, "this machine has no network");
                        continue;
                    }
                    if full(&live) {
                        board.http_fail(id, "too many requests still under way");
                        continue;
                    }
                    let closed = watch(&conns, id);
                    let (board, conns, egress, tx) =
                        (board.clone(), conns.clone(), egress.clone(), tx.clone());
                    let worker = live.clone();
                    std::thread::spawn(move || {
                        let _worker = worker;
                        http(
                            &board, &conns, &closed, &egress, id, &method, &url, &headers, &body,
                        );
                        let _ = tx.send(Msg::Wake);
                    });
                },
                Event::WsOpen { id, url, protocols } => {
                    if !options.network {
                        board.http_fail(id, "this machine has no network");
                        continue;
                    }
                    if full(&live) {
                        board.http_fail(id, "too many requests still under way");
                        continue;
                    }
                    let (wtx, wrx) = channel();
                    conns.lock().unwrap().websockets.insert(id, wtx);
                    let closed = watch(&conns, id);
                    let (board, conns, egress, tx) =
                        (board.clone(), conns.clone(), egress.clone(), tx.clone());
                    let worker = live.clone();
                    std::thread::spawn(move || {
                        let _worker = worker;
                        websocket(&board, &conns, &closed, &egress, id, &url, &protocols, wrx);
                        let _ = tx.send(Msg::Wake);
                    });
                },
                Event::WsMessage { id, text, data } => {
                    let n = data.len().max(1);
                    let sent = conns
                        .lock()
                        .unwrap()
                        .websockets
                        .get(&id)
                        .is_some_and(|w| w.send(WsOut::Message(text, data)).is_ok());
                    if !sent {
                        board.tcp_consumed(id, n);
                    }
                },
                Event::WsClose { id, code } => {
                    if let Some(w) = conns.lock().unwrap().websockets.remove(&id) {
                        let _ = w.send(WsOut::Close(code));
                    }
                },
                Event::TcpOpen { id, host, port } => {
                    if !options.network || full(&live) {
                        board.tcp_refuse(id);
                        continue;
                    }
                    let worker = live.clone();
                    let closed = watch(&conns, id);
                    // A link: a direct connection to its address (a Unix socket or a TCP
                    // one), the host's own choice
                    let (found, dialer) = {
                        let links = links.lock().unwrap();
                        let found = links
                            .list
                            .iter()
                            .find(|t| t.matches(&host, port))
                            .filter(|t| t.unix_path().is_some() || t.tcp_address().is_some())
                            .cloned();
                        (found, links.dialer.clone())
                    };
                    if let Some(l) = found {
                        let (board, conns, tx) = (board.clone(), conns.clone(), tx.clone());
                        std::thread::spawn(move || {
                            match dialer.and_then(|d| d(&l)).unwrap_or_else(|| link(&l)) {
                                Ok(s) => {
                                    board.tcp_accept(id);
                                    attach(&board, &conns, &closed, id, s, worker);
                                },
                                Err(_) => board.tcp_refuse(id),
                            }
                            let _ = tx.send(Msg::Wake);
                        });
                        continue;
                    }
                    let target = options.tunnels.iter().find(|t| t.matches(&host, port));

                    // A tcp:// tunnel: a connection to its address in place of the guest's
                    let (host, port) = match target.and_then(|t| t.tcp_address()) {
                        Some((h, p)) => (h, p),
                        None => (host, port),
                    };
                    if let Some(t) = target.filter(|t| t.tcp_address().is_none()) {
                        let (ttx, trx) = channel();
                        conns.lock().unwrap().tunnels.insert(id, ttx);
                        let url = t.url.clone();
                        let (board, conns, egress, tx) =
                            (board.clone(), conns.clone(), egress.clone(), tx.clone());
                        std::thread::spawn(move || {
                            let _worker = worker;
                            tunnel(&board, &conns, &closed, &egress, id, &url, trx);
                            let _ = tx.send(Msg::Wake);
                        });
                        continue;
                    }
                    let (board, conns, egress, tx) =
                        (board.clone(), conns.clone(), egress.clone(), tx.clone());
                    std::thread::spawn(move || {
                        match egress.connect(&host, port) {
                            Ok(s) => {
                                board.tcp_accept(id);
                                attach(&board, &conns, &closed, id, s, worker);
                            },
                            Err(_) => board.tcp_refuse(id),
                        }
                        let _ = tx.send(Msg::Wake);
                    });
                },
                Event::TcpConnected { id } => {
                    if let Some(s) = forwarding.remove(&id) {
                        let closed = watch(&conns, id);
                        attach(&board, &conns, &closed, id, s, live.clone());
                    }
                },
                Event::TcpData { id, data } => {
                    let c = conns.lock().unwrap();
                    let n = data.len();
                    let sent = c
                        .sockets
                        .get(&id)
                        .map(|(w, _)| w)
                        .or(c.tunnels.get(&id))
                        .is_some_and(|w| w.send(Some(data)).is_ok());
                    drop(c);
                    if !sent {
                        // Nowhere to go (not connected yet, or gone): dropped, so consumed
                        board.tcp_consumed(id, n);
                    }
                },
                Event::TcpEof { id } => {
                    let c = conns.lock().unwrap();
                    if let Some(w) = c.sockets.get(&id).map(|(w, _)| w).or(c.tunnels.get(&id)) {
                        let _ = w.send(None);
                    }
                },
                Event::TcpClosed { id } => {
                    if let Some(s) = forwarding.remove(&id) {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                    let mut c = conns.lock().unwrap();
                    // Stop reading at once. What the guest wrote before closing may still be queued
                    // for the writer, which closes the socket once it has sent it: dropping the
                    // sender ends its queue.
                    if let Some((_, s)) = c.sockets.remove(&id) {
                        let _ = s.shutdown(Shutdown::Read);
                    }
                    c.websockets.remove(&id);
                    c.tunnels.remove(&id);
                    if let Some(f) = c.open.remove(&id) {
                        f.store(true, Ordering::Release);
                    }
                    if let Some(s) = c.waiting.remove(&id) {
                        let _ = s.shutdown(Shutdown::Both);
                    }
                },
                Event::Serial(_) | Event::Console(_) => {},
            }
        }
    }
    // The host is going: its sockets close, and the threads working for a connection stop as if
    // the guest had closed it (dropping the senders ends the WebSockets' and tunnels' queues)
    let c = std::mem::take(&mut *conns.lock().unwrap());
    for (_, s) in c.sockets.into_values() {
        let _ = s.shutdown(Shutdown::Both);
    }
    for f in c.open.into_values() {
        f.store(true, Ordering::Release);
    }
    for s in c.waiting.into_values() {
        let _ = s.shutdown(Shutdown::Both);
    }
}

/// Wait while the guest is behind on what we sent it.
fn backpressure(board: &Board, closed: &AtomicBool, id: u32) {
    while board.tcp_buffered(id) > BACKLOG && !closed.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[allow(clippy::too_many_arguments)]
fn http(
    board: &Board,
    conns: &Shared,
    closed: &AtomicBool,
    egress: &Egress,
    id: u32,
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
) {
    let opened = |s: &TcpStream| hold(conns, closed, id, s);
    match egress.request_on(method, url, headers, body, &opened) {
        Ok(mut r) => {
            board.http_respond(id, r.status, &r.reason, &r.headers);
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                if closed.load(Ordering::Acquire) {
                    return;
                }
                match r.body.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        board.http_body(id, &buf[..n]);
                        backpressure(board, closed, id);
                    },
                    Err(_) => {
                        // A broken transfer: the guest sees the connection end early
                        release(conns, id);
                        board.http_fail(id, "the transfer broke");
                        return;
                    },
                }
            }
            release(conns, id);
            board.http_end(id);
        },
        Err(e) => {
            release(conns, id);
            board.http_fail(id, &format!("could not reach {url}: {e}"));
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn websocket(
    board: &Board,
    conns: &Shared,
    closed: &AtomicBool,
    egress: &Egress,
    id: u32,
    url: &str,
    protocols: &[String],
    out: Receiver<WsOut>,
) {
    let key = crate::dev::web::base64_encode(&random_bytes(16));
    let opened = |s: &TcpStream| hold(conns, closed, id, s);
    let answer = egress.websocket_on(url, protocols, &key, &opened);
    release(conns, id);
    let (protocol, reader) = match answer {
        Ok(x) => x,
        Err(e) => {
            conns.lock().unwrap().websockets.remove(&id);
            board.http_fail(id, &format!("could not open {url}: {e}"));
            return;
        },
    };
    board.ws_accept(id, &protocol);
    // One thread owns the stream (TLS can't be split): poll it, and send what is queued
    let mut buf = reader.buffer().to_vec();
    let mut conn = reader.into_inner();
    let _ = conn.tcp().set_read_timeout(Some(Duration::from_millis(20)));
    let _ = conn.tcp().set_write_timeout(Some(WRITE_WAIT));
    let mut messages = ws::Messages::default();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        if closed.load(Ordering::Acquire) {
            let _ = say(&mut conn, ws::CLOSE, &ws::close_payload(1001), closed);
            return;
        }
        loop {
            match out.try_recv() {
                Ok(WsOut::Message(t, data)) => {
                    let opcode = if t { ws::TEXT } else { ws::BINARY };
                    let ok = say(&mut conn, opcode, &data, closed).is_ok();
                    board.tcp_consumed(id, data.len().max(1));
                    if !ok {
                        board.ws_close(id, 1006);
                        return;
                    }
                },
                Ok(WsOut::Close(code)) => {
                    let _ = say(&mut conn, ws::CLOSE, &ws::close_payload(code), closed);
                    return;
                },
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            }
        }
        let _ = conn.flush();
        match conn.read(&mut chunk) {
            Ok(0) => {
                board.ws_close(id, 1006);
                return;
            },
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {},
            Err(_) => {
                board.ws_close(id, 1006);
                return;
            },
        }
        // Whole frames from the server, none past ws::MAX_MESSAGE (alone or put together)
        loop {
            if ws::oversized(&buf) {
                let _ = say(&mut conn, ws::CLOSE, &ws::close_payload(ws::TOO_BIG), closed);
                board.ws_close(id, ws::TOO_BIG);
                return;
            }
            let Some((frame, used)) = ws::parse(&buf) else { break };
            buf.drain(..used);
            match frame.opcode {
                ws::CLOSE => {
                    board.ws_close(id, ws::close_code(&frame.payload));
                    return;
                },
                ws::PING => {
                    let _ = say(&mut conn, ws::PONG, &frame.payload, closed);
                },
                ws::PONG => {},
                _ => match messages.push(frame) {
                    Ok(Some((text, data))) => {
                        board.ws_send(id, text, &data);
                        backpressure(board, closed, id);
                    },
                    Ok(None) => {},
                    Err(ws::TooBig) => {
                        let _ = say(&mut conn, ws::CLOSE, &ws::close_payload(ws::TOO_BIG), closed);
                        board.ws_close(id, ws::TOO_BIG);
                        return;
                    },
                },
            }
        }
    }
}

/// A guest TCP connection carried over a WebSocket to `url`. The guest's SYN waits until the
/// WebSocket is open, so a tunnel that can't be reached is refused like a direct connection.
fn tunnel(
    board: &Board,
    conns: &Shared,
    closed: &AtomicBool,
    egress: &Egress,
    id: u32,
    url: &str,
    out: Receiver<Option<Vec<u8>>>,
) {
    let key = crate::dev::web::base64_encode(&random_bytes(16));
    let opened = |s: &TcpStream| hold(conns, closed, id, s);
    let answer = egress.websocket_on(url, &[], &key, &opened);
    release(conns, id);
    let reader = match answer {
        Ok((_, r)) => r,
        Err(_) => {
            conns.lock().unwrap().tunnels.remove(&id);
            board.tcp_refuse(id);
            return;
        },
    };
    board.tcp_accept(id);
    // As in websocket(): one thread owns the stream, polling it and sending what is queued
    let mut buf = reader.buffer().to_vec();
    let mut conn = reader.into_inner();
    let _ = conn.tcp().set_read_timeout(Some(Duration::from_millis(20)));
    let _ = conn.tcp().set_write_timeout(Some(WRITE_WAIT));
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        // What the guest wrote goes out before the close that may follow it
        let mut gone = false;
        loop {
            match out.try_recv() {
                Ok(Some(data)) => {
                    let ok = say(&mut conn, ws::BINARY, &data, closed).is_ok();
                    board.tcp_consumed(id, data.len());
                    if !ok {
                        abort(board, conns, id);
                        return;
                    }
                },
                // A WebSocket can't half-close: close it, and keep reading until the far side
                // answers with its own close
                Ok(None) => {
                    let _ = say(&mut conn, ws::CLOSE, &ws::close_payload(1000), closed);
                },
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                // The guest closed, after what is queued
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    gone = true;
                    break;
                },
            }
        }
        if gone || closed.load(Ordering::Acquire) {
            let _ = say(&mut conn, ws::CLOSE, &ws::close_payload(1000), closed);
            return;
        }
        let _ = conn.flush();
        match conn.read(&mut chunk) {
            Ok(0) => {
                board.tcp_close(id);
                return;
            },
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {},
            Err(_) => {
                abort(board, conns, id);
                return;
            },
        }
        loop {
            // A frame no buffer should hold: the tunnel's far end is broken or hostile
            if ws::oversized(&buf) {
                let _ = say(&mut conn, ws::CLOSE, &ws::close_payload(ws::TOO_BIG), closed);
                abort(board, conns, id);
                return;
            }
            let Some((frame, used)) = ws::parse(&buf) else { break };
            buf.drain(..used);
            match frame.opcode {
                ws::CLOSE => {
                    board.tcp_close(id);
                    return;
                },
                ws::PING => {
                    let _ = say(&mut conn, ws::PONG, &frame.payload, closed);
                },
                ws::PONG => {},
                // A byte stream: fragments and text frames are just more bytes
                _ => {
                    board.tcp_send(id, &frame.payload);
                    backpressure(board, closed, id);
                },
            }
        }
    }
}

/// Send a server a frame (see `write_while_open`).
fn say(
    conn: &mut egress::Conn,
    opcode: u8,
    payload: &[u8],
    closed: &AtomicBool,
) -> std::io::Result<()> {
    write_while_open(conn, &client_frame(opcode, payload), closed, LINGER)
}

/// A frame to a server: clients mask theirs, with a fresh random key each.
fn client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    ws::encode(opcode, payload, Some(random_bytes(4).try_into().unwrap()))
}

/// Pump a socket and a guest connection into each other.
fn attach(
    board: &Arc<Board>,
    conns: &Shared,
    closed: &Arc<AtomicBool>,
    id: u32,
    stream: TcpStream,
    worker: Arc<()>,
) {
    let _ = stream.set_nodelay(true);
    // For the writer (see `write_while_open`)
    let _ = stream.set_write_timeout(Some(WRITE_WAIT));
    let (wtx, wrx) = channel::<Option<Vec<u8>>>();
    let Ok(mut writer) = stream.try_clone() else {
        abort(board, conns, id);
        return;
    };
    let Ok(mut reader) = stream.try_clone() else {
        abort(board, conns, id);
        return;
    };
    {
        let mut c = conns.lock().unwrap();
        // The guest closed before the socket was here (TcpClosed is handled under this lock, and
        // sets the flag): nothing would ever remove it
        if closed.load(Ordering::Acquire) {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        c.sockets.insert(id, (wtx, stream));
    }
    // guest -> socket: what is written is consumed, and opens the guest's window again
    let wboard = board.clone();
    let wclosed = closed.clone();
    std::thread::spawn(move || {
        let _worker = worker;
        while let Ok(msg) = wrx.recv() {
            match msg {
                Some(data) => {
                    let ok = write_while_open(&mut writer, &data, &wclosed, LINGER).is_ok();
                    wboard.tcp_consumed(id, data.len());
                    if !ok {
                        break;
                    }
                },
                None => {
                    let _ = writer.shutdown(Shutdown::Write);
                },
            }
        }
        // The guest has closed, and everything it wrote is sent (or the socket is gone)
        let _ = writer.shutdown(Shutdown::Both);
    });
    // socket -> guest
    let board = board.clone();
    let closed = closed.clone();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => {
                    board.tcp_close(id);
                    break;
                },
                Ok(n) => {
                    board.tcp_send(id, &buf[..n]);
                    backpressure(&board, &closed, id);
                },
            }
        }
    });
}

#[cfg(test)]
mod host_tests;

#[cfg(test)]
mod tests {
    use super::Tunnel;

    #[test]
    fn tunnel_specs() {
        let t = Tunnel::parse("DB.internal:5432=wss://proxy.example.com/db?x=1").unwrap();
        assert_eq!(t.host.as_deref(), Some("db.internal"));
        assert_eq!(
            (t.port, t.url.as_str()),
            (5432, "wss://proxy.example.com/db?x=1")
        );
        assert!(t.matches("db.INTERNAL", 5432));
        assert!(!t.matches("db.internal", 5433));
        assert!(!t.matches("other", 5432));

        let any = Tunnel::parse("6379=ws://127.0.0.1:7000").unwrap();
        assert_eq!(any.host, None);
        assert!(any.matches("anything", 6379));

        let tcp = Tunnel::parse("db.internal:5432=tcp://127.0.0.1:15432").unwrap();
        assert_eq!(tcp.tcp_address(), Some(("127.0.0.1".to_string(), 15432)));
        assert!(tcp.matches("db.internal", 5432));
        assert_eq!(t.tcp_address(), None);

        for bad in [
            "5432",
            "db:5432=tcp://x",
            "db:5432=tcp://x:0",
            "db:5432=tcp://:5432",
            "db:5432=udp://x:5432",
            ":5432=ws://x",
            "db:0=ws://x",
            "db:nope=ws://x",
            "=ws://x",
        ] {
            assert_eq!(Tunnel::parse(bad), None, "{bad}");
        }
    }
}
