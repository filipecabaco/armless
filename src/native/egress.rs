//! Getting out of a native host: direct connections, or through the HTTP(S) proxy the
//! environment names (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY`) — sandboxes often
//! allow nothing else. TLS uses the system's roots (`SSL_CERT_FILE` included), so proxies that
//! intercept TLS with their own CA work too.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
    /// `Basic …` for Proxy-Authorization
    pub auth: Option<String>,
}

impl Proxy {
    /// From `http://[user:pass@]host[:port]`.
    pub fn parse(url: &str) -> Option<Proxy> {
        let rest = url.split_once("://").map_or(url, |(_, r)| r);
        let rest = rest.split('/').next()?;
        let (auth, hostport) = match rest.rsplit_once('@') {
            Some((a, h)) => (
                Some(format!(
                    "Basic {}",
                    crate::dev::web::base64_encode(a.as_bytes())
                )),
                h,
            ),
            None => (None, rest),
        };
        let (host, port) = split_host_port(hostport, 80)?;
        Some(Proxy { host, port, auth })
    }
}

fn split_host_port(s: &str, default: u16) -> Option<(String, u16)> {
    if let Some(r) = s.strip_prefix('[') {
        let (h, rest) = r.split_once(']')?;
        let port = match rest.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if rest.is_empty() => default,
            None => return None,
        };
        return Some((h.to_string(), port));
    }
    match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => Some((h.to_string(), p.parse().ok()?)),
        _ => Some((s.to_string(), default)),
    }
}

/// A name or an address and nothing else: no `user@`, no `#…` or `\…` that a proxy would end it
/// at, no space or line end.
fn valid_host(h: &str) -> bool {
    let bare = h.strip_prefix('[').and_then(|r| r.strip_suffix(']')).unwrap_or(h);
    crate::dev::web::host_name(h) || bare.parse::<std::net::Ipv6Addr>().is_ok()
}

/// How the host reaches the outside world on the guest's behalf.
#[derive(Clone, Debug, Default)]
pub struct Egress {
    /// For https://, wss:// and other TCP (tunnelled with CONNECT)
    pub https_proxy: Option<Proxy>,
    /// For http:// and ws://
    pub http_proxy: Option<Proxy>,
    pub no_proxy: Vec<String>,
    /// Allow connections to loopback, private and link-local addresses (off: the guest can't
    /// reach the host's own services or its network).
    pub allow_private: bool,
    /// Nothing leaves at all: no connection, request or WebSocket of the guest's reaches the
    /// outside (links, which the host's program sets, still do). A machine whose network is only
    /// for what it is linked to and what forwards in.
    pub deny_all: bool,
    /// Only these TCP ports are reached (empty: any). `[443]` lets the guest out to HTTPS (and
    /// wss://) and nothing else: plain HTTP and any other protocol are refused. Its DNS is answered
    /// inside the machine (names get addresses of its own; the host looks them up on connect), so
    /// it is not affected.
    pub ports: Vec<u16>,
}

fn env(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()))
}

impl Egress {
    pub fn from_env() -> Egress {
        let all = env(&["ALL_PROXY", "all_proxy"]);
        Egress {
            https_proxy: env(&["HTTPS_PROXY", "https_proxy"])
                .or(all.clone())
                .and_then(|u| Proxy::parse(&u)),
            http_proxy: env(&["HTTP_PROXY", "http_proxy"])
                .or(all)
                .and_then(|u| Proxy::parse(&u)),
            no_proxy: env(&["NO_PROXY", "no_proxy"])
                .map(|v| {
                    v.split(',')
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            allow_private: false,
            deny_all: false,
            ports: Vec::new(),
        }
    }

    fn refused(&self, what: &str) -> io::Result<()> {
        if self.deny_all {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("{what}: this machine has no way out (egress none)")));
        }
        Ok(())
    }

