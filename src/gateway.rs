//! The model gateway: the one place a provider key is used. A harness process is spawned with the gateway's URL as
//! its provider base URL and a gateway token as its "API key"; the gateway swaps the token for the real credential,
//! forwards the call, streams the answer back, reads the usage, records one `rt.call` row and adds the tokens to the
//! live turn it can attribute them to. A turn over its cap, or a credential over its daily cap, gets 402 before the
//! call leaves. OpenAI-compatible HTTP (chat/completions and responses, streaming or not); other paths pass through
//! and are recorded without usage.

use crate::pg;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

pub const TOKEN_PREFIX: &str = "g_";
/// broken streams one turn may cost before the gateway stops forwarding its calls
pub const MIDSTREAM_CAP: i64 = 3;

pub struct Gateway {
    pub dsn: String,
    idle: tokio::sync::Mutex<Vec<pg::Client>>,
    http: reqwest::Client,
}

impl Gateway {
    pub fn new(dsn: String) -> Gateway {
        let http = reqwest::Client::builder().use_rustls_tls().build().expect("http client");
        Gateway { dsn, idle: tokio::sync::Mutex::new(Vec::new()), http }
    }
    async fn db(&self) -> Result<pg::Client, String> {
        while let Some(c) = self.idle.lock().await.pop() {
            if !c.is_closed() {
                return Ok(c);
            }
        }
        pg::connect(&self.dsn).await.map_err(|e| e.to_string())
    }
    async fn release(&self, c: pg::Client) {
        if !c.is_closed() {
            let mut idle = self.idle.lock().await;
            if idle.len() < 16 {
                idle.push(c);
            }
        }
    }
}

pub async fn bind(addr: &str) -> std::io::Result<TcpListener> {
    TcpListener::bind(addr).await
}

pub async fn serve(l: TcpListener, gw: Arc<Gateway>) -> std::io::Result<()> {
    eprintln!("gateway: listening on {}", l.local_addr()?);
    loop {
        let (s, _) = l.accept().await?;
        let gw = gw.clone();
        tokio::spawn(async move {
            let _ = conn(s, gw).await;
        });
    }
}

struct Req {
    method: String,
    path: String,
    auth: Option<String>,
    content_type: Option<String>,
    accept: Option<String>,
    /// the Messages API's own request headers (anthropic-version, anthropic-beta), passed through to an anthropic provider
    anthropic: Vec<(String, String)>,
    body: Vec<u8>,
    close: bool,
}

async fn read_req<R: tokio::io::AsyncBufRead + Unpin>(r: &mut R) -> std::io::Result<Option<Req>> {
    let mut line = String::new();
    if r.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
    let (mut len, mut auth, mut content_type, mut accept, mut close) = (0usize, None, None, None, false);
    let mut anthropic = Vec::new();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).await? == 0 {
            return Ok(None);
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let v = v.trim();
            match k.to_ascii_lowercase().as_str() {
                "content-length" => len = v.parse().unwrap_or(0),
                "authorization" => auth = v.strip_prefix("Bearer ").map(str::to_string).or(auth),
                // the Messages API carries its key in x-api-key: a harness speaking it presents its gateway token there
                "x-api-key" => auth = auth.or_else(|| Some(v.to_string())),
                h @ ("anthropic-version" | "anthropic-beta") => anthropic.push((h.to_string(), v.to_string())),
                "content-type" => content_type = Some(v.to_string()),
                "accept" => accept = Some(v.to_string()),
                "connection" => close = v.eq_ignore_ascii_case("close"),
                _ => {}
            }
        }
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(Some(Req { method, path, auth, content_type, accept, anthropic, body, close }))
}

