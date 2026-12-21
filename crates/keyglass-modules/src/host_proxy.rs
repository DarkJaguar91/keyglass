//! Loopback-only authenticated HTTP/HTTPS proxy for managed host module helpers.
//!
//! On macOS, Local Network privacy attributes outbound LAN sockets to the calling executable's
//! code-signing identity (or its live GUI parent app). External interpreters launched by a
//! background `keyglassd` (e.g. Python running `prusa_poller.py`) lose that attribution as soon
//! as Keyglass Studio closes, causing LAN requests to fail with `EHOSTUNREACH` (`Errno 65`).
//!
//! Routing managed helpers' `HTTP_PROXY` / `HTTPS_PROXY` through this loopback listener makes
//! `keyglassd` itself — signed with `dev.keyglass.studio` — open the outbound TCP sockets so
//! helpers keep working whether Studio is open or closed.

use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_CONCURRENT_CONNS: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REQUEST_BODY_BYTES: u64 = 16 * 1024 * 1024;

pub struct HostNetworkProxy {
    addr: SocketAddr,
    proxy_url: String,
    shutdown: Arc<AtomicBool>,
}

impl HostNetworkProxy {
    /// Starts an authenticated loopback proxy on an ephemeral `127.0.0.1` port.
    pub fn start() -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let secret = generate_secret();
        let expected_auth = format!("Basic {}", base64_encode(format!("kg:{secret}").as_bytes()));
        let proxy_url = format!("http://kg:{secret}@127.0.0.1:{}", addr.port());

        let shutdown = Arc::new(AtomicBool::new(false));
        let active = Arc::new(AtomicUsize::new(0));
        let shutdown_bg = shutdown.clone();
        let expected_bg = Arc::new(expected_auth);

        std::thread::Builder::new()
            .name("keyglass-host-proxy".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if shutdown_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        continue;
                    };
                    let prev = active.fetch_add(1, Ordering::AcqRel);
                    if prev >= MAX_CONCURRENT_CONNS {
                        active.fetch_sub(1, Ordering::AcqRel);
                        let mut s = stream;
                        let _ = s.write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                        );
                        continue;
                    }
                    let active_c = active.clone();
                    let auth_c = expected_bg.clone();
                    let _ = std::thread::Builder::new()
                        .name("keyglass-host-proxy-conn".into())
                        .spawn(move || {
                            struct Guard(Arc<AtomicUsize>);
                            impl Drop for Guard {
                                fn drop(&mut self) {
                                    self.0.fetch_sub(1, Ordering::AcqRel);
                                }
                            }
                            let _guard = Guard(active_c);
                            let _ = handle_connection(stream, &auth_c);
                        });
                }
            })?;

        Ok(Self {
            addr,
            proxy_url,
            shutdown,
        })
    }

    pub fn proxy_url(&self) -> &str {
        &self.proxy_url
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for HostNetworkProxy {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
    }
}