    /// Before a destination is handed to a proxy, which resolves names itself: refuse what is
    /// private as written (an IP literal, in any of the forms resolvers accept, or a `localhost`
    /// name), so that a proxy on loopback or in the host's network doesn't make
    /// `allow_private: false` mean nothing. Names the proxy resolves are its own policy's.
    fn named_private(&self, host: &str) -> io::Result<()> {
        if self.allow_private || !private_name(host) {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{host} is a private address: not reachable from the guest"),
        ))
    }

    /// A port the guest may not reach (`ports`)
    fn port_refused(&self, host: &str, port: u16) -> io::Result<()> {
        if !self.ports.is_empty() && !self.ports.contains(&port) {
            let allowed = self.ports.iter().map(u16::to_string).collect::<Vec<_>>().join(", ");
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{host}:{port}: only port {allowed} is reachable from the guest"),
            ));
        }
        Ok(())
    }

    fn bypass(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        self.no_proxy.iter().any(|p| {
            p == "*" || {
                let p = p.trim_start_matches("*.").trim_start_matches('.');
                host == p || host.ends_with(&format!(".{p}"))
            }
        })
    }

    fn proxy_for(&self, host: &str, tunnel: bool) -> Option<&Proxy> {
        if self.bypass(host) {
            return None;
        }
        if tunnel {
            self.https_proxy.as_ref()
        } else {
            self.http_proxy.as_ref()
        }
    }

    fn direct(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        let addrs: Vec<_> = (host, port).to_socket_addrs()?.collect();
        if !self.allow_private {
            if let Some(a) = addrs.iter().find(|a| private(a.ip())) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{host} is a private address ({}): not reachable from the guest",
                        a.ip()
                    ),
                ));
            }
        }
        reach(host, &addrs, TIMEOUT)
    }

    /// The proxy itself: wherever the environment says it is (often loopback or a private
    /// address), with the same connect timeout as everything else.
    fn proxy(&self, p: &Proxy) -> io::Result<TcpStream> {
        let addrs: Vec<_> = (p.host.as_str(), p.port).to_socket_addrs()?.collect();
        reach(&p.host, &addrs, TIMEOUT)
    }

    /// A TCP stream to host:port: direct, or tunnelled through the proxy with CONNECT.
    pub fn connect(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        self.refused(host)?;
        self.port_refused(host, port)?;
        if !valid_host(host) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{host:?} is not a host")));
        }
        let Some(p) = self.proxy_for(host, true) else {
            return self.direct(host, port);
        };
        self.named_private(host)?;
        let mut s = self.proxy(p)?;
        s.set_read_timeout(Some(TIMEOUT))?;
        let target =
            if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
        let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
        if let Some(a) = &p.auth {
            req.push_str(&format!("Proxy-Authorization: {a}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes())?;
        // Read the proxy's answer byte by byte: what follows it belongs to the tunnel
        let mut head = Vec::new();
        let mut b = [0u8];
        while !head.ends_with(b"\r\n\r\n") {
            if s.read(&mut b)? == 0 || head.len() > 16384 {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "the proxy closed the tunnel",
                ));
            }
            head.push(b[0]);
        }
        let status = String::from_utf8_lossy(&head);
        let code = status.split_whitespace().nth(1).unwrap_or("");
        if code != "200" {
            let line = status.lines().next().unwrap_or("").to_string();
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("proxy: {line}"),
            ));
        }
        s.set_read_timeout(None)?;
        Ok(s)
    }
}