async fn conn(s: TcpStream, gw: Arc<Gateway>) -> std::io::Result<()> {
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    while let Some(req) = read_req(&mut r).await? {
        let close = req.close;
        match gw.handle(req).await {
            Err((status, msg)) => {
                let body = json!({"error": {"message": msg, "type": "arun_gateway", "code": status}}).to_string();
                w.write_all(format!("HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", reason(status), body.len()).as_bytes()).await?;
            }
            Ok(Upstream::Whole { status, content_type, body }) => {
                w.write_all(format!("HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n", reason(status), body.len()).as_bytes()).await?;
                w.write_all(&body).await?;
            }
            Ok(Upstream::Stream { status, content_type, mut chunks, done }) => {
                w.write_all(format!("HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nCache-Control: no-cache\r\n\r\n", reason(status)).as_bytes()).await?;
                while let Some(c) = chunks.recv().await {
                    w.write_all(format!("{:x}\r\n", c.len()).as_bytes()).await?;
                    w.write_all(&c).await?;
                    w.write_all(b"\r\n").await?;
                }
                w.write_all(b"0\r\n\r\n").await?;
                let _ = done.await;
            }
        }
        w.flush().await?;
        if close {
            return Ok(());
        }
    }
    Ok(())
}

fn reason(s: u16) -> &'static str {
    match s { 200 => "OK", 400 => "Bad Request", 401 => "Unauthorized", 402 => "Payment Required", 404 => "Not Found", 429 => "Too Many Requests", 500 => "Internal Server Error", 502 => "Bad Gateway", _ => "" }
}

enum Upstream {
    Whole { status: u16, content_type: String, body: Vec<u8> },
    Stream { status: u16, content_type: String, chunks: tokio::sync::mpsc::Receiver<Bytes>, done: tokio::sync::oneshot::Receiver<()> },
}

/// The only paths a token may reach (review G1/G2): metered completions, and the model list. Anything else is 404.
pub const ALLOWED_PATHS: [&str; 5] = ["/v1/chat/completions", "/v1/responses", "/v1/embeddings", "/v1/models", "/v1/messages"];

pub fn allowed_path(path: &str) -> bool {
    let p = path.split(['?', '#']).next().unwrap_or("");
    // no dot segments and no empty segments: "/v1/chat/completions/../../files" would normalize into a forbidden path
    if p.split('/').skip(1).any(|seg| seg.is_empty() || seg == "." || seg == "..") || p.contains('\\') || p.contains('%') {
        return false;
    }
    ALLOWED_PATHS.iter().any(|a| p == *a || p.starts_with(&format!("{a}/")))
}

/// base + path, with the host asserted equal to the base's: a crafted request line can never move the key (review G1).
pub fn upstream_url(base: &str, path: &str) -> Result<reqwest::Url, String> {
    let b = reqwest::Url::parse(base).map_err(|e| format!("base_url: {e}"))?;
    let u = reqwest::Url::parse(&format!("{}{}", base.trim_end_matches('/'), path)).map_err(|e| format!("url: {e}"))?;
    if u.host_str() != b.host_str() || u.port_or_known_default() != b.port_or_known_default() || u.scheme() != b.scheme() || u.username() != "" {
        return Err("the request path would leave the credential's host".into());
    }
    // the path the provider will see, after the URL parser's normalization, must itself be allowed
    let base_path = b.path().trim_end_matches('/');
    let rel = u.path().strip_prefix(base_path).unwrap_or(u.path());
    if !allowed_path(rel) {
        return Err(format!("{} is not a path the gateway forwards", u.path()));
    }
    Ok(u)
}

#[derive(Clone)]
struct Who {
    tenant: String,
    owner: Option<String>,
    pool: String,
    harness: String,
    model: String,
    credential: String,
    pgid: Option<i32>,
    base_url: String,
    secret: String,
    daily_cap: Option<i64>,
    kind: String,
    model_map: Value,
    fallback: Vec<String>,
}

impl Gateway {
    async fn handle(&self, req: Req) -> Result<Upstream, (u16, String)> {
        let token = req.auth.clone().filter(|t| t.starts_with(TOKEN_PREFIX)).ok_or((401, "a gateway token is required".to_string()))?;
        let db = self.db().await.map_err(|e| (500, e))?;
        let r = self.handle_db(&db, &token, req).await;
        self.release(db).await;
        r
    }

