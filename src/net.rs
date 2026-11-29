//! HTTPS/HTTP client with rustls + Mozilla roots, custom headers, and redirect support.
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const MAX_BODY: usize = 24 << 20;
const MAX_REDIRECTS: usize = 6;

pub const SAFARI_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";

pub struct Response {
    pub status: u16,
    pub final_url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let c = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
            Arc::new(c)
        })
        .clone()
}

pub fn parse_url(url: &str) -> io::Result<(bool, String, u16, String)> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid URL scheme"));
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let default_port = if https { 443 } else { 80 };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad port"))?,
        ),
        None => (authority.to_string(), default_port),
    };
    Ok((https, host, port, path.to_string()))
}

pub fn resolve_url(base: &str, rel: &str) -> String {
    let rel = rel.trim();
    if rel.starts_with("https://") || rel.starts_with("http://") {
        return rel.to_string();
    }
    let Ok((https, host, port, base_path)) = parse_url(base) else {
        return rel.to_string();
    };
    let scheme = if https { "https" } else { "http" };
    let default_port = if https { 443 } else { 80 };
    let origin = if port == default_port {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    };
    if rel.starts_with("//") {
        return format!("{scheme}:{rel}");
    }
    if rel.starts_with('/') {
        return format!("{origin}{rel}");
    }
    let path_only = base_path.split('?').next().unwrap_or("/");
    let dir = match path_only.rfind('/') {
        Some(i) => &path_only[..=i],
        None => "/",
    };
    format!("{origin}{dir}{rel}")
}

pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                out.push_str(&format!("%{:02X}", b));
            }
        }
    }
    out
}

pub fn get(url: &str, headers: &[(&str, &str)]) -> io::Result<Response> {
    get_timeout(url, headers, 20)
}

pub fn get_timeout(url: &str, headers: &[(&str, &str)], timeout_secs: u64) -> io::Result<Response> {
    let mut current = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let resp = fetch_once(&current, headers, timeout_secs)?;
        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = resp.header("location") {
                current = resolve_url(&current, loc);
                continue;
            }
        }
        return Ok(resp);
    }
    Err(io::Error::other("too many redirects"))
}

fn fetch_once(url: &str, headers: &[(&str, &str)], timeout_secs: u64) -> io::Result<Response> {
    let (https, host, port, path) = parse_url(url)?;
    let sock = TcpStream::connect((host.as_str(), port))?;
    let _ = sock.set_read_timeout(Some(Duration::from_secs(timeout_secs)));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(timeout_secs)));

    let host_header = if (https && port == 443) || (!https && port == 80) {
        host.clone()
    } else {
        format!("{host}:{port}")
    };

    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n"
    );
    let mut has_ua = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("user-agent") {
            has_ua = true;
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_ua {
        req.push_str(&format!("User-Agent: {SAFARI_UA}\r\n"));
    }
    req.push_str("\r\n");

    if https {
        let name = rustls::pki_types::ServerName::try_from(host)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let conn = rustls::ClientConnection::new(tls_config(), name).map_err(io::Error::other)?;
        let mut tls = rustls::StreamOwned::new(conn, sock);
        tls.write_all(req.as_bytes())?;
        tls.flush()?;
        read_response(BufReader::with_capacity(32 << 10, tls), url.to_string())
    } else {
        let mut s = sock;
        s.write_all(req.as_bytes())?;
        s.flush()?;
        read_response(BufReader::with_capacity(32 << 10, s), url.to_string())
    }
}

fn read_response<R: Read>(mut r: BufReader<R>, final_url: String) -> io::Result<Response> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty response"));
    }
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| io::Error::other(format!("bad status line: {line:?}")))?;

    let mut headers = Vec::new();
    loop {
        line.clear();
        r.read_line(&mut line)?;
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let find = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };

    let mut body = Vec::new();
    if let Some(n) = find("content-length").and_then(|v| v.parse::<usize>().ok()) {
        if n > MAX_BODY {
            return Err(io::Error::other("response too large"));
        }
        body.resize(n, 0);
        r.read_exact(&mut body)?;
    } else if find("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        loop {
            line.clear();
            r.read_line(&mut line)?;
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
                .map_err(io::Error::other)?;
            if size == 0 {
                break;
            }
            if body.len() + size > MAX_BODY {
                return Err(io::Error::other("chunked response too large"));
            }
            let at = body.len();
            body.resize(at + size, 0);
            r.read_exact(&mut body[at..])?;
            line.clear();
            r.read_line(&mut line)?;
        }
    } else {
        match r.read_to_end(&mut body) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && !body.is_empty() => {}
            Err(e) => return Err(e),
        }
    }

    Ok(Response {
        status,
        final_url,
        headers,
        body,
    })
}