/// Connect to the first of `addrs` that answers within `timeout`.
pub(super) fn reach(host: &str, addrs: &[SocketAddr], timeout: Duration) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, format!("{host}: no address"));
    for a in addrs {
        match TcpStream::connect_timeout(a, timeout) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            },
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            v.is_loopback()
                || v.is_private()
                || v.is_link_local()
                || v.is_broadcast()
                // "this network", 0.0.0.0/8: Docker Desktop's host.docker.internal is 0.250.250.254
                || a == 0
                // carrier-grade NAT, and the reserved 240.0.0.0/4
                || a == 100 && (b & 0xc0) == 64
                || a >= 240
                // IETF protocol assignments, 192.0.0.0/24
                || a == 192 && b == 0 && c == 0
                // benchmarking, 198.18.0.0/15: local proxies' fake addresses often come from it
                || a == 198 && (b & 0xfe) == 18
                // multicast
                || (a & 0xf0) == 224
        },
        // An IPv4 address written as IPv6 is that IPv4 address
        IpAddr::V6(v) if v.to_ipv4_mapped().is_some() => {
            private(IpAddr::V4(v.to_ipv4_mapped().unwrap()))
        },
        IpAddr::V6(v) => {
            let s = v.segments();
            let low_v4 = || IpAddr::V4(std::net::Ipv4Addr::new(
                (s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8,
            ));
            v.is_loopback()
                || v.is_unspecified()
                // unique local fc00::/7, link-local fe80::/10, site-local fec0::/10
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] & 0xffc0) == 0xfec0
                // multicast
                || (s[0] & 0xff00) == 0xff00
                // IPv4-compatible ::a.b.c.d (deprecated): that IPv4 address
                || s[..6] == [0; 6] && private(low_v4())
                // NAT64 64:ff9b::/96 carries an IPv4 address; 64:ff9b:1::/48 is for local use
                || s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] && private(low_v4())
                || s[0] == 0x64 && s[1] == 0xff9b && s[2] == 1
                // 6to4 2002::/16 carries an IPv4 address in its next 32 bits
                || s[0] == 0x2002 && private(IpAddr::V4(std::net::Ipv4Addr::new(
                    (s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8,
                )))
                // Teredo 2001::/32 tunnels to an IPv4 address it hides
                || s[0] == 0x2001 && s[1] == 0
        },
    }
}

/// Whether `host`, as a guest wrote it, names a private address without any lookup: an IP
/// literal (bracketed IPv6 included, and the shorthand IPv4 forms `inet_aton` accepts, such as
/// `2130706433`, `0x7f.1` or `127.1`, which proxies may parse the same way) or `localhost`.
fn private_name(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    let h = h.strip_prefix('[').and_then(|r| r.strip_suffix(']')).unwrap_or(&h);
    if h.is_empty() || h == "localhost" || h.ends_with(".localhost") {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return private(ip);
    }
    inet_aton(h).is_some_and(|v| private(IpAddr::V4(v)))
}

/// IPv4 as `inet_aton` reads it: one to four parts, each decimal, `0x` hex or `0` octal, the
/// last filling the bytes the others leave.
fn inet_aton(s: &str) -> Option<std::net::Ipv4Addr> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() > 4 {
        return None;
    }
    let mut nums = Vec::with_capacity(4);
    for p in &parts {
        let n = if let Some(x) = p.strip_prefix("0x") {
            u64::from_str_radix(x, 16).ok()?
        } else if p.len() > 1 && p.starts_with('0') {
            u64::from_str_radix(&p[1..], 8).ok()?
        } else {
            p.parse::<u64>().ok()?
        };
        nums.push(n);
    }
    let (last, head) = nums.split_last()?;
    if head.iter().any(|&n| n > 0xff) || *last >= 1u64 << (8 * (4 - head.len())) {
        return None;
    }
    let mut v = *last as u32;
    for (i, &n) in head.iter().enumerate() {
        v |= (n as u32) << (24 - 8 * i);
    }
    Some(v.into())
}

/// A stream that may be TLS.
pub enum Conn {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Conn {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(b),
            Conn::Tls(s) => match s.read(b) {
                // Servers that close without close_notify: an end, not an error
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(0),
                r => r,
            },
        }
    }
}

impl Write for Conn {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(b),
            Conn::Tls(s) => s.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
        }
    }
}