    async fn handle_db(&self, db: &pg::Client, token: &str, req: Req) -> Result<Upstream, (u16, String)> {
        let e500 = |e: tokio_postgres::Error| (500, e.to_string());
        if !req.path.starts_with('/') || !allowed_path(&req.path) {
            return Err((404, format!("{} is not a path the gateway forwards", req.path)));
        }
        let row = db
            .query_opt(
                "SELECT g.tenant, g.pool, g.harness, g.model, g.credential, g.pgid, c.base_url, c.secret, c.daily_token_cap, g.owner, c.kind, c.model_map, c.fallback, c.client \
                 FROM rt.gateway_token g JOIN rt.credential c ON c.tenant = g.tenant AND c.name = g.credential \
                 WHERE g.token = $1 AND g.revoked_at IS NULL",
                &[&token],
            )
            .await
            .map_err(e500)?
            .ok_or((401, "unknown or revoked gateway token".to_string()))?;
        let who = Who { tenant: row.get(0), pool: row.get(1), harness: row.get(2), model: row.get(3), credential: row.get(4), pgid: row.get(5), base_url: row.get(6), secret: row.get(7), daily_cap: row.get(8), owner: row.get(9), kind: row.get(10), model_map: row.get(11), fallback: row.get(12) };
        let holder: Option<String> = row.get(13);
        // attribution: the live turns in the calling process, on THIS runtime and tenant (a pgid alone can repeat across hosts; review G6)
        let live = match who.pgid {
            Some(pgid) => db
                .query(
                    "SELECT t.id, a.turn_token_cap, coalesce(t.spent, 0) FROM rt.turn t JOIN rt.agent a ON a.tenant = t.tenant AND a.name = t.agent \
                     WHERE t.harness_pgid = $1 AND t.tenant = $2 AND ($3::text IS NULL OR t.owner = $3) AND t.ended_at IS NULL",
                    &[&pgid, &who.tenant, &who.owner],
                )
                .await
                .map_err(e500)?,
            None => Vec::new(),
        };
        let (turn_id, shared): (Option<i64>, bool) = match live.len() {
            1 => (Some(live[0].get(0)), false),
            0 => (None, false),
            _ => (None, true),
        };
        let path = req.path.clone();
        if let Some(t) = &live.first().filter(|_| live.len() == 1) {
            let (cap, spent): (Option<i64>, i64) = (t.get(1), t.get(2));
            if let Some(cap) = cap {
                if spent >= cap {
                    self.refuse(db, &who, turn_id, shared, &path, "turn_cap").await;
                    return Err((402, format!("turn token cap reached ({spent} of {cap} input+output tokens)")));
                }
            }
        }
        // a provider that keeps breaking its stream mid-answer is not retried without end on the turn's money: after
        // MIDSTREAM_CAP broken streams the rest of the turn's calls are refused here, never forwarded (lab L5: opencode
        // retried a broken stream 1028 times in one 60 s lease)
        if let Some(t) = turn_id {
            let broken: i64 = db.query_one("SELECT count(*) FROM rt.call WHERE turn_id = $1 AND note = 'midstream'", &[&t]).await.map_err(e500)?.get(0);
            if broken >= MIDSTREAM_CAP {
                self.note(db, &who, turn_id, shared, &path, 503, "midstream_cap").await;
                return Err((503, format!("the provider broke {broken} streams mid-answer on this turn; no more calls are forwarded for it")));
            }
        }
        if let Some(daily) = who.daily_cap {
            let used = used_today(db, &who).await.map_err(e500)?;
            if used >= daily {
                self.refuse(db, &who, turn_id, shared, &path, "daily_cap").await;
                return Err((402, format!("daily token cap of credential {} reached ({used} of {daily})", who.credential)));
            }
        }
        // the chain: this credential, then its fallbacks (same kind, checked at put and again here), a capped one skipped
        let mut chain = vec![who.clone()];
        if !who.fallback.is_empty() {
            let rows = db
                .query(
                    // the put's rule again at use (review pass 21): the primary's own client's, or shared; a row forced in
                    // by hand that breaks it is skipped, never spent
                    "SELECT c.name, c.base_url, c.secret, c.daily_token_cap, c.kind, c.model_map FROM unnest($2::text[]) WITH ORDINALITY f(n, i) \
                     JOIN rt.credential c ON c.tenant = $1 AND c.name = f.n AND (c.client IS NOT DISTINCT FROM $3 OR c.shared) ORDER BY f.i",
                    &[&who.tenant, &who.fallback, &holder],
                )
                .await
                .map_err(e500)?;
            for r in rows {
                let w = Who { credential: r.get(0), base_url: r.get(1), secret: r.get(2), daily_cap: r.get(3), kind: r.get(4), model_map: r.get(5), fallback: Vec::new(), ..who.clone() };
                if w.kind != who.kind {
                    continue;
                }
                if let Some(cap) = w.daily_cap {
                    if used_today(db, &w).await.map_err(e500)? >= cap {
                        continue;
                    }
                }
                chain.push(w);
            }
        }
        let is_json = req.content_type.as_deref().map_or(false, |c| c.starts_with("application/json"));
        let parsed = (is_json && !req.body.is_empty()).then(|| serde_json::from_slice::<Value>(&req.body).ok()).flatten();
        let streaming = parsed.as_ref().and_then(|v| v.get("stream")).and_then(Value::as_bool).unwrap_or(false);
        let method = reqwest::Method::from_bytes(req.method.as_bytes()).map_err(|_| (400, "bad method".to_string()))?;
        let last = chain.len() - 1;
        let mut who = who;
        let mut body_len = 0;
        let mut resp = None;
        for (i, w) in chain.into_iter().enumerate() {
            // the body per attempt: the agent's model (as this provider names it); a streaming chat completion asks for usage
            let mut body = req.body.clone();
            if let Some(mut v) = parsed.clone() {
                let a = with_usage(&mut v, &path);
                let model = w.model_map.get(&w.model).and_then(Value::as_str).unwrap_or(&w.model).to_string();
                let b = force_model(&mut v, &model);   // the agent's row names the model; the body cannot (review G3)
                let c = compat(&mut v, &path);
                if a || b || c {
                    body = v.to_string().into_bytes();
                }
            }
            body_len = body.len();
            if std::env::var("ARUN_GATEWAY_DEBUG").map_or(false, |v| !v.is_empty()) {
                // an operator's aid for a harness whose requests a provider rejects: the body's shape, never its prompt or a key
                let shape = serde_json::from_slice::<Value>(&body).ok().map(|v| {
                    let keys: Vec<&str> = v.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
                    format!("keys={keys:?} model={} stream={} reasoning={} include={} text={}", v["model"], v["stream"], v["reasoning"], v["include"], v["text"])
                });
                eprintln!("gateway: debug {} {} {} {} bytes: {}", w.harness, w.model, path, body.len(), shape.unwrap_or_default());
            }
            let url = upstream_url(&w.base_url, &path).map_err(|e| (400, e))?;
            let mut up = self.http.request(method.clone(), url);
            up = if w.kind == "anthropic" {
                let mut u = up.header("x-api-key", w.secret.as_str());
                for (k, v) in &req.anthropic {
                    u = u.header(k.as_str(), v.as_str());
                }
                u
            } else {
                up.header("Authorization", format!("Bearer {}", w.secret))
            };
            if let Some(ct) = &req.content_type {
                up = up.header("Content-Type", ct.as_str());
            }
            if let Some(a) = &req.accept {
                up = up.header("Accept", a.as_str());
            }
            let r = up.body(body).send().await;
            let refused = match &r {
                Ok(r) => fallback_status(r.status().as_u16()),
                Err(_) => true,
            };
            if refused && i < last {
                // the provider refused before answering: recorded on the credential that refused, then the next is tried
                let status = r.as_ref().map(|r| r.status().as_u16()).unwrap_or(502);
                self.note(db, &w, turn_id, shared, &path, status, "fallback").await;
                continue;
            }
            who = w;
            resp = Some(r.map_err(|e| (502, format!("upstream: {e}")))?);
            break;
        }
        let resp = resp.ok_or((502, "no credential in the chain could be tried".to_string()))?;
        let status = resp.status().as_u16();
        let content_type = resp.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("application/octet-stream").to_string();
        if streaming && content_type.starts_with("text/event-stream") {
            let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(64);
            let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
            let dsn = self.dsn.clone();
            let p = path.clone();
            tokio::spawn(async move {
                // the upstream is drained to its end even if the client is gone (a cancelled turn is exactly the
                // call that must be counted; the provider bills it; review N1)
                let mut stream = resp.bytes_stream();
                let mut all = Vec::new();
                let mut client_gone = false;
                let mut broke = false;
                loop {
                    match stream.next().await {
                        Some(Ok(c)) => {
                            all.extend_from_slice(&c);
                            if !client_gone && tx.send(c).await.is_err() {
                                client_gone = true;
                            }
                        }
                        Some(Err(_)) => {
                            broke = true;
                            break;
                        }
                        None => break,
                    }
                }
                drop(tx);
                let usage = usage_from_sse(&String::from_utf8_lossy(&all));
                let (usage, estimated) = match usage {
                    Some(u) => (Some(u), false),
                    None => (Some(((body_len / 4) as i64, 0)), true),   // from the REQUEST only: a response's bytes are not tokens (review H3)
                };
                // a provider that drops the stream after answering began: no fallback can follow (the harness has the
                // first bytes), so the call is noted `midstream` and the turn ends infra, never an attempt (review U2/V4)
                record_retry(&dsn, &who, turn_id, shared, &p, status, usage, estimated, broke.then_some("midstream")).await;
                let _ = done_tx.send(());
            });
            return Ok(Upstream::Stream { status, content_type, chunks: rx, done: done_rx });
        }
        let bytes = resp.bytes().await.map_err(|e| (502, format!("upstream body: {e}")))?;
        if status >= 400 {
            eprintln!("gateway: upstream {status} for {} {} {}: {}", who.harness, who.model, path, String::from_utf8_lossy(&bytes[..bytes.len().min(300)]).replace('\n', " "));
        }
        let usage = serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| usage_of(&v));
        // a completion without usage is estimated, never zero (review N1); a model list or an error carries none and is recorded as such
        let (usage, estimated) = match (usage, status, path.contains("/models")) {
            (Some(u), _, _) => (Some(u), false),
            (None, 200, false) => (Some(((body_len / 4) as i64, 0)), true),
            _ => (None, false),
        };
        if !record_with(db, &who, turn_id, shared, &path, status, usage, estimated, None).await {
            record_retry(&self.dsn, &who, turn_id, shared, &path, status, usage, estimated, None).await;
        }
        Ok(Upstream::Whole { status, content_type, body: bytes.to_vec() })
    }

    /// A refusal is recorded with its reason: a turn cap is the span's own doing, a daily cap is state outside it.
    async fn refuse(&self, db: &pg::Client, who: &Who, turn_id: Option<i64>, shared: bool, path: &str, note: &str) {
        self.note(db, who, turn_id, shared, path, 402, note).await
    }

    /// A call that carried no answer, recorded with why: a cap the gateway enforced (402), or a provider's refusal the
    /// chain moved past (`fallback`, with the provider's status).
    async fn note(&self, db: &pg::Client, who: &Who, turn_id: Option<i64>, shared: bool, path: &str, status: u16, note: &str) {
        let ok = db
            .execute(
                "INSERT INTO rt.call (tenant, pool, harness, model, credential, turn_id, shared, path, status, note, pgid) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
                &[&who.tenant, &who.pool, &who.harness, &who.model, &who.credential, &turn_id, &shared, &path, &(status as i32), &note, &who.pgid],
            )
            .await
            .is_ok();
        eprintln!("gateway: {} {} {} {} {} → {status} {note} turn={}", who.tenant, who.harness, who.model, who.credential, path, turn_id.map(|t| t.to_string()).unwrap_or_else(|| "-".into()));
        if !ok {
            eprintln!("gateway: FAILED to record a refusal ({} {} {path} {note})", who.tenant, who.credential);
        }
    }
}

