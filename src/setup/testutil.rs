//! Tiny local HTTP server for tests (supports `Range` and `If-Range`, optionally ignoring the range).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

pub struct TestServer {
    pub base: String,
    /// The `Range` header of every request, in arrival order (`None` when absent).
    pub ranges: Arc<Mutex<Vec<Option<String>>>>,
    /// The `If-Range` header of every request, in arrival order.
    pub if_ranges: Arc<Mutex<Vec<Option<String>>>>,
    /// The strong `ETag` every answer carries; an `If-Range` with another value gets the whole body (200).
    pub etag: String,
}

/// What the server saw of one request.
struct Request {
    path: String,
    range: Option<String>,
    if_range: Option<String>,
}

fn read_request(stream: &TcpStream) -> std::io::Result<Request> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let path = request_line.split_whitespace().nth(1).unwrap_or("/").to_string();
    let (mut range, mut if_range) = (None, None);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("range") {
                range = Some(v.trim().to_string());
            } else if k.eq_ignore_ascii_case("if-range") {
                if_range = Some(v.trim().to_string());
            }
        }
    }
    Ok(Request { path, range, if_range })
}

impl TestServer {
    /// Serves `routes` (path → body). With `honor_range == false` the server always answers 200 with the full body.
    pub fn start(routes: HashMap<String, Vec<u8>>, honor_range: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let base = format!("http://{}", listener.local_addr().unwrap());
        let ranges = Arc::new(Mutex::new(Vec::new()));
        let if_ranges = Arc::new(Mutex::new(Vec::new()));
        let etag = "\"muhatap-test-v1\"".to_string();
        let (seen, seen_if, tag) = (ranges.clone(), if_ranges.clone(), etag.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = handle(stream, &routes, honor_range, &tag, &seen, &seen_if);
            }
        });
        Self { base, ranges, if_ranges, etag }
    }

    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
}

/// Answers every request with the same raw status line, headers and body (GitHub error answers in tests).
/// Returns the server's base address.
pub fn canned(status: &str, headers: &[(&str, &str)], body: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    let reply = format!("{head}\r\n{body}");
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            if read_request(&stream).is_ok() {
                let _ = stream.write_all(reply.as_bytes());
            }
        }
    });
    base
}

fn handle(
    mut stream: TcpStream,
    routes: &HashMap<String, Vec<u8>>,
    honor_range: bool,
    etag: &str,
    seen: &Mutex<Vec<Option<String>>>,
    seen_if: &Mutex<Vec<Option<String>>>,
) -> std::io::Result<()> {
    let Request { path, range, if_range } = read_request(&stream)?;
    seen.lock().unwrap().push(range.clone());
    seen_if.lock().unwrap().push(if_range.clone());
    let Some(body) = routes.get(&path) else {
        return stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    };
    let total = body.len();
    // RFC 9110: a range whose If-Range does not match the current validator is ignored.
    let range_valid = if_range.as_deref().is_none_or(|v| v == etag);
    let start = range
        .as_deref()
        .and_then(|r| r.strip_prefix("bytes="))
        .and_then(|r| r.trim_end_matches('-').parse::<usize>().ok())
        .filter(|_| honor_range && range_valid);
    match start {
        Some(s) if s >= total => write!(
            stream,
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
        Some(s) => {
            write!(
                stream,
                "HTTP/1.1 206 Partial Content\r\nETag: {etag}\r\nContent-Range: bytes {s}-{}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                total - 1,
                total - s
            )?;
            stream.write_all(&body[s..])
        }
        None => {
            write!(stream, "HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n")?;
            stream.write_all(body)
        }
    }
}

/// Deterministic pseudo-random test payload.
pub fn payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| ((i * 31 + 7) ^ (i >> 8)) as u8).collect()
}
