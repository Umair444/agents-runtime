//! The hub: the runtime's one door, an MCP server over streamable HTTP. Two kinds of bearer token:
//!   - an AGENT SESSION token (minted per harness session) sees one tool, `send`, fenced to its live turn;
//!   - a CLIENT token (`c_…`, minted by the operator per tenant) sees `send`, `receive`, `agent`, and the resources
//!     `rt://agent/{name}`, `rt://agent/{name}/turns`, `rt://turn/{id}`.
//! Tools are writes; reads are resources, and a turn is watched by subscribing to it (resources/subscribe): the hub
//! says `notifications/resources/updated` on the session's GET stream and the client reads the record again. SQL
//! underneath is the implementation, never the contract.
//! The HTTP side is the smallest HTTP/1.1 that MCP's streamable transport needs (POST + JSON reply; GET with an
//! Mcp-Session-Id → the session's notification stream; GET without one → 405).

use crate::pg;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

pub const MCP_VERSION: &str = "2025-06-18";
/// A client token starts with this; a session token is bare hex. One prefix test picks the lookup.
pub const CLIENT_PREFIX: &str = "c_";
/// The record's doorbell (sql/rt.sql, 1.6): {tenant, agent, turn} whenever what rt://turn/{id} returns changes.
const TURN_CHANNEL: &str = "rt_turn";
/// A session with no open stream is forgotten after this long unused (its subscriptions with it).
const SESSION_IDLE: Duration = Duration::from_secs(3600);
const SESSION_SUBS: usize = 1000;
/// Sessions one client may hold; past it, its longest-unused session without a stream is forgotten (review pass 24, 2).
const CLIENT_SESSIONS: usize = 64;

/// One MCP session's subscriptions, held by the hub that issued the session id. A turn-changed doorbell queues the
/// turn's URI in `pending` (a set: a busy turn is one notification per read, never a backlog) and wakes the stream.
struct Session {
    tenant: String,
    client: String,
    subs: HashSet<String>,
    pending: HashSet<String>,
    wake: Arc<tokio::sync::Notify>,
    streams: usize,
    seen: Instant,
}
type Sessions = Arc<Mutex<HashMap<String, Session>>>;

pub struct Hub {
    pub dsn: String,
    /// idle Postgres connections, reused across calls (a connect is ~10 ms; a call should not pay it)
    pub idle: tokio::sync::Mutex<Vec<pg::Client>>,
    /// a send is proof of life: it extends the live turn's lease like an ACP event would, never past the ceiling
    pub lease_s: f64,
    pub ceiling_s: f64,
    /// client `servers` may name loopback / private hosts (review AA3: an SSRF hole on a public runtime). Off by default.
    pub allow_private_servers: bool,
    /// sends one turn attempt may make before the hub refuses the next (ARUN_TURN_SEND_CAP, default 32)
    pub send_cap: i64,
    sessions: Sessions,
    /// one LISTEN on rt_turn per hub, started by the first subscription
    doorbell: tokio::sync::OnceCell<()>,
}

/// Sends one turn attempt may make when ARUN_TURN_SEND_CAP is unset (`arun config get ARUN_TURN_SEND_CAP`).
pub const DEFAULT_TURN_SEND_CAP: i64 = 32;

impl Hub {
    pub fn new(dsn: String, lease_s: f64, ceiling_s: f64, allow_private_servers: bool) -> Hub {
        let send_cap = std::env::var("ARUN_TURN_SEND_CAP").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_TURN_SEND_CAP);
        Hub { dsn, idle: tokio::sync::Mutex::new(Vec::new()), lease_s, ceiling_s, allow_private_servers, send_cap, sessions: Arc::default(), doorbell: tokio::sync::OnceCell::new() }
    }

    async fn db(&self) -> Result<pg::Client, String> {
        while let Some(c) = self.idle.lock().await.pop() {
            if !c.is_closed() {
                return Ok(c);
            }
        }
        pg::connect(&self.dsn).await.map_err(|e| e.to_string())
    }

    /// The doorbell: LISTEN rt_turn, ringing every session subscribed to the turn or its agent's turns. Established
    /// before the first subscribe returns; after a reconnect every subscription is rung once, since a NOTIFY sent
    /// while no LISTEN was open is gone and the reader must look again.
    async fn doorbell(&self) {
        self.doorbell
            .get_or_init(|| async {
                let (sessions, dsn) = (self.sessions.clone(), self.dsn.clone());
                let mut rx = pg::listen(&dsn, TURN_CHANNEL).await.ok();
                tokio::spawn(async move {
                    loop {
                        if let Some(r) = rx.as_mut() {
                            while let Some(p) = r.recv().await {
                                ring(&sessions, &p);
                            }
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        rx = pg::listen(&dsn, TURN_CHANNEL).await.ok();
                        if rx.is_some() {
                            for s in sessions.lock().unwrap().values_mut() {
                                s.pending.extend(s.subs.iter().cloned());
                                s.wake.notify_one();
                            }
                        }
                    }
                });
            })
            .await;
    }

    /// The session `sid`, bound to the client that first uses it; another client presenting it is refused.
    fn session<R>(&self, sid: &str, tenant: &str, client: &str, f: impl FnOnce(&mut Session) -> R) -> Result<R, String> {
        let mut all = self.sessions.lock().unwrap();
        all.retain(|_, s| s.streams > 0 || s.seen.elapsed() < SESSION_IDLE);
        if !all.contains_key(sid) {
            let mine: Vec<(&String, &Session)> = all.iter().filter(|(_, s)| s.tenant == tenant && s.client == client).collect();
            if mine.len() >= CLIENT_SESSIONS {
                let Some(old) = mine.iter().filter(|(_, s)| s.streams == 0).min_by_key(|(_, s)| s.seen).map(|(k, _)| (*k).clone()) else {
                    return Err(format!("this client already holds {CLIENT_SESSIONS} sessions with open streams"));
                };
                all.remove(&old);
            }
        }
        let s = all.entry(sid.to_string()).or_insert_with(|| Session {
            tenant: tenant.into(),
            client: client.into(),
            subs: HashSet::new(),
            pending: HashSet::new(),
            wake: Arc::default(),
            streams: 0,
            seen: Instant::now(),
        });
        if s.tenant != tenant || s.client != client {
            return Err("this session belongs to another client".into());
        }
        s.seen = Instant::now();
        Ok(f(s))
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

/// One doorbell payload → the sessions that watch that turn, directly or through its agent's turns.
fn ring(sessions: &Sessions, payload: &str) {
    let Ok(v) = serde_json::from_str::<Value>(payload) else { return };
    let (Some(tenant), Some(agent), Some(turn)) = (v["tenant"].as_str(), v["agent"].as_str(), v["turn"].as_i64()) else { return };
    let (turns, one) = (format!("rt://agent/{agent}/turns"), format!("rt://turn/{turn}"));
    for s in sessions.lock().unwrap().values_mut() {
        if s.tenant == tenant && (s.subs.contains(&turns) || s.subs.contains(&one)) {
            s.pending.insert(one.clone());
            s.wake.notify_one();
        }
    }
}

/// What can be subscribed: an agent's turns (rung with the turn that changed) or one turn.
fn watchable(uri: &str) -> Option<(&str, &str)> {
    let path = uri.strip_prefix("rt://")?;
    match path.split('/').collect::<Vec<_>>().as_slice() {
        ["agent", name, "turns"] if !name.is_empty() => Some(("agent", *name)),
        ["turn", id] if id.parse::<i64>().is_ok() => Some(("turn", *id)),
        _ => None,
    }
}

pub async fn bind(addr: &str) -> std::io::Result<TcpListener> {
    TcpListener::bind(addr).await
}

pub async fn serve(l: TcpListener, hub: Arc<Hub>) -> std::io::Result<()> {
    eprintln!("hub: listening on {}", l.local_addr()?);
    loop {
        let (s, _) = l.accept().await?;
        let hub = hub.clone();
        tokio::spawn(async move {
            let _ = conn(s, hub).await;
        });
    }
}

async fn conn(s: TcpStream, hub: Arc<Hub>) -> std::io::Result<()> {
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
        let mut len = 0usize;
        let mut auth = None;
        let mut sid: Option<String> = None;
        let mut close = false;
        loop {
            let mut h = String::new();
            if r.read_line(&mut h).await? == 0 {
                return Ok(());
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                match k.to_ascii_lowercase().as_str() {
                    "content-length" => len = v.trim().parse().unwrap_or(0),
                    "authorization" => auth = v.trim().strip_prefix("Bearer ").map(str::to_string),
                    "connection" => close = v.trim().eq_ignore_ascii_case("close"),
                    "mcp-session-id" => sid = Some(v.trim().to_string()).filter(|s| !s.is_empty() && s.len() <= 128),
                    _ => {}
                }
            }
        }
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).await?;
        if let ("GET", "/mcp", Some(sid)) = (method.as_str(), path.as_str(), sid.as_deref()) {
            return stream(w, auth, sid, &hub).await;
        }
        let mut issued = None;
        let (status, reply) = match (method.as_str(), path.as_str()) {
            ("POST", "/mcp") => match serde_json::from_slice::<Value>(&body) {
                Ok(req) => {
                    if req.get("method").and_then(Value::as_str) == Some("initialize") {
                        issued = Some(format!("s_{}", pg::token()));
                    }
                    handle(req, auth.as_deref(), sid.as_deref(), &hub).await
                }
                Err(_) => (400, Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}))),
            },
            ("GET" | "DELETE", "/mcp") => (405, None),
            _ => (404, None),
        };
        let text = reply.map(|v| v.to_string()).unwrap_or_default();
        let head = format!(
            "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\n\r\n",
            match status { 200 => "OK", 202 => "Accepted", 401 => "Unauthorized", 405 => "Method Not Allowed", 404 => "Not Found", _ => "Bad Request" },
            issued.map(|s| format!("Mcp-Session-Id: {s}\r\n")).unwrap_or_default(),
            text.len()
        );
        w.write_all(head.as_bytes()).await?;
        w.write_all(text.as_bytes()).await?;
        if close {
            return Ok(());
        }
    }
}