/// One rt.call row and the turn's running spend. Returns false if the write failed (the caller retries once on a
/// fresh connection and logs; a lost row would undercount a cap in silence; review N3).
async fn record_with(db: &pg::Client, who: &Who, turn_id: Option<i64>, shared: bool, path: &str, status: u16, usage: Option<(i64, i64)>, estimated: bool, note: Option<&str>) -> bool {
    let (ti, to) = match usage {
        Some((i, o)) => (Some(i), Some(o)),
        None => (None, None),
    };
    let ok = db
        .execute(
            "INSERT INTO rt.call (tenant, pool, harness, model, credential, turn_id, shared, path, status, tokens_in, tokens_out, estimated, pgid, note) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
            &[&who.tenant, &who.pool, &who.harness, &who.model, &who.credential, &turn_id, &shared, &path, &(status as i32), &ti, &to, &estimated, &who.pgid, &note],
        )
        .await
        .is_ok();
    if ok {
        if let (Some(t), Some((i, o))) = (turn_id, usage) {
            let _ = db.execute("UPDATE rt.turn SET spent = coalesce(spent, 0) + $2 WHERE id = $1 AND ended_at IS NULL", &[&t, &(i + o)]).await;
        }
        eprintln!(
            "gateway: {} {} {} {} → {status} in={} out={}{} turn={}{}",
            who.tenant, who.harness, who.model, path, ti.unwrap_or(-1), to.unwrap_or(-1), if estimated { " (estimated)" } else { "" },
            turn_id.map(|t| t.to_string()).unwrap_or_else(|| "-".into()), if shared { " shared" } else { "" }
        );
    }
    ok
}