impl Conn {
    pub fn tcp(&self) -> &TcpStream {
        match self {
            Conn::Plain(s) => s,
            Conn::Tls(s) => s.get_ref(),
        }
    }
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            for c in rustls_native_certs::load_native_certs().certs {
                let _ = roots.add(c);
            }
            if roots.is_empty() {
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            }
            use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};
            // Deprecated for having no post-quantum key exchange; the other provider, aws-lc-rs, adds a
            // C library to every build
            #[allow(deprecated)]
            let mut provider = rustls::crypto::ring::default_provider();
            // X25519 first: rustls 0.23.48 moved P-384 ahead of it
            provider.kx_groups = vec![X25519, SECP256R1, SECP384R1];
            let provider = Arc::new(provider);
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("TLS versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

/// The parts of a URL a request needs.
pub struct Target {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    /// Path and query
    pub path: String,
}

impl Target {
    /// The request is made from the parts, so each must be only what it says: None for a URL
    /// with a space or a control character anywhere, or with more than a host and port before
    /// its path (`user@`, `\`). A fragment is not sent.
    pub fn parse(url: &str) -> Option<Target> {
        if url.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return None;
        }
        let url = url.split_once('#').map_or(url, |(u, _)| u);
        let (scheme, rest) = url.split_once("://")?;
        let secure = match scheme.to_ascii_lowercase().as_str() {
            "https" | "wss" => true,
            "http" | "ws" => false,
            _ => return None,
        };
        let (hostport, path) = match rest.find(['/', '?']) {
            Some(i) => (&rest[..i], rest[i..].to_string()),
            None => (rest, "/".to_string()),
        };
        let path = if path.starts_with('?') { format!("/{path}") } else { path };
        let (host, port) = split_host_port(hostport, if secure { 443 } else { 80 })?;
        if !valid_host(&host) {
            return None;
        }
        Some(Target {
            secure,
            host,
            port,
            path,
        })
    }

    fn authority(&self) -> String {
        let host =
            if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == if self.secure { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// `url`'s parts, or the error a request to it fails with.
    fn of(url: &str) -> io::Result<Target> {
        Target::parse(url)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("bad URL {url}")))
    }

    /// The stream for a request over `tcp`: with TLS on it, if the URL asks for that.
    fn secured(&self, tcp: TcpStream) -> io::Result<Conn> {
        if !self.secure {
            return Ok(Conn::Plain(tcp));
        }
        let name = rustls::pki_types::ServerName::try_from(self.host.clone())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let conn = rustls::ClientConnection::new(tls_config(), name).map_err(io::Error::other)?;
        Ok(Conn::Tls(Box::new(rustls::StreamOwned::new(conn, tcp))))
    }
}

impl Egress {
    /// Open the stream for a request to `t`, and the request target to put in it (absolute
    /// for plain HTTP through a proxy).
    pub fn open(&self, t: &Target) -> io::Result<(Conn, String)> {
        self.refused(&t.host)?;
        self.port_refused(&t.host, t.port)?;
        if !t.secure {
            if let Some(p) = self.proxy_for(&t.host, false) {
                self.named_private(&t.host)?;
                let s = self.proxy(p)?;
                return Ok((
                    Conn::Plain(s),
                    format!("http://{}{}", t.authority(), t.path),
                ));
            }
        }
        Ok((t.secured(self.connect(&t.host, t.port)?)?, t.path.clone()))
    }

    fn proxy_auth(&self, t: &Target) -> Option<String> {
        if t.secure {
            return None;
        }
        self.proxy_for(&t.host, false).and_then(|p| p.auth.clone())
    }
}

/// An HTTP/1.1 response being read.
pub struct Response {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Box<dyn Read + Send>,
}

/// A response's status, reason and headers.
type Head = (u16, String, Vec<(String, String)>);

/// The first of `headers` named `name`.
fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(h, _)| h.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// The longest line of a response head (or a chunk-size line) taken from a server or a proxy,
/// the most header lines, and the most interim responses before the real one.
const MAX_LINE: u64 = 16 << 10;
const MAX_HEADERS: usize = 256;
const MAX_INTERIM: usize = 16;

/// One line, of at most MAX_LINE bytes: a server sending more without an end of line is refused,
/// not buffered without end. Returns the bytes read (0 at the end of the stream).
fn read_line(r: &mut impl BufRead, line: &mut String) -> io::Result<usize> {
    let n = r.take(MAX_LINE).read_line(line)?;
    if n as u64 == MAX_LINE && !line.ends_with('\n') {
        return Err(io::Error::other("a response line too long"));
    }
    Ok(n)
}

fn read_head(r: &mut BufReader<Conn>) -> io::Result<Head> {
    let mut line = String::new();
    for _ in 0..=MAX_INTERIM {
        line.clear();
        if read_line(r, &mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "no response"));
        }
        let mut parts = line.trim_end().splitn(3, ' ');
        let _version = parts.next();
        let status: u16 = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| io::Error::other("bad status line"))?;
        let reason = parts.next().unwrap_or("").to_string();
        let mut headers = Vec::new();
        loop {
            let mut h = String::new();
            if read_line(r, &mut h)? == 0 || h.trim_end().is_empty() {
                break;
            }
            if headers.len() == MAX_HEADERS {
                return Err(io::Error::other("too many response headers"));
            }
            if let Some((k, v)) = h.trim_end().split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        // Interim answers (100 Continue, 103 Early Hints): the real one follows
        if (100..200).contains(&status) && status != 101 {
            continue;
        }
        return Ok((status, reason, headers));
    }
    Err(io::Error::other("too many interim responses"))
}