/// GET /mcp with an Mcp-Session-Id: the session's notification stream (SSE), for as long as the client stays. Client
/// tokens only. It carries `notifications/resources/updated` for what the session subscribed to, never content: the
/// client reads the resource, so a missed or merged notification costs nothing but a moment.
async fn stream(mut w: tokio::net::tcp::OwnedWriteHalf, auth: Option<String>, sid: &str, hub: &Hub) -> std::io::Result<()> {
    let who = match (hub.db().await, auth.as_deref()) {
        (Ok(db), Some(t)) if t.starts_with(CLIENT_PREFIX) => {
            let p = principal(&db, t).await.ok().flatten();
            hub.release(db).await;
            p
        }
        _ => None,
    };
    let Some(Principal::Client { tenant, name }) = who else {
        w.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n").await?;
        return Ok(());
    };
    let Ok(wake) = hub.session(sid, &tenant, &name, |s| {
        s.streams += 1;
        s.wake.clone()
    }) else {
        w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").await?;
        return Ok(());
    };
    let r = async {
        w.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n").await?;
        loop {
            let due: Vec<String> = hub.session(sid, &tenant, &name, |s| s.pending.drain().collect()).unwrap_or_default();
            for uri in due {
                let n = json!({"jsonrpc": "2.0", "method": "notifications/resources/updated", "params": {"uri": uri}});
                w.write_all(format!("event: message\ndata: {n}\n\n").as_bytes()).await?;
            }
            if tokio::time::timeout(Duration::from_secs(15), wake.notified()).await.is_err() {
                w.write_all(b": ping\n\n").await?;
            }
        }
    }
    .await;
    let _ = hub.session(sid, &tenant, &name, |s| s.streams -= 1);
    r
}

/// Who holds the bearer.
#[derive(Debug, Clone, PartialEq)]
pub enum Principal {
    Agent { tenant: String, agent: String },
    Client { tenant: String, name: String },
}

async fn principal(db: &pg::Client, token: &str) -> Result<Option<Principal>, String> {
    if token.starts_with(CLIENT_PREFIX) {
        let r = db.query_opt("SELECT tenant, name FROM rt.client WHERE token = $1", &[&token]).await.map_err(|e| e.to_string())?;
        return Ok(r.map(|r| Principal::Client { tenant: r.get(0), name: r.get(1) }));
    }
    // a session token: the agent's one conversation (rt.agent), or one of its threads (rt.session, 1.7)
    let r = db
        .query_opt("SELECT tenant, name FROM rt.agent WHERE token = $1 UNION ALL SELECT tenant, agent FROM rt.session WHERE token = $1 LIMIT 1", &[&token])
        .await
        .map_err(|e| e.to_string())?;
    Ok(r.map(|r| Principal::Agent { tenant: r.get(0), agent: r.get(1) }))
}

/// The tools a principal sees. Pure: the whole client-facing contract, in one place.
pub fn tools_for(p: &Principal) -> Vec<Value> {
    let send_props = |with_from: bool, with_key: bool| {
        let mut m = serde_json::Map::new();
        if with_from {
            m.insert("from".into(), json!({"type": "string", "description": "the name you send as (a name you own in your tenant; never an agent's)"}));
        }
        m.insert("to".into(), json!({"type": "string", "description": "the recipient's name"}));
        m.insert("body".into(), json!({"type": "string"}));
        m.insert("thread".into(), json!({"type": "string", "description": "the conversation this belongs to; omit to start one"}));
        m.insert("reply_to".into(), json!({"type": "integer", "description": "the id of the message this answers"}));
        if with_key {
            m.insert("key".into(), json!({"type": "string", "description": "your idempotency key: a repeat with the same body returns the first id; a repeat with another body is refused"}));
        }
        Value::Object(m)
    };
    match p {
        Principal::Agent { .. } => vec![json!({
            "name": "send",
            "description": "Send a message on the wire: the only way anything you say reaches anyone. to = the recipient; thread = the thread you are answering (omit to start one); reply_to = the #id of the message you answer.",
            "inputSchema": {"type": "object", "required": ["to", "body"], "properties": send_props(false, false)}})],
        Principal::Client { .. } => vec![
            json!({
                "name": "send",
                "description": "Put a message on the wire as one of your names. Mail to an agent wakes it.",
                "inputSchema": {"type": "object", "required": ["from", "to", "body"], "properties": send_props(true, true)}}),
            json!({
                "name": "receive",
                "description": "Your mail: pending messages addressed to the names you own, oldest first. Delivery is AT LEAST ONCE: rows stay pending until you pass after = the last id you processed, which acks every row up to it.",
                "inputSchema": {"type": "object", "properties": {
                    "after": {"type": "integer", "description": "ack everything with id <= after, then return what follows"},
                    "wait": {"type": "number", "description": "seconds to hold the call open (max 30) while nothing is pending: a long-poll"},
                    "limit": {"type": "integer", "description": "default 50, max 500"}}}}),
            json!({
                "name": "credential",
                "description": "Store a model provider key for your tenant, write-only: it is never readable again, through any tool or resource. Agents whose `credential` names it call the model through the runtime's gateway; the key never enters a harness process. base_url = the provider's root (https://api.openai.com, https://openrouter.ai/api, https://api.anthropic.com). kind = its wire: 'openai' (OpenAI-compatible, the default) or 'anthropic' (the Messages API); or 'login': a harness login (a Claude subscription token from `claude setup-token`), which no gateway carries: it goes into the agent's harness process itself, on a harness that takes logins (rt://harnesses), and needs no base_url. Replacing a login moves the agent onto it at its next turn. daily_token_cap = input+output tokens per UTC day. fallback = your other credentials of the same kind, tried in order when this provider refuses before answering (401/402/403/429/5xx). model_map = this provider's id for a model where it differs ({\"gpt-5.4-mini\": \"openai/gpt-5.4-mini\"}). A repeat replaces the key.",
                "inputSchema": {"type": "object", "required": ["name"], "properties": {
                    "name": {"type": "string"}, "base_url": {"type": "string"}, "secret": {"type": "string"}, "daily_token_cap": {"type": "integer"},
                    "kind": {"type": "string", "enum": ["openai", "anthropic", "login"]}, "fallback": {"type": "array", "items": {"type": "string"}},
                    "model_map": {"type": "object", "additionalProperties": {"type": "string"}},
                    "retire": {"type": "boolean", "description": "true deletes your credential of this name (base_url and secret are then not needed)"}}}}),
            json!({
                "name": "agent",
                "description": "Create or update an agent in your tenant (the charter is who it is; harness and model are its body). servers = your own MCP servers for it: [{name, url, headers}]. retire = true removes it; its pending mail becomes yours to receive. keep = how long its harness session stays alive: 'turn' (torn down after every turn), '<seconds>' (warm that long after its last turn), 'forever' (started now, never reaped, restarted if it dies), 'auto' (the runtime decides from host load), 'default' (the runtime's window). stop = true kills it now and keeps it down (its live turn ends 'stopped', its mail waits, nothing is lost); stop = false brings it back.",
                "inputSchema": {"type": "object", "required": ["name"], "properties": {
                    "name": {"type": "string"}, "charter": {"type": "string"}, "harness": {"type": "string"}, "model": {"type": "string"},
                    "credential": {"type": "string"}, "pool": {"type": "string"}, "memory": {"type": "string"},
                    "servers": {"type": "array", "items": {"type": "object", "required": ["name", "url"], "properties": {
                        "name": {"type": "string"}, "url": {"type": "string"}, "headers": {"type": "object", "additionalProperties": {"type": "string"}}}}},
                    "turn_token_cap": {"type": "integer"}, "retire": {"type": "boolean"},
                    "keep": {"type": "string", "description": "turn | <seconds> | forever | auto | default"}, "stop": {"type": "boolean"},
                    "withdraw": {"type": "boolean", "description": "take back a stopped agent's pending mail unread (status withdrawn), so you can hand it on another way"},
                    "session": {"type": "string", "description": "adopt a session the harness already stored (a resume harness loads it on the next turn instead of opening a new one); '' forgets it"},
                    "retain": {"type": "string", "description": "all (default) | none: keep only a hash and length of its mail and no step text once a turn is done with them"},
                    "max_turn_s": {"type": "integer", "description": "its own turn ceiling, 30..86400 seconds (default: the runtime's)"},
                    "threads": {"type": "integer", "description": "1..64: how many of its threads it works on at once, each its own conversation with its own session and history (default 1: one conversation for all its mail)"},
                    "workspace": {"type": "string", "description": "its working directory on the runtime host; only under a root the operator declared (ARUN_WORKSPACE_ROOTS). '' clears it"}}}}),
        ],
    }
}