async fn record_retry(dsn: &str, who: &Who, turn_id: Option<i64>, shared: bool, path: &str, status: u16, usage: Option<(i64, i64)>, estimated: bool, note: Option<&str>) {
    match pg::connect(dsn).await {
        Ok(db) if record_with(&db, who, turn_id, shared, path, status, usage, estimated, note).await => {}
        _ => eprintln!("gateway: FAILED to record a call ({} {} {path} {status}, usage {usage:?}); the caps undercount by it", who.tenant, who.credential),
    }
}

/// Input+output tokens a credential has carried since 00:00 UTC.
async fn used_today(db: &pg::Client, who: &Who) -> Result<i64, tokio_postgres::Error> {
    Ok(db
        .query_one(
            "SELECT coalesce(sum(coalesce(tokens_in, 0) + coalesce(tokens_out, 0)), 0)::bigint FROM rt.call WHERE tenant = $1 AND credential = $2 AND at >= date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'",
            &[&who.tenant, &who.credential],
        )
        .await?
        .get(0))
}

/// A provider status that means "not this key, try the next": the key is refused (401/403), out of credit (402),
/// rate limited (429) or the provider is failing (5xx). Anything else is the request's own answer and is returned.
pub fn fallback_status(s: u16) -> bool {
    matches!(s, 401 | 402 | 403 | 429) || s >= 500
}