/// `Transfer-Encoding: chunked`, decoded. A stream that ends before the last chunk, or in what
/// follows it, is an error: the body is cut short.
struct Chunked {
    r: BufReader<Conn>,
    left: usize,
    done: bool,
}

impl Chunked {
    /// The next line: None if the stream ends before it.
    fn line(&mut self) -> io::Result<Option<String>> {
        let mut line = String::new();
        if read_line(&mut self.r, &mut line)? == 0 {
            return Ok(None);
        }
        if !line.ends_with('\n') {
            return Err(cut_short());
        }
        Ok(Some(line))
    }

    /// What follows the last chunk: trailers (ignored), then an empty line. A server that closes
    /// instead of sending any of it has still sent the whole body.
    fn trailers(&mut self) -> io::Result<()> {
        let mut next = self.line()?;
        for _ in 0..=MAX_HEADERS {
            match next {
                None => return Ok(()),
                Some(l) if l.trim().is_empty() => return Ok(()),
                Some(_) => next = Some(self.line()?.ok_or_else(cut_short)?),
            }
        }
        Err(io::Error::other("too many trailers"))
    }
}

fn cut_short() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "the body was cut short")
}

impl Read for Chunked {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.done {
            return Ok(0);
        }
        if self.left == 0 {
            let mut line = self.line()?.ok_or_else(cut_short)?;
            if line.trim().is_empty() {
                line = self.line()?.ok_or_else(cut_short)?;
            }
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
                .map_err(|_| io::Error::other("bad chunk size"))?;
            if size == 0 {
                self.trailers()?;
                self.done = true;
                return Ok(0);
            }
            self.left = size;
        }
        let max = out.len().min(self.left);
        let n = self.r.read(&mut out[..max])?;
        if n == 0 && max > 0 {
            return Err(cut_short());
        }
        self.left -= n;
        if self.left == 0 {
            let mut crlf = [0u8; 2];
            let _ = self.r.read_exact(&mut crlf);
        }
        Ok(n)
    }
}

impl Egress {
    /// Make an HTTP request (the guest's, as the web relay saw it).
    pub fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> io::Result<Response> {
        self.request_on(method, url, headers, body, &|_| {})
    }