fn rpc_err(id: &Value, code: i64, msg: &str) -> (u16, Option<Value>) {
    (200, Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}})))
}
fn ok(id: &Value, result: Value) -> (u16, Option<Value>) {
    (200, Some(json!({"jsonrpc": "2.0", "id": id, "result": result})))
}
fn tool_result(id: &Value, r: Result<Value, String>) -> (u16, Option<Value>) {
    match r {
        Ok(v) => ok(id, json!({"content": [{"type": "text", "text": v.to_string()}], "structuredContent": v, "isError": false})),
        Err(e) => ok(id, json!({"content": [{"type": "text", "text": format!("refused: {e}")}], "isError": true})),
    }
}

async fn handle(req: Value, bearer: Option<&str>, sid: Option<&str>, hub: &Hub) -> (u16, Option<Value>) {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    if id.is_null() {
        return (202, None); // a notification (notifications/initialized)
    }
    match method {
        "initialize" => {
            return ok(&id, json!({"protocolVersion": MCP_VERSION, "capabilities": {"tools": {}, "resources": {"subscribe": true}},
                                   "serverInfo": {"name": "arun-hub", "version": env!("CARGO_PKG_VERSION")}}));
        }
        "ping" => return ok(&id, json!({})),
        _ => {}
    }
    let Some(token) = bearer else { return (401, None) };
    let mut db = match hub.db().await {
        Ok(c) => c,
        Err(e) => return rpc_err(&id, -32000, &format!("db: {e}")),
    };
    let r = handle_with(&req, &id, method, token, sid, &mut db, hub).await;
    hub.release(db).await;
    r
}

async fn handle_with(req: &Value, id: &Value, method: &str, token: &str, sid: Option<&str>, db: &mut pg::Client, hub: &Hub) -> (u16, Option<Value>) {
    let id = id.clone();
    let who = match principal(db, token).await {
        Ok(Some(p)) => p,
        Ok(None) => return (401, None),
        Err(e) => return rpc_err(&id, -32000, &e),
    };
    let p = req.get("params").cloned().unwrap_or(Value::Null);
    match (method, &who) {
        ("tools/list", _) => ok(&id, json!({"tools": tools_for(&who)})),
        ("tools/call", _) => {
            let name = p.get("name").and_then(Value::as_str).unwrap_or("");
            let a = p.get("arguments").cloned().unwrap_or(Value::Null);
            let r = match (name, &who) {
                ("send", Principal::Agent { .. }) => send_agent(db, token, &a, hub.lease_s, hub.ceiling_s, hub.send_cap).await.map(|m| json!({"id": m})),
                ("send", Principal::Client { tenant, name }) => send_client(db, tenant, name, &a).await,
                ("receive", Principal::Client { tenant, name }) => receive(db, tenant, name, &a).await,
                ("agent", Principal::Client { tenant, name }) => agent_put(db, tenant, name, &a, hub.allow_private_servers).await,
                ("credential", Principal::Client { tenant, name }) => credential_put(db, tenant, name, &a, hub.allow_private_servers).await,
                _ => return rpc_err(&id, -32602, "unknown tool"),
            };
            tool_result(&id, r)
        }
        ("resources/list", Principal::Client { tenant, .. }) => match db.query("SELECT name FROM rt.agent WHERE tenant = $1 ORDER BY name", &[tenant]).await {
            Ok(rows) => ok(&id, json!({"resources": rows.iter().map(|r| {
                let n: String = r.get(0);
                json!({"uri": format!("rt://agent/{n}"), "name": n, "mimeType": "application/json"})
            }).chain([json!({"uri": "rt://harnesses", "name": "harnesses", "mimeType": "application/json"}), json!({"uri": "rt://credentials", "name": "credentials", "mimeType": "application/json"})]).collect::<Vec<_>>()})),
            Err(e) => rpc_err(&id, -32000, &e.to_string()),
        },
        ("resources/templates/list", Principal::Client { .. }) => ok(&id, json!({"resourceTemplates": [
            {"uriTemplate": "rt://agent/{name}", "name": "an agent: charter, body, servers (header values redacted)", "mimeType": "application/json"},
            {"uriTemplate": "rt://agent/{name}/turns{?before,limit}", "name": "an agent's turns, newest first, paged by id", "mimeType": "application/json"},
            {"uriTemplate": "rt://turn/{id}{?after}", "name": "one turn with its steps so far (a live turn shows its progress); after = only steps from that seq on (the last may have grown)", "mimeType": "application/json"}]})),
        ("resources/subscribe" | "resources/unsubscribe", Principal::Client { tenant, name }) => {
            let Some(sid) = sid else { return rpc_err(&id, -32600, "subscribing needs an MCP session: send the Mcp-Session-Id that initialize returned") };
            let uri = p.get("uri").and_then(Value::as_str).unwrap_or("").to_string();
            if method == "resources/unsubscribe" {
                return match hub.session(sid, tenant, name, |s| s.subs.remove(&uri)) {
                    Ok(_) => ok(&id, json!({})),
                    Err(e) => rpc_err(&id, -32600, &e),
                };
            }
            let Some((what, key)) = watchable(&uri) else { return rpc_err(&id, -32602, "only rt://agent/{name}/turns and rt://turn/{id} can be subscribed") };
            let found = match what {
                "agent" => db.query_opt("SELECT 1 FROM rt.agent WHERE tenant = $1 AND name = $2", &[tenant, &key]).await,
                _ => db.query_opt("SELECT 1 FROM rt.turn WHERE tenant = $1 AND id = $2", &[tenant, &key.parse::<i64>().unwrap_or(0)]).await,
            };
            match found {
                Ok(Some(_)) => {}
                Ok(None) => return rpc_err(&id, -32002, "resource not found"),
                Err(e) => return rpc_err(&id, -32000, &e.to_string()),
            }
            hub.doorbell().await;
            match hub.session(sid, tenant, name, |s| (s.subs.len() < SESSION_SUBS || s.subs.contains(&uri)).then(|| s.subs.insert(uri))) {
                Ok(Some(_)) => ok(&id, json!({})),
                Ok(None) => rpc_err(&id, -32600, "too many subscriptions on this session"),
                Err(e) => rpc_err(&id, -32600, &e),
            }
        }
        ("resources/read", Principal::Client { tenant, name }) => {
            let uri = p.get("uri").and_then(Value::as_str).unwrap_or("");
            match read_resource(db, tenant, name, uri).await {
                Ok(Some(v)) => ok(&id, json!({"contents": [{"uri": uri, "mimeType": "application/json", "text": v.to_string()}]})),
                Ok(None) => rpc_err(&id, -32002, "resource not found"),
                Err(e) => rpc_err(&id, -32000, &e),
            }
        }
        ("resources/list" | "resources/templates/list" | "resources/read" | "resources/subscribe" | "resources/unsubscribe", Principal::Agent { .. }) => rpc_err(&id, -32601, "an agent session has no resources"),
        _ => rpc_err(&id, -32601, "method not found"),
    }
}