/// The one provider-compatibility rewrite the gateway makes: OpenAI-compatible adapters send `max_tokens` on chat
/// completions, which current OpenAI models reject in favour of `max_completion_tokens`. Nothing else is touched.
pub fn compat(v: &mut Value, path: &str) -> bool {
    if !path.contains("/chat/completions") {
        return false;
    }
    let Some(o) = v.as_object_mut() else { return false };
    if o.contains_key("max_completion_tokens") {
        return false;
    }
    match o.remove("max_tokens") {
        Some(n) => {
            o.insert("max_completion_tokens".into(), n);
            true
        }
        None => false,
    }
}

/// The body's model is replaced by the token's (the agent row's). Returns true if the body changed.
pub fn force_model(v: &mut Value, model: &str) -> bool {
    let Some(o) = v.as_object_mut() else { return false };
    if o.get("model").and_then(Value::as_str) == Some(model) {
        return false;
    }
    o.insert("model".into(), json!(model));
    true
}

/// For a streaming chat completion, ask the provider to put usage in the final chunk. Returns true if the body changed.
pub fn with_usage(v: &mut Value, path: &str) -> bool {
    if !path.contains("/chat/completions") || v.get("stream").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let Some(o) = v.as_object_mut() else { return false };
    let so = o.entry("stream_options").or_insert_with(|| json!({}));
    if so.get("include_usage").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    if let Some(so) = so.as_object_mut() {
        so.insert("include_usage".into(), json!(true));
        return true;
    }
    false
}