    /// `request`, showing the caller the socket before anything is waited for on it, so that it
    /// can shut it down to give up.
    pub(crate) fn request_on(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
        opened: &dyn Fn(&TcpStream),
    ) -> io::Result<Response> {
        let t = Target::of(url)?;
        let (mut conn, target) = self.open(&t)?;
        opened(conn.tcp());
        let mut req = format!("{method} {target} HTTP/1.1\r\nHost: {}\r\n", t.authority());
        for (k, v) in headers {
            if !crate::dev::web::not_forwarded(&k.to_ascii_lowercase()) {
                req.push_str(&format!("{k}: {v}\r\n"));
            }
        }
        if !body.is_empty()
            || !matches!(
                method.to_ascii_uppercase().as_str(),
                "GET" | "HEAD" | "DELETE" | "OPTIONS"
            )
        {
            req.push_str(&format!("content-length: {}\r\n", body.len()));
        }
        if let Some(a) = self.proxy_auth(&t) {
            req.push_str(&format!("Proxy-Authorization: {a}\r\n"));
        }
        req.push_str("connection: close\r\n\r\n");
        conn.write_all(req.as_bytes())?;
        conn.write_all(body)?;
        conn.flush()?;
        let mut r = BufReader::with_capacity(64 * 1024, conn);
        let (status, reason, headers) = read_head(&mut r)?;
        let no_body = method.eq_ignore_ascii_case("HEAD") || status == 204 || status == 304;
        let body: Box<dyn Read + Send> = if no_body {
            Box::new(io::empty())
        } else if header(&headers, "transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
        {
            Box::new(Chunked {
                r,
                left: 0,
                done: false,
            })
        } else if let Some(n) = header(&headers, "content-length").and_then(|v| v.parse::<u64>().ok()) {
            Box::new(r.take(n))
        } else {
            Box::new(r)
        };
        Ok(Response {
            status,
            reason,
            headers,
            body,
        })
    }

    /// Open a WebSocket: the server's chosen subprotocol, and the stream (frames from here on).
    pub fn websocket(
        &self,
        url: &str,
        protocols: &[String],
        key: &str,
    ) -> io::Result<(String, BufReader<Conn>)> {
        self.websocket_on(url, protocols, key, &|_| {})
    }

    /// `websocket`, showing the caller the socket as `request_on` does.
    pub(crate) fn websocket_on(
        &self,
        url: &str,
        protocols: &[String],
        key: &str,
        opened: &dyn Fn(&TcpStream),
    ) -> io::Result<(String, BufReader<Conn>)> {
        let t = Target::of(url)?;
        // A WebSocket is a long-lived stream: always a tunnel (or direct), never a forwarding proxy
        let tcp = self.connect(&t.host, t.port)?;
        opened(&tcp);
        let mut conn = t.secured(tcp)?;
        let mut req = format!(
            "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n",
            t.path,
            t.authority()
        );
        if !protocols.is_empty() {
            req.push_str(&format!(
                "Sec-WebSocket-Protocol: {}\r\n",
                protocols.join(", ")
            ));
        }
        req.push_str("\r\n");
        conn.write_all(req.as_bytes())?;
        conn.flush()?;
        let mut r = BufReader::with_capacity(64 * 1024, conn);
        let (status, reason, headers) = read_head(&mut r)?;
        if status != 101 {
            return Err(io::Error::other(format!(
                "the server answered {status} {reason}"
            )));
        }
        // A server that switched to WebSocket says so, and proves it read our key (RFC 6455
        // 4.1): anything else, such as a cache or a proxy answering 101, isn't one
        let expected = crate::dev::web::ws::accept_key(key);
        if !header(&headers, "upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
            || header(&headers, "sec-websocket-accept") != Some(expected.as_str())
        {
            return Err(io::Error::other("the server's answer is not a WebSocket handshake"));
        }
        let protocol = header(&headers, "sec-websocket-protocol").unwrap_or_default().to_string();
        Ok((protocol, r))
    }
}

#[cfg(test)]
mod http_tests;

#[cfg(test)]
mod tests {
    use super::{private, private_name};

    #[test]
    fn private_addresses() {
        for a in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.65.254",
            "169.254.169.254",
            "0.250.250.254",
            "0.0.0.0",
            "100.64.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:0.250.250.254",
            "192.0.0.170",
            "198.18.0.1",
            "198.19.255.254",
            "224.0.0.1",
            "fec0::1",
            "ff02::1",
            "::127.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::7f00:1",
            "64:ff9b:1::1",
            "2002:7f00:1::1",
            "2002:c0a8:101::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
        ] {
            assert!(private(a.parse().unwrap()), "{a} should be private");
        }
        for a in [
            "140.82.121.6",
            "1.1.1.1",
            "100.128.0.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
            "198.20.0.1",
            "64:ff9b::101:101",
            "2002:101:101::1",
            "2001:db8::1",
        ] {
            assert!(!private(a.parse().unwrap()), "{a} should be reachable");
        }
    }

    #[test]
    fn names_that_are_private_as_written() {
        for h in [
            "localhost",
            "LOCALHOST.",
            "db.localhost",
            "127.0.0.1",
            "127.1",
            "2130706433",
            "0x7f.1",
            "0177.0.0.1",
            "0x7f000001",
            "169.254.169.254",
            "0xa9.0xfe.0xa9.0xfe",
            "[::1]",
            "::ffff:10.0.0.1",
            "[fd00:ec2::254]",
            "0",
        ] {
            assert!(private_name(h), "{h} should be private");
        }
        for h in ["example.com", "1.1.1.1", "16843009", "[2606:4700::1111]", "0x1.0x1.0x1.0x1", "localhost.example.com", "127.0.0.1.nip.io"] {
            assert!(!private_name(h), "{h} should not be refused by name");
        }
    }
}