fn arg_str<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

/// Token → (tenant, agent, live turn); then one row on the wire and one in rt.sent under the agent's live turn, in
/// one transaction. The agent's `from` is its identity; it cannot be anything else.
async fn send_agent(db: &mut pg::Client, token: &str, a: &Value, lease_s: f64, ceiling_s: f64, send_cap: i64) -> Result<i64, String> {
    let to = arg_str(a, "to").ok_or("to is required")?;
    let body = arg_str(a, "body").ok_or("body is required")?;
    let reply_to = a.get("reply_to").and_then(Value::as_i64);
    if let Ok(nonce) = std::env::var("ARUN_REFUSE_SUBSTR") {
        if !nonce.is_empty() && body.contains(&nonce) {
            return Err("the body contains a value this lab run forbids on the wire".into()); // a1 X2, lab only
        }
    }
    let tx = db.transaction().await.map_err(|e| e.to_string())?;
    // the token names (tenant, agent, session); a send is allowed only inside that session's LIVE turn (review Q3);
    // the live turn row is locked for the send (review V1): sends within one attempt run one at a time
    let who = tx
        .query_opt(
            "WITH s AS (SELECT tenant, name AS agent, session_id FROM rt.agent WHERE token = $1 \
                        UNION ALL SELECT tenant, agent, session_id FROM rt.session WHERE token = $1) \
             SELECT s.tenant, s.agent, t.id, t.from_msg_id FROM s JOIN rt.turn t ON t.tenant = s.tenant AND t.agent = s.agent AND t.ended_at IS NULL \
             WHERE t.session_id = s.session_id FOR UPDATE OF t",
            &[&token],
        )
        .await
        .map_err(|e| e.to_string())?;
    let who = who.ok_or("no live turn for this session: a send outside a turn, or after its lease ended, is refused")?;
    let (tenant, agent, turn_id, lo): (String, String, i64, i64) = (who.get(0), who.get(1), who.get(2), who.get(3));
    // a thread-less send gets a thread named by the SPAN it answers (review U1): retries of the span collide on purpose
    let thread = arg_str(a, "thread").map(str::to_string).unwrap_or_else(|| format!("arun-{agent}-{lo}"));
    // the belt (review P2/U2; measured: 2 of 2 retries re-answered despite being told). Earlier attempts on an overlapping
    // span sent n messages to this (to, thread); this attempt's first n sends there are ABSORBED: the model is told
    // they succeeded (with the earlier id), so it has nothing to retry; send n+1 passes.
    let earlier: Vec<i64> = tx
        .query(
            "SELECT DISTINCT m.id FROM rt.sent s JOIN rt.turn t ON t.id = s.turn_id JOIN rt.message m ON m.id = s.msg_id, rt.turn cur \
             WHERE cur.id = $1 AND t.tenant = cur.tenant AND t.agent = cur.agent AND t.id <> cur.id \
               AND t.from_msg_id <= cur.to_msg_id AND t.to_msg_id >= cur.from_msg_id \
               AND m.to_agent = $2 AND m.thread = $3 ORDER BY m.id",
            &[&turn_id, &to, &thread],
        )
        .await
        .map_err(|e| e.to_string())?
        .iter()
        .map(|r| r.get(0))
        .collect();
    if !earlier.is_empty() {
        let mine: i64 = tx
            .query_one(
                "SELECT count(DISTINCT s.msg_id) FROM rt.sent s JOIN rt.message m ON m.id = s.msg_id WHERE s.turn_id = $1 AND m.to_agent = $2 AND m.thread = $3",
                &[&turn_id, &to, &thread],
            )
            .await
            .map_err(|e| e.to_string())?
            .get(0);
        if (mine as usize) < earlier.len() {
            let absorbed = earlier[mine as usize];
            tx.execute(
                "INSERT INTO rt.sent (turn_id, seq, msg_id) SELECT $1, coalesce((SELECT max(seq) FROM rt.sent WHERE turn_id = $1), 0) + 1, $2",
                &[&turn_id, &absorbed],
            )
            .await
            .map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(absorbed);
        }
    }
    if let Some(r) = reply_to {
        check_reply_to(&tx, &tenant, r).await?;
    }
    // a send storm (measured: one turn sent "f1" 50 times until its lease expired) is cut at a per-attempt count
    let sent: i64 = tx.query_one("SELECT count(*) FROM rt.sent WHERE turn_id = $1", &[&turn_id]).await.map_err(|e| e.to_string())?.get(0);
    if sent >= send_cap {
        tx.rollback().await.map_err(|e| e.to_string())?;
        return Err(format!("this turn has sent {sent} messages, its limit; end the turn"));
    }
    let msg_id: i64 = tx
        .query_one(
            "INSERT INTO rt.message (tenant, from_agent, to_agent, thread, reply_to, body) VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
            &[&tenant, &agent, &to, &thread, &reply_to, &body],
        )
        .await
        .map_err(|e| e.to_string())?
        .get(0);
    let n = tx
        .execute(
            "INSERT INTO rt.sent (turn_id, seq, msg_id) \
             SELECT $1, coalesce((SELECT max(seq) FROM rt.sent s WHERE s.turn_id = $1), 0) + 1, $2 \
             WHERE EXISTS (SELECT 1 FROM rt.turn WHERE id = $1 AND ended_at IS NULL)",
            &[&turn_id, &msg_id],
        )
        .await
        .map_err(|e| e.to_string())?;
    if n != 1 {
        tx.rollback().await.map_err(|e| e.to_string())?;
        return Err("the turn ended while sending; nothing was sent".into());
    }
    tx.execute(
        "UPDATE rt.turn SET heartbeat_at = now(), lease_until = least(now() + make_interval(secs => $2), started_at + make_interval(secs => \
           coalesce((SELECT a.max_turn_s FROM rt.agent a WHERE a.tenant = rt.turn.tenant AND a.name = rt.turn.agent)::float8, $3))) WHERE id = $1 AND ended_at IS NULL",
        &[&turn_id, &lease_s, &ceiling_s],
    )
    .await
    .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(msg_id)
}

async fn check_reply_to(tx: &tokio_postgres::Transaction<'_>, tenant: &str, r: i64) -> Result<(), String> {
    let n = tx.execute("SELECT 1 FROM rt.message WHERE id = $1 AND tenant = $2", &[&r, &tenant]).await.map_err(|e| e.to_string())?;
    if n == 0 {
        return Err(format!("reply_to {r}: no such message in your tenant"));
    }
    Ok(())
}