/// (input, output) tokens from a chat completion (`usage.prompt_tokens/completion_tokens`), a responses result
/// (`usage.input_tokens/output_tokens`) or a `response.completed` event (`response.usage`).
pub fn usage_of(v: &Value) -> Option<(i64, i64)> {
    let u = v.get("usage").filter(|u| u.is_object()).or_else(|| v.pointer("/response/usage"))?;
    let i = u.get("prompt_tokens").or_else(|| u.get("input_tokens"))?.as_i64()?
        + ["cache_creation_input_tokens", "cache_read_input_tokens"].iter().filter_map(|k| u.get(*k).and_then(Value::as_i64)).sum::<i64>();   // the Messages API counts cache apart
    let o = u.get("completion_tokens").or_else(|| u.get("output_tokens")).and_then(Value::as_i64).unwrap_or(0);   // embeddings report no output
    Some((i, o))
}

/// The usage in an SSE body: the last `data:` event that carries one (chat: the final chunk; responses: response.completed).
pub fn usage_from_sse(text: &str) -> Option<(i64, i64)> {
    let events: Vec<Value> = text.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim).filter_map(|d| serde_json::from_str::<Value>(d).ok()).collect();
    // the Messages API splits usage: input (and cache) in message_start, the running output total in message_delta
    if let Some(start) = events.iter().find(|v| v["type"] == "message_start") {
        let u = &start["message"]["usage"];
        let input = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"].iter().filter_map(|k| u[*k].as_i64()).sum();
        let output = events.iter().filter(|v| v["type"] == "message_delta").filter_map(|v| v["usage"]["output_tokens"].as_i64()).last().or_else(|| u["output_tokens"].as_i64()).unwrap_or(0);
        return Some((input, output));
    }
    text.lines().filter_map(|l| l.strip_prefix("data:")).map(str::trim).filter(|d| !d.is_empty() && *d != "[DONE]").filter_map(|d| serde_json::from_str::<Value>(d).ok()).filter_map(|v| usage_of(&v)).last()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_shapes() {
        assert_eq!(usage_of(&json!({"usage": {"prompt_tokens": 10, "completion_tokens": 3}})), Some((10, 3)));
        assert_eq!(usage_of(&json!({"usage": {"input_tokens": 7, "output_tokens": 2, "total_tokens": 9}})), Some((7, 2)));
        assert_eq!(usage_of(&json!({"type": "response.completed", "response": {"usage": {"input_tokens": 1, "output_tokens": 1}}})), Some((1, 1)));
        assert_eq!(usage_of(&json!({"usage": {"prompt_tokens": 8, "total_tokens": 8}})), Some((8, 0)), "embeddings");
        assert_eq!(usage_of(&json!({"choices": []})), None);
        assert_eq!(usage_of(&json!({"usage": null})), None);
    }

    #[test]
    fn messages_api_usage() {
        assert_eq!(usage_of(&json!({"usage": {"input_tokens": 5, "cache_read_input_tokens": 10, "output_tokens": 2}})), Some((15, 2)));
        let s = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":9,\"cache_creation_input_tokens\":1,\"output_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n";
        assert_eq!(usage_from_sse(s), Some((10, 42)));
        assert!(fallback_status(429) && fallback_status(401) && fallback_status(503) && !fallback_status(400) && !fallback_status(404) && !fallback_status(200));
        assert!(allowed_path("/v1/messages") && allowed_path("/v1/messages/count_tokens"));
    }

    #[test]
    fn sse_takes_the_last_usage() {
        let s = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}],\"usage\":null}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\ndata: [DONE]\n";
        assert_eq!(usage_from_sse(s), Some((5, 2)));
        let r = "event: response.output_text.delta\ndata: {\"delta\":\"x\"}\n\nevent: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":4,\"output_tokens\":1}}}\n";
        assert_eq!(usage_from_sse(r), Some((4, 1)));
        assert_eq!(usage_from_sse("data: [DONE]\n"), None);
    }

    #[test]
    fn paths_are_allowlisted_and_the_host_cannot_move() {
        assert!(allowed_path("/v1/chat/completions"));
        assert!(allowed_path("/v1/responses?x=1"));
        assert!(allowed_path("/v1/models/gpt-5.4-nano"));
        for bad in ["/v1/files", "/v1/batches", "/v1/fine_tuning/jobs", "/v1/images/generations", "v1/chat/completions", "@evil.com/x", "/v1/chat/completionsx", ""] {
            assert!(!allowed_path(bad), "{bad}");
        }
        assert_eq!(upstream_url("https://api.openai.com", "/v1/responses").unwrap().as_str(), "https://api.openai.com/v1/responses");
        assert!(upstream_url("https://api.openai.com", "@evil.com/x").is_err());
        assert!(upstream_url("https://api.openai.com", "//evil.com/x").is_err(), "a double slash is a path here, and not an allowed one");
        assert!(upstream_url("https://api.openai.com", "/v1/responses?u=https://evil.com").is_ok(), "a query string is not a host");
        assert!(upstream_url("http://127.0.0.1:8080", "/v1/responses").is_ok());
        assert!(upstream_url("http://127.0.0.1:8080", "/v1/x").is_err(), "not allowlisted");
        assert!(!allowed_path("/v1/chat/completions/../../files"));
        assert!(!allowed_path("/v1/chat/completions//x"));
        assert!(!allowed_path("/v1/chat/completions/%2e%2e/files"));
        assert!(upstream_url("http://127.0.0.1:8080", ":9090/v1/x").is_err());
    }

    #[test]
    fn max_tokens_becomes_max_completion_tokens_on_chat_only() {
        let mut v = json!({"model": "m", "max_tokens": 50, "messages": []});
        assert!(compat(&mut v, "/v1/chat/completions"));
        assert_eq!(v["max_completion_tokens"], 50);
        assert!(v.get("max_tokens").is_none());
        let mut v = json!({"model": "m", "max_tokens": 50, "max_completion_tokens": 9});
        assert!(!compat(&mut v, "/v1/chat/completions"));
        let mut v = json!({"model": "m", "max_tokens": 50});
        assert!(!compat(&mut v, "/v1/responses"));
    }

    #[test]
    fn the_model_is_the_tokens() {
        let mut v = json!({"model": "other", "input": "x"});
        assert!(force_model(&mut v, "mine"));
        assert_eq!(v["model"], "mine");
        assert!(!force_model(&mut v, "mine"));
        let mut v = json!({"input": "x"});
        assert!(force_model(&mut v, "mine"));
    }

    #[test]
    fn stream_options_are_injected_for_streaming_chat_only() {
        let mut v = json!({"model": "m", "stream": true, "messages": []});
        assert!(with_usage(&mut v, "/v1/chat/completions"));
        assert_eq!(v["stream_options"]["include_usage"], true);
        assert!(!with_usage(&mut v, "/v1/chat/completions"), "idempotent");
        let mut v = json!({"model": "m", "messages": []});
        assert!(!with_usage(&mut v, "/v1/chat/completions"));
        let mut v = json!({"model": "m", "stream": true, "input": "x"});
        assert!(!with_usage(&mut v, "/v1/responses"));
        assert!(v.get("stream_options").is_none());
    }
}
