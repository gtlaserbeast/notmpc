//! Just enough HTTP/1.1 for a Plex server and a Plex Companion player on
//! the local network: one request per connection, plain `http://`, with
//! bodies sized by Content-Length, chunked, or ended by the close.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

/// Where requests go: `host:port`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Server {
    pub host: String,
    pub port: u16,
}

impl Server {
    /// `http://host:port` (or `host:port`, or just `host` with `default_port`).
    pub fn parse(url: &str, default_port: u16) -> Result<Self> {
        let url = url.trim().trim_end_matches('/');
        if url.starts_with("https://") {
            bail!("{url}: only plain http:// is supported (use the server's LAN address)");
        }
        let rest = url.strip_prefix("http://").unwrap_or(url);
        if rest.is_empty() || rest.contains('/') {
            bail!("{url:?}: expected http://host:port");
        }
        let (host, port) = match rest.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && !h.ends_with(':') => {
                (h, p.parse().map_err(|_| anyhow!("{url}: bad port {p:?}"))?)
            }
            _ => (rest, default_port),
        };
        Ok(Self { host: host.trim_matches(['[', ']']).to_owned(), port })
    }
}

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    /// The body, if the status is 2xx.
    pub fn ok(self) -> Result<Vec<u8>> {
        if (200..300).contains(&self.status) { Ok(self.body) } else { bail!("HTTP {}", self.status) }
    }
}

/// Sends one request and reads the whole response. `timeout` bounds the
/// connect and each read/write.
pub fn request(
    method: &str,
    server: &Server,
    path: &str,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<Response> {
    let addr = (server.host.as_str(), server.port)
        .to_socket_addrs()
        .with_context(|| format!("resolving {}", server.host))?
        .next()
        .ok_or_else(|| anyhow!("{}: no address", server.host))?;
    let mut stream =
        TcpStream::connect_timeout(&addr, timeout).with_context(|| format!("{}:{}", server.host, server.port))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nContent-Length: 0\r\n",
        server.host, server.port
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    read_response(BufReader::new(stream))
}

fn read_response(mut r: impl BufRead) -> Result<Response> {
    let mut line = String::new();
    r.read_line(&mut line)?;
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("bad HTTP status line {:?}", line.trim_end()))?;
    let (mut length, mut chunked) = (None, false);
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            bail!("connection closed in the headers");
        }
        let h = line.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                length = v.parse::<usize>().ok();
            } else if k.eq_ignore_ascii_case("transfer-encoding") && v.eq_ignore_ascii_case("chunked") {
                chunked = true;
            }
        }
    }
    let mut body = Vec::new();
    if chunked {
        loop {
            line.clear();
            r.read_line(&mut line)?;
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or(""), 16)
                .map_err(|_| anyhow!("bad chunk size {:?}", line.trim()))?;
            if size == 0 {
                break;
            }
            let start = body.len();
            body.resize(start + size, 0);
            r.read_exact(&mut body[start..])?;
            line.clear();
            r.read_line(&mut line)?;
        }
    } else if let Some(n) = length {
        body.resize(n, 0);
        r.read_exact(&mut body)?;
    } else {
        r.read_to_end(&mut body)?;
    }
    Ok(Response { status, body })
}

/// Percent-encodes a query value (everything but RFC 3986 unreserved).
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `path?k=v&...`, values encoded.
pub fn with_query(path: &str, params: &[(&str, String)]) -> String {
    if params.is_empty() {
        return path.to_owned();
    }
    let q: Vec<String> = params.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect();
    format!("{path}{}{}", if path.contains('?') { '&' } else { '?' }, q.join("&"))
}

/// Attributes of the first `<tag ...>` element in `xml` whose attributes
/// satisfy `pick`. Enough for Plex Companion's small, flat replies.
pub fn xml_element(xml: &str, tag: &str, pick: impl Fn(&[(String, String)]) -> bool) -> Option<Vec<(String, String)>> {
    let open = format!("<{tag}");
    let mut rest = xml;
    while let Some(at) = rest.find(&open) {
        let after = &rest[at + open.len()..];
        if !after.starts_with(|c: char| c.is_whitespace() || c == '/' || c == '>') {
            rest = after;
            continue;
        }
        let end = after.find('>').unwrap_or(after.len());
        let attrs = xml_attrs(&after[..end]);
        if pick(&attrs) {
            return Some(attrs);
        }
        rest = &after[end..];
    }
    None
}

fn xml_attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(eq) = rest.find("=\"") {
        let name = rest[..eq].rsplit(|c: char| c.is_whitespace()).next().unwrap_or("").to_owned();
        let after = &rest[eq + 2..];
        let Some(close) = after.find('"') else { break };
        out.push((name, unescape(&after[..close])));
        rest = &after[close + 1..];
    }
    out
}

fn unescape(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_servers() {
        let s = |u| Server::parse(u, 32400).unwrap();
        assert_eq!(s("http://10.0.0.2:32400"), Server { host: "10.0.0.2".into(), port: 32400 });
        assert_eq!(s("http://10.0.0.2/"), Server { host: "10.0.0.2".into(), port: 32400 });
        assert_eq!(s("10.0.0.3:9"), Server { host: "10.0.0.3".into(), port: 9 });
        assert!(Server::parse("https://x:1", 1).is_err());
        assert!(Server::parse("http://x:1/library", 1).is_err());
        assert!(Server::parse("http://x:port", 1).is_err());
    }

    #[test]
    fn reads_all_three_body_kinds() {
        let read = |raw: &str| read_response(raw.as_bytes()).unwrap();
        let r = read("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloEXTRA");
        assert_eq!((r.status, r.body.as_slice()), (200, b"hello".as_slice()));
        let r = read("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5;x=y\r\npedia\r\n0\r\n\r\n");
        assert_eq!(r.body, b"Wikipedia");
        let r = read("HTTP/1.0 404 Not Found\r\nServer: x\r\n\r\nall of it");
        assert_eq!((r.status, r.body.as_slice()), (404, b"all of it".as_slice()));
        assert!(read_response("garbage\r\n\r\n".as_bytes()).is_err());
    }

    #[test]
    fn encodes_queries() {
        assert_eq!(encode("server://ab/c,d e&f"), "server%3A%2F%2Fab%2Fc%2Cd%20e%26f");
        assert_eq!(with_query("/a", &[("x", "1".into()), ("y", "a b".into())]), "/a?x=1&y=a%20b");
        assert_eq!(with_query("/a?k=1", &[("x", "2".into())]), "/a?k=1&x=2");
        assert_eq!(with_query("/a", &[]), "/a");
    }

    #[test]
    fn finds_elements_and_attributes() {
        let xml = r#"<MediaContainer commandID="1">
  <Timeline type="music" state="playing" time="392153" key="/library/metadata/41529" title="A &amp; B"/>
  <Timeline type="video" state="stopped"/>
  <Timelines type="x"/>
</MediaContainer>"#;
        let get = |a: &[(String, String)], k: &str| a.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        let music = xml_element(xml, "Timeline", |a| get(a, "type").as_deref() == Some("music")).unwrap();
        assert_eq!(get(&music, "time").as_deref(), Some("392153"));
        assert_eq!(get(&music, "title").as_deref(), Some("A & B"));
        let video = xml_element(xml, "Timeline", |a| get(a, "type").as_deref() == Some("video")).unwrap();
        assert_eq!(get(&video, "state").as_deref(), Some("stopped"));
        assert!(xml_element(xml, "Timeline", |a| get(a, "type").as_deref() == Some("x")).is_none(), "not <Timelines>");
    }
}