/// A client sends as one of its names. The name is claimed on first use; a name that is an agent's, or another
/// client's, is refused (review AA1). `key` makes the send idempotent; a repeat with a different body is a client bug
/// and is refused (review AA4).
async fn send_client(db: &mut pg::Client, tenant: &str, client: &str, a: &Value) -> Result<Value, String> {
    let from = arg_str(a, "from").ok_or("from is required")?;
    let to = arg_str(a, "to").ok_or("to is required")?;
    let body = arg_str(a, "body").ok_or("body is required")?;
    let thread = arg_str(a, "thread");
    let reply_to = a.get("reply_to").and_then(Value::as_i64);
    let key = arg_str(a, "key");
    let tx = db.transaction().await.map_err(|e| e.to_string())?;
    claim_name(&tx, tenant, client, from).await?;
    if let Some(r) = reply_to {
        check_reply_to(&tx, tenant, r).await?;
    }
    let row = tx
        .query_opt(
            "INSERT INTO rt.message (tenant, from_agent, to_agent, thread, reply_to, body, key) VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (tenant, from_agent, key) WHERE key IS NOT NULL DO NOTHING RETURNING id",
            &[&tenant, &from, &to, &thread, &reply_to, &body, &key],
        )
        .await
        .map_err(|e| e.to_string())?;
    let (id, repeat) = match row {
        Some(r) => (r.get::<_, i64>(0), false),
        None => {
            let r = tx
                .query_one("SELECT id, body FROM rt.message WHERE tenant = $1 AND from_agent = $2 AND key = $3", &[&tenant, &from, &key])
                .await
                .map_err(|e| e.to_string())?;
            if r.get::<_, String>(1) != body {
                tx.rollback().await.map_err(|e| e.to_string())?;
                return Err(format!("key {:?} was already used with a different body (message {})", key.unwrap_or(""), r.get::<_, i64>(0)));
            }
            (r.get(0), true)
        }
    };
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(json!({"id": id, "repeat": repeat}))
}

/// `name` must be free, or already this client's. An agent's name and another client's name are refused.
async fn claim_name(tx: &tokio_postgres::Transaction<'_>, tenant: &str, client: &str, name: &str) -> Result<(), String> {
    let is_agent = tx.execute("SELECT 1 FROM rt.agent WHERE tenant = $1 AND name = $2", &[&tenant, &name]).await.map_err(|e| e.to_string())?;
    if is_agent > 0 {
        return Err(format!("{name} is an agent: only its own session speaks as it"));
    }
    let owner: Option<String> = tx
        .query_opt(
            "INSERT INTO rt.client_name (tenant, name, client) VALUES ($1, $2, $3) ON CONFLICT (tenant, name) DO UPDATE SET client = rt.client_name.client RETURNING client",
            &[&tenant, &name, &client],
        )
        .await
        .map_err(|e| e.to_string())?
        .map(|r| r.get(0));
    match owner.as_deref() {
        Some(c) if c == client => Ok(()),
        Some(_) => Err(format!("{name} belongs to another client of this tenant")),
        None => Err("claim failed".into()),
    }
}

/// At-least-once mail (review AA2): ack everything up to `after`, then return the pending rows addressed to the caller's
/// names, oldest first. Rows stay pending until a later call acks them.
async fn receive(db: &mut pg::Client, tenant: &str, client: &str, a: &Value) -> Result<Value, String> {
    let after = a.get("after").and_then(Value::as_i64);
    let limit = a.get("limit").and_then(Value::as_i64).unwrap_or(50).clamp(1, 500);
    // wait: long-poll up to this many seconds (max 30) while nothing is pending, so a client never loops on an empty read
    let wait = a.get("wait").and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 30.0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs_f64(wait);
    let tx = db.transaction().await.map_err(|e| e.to_string())?;
    let acked = match after {
        Some(n) => tx
            .execute(
                "UPDATE rt.message m SET status = 'delivered', delivered_at = now() WHERE m.tenant = $1 AND m.status = 'pending' AND m.id <= $3 \
                   AND EXISTS (SELECT 1 FROM rt.client_name c WHERE c.tenant = m.tenant AND c.name = m.to_agent AND c.client = $2)",
                &[&tenant, &client, &n],
            )
            .await
            .map_err(|e| e.to_string())?,
        None => 0,
    };
    tx.commit().await.map_err(|e| e.to_string())?;
    let rows = loop {
        let rows = db
            .query(
            "SELECT m.id, m.from_agent, m.to_agent, m.thread, m.reply_to, m.body, m.created_at FROM rt.message m \
             WHERE m.tenant = $1 AND m.status = 'pending' AND m.id > $3 \
               AND EXISTS (SELECT 1 FROM rt.client_name c WHERE c.tenant = m.tenant AND c.name = m.to_agent AND c.client = $2) \
             ORDER BY m.id LIMIT $4",
            &[&tenant, &client, &after.unwrap_or(0), &limit],
        )
        .await
        .map_err(|e| e.to_string())?;
        if !rows.is_empty() || std::time::Instant::now() >= deadline {
            break rows;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    let messages: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({"id": r.get::<_, i64>(0), "from": r.get::<_, String>(1), "to": r.get::<_, String>(2), "thread": r.get::<_, Option<String>>(3),
                   "reply_to": r.get::<_, Option<i64>>(4), "body": r.get::<_, String>(5), "created_at": r.get::<_, chrono::DateTime<chrono::Utc>>(6).to_rfc3339()})
        })
        .collect();
    Ok(json!({"acked": acked, "messages": messages}))
}