fn handle_connection(mut client: TcpStream, expected_auth: &str) -> io::Result<()> {
    let _ = client.set_read_timeout(Some(IO_TIMEOUT));
    let _ = client.set_write_timeout(Some(IO_TIMEOUT));

    let (head_bytes, leftover) = match read_header_block(&mut client) {
        Ok(v) => v,
        Err(_) => {
            let _ = client.write_all(
                b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            return Ok(());
        }
    };

    let head_str = match std::str::from_utf8(&head_bytes) {
        Ok(s) => s,
        Err(_) => {
            let _ = client.write_all(
                b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
            return Ok(());
        }
    };

    let mut lines = head_str.split("\r\n");
    let Some(req_line) = lines.next() else {
        return Ok(());
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target), Some(_version)) = (parts.next(), parts.next(), parts.next())
    else {
        let _ = client.write_all(
            b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
        return Ok(());
    };

    let mut proxy_auth: Option<&str> = None;
    let mut forward_headers: Vec<(&str, &str)> = Vec::new();
    let mut content_length: u64 = 0;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        let name_t = name.trim();
        let val_t = val.trim();
        if name_t.eq_ignore_ascii_case("proxy-authorization") {
            proxy_auth = Some(val_t);
            continue;
        }
        if name_t.eq_ignore_ascii_case("proxy-connection")
            || name_t.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        if name_t.eq_ignore_ascii_case("content-length") {
            if let Ok(n) = val_t.parse::<u64>() {
                content_length = n;
            }
        }
        forward_headers.push((name_t, val_t));
    }

    if !proxy_auth.is_some_and(|got| constant_time_eq(got.as_bytes(), expected_auth.as_bytes())) {
        let _ = client.write_all(
            b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"keyglass\"\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
        return Ok(());
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        return handle_connect(client, target, &leftover);
    }

    if content_length > MAX_REQUEST_BODY_BYTES {
        let _ = client.write_all(
            b"HTTP/1.1 413 Payload Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
        return Ok(());
    }

    handle_http_forward(
        client,
        method,
        target,
        &forward_headers,
        content_length,
        &leftover,
    )
}

fn handle_connect(mut client: TcpStream, authority: &str, leftover: &[u8]) -> io::Result<()> {
    let mut upstream = match connect_host_port(authority, 443) {
        Ok(s) => s,
        Err(e) => {
            send_bad_gateway(&mut client, &e);
            return Ok(());
        }
    };
    let _ = upstream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = upstream.set_write_timeout(Some(IO_TIMEOUT));

    client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")?;
    client.flush()?;
    if !leftover.is_empty() {
        upstream.write_all(leftover)?;
    }

    let mut c_read = client.try_clone()?;
    let mut u_write = upstream.try_clone()?;
    let pump = std::thread::spawn(move || {
        let _ = io::copy(&mut c_read, &mut u_write);
        let _ = u_write.shutdown(std::net::Shutdown::Write);
    });
    let _ = io::copy(&mut upstream, &mut client);
    let _ = client.shutdown(std::net::Shutdown::Write);
    let _ = pump.join();
    Ok(())
}

fn handle_http_forward(
    mut client: TcpStream,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    content_length: u64,
    leftover: &[u8],
) -> io::Result<()> {
    let Some((authority, path_and_query)) = parse_http_target(target) else {
        let _ = client.write_all(
            b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        );
        return Ok(());
    };

    let mut upstream = match connect_host_port(&authority, 80) {
        Ok(s) => s,
        Err(e) => {
            send_bad_gateway(&mut client, &e);
            return Ok(());
        }
    };
    let _ = upstream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = upstream.set_write_timeout(Some(IO_TIMEOUT));

    let mut out = Vec::with_capacity(512);
    let _ = write!(out, "{method} {path_and_query} HTTP/1.1\r\n");
    let has_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
    if !has_host {
        let _ = write!(out, "Host: {authority}\r\n");
    }
    for (k, v) in headers {
        let _ = write!(out, "{k}: {v}\r\n");
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    upstream.write_all(&out)?;

    if content_length > 0 {
        let from_leftover = (leftover.len() as u64).min(content_length) as usize;
        if from_leftover > 0 {
            upstream.write_all(&leftover[..from_leftover])?;
        }
        let remaining = content_length.saturating_sub(from_leftover as u64);
        if remaining > 0 {
            let mut body_reader = (&mut client).take(remaining);
            io::copy(&mut body_reader, &mut upstream)?;
        }
    }
    upstream.flush()?;

    let _ = io::copy(&mut upstream, &mut client);
    let _ = client.flush();
    Ok(())
}

fn parse_http_target(target: &str) -> Option<(String, String)> {
    let rest = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("HTTP://"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some((authority.to_string(), path.to_string()))
}

fn connect_host_port(authority: &str, default_port: u16) -> io::Result<TcpStream> {
    let addr_str = if authority.starts_with('[') {
        if authority.contains("]:") {
            authority.to_string()
        } else {
            format!("{authority}:{default_port}")
        }
    } else if authority.contains(':') {
        authority.to_string()
    } else {
        format!("{authority}:{default_port}")
    };

    let mut last_err = io::Error::new(io::ErrorKind::AddrNotAvailable, "could not resolve host");
    for addr in addr_str.to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn read_header_block(stream: &mut TcpStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(pos) = find_header_end(&buf) {
            let leftover = buf.split_off(pos + 4);
            buf.truncate(pos);
            return Ok((buf, leftover));
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP header block too large",
            ));
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF before header end",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn send_bad_gateway(client: &mut TcpStream, err: &io::Error) {
    let body = format!("Keyglass local network proxy error: {err}");
    let resp = format!(
        "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = client.write_all(resp.as_bytes());
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn generate_secret() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut hasher = Sha256::new();
    #[cfg(unix)]
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let mut entropy = [0u8; 32];
        let _ = f.read_exact(&mut entropy);
        hasher.update(entropy);
    }
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    if let Ok(d) = SystemTime::now().duration_since(UNIX_EPOCH) {
        hasher.update(d.as_nanos().to_le_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{b:02x}"));
    }
    hex
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_forwards_http_strips_proxy_auth_and_rejects_unauthenticated_clients() {
        // Fake upstream HTTP server that echoes back the raw request line + headers.
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_addr = upstream.local_addr().unwrap();
        let up_thread = std::thread::spawn(move || {
            let (mut s, _) = upstream.accept().unwrap();
            let (head, _) = read_header_block(&mut s).unwrap();
            let body = String::from_utf8_lossy(&head).into_owned();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(resp.as_bytes()).unwrap();
        });

        let proxy = HostNetworkProxy::start().unwrap();

        // 1. Unauthenticated caller must be rejected with 407.
        let mut unauth = TcpStream::connect(proxy.addr()).unwrap();
        write!(
            unauth,
            "GET http://{up_addr}/api/v1/status HTTP/1.1\r\nHost: {up_addr}\r\n\r\n"
        )
        .unwrap();
        let mut resp_unauth = String::new();
        unauth.read_to_string(&mut resp_unauth).unwrap();
        assert!(
            resp_unauth.starts_with("HTTP/1.1 407 "),
            "got: {resp_unauth}"
        );

        // 2. Authenticated caller reaches upstream and Proxy-Authorization is stripped.
        let creds = proxy
            .proxy_url()
            .strip_prefix("http://")
            .unwrap()
            .split('@')
            .next()
            .unwrap();
        let auth_hdr = format!("Basic {}", base64_encode(creds.as_bytes()));
        let mut authed = TcpStream::connect(proxy.addr()).unwrap();
        write!(
            authed,
            "GET http://{up_addr}/api/v1/status HTTP/1.1\r\nHost: {up_addr}\r\nX-Api-Key: secret123\r\nProxy-Authorization: {auth_hdr}\r\n\r\n"
        )
        .unwrap();
        let mut resp_ok = String::new();
        authed.read_to_string(&mut resp_ok).unwrap();
        assert!(resp_ok.starts_with("HTTP/1.1 200 OK"), "got: {resp_ok}");
        assert!(resp_ok.contains("GET /api/v1/status HTTP/1.1"));
        assert!(resp_ok.contains("X-Api-Key: secret123"));
        assert!(
            !resp_ok.to_ascii_lowercase().contains("proxy-authorization"),
            "Proxy-Authorization leaked upstream: {resp_ok}"
        );

        up_thread.join().unwrap();
    }

    #[test]
    fn proxy_connect_tunnels_bidirectional_bytes() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_addr = upstream.local_addr().unwrap();
        let up_thread = std::thread::spawn(move || {
            let (mut s, _) = upstream.accept().unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"PING");
            s.write_all(b"PONG").unwrap();
        });

        let proxy = HostNetworkProxy::start().unwrap();
        let creds = proxy
            .proxy_url()
            .strip_prefix("http://")
            .unwrap()
            .split('@')
            .next()
            .unwrap();
        let auth_hdr = format!("Basic {}", base64_encode(creds.as_bytes()));

        let mut client = TcpStream::connect(proxy.addr()).unwrap();
        write!(
            client,
            "CONNECT {up_addr} HTTP/1.1\r\nHost: {up_addr}\r\nProxy-Authorization: {auth_hdr}\r\n\r\n"
        )
        .unwrap();
        let (head, _) = read_header_block(&mut client).unwrap();
        assert!(
            std::str::from_utf8(&head)
                .unwrap()
                .starts_with("HTTP/1.1 200 "),
            "unexpected CONNECT reply: {}",
            String::from_utf8_lossy(&head)
        );
        client.write_all(b"PING").unwrap();
        let mut reply = [0u8; 4];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"PONG");

        up_thread.join().unwrap();
    }
}
