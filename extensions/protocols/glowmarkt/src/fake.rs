//! Local stand-in for Hildebrand Glow's Glowmarkt API (`api.glowmarkt.com/api/v0-1`), recording
//! every HTTP request so tests can inspect auth headers, query parameters, retries, and rate
//! limits.

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// One HTTP request received by the fake Glowmarkt server.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

/// Scripted HTTP response.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl Response {
    pub fn ok(body: Value) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body,
        }
    }

    pub fn status(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body,
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

#[derive(Debug, Default)]
pub struct FakeState {
    /// Tokens issued by `POST /auth`; the last one is currently valid.
    pub tokens: Vec<String>,
    /// Optional scripted auth response queue (pops from front before default auth).
    pub auth_queue: VecDeque<Response>,
    /// Virtual entities returned by `GET /virtualentity`.
    pub virtual_entities: Value,
    /// Optional scripted response queue for `GET /virtualentity`.
    pub ve_queue: VecDeque<Response>,
    /// Readings returned by `GET /resource/{id}/readings`, keyed by resource id.
    pub readings: BTreeMap<String, Value>,
    /// Optional scripted response queue for `GET /resource/{id}/readings` (any resource).
    pub readings_queue: VecDeque<Response>,
    /// Every request received in order.
    pub requests: Vec<Request>,
}

#[derive(Debug, Clone)]
pub struct Fake {
    pub base_url: String,
    pub state: Arc<Mutex<FakeState>>,
}

impl Fake {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr: SocketAddr = listener.local_addr().expect("local addr");
        let state = Arc::new(Mutex::new(FakeState {
            virtual_entities: json!([]),
            ..FakeState::default()
        }));
        let shared = Arc::clone(&state);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, Arc::clone(&shared)));
            }
        });
        Self {
            base_url: format!("http://{addr}/api/v0-1"),
            state,
        }
    }

    pub fn with(&self, change: impl FnOnce(&mut FakeState)) {
        change(&mut self.state.lock().expect("fake state"));
    }

    pub fn requests(&self) -> Vec<Request> {
        self.state.lock().expect("fake state").requests.clone()
    }
}

async fn serve(mut stream: TcpStream, state: Arc<Mutex<FakeState>>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = header_text.lines();
    let Some(request_line) = lines.next() else {
        return;
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("");
    let (path, query) = split_target(target);

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let Ok(n) = stream.read(&mut chunk).await else {
            return;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_length]).into_owned();

    let req = Request {
        method,
        path,
        query,
        headers,
        body,
    };
    let resp = dispatch(&state, req);
    let body_bytes = serde_json::to_vec(&resp.body).expect("json body");
    let mut raw = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        reason(resp.status),
        body_bytes.len()
    );
    for (k, v) in &resp.headers {
        raw.push_str(&format!("{k}: {v}\r\n"));
    }
    raw.push_str("\r\n");
    let _ = stream.write_all(raw.as_bytes()).await;
    let _ = stream.write_all(&body_bytes).await;
    let _ = stream.shutdown().await;
}

fn dispatch(state: &Arc<Mutex<FakeState>>, req: Request) -> Response {
    let mut s = state.lock().expect("fake state");
    s.requests.push(req.clone());

    if req.path == "/api/v0-1/auth" && req.method == "POST" {
        if let Some(scripted) = s.auth_queue.pop_front() {
            return scripted;
        }
        let next = s.tokens.len() + 1;
        let token = format!("tok-{next}");
        s.tokens.push(token.clone());
        return Response::ok(json!({
            "valid": true,
            "token": token,
            "exp": 1_900_000_000u64,
        }));
    }

    // Authenticated endpoints require the latest issued token.
    let expected_token = s.tokens.last().cloned();
    let given_token = req.headers.get("token").cloned();
    if expected_token.is_none() || given_token != expected_token {
        return Response::status(401, json!({ "error": "unauthorized" }));
    }

    if req.path == "/api/v0-1/virtualentity" && req.method == "GET" {
        if let Some(scripted) = s.ve_queue.pop_front() {
            return scripted;
        }
        return Response::ok(s.virtual_entities.clone());
    }

    if let Some(rest) = req.path.strip_prefix("/api/v0-1/resource/")
        && let Some(resource_id) = rest.strip_suffix("/readings")
        && req.method == "GET"
    {
        if let Some(scripted) = s.readings_queue.pop_front() {
            return scripted;
        }
        let body = s
            .readings
            .get(resource_id)
            .cloned()
            .unwrap_or_else(|| json!({ "status": "OK", "data": [] }));
        return Response::ok(body);
    }

    Response::status(404, json!({ "error": "not found" }))
}

fn split_target(target: &str) -> (String, BTreeMap<String, String>) {
    let (path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let mut query = BTreeMap::new();
    for pair in raw_query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(k.to_owned(), v.to_owned());
    }
    (path.to_owned(), query)
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}