/// Create, update or retire an agent in the caller's tenant. Optional fields keep their value on update.
async fn agent_put(db: &mut pg::Client, tenant: &str, client: &str, a: &Value, allow_private: bool) -> Result<Value, String> {
    let name = arg_str(a, "name").ok_or("name is required")?;
    if name.contains('/') || name.contains(char::is_whitespace) {
        return Err("name may not contain '/' or whitespace".into());
    }
    // keep: refused at the door when malformed ('default' clears it to the runtime's window)
    let keep: Option<Option<String>> = match arg_str(a, "keep") {
        None => None,
        Some(k) if k == "default" => Some(None),
        Some(k) if crate::lifecycle::Keep::valid(&k) => Some(Some(k.to_string())),
        Some(k) => return Err(format!("keep '{k}': expected turn, <seconds>, forever, auto or default")),
    };
    let stop = a.get("stop").and_then(Value::as_bool);
    let workspace = arg_str(a, "workspace");
    let max_turn = a.get("max_turn_s").and_then(Value::as_i64);
    let threads = a.get("threads").and_then(Value::as_i64);
    if let Some(n) = threads {
        if !(1..=64).contains(&n) {
            return Err(format!("threads {n}: expected 1..64"));
        }
    }
    let retain = arg_str(a, "retain");
    if let Some(r) = retain.as_deref() {
        if r != "all" && r != "none" {
            return Err(format!("retain '{r}': expected all or none"));
        }
    }
    if let Some(n) = max_turn {
        if !(30..=86400).contains(&n) {
            return Err(format!("max_turn_s {n}: expected 30..86400"));
        }
    }
    if let Some(w) = workspace.as_deref().filter(|w| !w.is_empty()) {
        if !crate::lifecycle::workspace_allowed(w, &std::env::var("ARUN_WORKSPACE_ROOTS").unwrap_or_default()) {
            return Err(format!("workspace '{w}' is not under a root the operator declared (ARUN_WORKSPACE_ROOTS)"));
        }
    }
    let tx = db.transaction().await.map_err(|e| e.to_string())?;
    let owner: Option<String> = tx
        .query_opt("SELECT client FROM rt.client_name WHERE tenant = $1 AND name = $2", &[&tenant, &name])
        .await
        .map_err(|e| e.to_string())?
        .map(|r| r.get(0));
    if matches!(owner.as_deref(), Some(c) if c != client) {
        return Err(format!("{name} belongs to another client of this tenant"));
    }
    // an existing agent belongs to the client that made it (review pass 14): another client may neither change nor retire it
    let made_by: Option<Option<String>> = tx
        .query_opt("SELECT client FROM rt.agent WHERE tenant = $1 AND name = $2", &[&tenant, &name])
        .await
        .map_err(|e| e.to_string())?
        .map(|r| r.get(0));
    match &made_by {
        Some(Some(c)) if c != client => return Err(format!("agent {name} was made by another client of this tenant")),
        Some(None) => return Err(format!("agent {name} was made by the operator: only the operator changes it (or assigns it a client)")),
        _ => {}
    }
    if a.get("retire").and_then(Value::as_bool) == Some(true) {
        // the live turn, if any, finishes on its own (its close needs no agent row); pending mail becomes the client's
        let gone = tx.execute("DELETE FROM rt.agent WHERE tenant = $1 AND name = $2", &[&tenant, &name]).await.map_err(|e| e.to_string())?;
        tx.execute("INSERT INTO rt.client_name (tenant, name, client) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING", &[&tenant, &name, &client]).await.map_err(|e| e.to_string())?;
        let pending: i64 = tx
            .query_one("SELECT count(*) FROM rt.message WHERE tenant = $1 AND to_agent = $2 AND status = 'pending'", &[&tenant, &name])
            .await
            .map_err(|e| e.to_string())?
            .get(0);
        tx.commit().await.map_err(|e| e.to_string())?;
        return Ok(json!({"name": name, "retired": gone > 0, "pending_mail_now_yours": pending}));
    }
    let servers = match a.get("servers") {
        None | Some(Value::Null) => None,
        Some(v) => Some(check_servers(v, allow_private)?),
    };
    // a credential is usable by the client that stored it, or by every client if the operator stored it SHARED; an
    // operator credential that is not shared is nobody's to bind (review G4/H2, same polarity as agents)
    if let Some(cred) = arg_str(a, "credential") {
        let row = tx
            .query_opt("SELECT client, shared FROM rt.credential WHERE tenant = $1 AND name = $2", &[&tenant, &cred])
            .await
            .map_err(|e| e.to_string())?;
        match row.map(|r| (r.get::<_, Option<String>>(0), r.get::<_, bool>(1))) {
            None => return Err(format!("credential {cred}: no such credential in your tenant")),
            Some((Some(c), _)) if c != client => return Err(format!("credential {cred} belongs to another client of this tenant")),
            Some((None, false)) => return Err(format!("credential {cred} was stored by the operator and is not shared")),
            _ => {}
        }
    }
    let cap = a.get("turn_token_cap").and_then(Value::as_i64);
    let exists = made_by.is_some();
    if !exists {
        let (Some(charter), Some(harness), Some(model)) = (arg_str(a, "charter"), arg_str(a, "harness"), arg_str(a, "model")) else {
            return Err("a new agent needs charter, harness and model".into());
        };
        tx.execute(
            "INSERT INTO rt.agent (tenant, name, charter, memory, harness, model, credential, pool, turn_token_cap, servers, client) \
             VALUES ($1, $2, $3, $4, $5, $6, coalesce($7, ''), coalesce($8, 'shared'), $9, $10, $11)",
            &[&tenant, &name, &charter, &arg_str(a, "memory"), &harness, &model, &arg_str(a, "credential"), &arg_str(a, "pool"), &cap, &servers, &client],
        )
        .await
        .map_err(|e| e.to_string())?;
    } else {
        tx.execute(
            "UPDATE rt.agent SET charter = coalesce($3, charter), memory = coalesce($4, memory), harness = coalesce($5, harness), model = coalesce($6, model), \
                                 credential = coalesce($7, credential), pool = coalesce($8, pool), turn_token_cap = coalesce($9, turn_token_cap), servers = coalesce($10, servers), \
                                 client = coalesce(client, $11), \
                                 session_id = CASE WHEN $5::text IS DISTINCT FROM NULL AND $5::text IS DISTINCT FROM harness OR $6::text IS DISTINCT FROM NULL AND $6::text IS DISTINCT FROM model \
                                                    OR $7::text IS DISTINCT FROM NULL AND $7::text IS DISTINCT FROM credential OR $8::text IS DISTINCT FROM NULL AND $8::text IS DISTINCT FROM pool \
                                                    OR $10::jsonb IS DISTINCT FROM NULL AND $10::jsonb IS DISTINCT FROM servers THEN NULL ELSE session_id END \
             WHERE tenant = $1 AND name = $2",   // a CHANGED body or servers ends the current session (a client re-stating the same values keeps it: measured, a bridge restart re-put every resident and cleared its session)
            &[&tenant, &name, &arg_str(a, "charter"), &arg_str(a, "memory"), &arg_str(a, "harness"), &arg_str(a, "model"), &arg_str(a, "credential"), &arg_str(a, "pool"), &cap, &servers, &client],
        )
        .await
        .map_err(|e| e.to_string())?;
    }
    if let Some(w) = &workspace {
        // a new directory is a new session: the harness's stored sessions are keyed by cwd
        tx.execute("UPDATE rt.agent SET workspace = NULLIF($3, ''), session_id = NULL WHERE tenant = $1 AND name = $2 AND workspace IS DISTINCT FROM NULLIF($3, '')", &[&tenant, &name, w]).await.map_err(|e| e.to_string())?;
    }
    if let Some(sid) = arg_str(a, "session") {
        if sid.len() > 200 || sid.contains(char::is_whitespace) {
            return Err("session: an id, at most 200 characters, no whitespace".into());
        }
        tx.execute("UPDATE rt.agent SET session_id = NULLIF($3, '') WHERE tenant = $1 AND name = $2", &[&tenant, &name, &sid]).await.map_err(|e| e.to_string())?;
    }
    if let Some(r) = &retain {
        tx.execute("UPDATE rt.agent SET retain = NULLIF($3, 'all') WHERE tenant = $1 AND name = $2", &[&tenant, &name, r]).await.map_err(|e| e.to_string())?;
    }
    if let Some(n) = max_turn {
        tx.execute("UPDATE rt.agent SET max_turn_s = $3 WHERE tenant = $1 AND name = $2", &[&tenant, &name, &(n as i32)]).await.map_err(|e| e.to_string())?;
    }
    if let Some(n) = threads {
        tx.execute("UPDATE rt.agent SET threads = NULLIF($3, 1) WHERE tenant = $1 AND name = $2", &[&tenant, &name, &(n as i32)]).await.map_err(|e| e.to_string())?;
    }
    if let Some(k) = &keep {
        tx.execute("UPDATE rt.agent SET keep = $3 WHERE tenant = $1 AND name = $2", &[&tenant, &name, k]).await.map_err(|e| e.to_string())?;
    }
    // the runtime holding it sees a stop on its next lifecycle pass (≤ 1 s): its live turn is fenced, its session dropped
    let stop_sql = match stop {
        Some(true) => Some("UPDATE rt.agent SET stopped_at = coalesce(stopped_at, now()), warm_by = NULL WHERE tenant = $1 AND name = $2"),
        Some(false) => Some("UPDATE rt.agent SET stopped_at = NULL WHERE tenant = $1 AND name = $2"),
        None => None,
    };
    if let Some(q) = stop_sql {
        tx.execute(q, &[&tenant, &name]).await.map_err(|e| e.to_string())?;
    }
    // withdraw: a STOPPED agent's pending mail is taken back unread (status 'withdrawn'), so a client that hands the
    // same work on another way (its own re-send) never has it answered twice. Only once no turn of it is live.
    let mut withdrawn = None;
    if a.get("withdraw").and_then(Value::as_bool) == Some(true) {
        let r = tx
            .query_one(
                "SELECT stopped_at IS NOT NULL, EXISTS (SELECT 1 FROM rt.turn WHERE tenant = $1 AND agent = $2 AND ended_at IS NULL) FROM rt.agent WHERE tenant = $1 AND name = $2",
                &[&tenant, &name],
            )
            .await
            .map_err(|e| e.to_string())?;
        if !r.get::<_, bool>(0) || r.get::<_, bool>(1) {
            return Err("withdraw takes back a STOPPED agent's mail, once its last turn has ended: stop it, then withdraw".into());
        }
        let n = tx
            .execute("UPDATE rt.message SET status = 'withdrawn', delivered_at = now() WHERE tenant = $1 AND to_agent = $2 AND status = 'pending'", &[&tenant, &name])
            .await
            .map_err(|e| e.to_string())?;
        withdrawn = Some(n);
    }
    // the name is now the agent's: a client that owned it hands it over
    tx.execute("DELETE FROM rt.client_name WHERE tenant = $1 AND name = $2", &[&tenant, &name]).await.map_err(|e| e.to_string())?;
    let st = tx.query_one("SELECT keep, stopped_at IS NOT NULL FROM rt.agent WHERE tenant = $1 AND name = $2", &[&tenant, &name]).await.map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    let mut out = json!({"name": name, "created": !exists, "keep": st.get::<_, Option<String>>(0).unwrap_or_else(|| "default".into()), "stopped": st.get::<_, bool>(1)});
    if let Some(n) = withdrawn {
        out["withdrawn"] = json!(n);
    }
    Ok(out)
}

/// A client's provider key: stored for the gateway, never read back. Owned by the client that stored it.
async fn credential_put(db: &mut pg::Client, tenant: &str, client: &str, a: &Value, allow_private: bool) -> Result<Value, String> {
    let name = arg_str(a, "name").ok_or("name is required")?;
    // retire (1.5.1): the client's own key is deleted; an agent naming it is refused at its next call, a chain skips it
    if a.get("retire").and_then(Value::as_bool) == Some(true) {
        let n = db
            .execute("DELETE FROM rt.credential WHERE tenant = $1 AND name = $2 AND client = $3", &[&tenant, &name, &client])
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err(format!("credential {name}: not yours, or no such credential"));
        }
        db.execute("UPDATE rt.gateway_token SET revoked_at = now() WHERE tenant = $1 AND credential = $2 AND revoked_at IS NULL", &[&tenant, &name])
            .await
            .map_err(|e| e.to_string())?;
        return Ok(json!({"name": name, "retired": true}));
    }
    let kind = arg_str(a, "kind").unwrap_or_else(|| "openai".into());
    if kind != "openai" && kind != "anthropic" && kind != "login" {
        return Err("kind is 'openai', 'anthropic' or 'login'".into());
    }
    let secret = arg_str(a, "secret").ok_or("secret is required")?;
    // a login goes into the harness process itself (its spec's login_env), never through the gateway: no base_url
    let base = if kind == "login" {
        Default::default()
    } else {
        let base = arg_str(a, "base_url").ok_or("base_url is required")?;
        // the same host rule as servers (review G5): the gateway would read an internal service's answers back to the agent
        check_servers(&json!([{"name": name, "url": base}]), allow_private)?;
        base
    };
    let cap = a.get("daily_token_cap").and_then(Value::as_i64);
    let owner: Option<Option<String>> = db
        .query_opt("SELECT client FROM rt.credential WHERE tenant = $1 AND name = $2", &[&tenant, &name])
        .await
        .map_err(|e| e.to_string())?
        .map(|r| r.get(0));
    match &owner {
        Some(Some(c)) if c != client => return Err(format!("credential {name} belongs to another client of this tenant")),
        Some(None) => return Err(format!("credential {name} was stored by the operator")),
        _ => {}
    }
    let fallback: Vec<String> = match a.get("fallback") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(v)) => v.iter().map(|x| x.as_str().map(str::to_string).ok_or("fallback is a list of credential names")).collect::<Result<_, _>>()?,
        _ => return Err("fallback is a list of credential names".into()),
    };
    if kind == "login" && !fallback.is_empty() {
        return Err("a login has no fallback".into());
    }
    // a chain is this client's own credentials of the same kind (another wire is another request format), never itself
    for f in &fallback {
        let r = db.query_opt("SELECT kind, client, shared FROM rt.credential WHERE tenant = $1 AND name = $2", &[&tenant, f]).await.map_err(|e| e.to_string())?;
        match r {
            _ if f == &name => return Err("a credential cannot fall back to itself".into()),
            None => return Err(format!("fallback {f}: no such credential")),
            // yours, or one the operator shared with every client; never another client's, never an operator's private key
            Some(r) if r.get::<_, Option<String>>(1).as_deref() != Some(client) && !r.get::<_, bool>(2) => return Err(format!("fallback {f} is not yours and not shared")),
            Some(r) if r.get::<_, String>(0) != kind => return Err(format!("fallback {f} is kind {}, not {kind}", r.get::<_, String>(0))),
            _ => {}
        }
    }
    let model_map = match a.get("model_map") {
        None | Some(Value::Null) => json!({}),
        Some(m) if m.as_object().map_or(false, |o| o.values().all(Value::is_string)) => m.clone(),
        _ => return Err("model_map is an object of strings".into()),
    };
    db.execute(
        "INSERT INTO rt.credential (tenant, name, base_url, secret, daily_token_cap, client, kind, fallback, model_map) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         ON CONFLICT (tenant, name) DO UPDATE SET base_url = EXCLUDED.base_url, secret = EXCLUDED.secret, daily_token_cap = EXCLUDED.daily_token_cap, \
         kind = EXCLUDED.kind, fallback = EXCLUDED.fallback, model_map = EXCLUDED.model_map, updated_at = now()",
        &[&tenant, &name, &base, &secret, &cap, &client, &kind, &fallback, &model_map],
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(json!({"name": name, "stored": true, "replaced": owner.is_some()}))
}

/// `servers` is an array of {name, url, headers?}; every url is http(s) and, unless the operator allows it, names no
/// loopback, link-local or private host (review AA3). Hostnames are resolved now; the harness resolves again at connect.
pub fn check_servers(v: &Value, allow_private: bool) -> Result<Value, String> {
    let arr = v.as_array().ok_or("servers must be an array")?;
    for s in arr {
        let name = s.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).ok_or("each server needs a name")?;
        if name == "wire" {
            return Err("the server name 'wire' is the hub's".into());
        }
        let url = s.get("url").and_then(Value::as_str).ok_or("each server needs a url")?;
        let host = url_host(url).ok_or_else(|| format!("{name}: url must be http(s)://host[:port]/path"))?;
        if let Some(h) = s.get("headers") {
            if !h.is_object() || !h.as_object().unwrap().values().all(Value::is_string) {
                return Err(format!("{name}: headers must be an object of strings"));
            }
        }
        if !allow_private {
            let addrs: Vec<IpAddr> = match host.parse::<IpAddr>() {
                Ok(ip) => vec![ip],
                Err(_) => std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), 443)).map_err(|e| format!("{name}: {host}: {e}"))?.map(|a| a.ip()).collect(),
            };
            if addrs.is_empty() || addrs.iter().any(|ip| is_private(ip)) {
                return Err(format!("{name}: {host} resolves to a loopback, link-local or private address; the operator must allow that (ARUN_ALLOW_PRIVATE_SERVERS=1)"));
            }
        }
    }
    Ok(Value::Array(arr.clone()))
}

fn url_host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?; // userinfo, if any
    let host = if let Some(v6) = authority.strip_prefix('[') { v6.split(']').next()? } else { authority.split(':').next()? };
    (!host.is_empty()).then(|| host.to_string())
}

fn is_private(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_loopback() || v.is_link_local() || v.is_private() || v.is_unspecified() || v.is_broadcast() || v.octets()[0] == 0 || (v.octets()[0] == 100 && (64..128).contains(&v.octets()[1])),
        IpAddr::V6(v) => v.is_loopback() || v.is_unspecified() || (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80 || v.to_ipv4_mapped().map_or(false, |v4| is_private(&IpAddr::V4(v4))),
    }
}

/// The bodies this runtime offers, so a client can offer only pairs that run: each harness, the credential kind its
/// gateway speaks (absent = it cannot use a credential) and the vendor login it runs on without one.
fn harnesses() -> Value {
    let path = std::env::var("ARUN_HARNESSES").unwrap_or_else(|_| "harnesses.json".into());
    let specs: std::collections::BTreeMap<String, crate::pool::HarnessSpec> =
        std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    Value::Array(
        specs
            .into_iter()
            .map(|(name, h)| {
                let kind = (!h.gateway.is_empty()).then(|| h.kind.clone().unwrap_or_else(|| "openai".into()));
                json!({"name": name, "credential_kind": kind, "login": h.login, "takes_login": h.login_env.is_some(), "confined": h.confine})
            })
            .collect(),
    )
}

/// `rt://harnesses` · `rt://credentials` (the caller's and the shared, without secrets) · `rt://agent/{name}` · `rt://agent/{name}/turns?before=<id>&limit=<n>` · `rt://turn/{id}`; always inside the tenant.
async fn read_resource(db: &pg::Client, tenant: &str, client: &str, uri: &str) -> Result<Option<Value>, String> {
    let e = |e: tokio_postgres::Error| e.to_string();
    let Some(path) = uri.strip_prefix("rt://") else { return Ok(None) };
    if path == "harnesses" {
        return Ok(Some(harnesses()));
    }
    if path == "credentials" {
        // names and shape only: a secret is never readable again (the credential tool's promise)
        let rows = db
            .query(
                "SELECT name, kind, base_url, fallback, daily_token_cap, shared, client IS NOT DISTINCT FROM $2 FROM rt.credential WHERE tenant = $1 AND (client = $2 OR shared) ORDER BY name",
                &[&tenant, &client],
            )
            .await
            .map_err(e)?;
        return Ok(Some(Value::Array(
            rows.iter()
                .map(|r| json!({"name": r.get::<_, String>(0), "kind": r.get::<_, String>(1), "host": url_host(&r.get::<_, String>(2)), "fallback": r.get::<_, Vec<String>>(3), "daily_token_cap": r.get::<_, Option<i64>>(4), "shared": r.get::<_, bool>(5), "mine": r.get::<_, bool>(6)}))
                .collect(),
        )));
    }
    let (path, query) = path.split_once('?').map(|(p, q)| (p, Some(q))).unwrap_or((path, None));
    let q = |k: &str| query.and_then(|q| q.split('&').find_map(|kv| kv.strip_prefix(&format!("{k}=")))).and_then(|v| v.parse::<i64>().ok());
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["agent", name] => {
            let r = db
                .query_opt("SELECT charter, memory, harness, model, pool, turn_token_cap, servers, created_at, session_id IS NOT NULL, coalesce(keep, 'default'), stopped_at, coalesce(threads, 1) FROM rt.agent WHERE tenant = $1 AND name = $2", &[&tenant, name])
                .await
                .map_err(e)?;
            Ok(r.map(|r| {
                json!({"name": name, "charter": r.get::<_, String>(0), "memory": r.get::<_, Option<String>>(1), "harness": r.get::<_, String>(2), "model": r.get::<_, String>(3),
                       "pool": r.get::<_, String>(4), "turn_token_cap": r.get::<_, Option<i64>>(5), "servers": redact_servers(r.get::<_, Option<Value>>(6)),
                       "created_at": r.get::<_, chrono::DateTime<chrono::Utc>>(7).to_rfc3339(), "has_session": r.get::<_, bool>(8),
                       "keep": r.get::<_, String>(9), "stopped_at": r.get::<_, Option<chrono::DateTime<chrono::Utc>>>(10).map(|t| t.to_rfc3339()),
                       "threads": r.get::<_, i32>(11)})
            }))
        }
        ["agent", name, "turns"] => {
            let (before, limit) = (q("before").unwrap_or(i64::MAX), q("limit").unwrap_or(50).clamp(1, 500));
            let rows = db
                .query(
                    "SELECT id, harness, model, from_msg_id, to_msg_id, started_at, ended_at, stop_reason, tokens_in, tokens_out, error FROM rt.turn \
                     WHERE tenant = $1 AND agent = $2 AND id < $3 ORDER BY id DESC LIMIT $4",
                    &[&tenant, name, &before, &limit],
                )
                .await
                .map_err(e)?;
            let turns: Vec<Value> = rows.iter().map(turn_json).collect();
            let next = rows.last().map(|r| r.get::<_, i64>(0));
            Ok(Some(json!({"agent": name, "turns": turns, "next_before": next})))
        }
        ["turn", id] => {
            let Ok(id) = id.parse::<i64>() else { return Ok(None) };
            let Some(t) = db
                .query_opt(
                    "SELECT t.id, t.harness, t.model, t.from_msg_id, t.to_msg_id, t.started_at, t.ended_at, t.stop_reason, t.tokens_in, t.tokens_out, t.error, t.agent, coalesce(t.thread, m.thread) \
                     FROM rt.turn t LEFT JOIN rt.message m ON m.id = t.to_msg_id WHERE t.tenant = $1 AND t.id = $2",
                    &[&tenant, &id],
                )
                .await
                .map_err(e)?
            else {
                return Ok(None);
            };
            let steps = db
                .query("SELECT seq, kind, content, update, at FROM rt.step WHERE turn_id = $1 AND seq >= $2 ORDER BY seq", &[&id, &(q("after").unwrap_or(0) as i32)])
                .await
                .map_err(e)?;
            let mut v = turn_json(&t);
            v["agent"] = json!(t.get::<_, String>(11));
            v["thread"] = json!(t.get::<_, Option<String>>(12));
            v["live"] = json!(t.get::<_, Option<chrono::DateTime<chrono::Utc>>>(6).is_none());
            v["steps"] = Value::Array(
                steps
                    .iter()
                    .map(|s| json!({"seq": s.get::<_, i32>(0), "kind": s.get::<_, String>(1), "content": s.get::<_, String>(2), "update": s.get::<_, Option<Value>>(3), "at": s.get::<_, chrono::DateTime<chrono::Utc>>(4).to_rfc3339()}))
                    .collect(),
            );
            Ok(Some(v))
        }
        _ => Ok(None),
    }
}

fn turn_json(r: &tokio_postgres::Row) -> Value {
    json!({"id": r.get::<_, i64>(0), "harness": r.get::<_, String>(1), "model": r.get::<_, String>(2), "from_msg_id": r.get::<_, i64>(3), "to_msg_id": r.get::<_, i64>(4),
           "started_at": r.get::<_, chrono::DateTime<chrono::Utc>>(5).to_rfc3339(), "ended_at": r.get::<_, Option<chrono::DateTime<chrono::Utc>>>(6).map(|t| t.to_rfc3339()),
           "stop_reason": r.get::<_, Option<String>>(7), "tokens_in": r.get::<_, Option<i64>>(8), "tokens_out": r.get::<_, Option<i64>>(9), "error": r.get::<_, Option<String>>(10)})
}

/// A client's server headers are its secrets: values are never read back (review AA3).
pub fn redact_servers(v: Option<Value>) -> Option<Value> {
    v.map(|v| match v {
        Value::Array(a) => Value::Array(
            a.into_iter()
                .map(|mut s| {
                    if let Some(h) = s.get_mut("headers").and_then(Value::as_object_mut) {
                        for val in h.values_mut() {
                            *val = json!("***");
                        }
                    }
                    s
                })
                .collect(),
        ),
        other => other,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_sees_send_only_and_a_client_sees_three() {
        let a = tools_for(&Principal::Agent { tenant: "t".into(), agent: "x".into() });
        assert_eq!(a.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(), ["send"]);
        assert!(a[0]["inputSchema"]["properties"].get("from").is_none());
        let c = tools_for(&Principal::Client { tenant: "t".into(), name: "c".into() });
        assert_eq!(c.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(), ["send", "receive", "credential", "agent"]);
        assert_eq!(c[0]["inputSchema"]["required"], json!(["from", "to", "body"]));
    }

    #[test]
    fn servers_are_checked_for_shape_and_private_hosts() {
        let ok = json!([{"name": "app", "url": "https://93.184.216.34/mcp", "headers": {"Authorization": "Bearer x"}}]);
        assert!(check_servers(&ok, false).is_ok());
        for bad in ["http://127.0.0.1:8471/mcp", "http://10.1.2.3/mcp", "http://192.168.1.1/mcp", "http://169.254.169.254/latest", "http://[::1]/mcp", "http://100.64.0.1/x"] {
            assert!(check_servers(&json!([{"name": "a", "url": bad}]), false).is_err(), "{bad}");
            assert!(check_servers(&json!([{"name": "a", "url": bad}]), true).is_ok(), "{bad} allowed");
        }
        assert!(check_servers(&json!([{"name": "wire", "url": "https://1.1.1.1/"}]), true).is_err());
        assert!(check_servers(&json!([{"url": "https://1.1.1.1/"}]), true).is_err());
        assert!(check_servers(&json!([{"name": "a", "url": "ftp://1.1.1.1/"}]), true).is_err());
        assert!(check_servers(&json!([{"name": "a", "url": "https://1.1.1.1/", "headers": {"k": 1}}]), true).is_err());
        assert!(check_servers(&json!({}), true).is_err());
    }

    #[test]
    fn url_host_handles_ports_userinfo_and_v6() {
        assert_eq!(url_host("https://a.example:8443/mcp?x=1").as_deref(), Some("a.example"));
        assert_eq!(url_host("http://u:p@h/").as_deref(), Some("h"));
        assert_eq!(url_host("http://[::1]:80/").as_deref(), Some("::1"));
        assert_eq!(url_host("h/"), None);
    }

    #[test]
    fn redaction_keeps_names_and_urls() {
        let v = redact_servers(Some(json!([{"name": "a", "url": "https://x/", "headers": {"Authorization": "Bearer s"}}, {"name": "b", "url": "https://y/"}]))).unwrap();
        assert_eq!(v[0]["headers"]["Authorization"], "***");
        assert_eq!(v[0]["url"], "https://x/");
        assert!(v[1].get("headers").is_none());
    }
}
