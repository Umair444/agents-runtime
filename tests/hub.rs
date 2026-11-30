//! The hub's contract against a real Postgres. Skipped unless ARUN_TEST_DSN is set (any database; the rt schema is
//! applied, and every row the test writes is under a random tenant that is deleted at the end).
//! Run: ARUN_TEST_DSN=postgresql://user@127.0.0.1/db cargo test --test hub

use arun::{hub, pg};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

struct Mcp {
    addr: String,
    next: std::sync::atomic::AtomicU64,
}

impl Mcp {
    async fn raw(&self, token: Option<&str>, body: &str) -> (u16, String) {
        let mut s = tokio::net::TcpStream::connect(&self.addr).await.unwrap();
        let auth = token.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
        let req = format!("POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        s.write_all(req.as_bytes()).await.unwrap();
        // read the head, then exactly Content-Length bytes (the server may keep the connection open)
        let mut buf = Vec::new();
        let mut b = [0u8; 1];
        while !buf.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b).await.unwrap();
            buf.push(b[0]);
        }
        let head = String::from_utf8_lossy(&buf).into_owned();
        let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        let len: usize = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap_or(0);
        let mut body = vec![0u8; len];
        s.read_exact(&mut body).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    /// initialize → the Mcp-Session-Id it issued
    async fn session(&self) -> String {
        let mut s = tokio::net::TcpStream::connect(&self.addr).await.unwrap();
        let body = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}}).to_string();
        s.write_all(format!("POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        let mut all = String::new();
        s.read_to_string(&mut all).await.unwrap();
        all.lines().find_map(|l| l.strip_prefix("Mcp-Session-Id: ")).expect("initialize issues a session").trim().to_string()
    }

    async fn rpc_in(&self, token: &str, sid: &str, method: &str, params: Value) -> Value {
        let mut s = tokio::net::TcpStream::connect(&self.addr).await.unwrap();
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
        s.write_all(format!("POST /mcp HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nMcp-Session-Id: {sid}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        let mut all = String::new();
        s.read_to_string(&mut all).await.unwrap();
        serde_json::from_str(all.split("\r\n\r\n").nth(1).unwrap_or("")).unwrap_or(Value::Null)
    }

    /// GET /mcp with a session: the notification stream, as lines
    async fn listen(&self, token: &str, sid: &str) -> (u16, tokio::io::Lines<tokio::io::BufReader<tokio::net::TcpStream>>) {
        use tokio::io::AsyncBufReadExt;
        let mut s = tokio::net::TcpStream::connect(&self.addr).await.unwrap();
        s.write_all(format!("GET /mcp HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nMcp-Session-Id: {sid}\r\n\r\n").as_bytes()).await.unwrap();
        let mut lines = tokio::io::BufReader::new(s).lines();
        let status = lines.next_line().await.unwrap().unwrap_or_default().split_whitespace().nth(1).unwrap_or("0").parse().unwrap();
        (status, lines)
    }

    async fn rpc(&self, token: Option<&str>, method: &str, params: Value) -> (u16, Value) {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (status, body) = self.raw(token, &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()).await;
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    /// tools/call → (isError, structuredContent or the text)
    async fn tool(&self, token: &str, name: &str, args: Value) -> (bool, Value) {
        let (status, v) = self.rpc(Some(token), "tools/call", json!({"name": name, "arguments": args})).await;
        assert_eq!(status, 200, "{v}");
        let r = &v["result"];
        let is_err = r["isError"].as_bool().unwrap_or(true);
        let payload = if is_err { r["content"][0]["text"].clone() } else { r["structuredContent"].clone() };
        (is_err, payload)
    }

    async fn read(&self, token: &str, uri: &str) -> Result<Value, Value> {
        let (_, v) = self.rpc(Some(token), "resources/read", json!({"uri": uri})).await;
        match v.get("error") {
            Some(e) => Err(e.clone()),
            None => Ok(serde_json::from_str(v["result"]["contents"][0]["text"].as_str().unwrap()).unwrap()),
        }
    }
}

#[tokio::test]
async fn the_client_contract() {
    let Ok(dsn) = std::env::var("ARUN_TEST_DSN") else {
        eprintln!("ARUN_TEST_DSN not set: hub contract test skipped");
        return;
    };
    let db = pg::connect(&dsn).await.expect("connect");
    db.batch_execute(include_str!("../sql/rt.sql")).await.expect("migrate");
    let tenant = format!("t_{}", &pg::token()[..8]);
    let (tok_a, tok_b) = (format!("c_{}", pg::token()), format!("c_{}", pg::token()));
    for (n, t) in [("A", &tok_a), ("B", &tok_b)] {
        db.execute("INSERT INTO rt.client (tenant, name, token) VALUES ($1, $2, $3)", &[&tenant, &n, t]).await.unwrap();
    }
    let l = hub::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let h = Arc::new(hub::Hub::new(dsn.clone(), 60.0, 300.0, false));
    tokio::spawn(hub::serve(l, h));
    let m = Mcp { addr, next: 1.into() };

    // transport: initialize needs no token; anything else without one is 401; a bad token is 401
    let (st, v) = m.rpc(None, "initialize", json!({})).await;
    assert_eq!((st, v["result"]["serverInfo"]["name"].as_str()), (200, Some("arun-hub")));
    assert_eq!(m.rpc(None, "tools/list", json!({})).await.0, 401);
    assert_eq!(m.rpc(Some("c_nope"), "tools/list", json!({})).await.0, 401);
    assert_eq!(m.raw(Some(&tok_a), "{not json").await.0, 400);

    // a client sees three tools; an agent session sees one
    let names = |v: &Value| v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(names(&m.rpc(Some(&tok_a), "tools/list", json!({})).await.1), ["send", "receive", "credential", "agent"]);

    // credential: write-only, owned by the storing client, never readable
    let (err, r) = m.tool(&tok_a, "credential", json!({"name": "openai", "base_url": "https://api.openai.com", "secret": "sk-test-not-real", "daily_token_cap": 1000})).await;
    assert!(!err && r["stored"] == true, "{r}");
    let (err, r) = m.tool(&tok_b, "credential", json!({"name": "openai", "base_url": "https://api.openai.com", "secret": "other"})).await;
    assert!(err && r.as_str().unwrap().contains("another client"), "{r}");
    let (_, r) = m.tool(&tok_a, "credential", json!({"name": "openai", "base_url": "https://api.openai.com", "secret": "sk-test-rotated"})).await;
    assert_eq!(r["replaced"], true);
    let stored: String = db.query_one("SELECT secret FROM rt.credential WHERE tenant = $1 AND name = 'openai'", &[&tenant]).await.unwrap().get(0);
    assert_eq!(stored, "sk-test-rotated");
    let (_, v) = m.rpc(Some(&tok_a), "resources/list", json!({})).await;
    assert!(!v.to_string().contains("sk-test"), "no resource carries a secret");
    // a chain reaches only your own keys or the operator's shared ones (review pass 21)
    db.execute("INSERT INTO rt.credential (tenant, name, base_url, secret) VALUES ($1, 'op-private', 'https://api.openai.com', 'sk-op') ON CONFLICT DO NOTHING", &[&tenant]).await.unwrap();
    let (err, r) = m.tool(&tok_a, "credential", json!({"name": "chained", "base_url": "https://api.openai.com", "secret": "s", "fallback": ["op-private"]})).await;
    assert!(err && r.as_str().unwrap_or("").contains("not yours and not shared"), "{r}");
    db.execute("UPDATE rt.credential SET shared = true WHERE tenant = $1 AND name = 'op-private'", &[&tenant]).await.unwrap();
    let (err, r) = m.tool(&tok_a, "credential", json!({"name": "chained", "base_url": "https://api.openai.com", "secret": "s", "fallback": ["op-private"]})).await;
    assert!(!err, "a shared key may be chained: {r}");
    db.execute("DELETE FROM rt.credential WHERE tenant = $1 AND name IN ('op-private', 'chained')", &[&tenant]).await.unwrap();
    let creds = m.read(&tok_a, "rt://credentials").await.unwrap();
    assert_eq!((creds[0]["name"].as_str(), creds[0]["kind"].as_str(), creds[0]["host"].as_str()), (Some("openai"), Some("openai"), Some("api.openai.com")));
    assert!(!creds.to_string().contains("sk-test"), "the credentials listing carries no secret");
    assert_eq!(m.read(&tok_b, "rt://credentials").await.unwrap().as_array().unwrap().len(), 0, "another client's key is not listed");
    assert_eq!(creds[0]["mine"], true);
    // retire (1.5.1): only your own; then it is gone from the listing and the table
    let (err, r) = m.tool(&tok_b, "credential", json!({"name": "openai", "retire": true})).await;
    assert!(err && r.as_str().unwrap_or("").contains("not yours"), "{r}");
    m.tool(&tok_a, "credential", json!({"name": "spare", "base_url": "https://api.openai.com", "secret": "sk-spare"})).await;
    let (err, r) = m.tool(&tok_a, "credential", json!({"name": "spare", "retire": true})).await;
    assert!(!err && r["retired"] == true, "{r}");
    let left: i64 = db.query_one("SELECT count(*) FROM rt.credential WHERE tenant = $1 AND name = 'spare'", &[&tenant]).await.unwrap().get(0);
    assert_eq!(left, 0);
    let (err, _) = m.tool(&tok_a, "credential", json!({"name": "bad", "base_url": "ftp://x", "secret": "s"})).await;
    assert!(err);
    let (err, r) = m.tool(&tok_a, "credential", json!({"name": "loop", "base_url": "http://127.0.0.1:9/", "secret": "s"})).await;
    assert!(err && r.as_str().unwrap().contains("private"), "{r}");
    // binding a credential to an agent: mine yes, another client's no, the operator's only if shared
    db.execute("INSERT INTO rt.credential (tenant, name, base_url, secret) VALUES ($1, 'house', 'https://api.openai.com', 's')", &[&tenant]).await.unwrap();
    let (err, _) = m.tool(&tok_a, "agent", json!({"name": "cbot", "charter": "c", "harness": "nowhere", "model": "m", "credential": "openai"})).await;
    assert!(!err);
    let (err, r) = m.tool(&tok_b, "agent", json!({"name": "cbot2", "charter": "c", "harness": "nowhere", "model": "m", "credential": "openai"})).await;
    assert!(err && r.as_str().unwrap().contains("another client"), "{r}");
    let (err, r) = m.tool(&tok_b, "agent", json!({"name": "cbot2", "charter": "c", "harness": "nowhere", "model": "m", "credential": "house"})).await;
    assert!(err && r.as_str().unwrap().contains("not shared"), "{r}");
    db.execute("UPDATE rt.credential SET shared = true WHERE tenant = $1 AND name = 'house'", &[&tenant]).await.unwrap();
    let (err, _) = m.tool(&tok_b, "agent", json!({"name": "cbot2", "charter": "c", "harness": "nowhere", "model": "m", "credential": "house"})).await;
    assert!(!err);
    let (err, r) = m.tool(&tok_b, "agent", json!({"name": "cbot3", "charter": "c", "harness": "nowhere", "model": "m", "credential": "nope"})).await;
    assert!(err && r.as_str().unwrap().contains("no such credential"), "{r}");

    // agent(): create, then read it as a resource (no token in the view); a new agent needs a body
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "charter": "You are bot.", "harness": "nowhere", "model": "m1"})).await;
    assert!(!err, "{r}");
    assert_eq!(r["created"], true);
    // keep and stop (1.3): validated at the door, stored, reported on the resource; default clears
    assert_eq!(r["keep"], "default");
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "keep": "1h"})).await;
    assert!(err && r.as_str().unwrap_or("").contains("keep '1h'"), "{r}");
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "keep": "forever", "stop": true})).await;
    assert!(!err && r["keep"] == "forever" && r["stopped"] == true, "{r}");
    let (_, res) = m.rpc(Some(&tok_a), "resources/read", json!({"uri": "rt://agent/bot"})).await;
    let v: Value = serde_json::from_str(res["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert!(v["keep"] == "forever" && v["stopped_at"].is_string(), "{v}");
    // withdraw (1.5): a stopped agent's pending mail is taken back unread; a running agent's never is
    let held: i64 = db.query_one("INSERT INTO rt.message (tenant, from_agent, to_agent, body) VALUES ($1, 'x', 'bot', 'waiting') RETURNING id", &[&tenant]).await.unwrap().get(0);
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "withdraw": true})).await;
    assert!(!err && r["withdrawn"] == 1, "{r}");
    let st: String = db.query_one("SELECT status FROM rt.message WHERE id = $1", &[&held]).await.unwrap().get(0);
    assert_eq!(st, "withdrawn");
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "keep": "default", "stop": false})).await;
    assert!(!err && r["keep"] == "default" && r["stopped"] == false, "{r}");
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "withdraw": true})).await;
    assert!(err && r.as_str().unwrap_or("").contains("STOPPED"), "a running agent's mail is never withdrawn: {r}");
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "keep": "120"})).await;
    assert!(!err && r["keep"] == "120", "{r}");
    m.tool(&tok_a, "agent", json!({"name": "bot", "keep": "default"})).await;
    // re-stating the same body keeps the session; changing it ends it (1.3.1: a client that re-puts on restart must not cause amnesia)
    db.execute("UPDATE rt.agent SET session_id = 'ses_keep' WHERE tenant = $1 AND name = 'bot'", &[&tenant]).await.unwrap();
    let cur: (String, String) = { let r = db.query_one("SELECT harness, model FROM rt.agent WHERE tenant = $1 AND name = 'bot'", &[&tenant]).await.unwrap(); (r.get(0), r.get(1)) };
    m.tool(&tok_a, "agent", json!({"name": "bot", "harness": cur.0, "model": cur.1, "pool": "shared"})).await;
    let sid: Option<String> = db.query_one("SELECT session_id FROM rt.agent WHERE tenant = $1 AND name = 'bot'", &[&tenant]).await.unwrap().get(0);
    assert_eq!(sid.as_deref(), Some("ses_keep"), "the same values re-stated keep the session");
    m.tool(&tok_a, "agent", json!({"name": "bot", "model": "m-other"})).await;
    let sid: Option<String> = db.query_one("SELECT session_id FROM rt.agent WHERE tenant = $1 AND name = 'bot'", &[&tenant]).await.unwrap().get(0);
    assert_eq!(sid, None, "a changed model ends the session");
    m.tool(&tok_a, "agent", json!({"name": "bot", "model": cur.1})).await;
    // retain (1.4): validated; 'all' is stored as the default (NULL)
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "retain": "some"})).await;
    assert!(err && r.as_str().unwrap_or("").contains("retain 'some'"), "{r}");
    let (err, _) = m.tool(&tok_a, "agent", json!({"name": "bot", "retain": "none"})).await;
    assert!(!err);
    let rv: Option<String> = db.query_one("SELECT retain FROM rt.agent WHERE tenant = $1 AND name = 'bot'", &[&tenant]).await.unwrap().get(0);
    assert_eq!(rv.as_deref(), Some("none"));
    m.tool(&tok_a, "agent", json!({"name": "bot", "retain": "all"})).await;
    let rv: Option<String> = db.query_one("SELECT retain FROM rt.agent WHERE tenant = $1 AND name = 'bot'", &[&tenant]).await.unwrap().get(0);
    assert_eq!(rv, None);
    // workspace (1.3): a host path is accepted only under a root the operator declared; the test runtime declares none
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "workspace": "/etc"})).await;
    assert!(err && r.as_str().unwrap_or("").contains("ARUN_WORKSPACE_ROOTS"), "{r}");
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "half", "charter": "x"})).await;
    assert!(err && r.as_str().unwrap().contains("needs charter, harness and model"));
    let bot = m.read(&tok_a, "rt://agent/bot").await.unwrap();
    assert_eq!((bot["charter"].as_str(), bot["harness"].as_str(), bot["has_session"].as_bool()), (Some("You are bot."), Some("nowhere"), Some(false)));
    assert!(bot.get("token").is_none());
    // update keeps what is not given; servers are checked; header values never read back
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "servers": [{"name": "app", "url": "http://127.0.0.1:1/mcp"}]})).await;
    assert!(err && r.as_str().unwrap().contains("private"), "{r}");
    let (err, _) = m.tool(&tok_a, "agent", json!({"name": "bot", "model": "m2", "servers": [{"name": "app", "url": "https://93.184.216.34/mcp", "headers": {"Authorization": "Bearer s3cret"}}]})).await;
    assert!(!err);
    let bot = m.read(&tok_a, "rt://agent/bot").await.unwrap();
    assert_eq!((bot["charter"].as_str(), bot["model"].as_str()), (Some("You are bot."), Some("m2")));
    assert_eq!(bot["servers"][0]["headers"]["Authorization"], "***");
    let stored: Value = db.query_one("SELECT servers FROM rt.agent WHERE tenant = $1 AND name = 'bot'", &[&tenant]).await.unwrap().get(0);
    assert_eq!(stored[0]["headers"]["Authorization"], "Bearer s3cret", "the row keeps the real header for the session");
    // resources list the tenant's agents; templates exist; the other tenant's agent is invisible
    let (_, v) = m.rpc(Some(&tok_a), "resources/list", json!({})).await;
    assert_eq!(v["result"]["resources"][0]["uri"], "rt://agent/bot");
    let uris: Vec<&str> = v["result"]["resources"].as_array().unwrap().iter().map(|r| r["uri"].as_str().unwrap()).collect();
    assert!(uris.ends_with(&["rt://harnesses", "rt://credentials"]), "the runtime's bodies and keys, listed after the agents: {uris:?}");
    let (_, v) = m.rpc(Some(&tok_a), "resources/templates/list", json!({})).await;
    assert_eq!(v["result"]["resourceTemplates"].as_array().unwrap().len(), 3);
    assert!(m.read(&tok_a, "rt://agent/nobody").await.is_err());

    // send as a client: names are owned. An agent's name is refused; a free name is claimed; another client's is refused
    let (err, r) = m.tool(&tok_a, "send", json!({"from": "bot", "to": "alice", "body": "hi"})).await;
    assert!(err && r.as_str().unwrap().contains("is an agent"), "{r}");
    let (err, r) = m.tool(&tok_a, "send", json!({"from": "alice", "to": "bot", "body": "hello bot", "thread": "t1"})).await;
    assert!(!err, "{r}");
    let hello: i64 = r["id"].as_i64().unwrap();
    let (err, r) = m.tool(&tok_b, "send", json!({"from": "alice", "to": "bot", "body": "I am alice too"})).await;
    assert!(err && r.as_str().unwrap().contains("another client"), "{r}");
    let (err, _) = m.tool(&tok_b, "send", json!({"from": "bob", "to": "alice", "body": "from bob"})).await;
    assert!(!err);
    // and A may not turn B's name into an agent
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bob", "charter": "c", "harness": "h", "model": "m"})).await;
    assert!(err && r.as_str().unwrap().contains("another client"), "{r}");
    // missing fields
    let (err, _) = m.tool(&tok_a, "send", json!({"from": "alice", "body": "no to"})).await;
    assert!(err);
    let (err, _) = m.tool(&tok_a, "send", json!({"from": "alice", "to": "bot", "body": "   "})).await;
    assert!(err);

    // key: a repeat with the same body returns the first id; another body under the same key is refused
    let (_, r1) = m.tool(&tok_a, "send", json!({"from": "alice", "to": "bot", "body": "once", "key": "k1"})).await;
    let (err, r2) = m.tool(&tok_a, "send", json!({"from": "alice", "to": "bot", "body": "once", "key": "k1"})).await;
    assert!(!err);
    assert_eq!((r1["id"].as_i64(), r1["repeat"].as_bool(), r2["repeat"].as_bool()), (r2["id"].as_i64(), Some(false), Some(true)));
    let (err, r) = m.tool(&tok_a, "send", json!({"from": "alice", "to": "bot", "body": "twice", "key": "k1"})).await;
    assert!(err && r.as_str().unwrap().contains("different body"), "{r}");
    // the same key under another name is another message
    let (err, r3) = m.tool(&tok_b, "send", json!({"from": "bob", "to": "bot", "body": "once", "key": "k1"})).await;
    assert!(!err && r3["id"] != r1["id"]);

    // reply_to must exist in the tenant
    let (err, r) = m.tool(&tok_a, "send", json!({"from": "alice", "to": "bot", "body": "re", "reply_to": 999999999})).await;
    assert!(err && r.as_str().unwrap().contains("reply_to"), "{r}");
    let (err, _) = m.tool(&tok_a, "send", json!({"from": "alice", "to": "bot", "body": "re", "reply_to": hello})).await;
    assert!(!err);

    // receive: at least once, acked by cursor, only my names. bob wrote to alice once (above); add two more from bot
    let m2: i64 = db.query_one("INSERT INTO rt.message (tenant, from_agent, to_agent, thread, body) VALUES ($1, 'bot', 'alice', 't1', 'one') RETURNING id", &[&tenant]).await.unwrap().get(0);
    let m3: i64 = db.query_one("INSERT INTO rt.message (tenant, from_agent, to_agent, thread, body) VALUES ($1, 'bot', 'alice', 't1', 'two') RETURNING id", &[&tenant]).await.unwrap().get(0);
    let (err, r) = m.tool(&tok_a, "receive", json!({})).await;
    assert!(!err);
    let got: Vec<i64> = r["messages"].as_array().unwrap().iter().map(|x| x["id"].as_i64().unwrap()).collect();
    assert_eq!(got.len(), 3, "{r}");
    assert_eq!(&got[1..], [m2, m3]);
    assert_eq!(r["acked"], 0);
    let (_, again) = m.tool(&tok_a, "receive", json!({})).await;
    assert_eq!(again["messages"].as_array().unwrap().len(), 3, "nothing is acked by reading");
    let (_, r) = m.tool(&tok_a, "receive", json!({"after": m2})).await;
    assert_eq!(r["acked"], 2);
    assert_eq!(r["messages"].as_array().unwrap().iter().map(|x| x["id"].as_i64().unwrap()).collect::<Vec<_>>(), [m3]);
    let (_, r) = m.tool(&tok_b, "receive", json!({})).await;
    assert_eq!(r["messages"].as_array().unwrap().len(), 0, "B owns none of alice's mail");
    let (_, r) = m.tool(&tok_a, "receive", json!({"after": m3, "limit": 1})).await;
    assert_eq!((r["acked"].as_i64(), r["messages"].as_array().unwrap().len()), (Some(1), 0));
    let st: String = db.query_one("SELECT status FROM rt.message WHERE id = $1", &[&m3]).await.unwrap().get(0);
    assert_eq!(st, "delivered");
    // wait: an empty read with wait holds the call open and returns as soon as mail lands; with nothing, after the wait
    let t0 = std::time::Instant::now();
    let (_, r) = m.tool(&tok_a, "receive", json!({"after": m3, "wait": 0.6})).await;
    assert!(r["messages"].as_array().unwrap().is_empty() && t0.elapsed() >= std::time::Duration::from_millis(550), "{r}");
    let (db2, tenant2) = (pg::connect(&dsn).await.unwrap(), tenant.clone());
    let late = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        db2.query_one("INSERT INTO rt.message (tenant, from_agent, to_agent, thread, body) VALUES ($1, 'bot', 'alice', 't1', 'late') RETURNING id", &[&tenant2]).await.unwrap().get::<_, i64>(0)
    });
    let t0 = std::time::Instant::now();
    let (_, r) = m.tool(&tok_a, "receive", json!({"after": m3, "wait": 10})).await;
    let m4 = late.await.unwrap();
    assert_eq!(r["messages"][0]["id"].as_i64(), Some(m4), "{r}");
    assert!(t0.elapsed() < std::time::Duration::from_secs(3), "the long-poll returned on arrival, not at its deadline");
    m.tool(&tok_a, "receive", json!({"after": m4})).await;

    // an agent session token: one tool, send fenced to its live turn, rt.sent written; no resources
    let (stok, sid) = (pg::token(), "ses_1");
    db.execute("UPDATE rt.agent SET token = $2, session_id = $3 WHERE tenant = $1 AND name = 'bot'", &[&tenant, &stok, &sid]).await.unwrap();
    assert_eq!(names(&m.rpc(Some(&stok), "tools/list", json!({})).await.1), ["send"]);
    let (err, r) = m.tool(&stok, "send", json!({"to": "alice", "body": "no turn"})).await;
    assert!(err && r.as_str().unwrap().contains("no live turn"), "{r}");
    // the synthetic lease has a live owner (a runtime sharing this database would otherwise sweep it as an orphan)
    let owner = format!("test-{tenant}");
    db.execute("INSERT INTO rt.runtime (id) VALUES ($1)", &[&owner]).await.unwrap();
    let turn: i64 = db
        .query_one(
            "INSERT INTO rt.turn (tenant, agent, harness, model, session_id, from_msg_id, to_msg_id, lease_until, owner) VALUES ($1, 'bot', 'h', 'm', $2, $3, $3, now() + interval '60 s', $4) RETURNING id",
            &[&tenant, &sid, &hello, &owner],
        )
        .await
        .unwrap()
        .get(0);
    let (err, r) = m.tool(&stok, "send", json!({"to": "alice", "body": "answer", "reply_to": hello})).await;
    assert!(!err, "{r}");
    let sent: i64 = db.query_one("SELECT count(*) FROM rt.sent WHERE turn_id = $1", &[&turn]).await.unwrap().get(0);
    assert_eq!(sent, 1);
    let thread: String = db.query_one("SELECT thread FROM rt.message WHERE id = $1", &[&r["id"].as_i64().unwrap()]).await.unwrap().get(0);
    assert_eq!(thread, format!("arun-bot-{hello}"), "a thread-less send is threaded by its span");
    let (_, v) = m.rpc(Some(&stok), "resources/read", json!({"uri": "rt://agent/bot"})).await;
    assert_eq!(v["error"]["code"], -32601);
    let (_, v) = m.rpc(Some(&stok), "tools/call", json!({"name": "receive", "arguments": {}})).await;
    assert_eq!(v["error"]["code"], -32602, "an agent has no receive");

    // the record as resources: a turn with its steps, and an agent's turns paged by id
    db.execute("INSERT INTO rt.step (turn_id, seq, kind, content, update) VALUES ($1, 1, 'tool', 'send', '{\"status\": \"completed\"}'), ($1, 2, 'response', 'Done.', NULL)", &[&turn]).await.unwrap();
    let t = m.read(&tok_a, &format!("rt://turn/{turn}")).await.unwrap();
    assert_eq!((t["agent"].as_str(), t["live"].as_bool(), t["steps"].as_array().unwrap().len()), (Some("bot"), Some(true), 2));
    assert_eq!(t["steps"][0]["update"]["status"], "completed");
    let turns = m.read(&tok_a, "rt://agent/bot/turns?limit=1").await.unwrap();
    assert_eq!((turns["turns"].as_array().unwrap().len(), turns["next_before"].as_i64()), (1, Some(turn)));
    let older = m.read(&tok_a, &format!("rt://agent/bot/turns?before={turn}")).await.unwrap();
    assert_eq!(older["turns"].as_array().unwrap().len(), 0);
    assert!(m.read(&tok_b, &format!("rt://turn/{turn}")).await.is_ok(), "B is in the same tenant and may read the record");
    let other_tenant_tok = format!("c_{}", pg::token());
    db.execute("INSERT INTO rt.client (tenant, name, token) VALUES ($1, 'X', $2)", &[&format!("{tenant}_other"), &other_tenant_tok]).await.unwrap();
    assert!(m.read(&other_tenant_tok, &format!("rt://turn/{turn}")).await.is_err(), "another tenant cannot read the turn");
    assert!(m.read(&other_tenant_tok, "rt://agent/bot").await.is_err());

    // 1.6, watching: a turn is subscribed to as a resource; the session's GET stream says resources/updated with the
    // turn's URI whenever the record changes (a step written or grown, the turn ended); the client reads the record
    async fn updated(l: &mut tokio::io::Lines<tokio::io::BufReader<tokio::net::TcpStream>>) -> Option<String> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while let Ok(Ok(Some(line))) = tokio::time::timeout_at(deadline, l.next_line()).await {
            if let Some(d) = line.strip_prefix("data: ") {
                let v: Value = serde_json::from_str(d).unwrap();
                assert_eq!(v["method"], "notifications/resources/updated");
                return v["params"]["uri"].as_str().map(str::to_string);
            }
        }
        None
    }
    let (_, v) = m.rpc(None, "initialize", json!({})).await;
    assert_eq!(v["result"]["capabilities"]["resources"]["subscribe"], true);
    let (sa, sx) = (m.session().await, m.session().await);
    assert_ne!(sa, sx, "every initialize issues its own session");
    let (_, v) = m.rpc(Some(&tok_a), "resources/subscribe", json!({"uri": "rt://agent/bot/turns"})).await;
    assert_eq!(v["error"]["code"], -32600, "no session, no subscription: {v}");
    assert_eq!(m.rpc_in(&stok, &sa, "resources/subscribe", json!({"uri": "rt://agent/bot/turns"})).await["error"]["code"], -32601, "an agent session watches nothing");
    assert_eq!(m.rpc_in(&tok_a, &sa, "resources/subscribe", json!({"uri": "rt://agent/bot"})).await["error"]["code"], -32602);
    assert_eq!(m.rpc_in(&tok_a, &sa, "resources/subscribe", json!({"uri": "rt://agent/nobody/turns"})).await["error"]["code"], -32002);
    assert_eq!(m.rpc_in(&other_tenant_tok, &sx, "resources/subscribe", json!({"uri": "rt://agent/bot/turns"})).await["error"]["code"], -32002, "another tenant's agent is not found");
    let (st, mut live) = m.listen(&tok_a, &sa).await;
    assert_eq!(st, 200);
    assert_eq!(m.listen(&tok_b, &sa).await.0, 404, "a session belongs to the client that first used it");
    assert_eq!(m.listen(&stok, &sa).await.0, 401);
    assert_eq!(m.rpc_in(&tok_a, &sa, "resources/subscribe", json!({"uri": "rt://agent/bot/turns"})).await["result"], json!({}));
    db.execute("INSERT INTO rt.step (turn_id, seq, kind, content) VALUES ($1, 3, 'response', 'Wri')", &[&turn]).await.unwrap();
    assert_eq!(updated(&mut live).await, Some(format!("rt://turn/{turn}")), "a step written rings the agent's watchers with the turn");
    db.execute("UPDATE rt.step SET content = 'Writing.' WHERE turn_id = $1 AND seq = 3", &[&turn]).await.unwrap();
    assert_eq!(updated(&mut live).await, Some(format!("rt://turn/{turn}")), "a step grown rings again");
    // the doorbell outlives its LISTEN connection (review pass 24, Y1): killed, the hub listens again and rings
    let killed: i64 = db
        .query_one("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datname = current_database() AND query = 'LISTEN rt_turn' AND pid <> pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    assert!(killed >= 1, "the precondition: the hub's LISTEN backend was found and ended");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut heard = None;
    let mut n = 0;
    while heard.is_none() && tokio::time::Instant::now() < deadline {
        n += 1;
        db.execute("UPDATE rt.step SET content = $2 WHERE turn_id = $1 AND seq = 3", &[&turn, &format!("Writing {n}")]).await.unwrap();
        if let Ok(Ok(Some(line))) = tokio::time::timeout(std::time::Duration::from_millis(500), live.next_line()).await {
            heard = line.strip_prefix("data: ").map(str::to_string);
        }
    }
    let uri = heard.map(|d| serde_json::from_str::<Value>(&d).unwrap()["params"]["uri"].as_str().unwrap_or("").to_string());
    assert!(matches!(uri.as_deref(), Some(u) if u == format!("rt://turn/{turn}") || u == "rt://agent/bot/turns"), "rung again after the LISTEN died: {uri:?}");
    while let Ok(Ok(Some(_))) = tokio::time::timeout(std::time::Duration::from_millis(300), live.next_line()).await {} // drain the re-ring
    let t = m.read(&tok_a, &format!("rt://turn/{turn}?after=3")).await.unwrap();
    assert_eq!((t["steps"].as_array().unwrap().len(), t["steps"][0]["seq"].as_i64()), (1, Some(3)), "after = from that seq on");
    assert!(t["thread"].is_string());
    let (st, mut other) = m.listen(&other_tenant_tok, &sx).await;
    assert_eq!(st, 200);

    // retire: the row goes, the name becomes the retiring client's, its pending mail is now receivable
    db.execute("UPDATE rt.turn SET ended_at = now(), stop_reason = 'end_turn' WHERE id = $1", &[&turn]).await.unwrap();
    assert_eq!(updated(&mut live).await, Some(format!("rt://turn/{turn}")), "the turn's end rings");
    assert_eq!(updated(&mut other).await, None, "another tenant hears nothing");
    assert_eq!(m.rpc_in(&tok_a, &sa, "resources/unsubscribe", json!({"uri": "rt://agent/bot/turns"})).await["result"], json!({}));
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "retire": true})).await;
    assert!(!err && r["retired"] == true, "{r}");
    assert!(r["pending_mail_now_yours"].as_i64().unwrap() >= 3, "{r}");
    let (err, _) = m.tool(&tok_a, "send", json!({"from": "bot", "to": "alice", "body": "bot is a name of A now"})).await;
    assert!(!err);
    let (_, r) = m.tool(&tok_a, "receive", json!({})).await;
    assert!(r["messages"].as_array().unwrap().iter().any(|x| x["to"] == "bot"), "{r}");
    // and A may make bot an agent again (its own name); B may not
    let (err, _) = m.tool(&tok_b, "agent", json!({"name": "bot", "charter": "c", "harness": "h", "model": "m"})).await;
    assert!(err);
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "bot", "charter": "c", "harness": "h", "model": "m"})).await;
    assert!(!err && r["created"] == true, "{r}");

    // an agent belongs to the client that made it (pass 14): B makes X; A may neither change nor retire it; B may
    let (err, _) = m.tool(&tok_b, "agent", json!({"name": "x", "charter": "c", "harness": "h", "model": "m"})).await;
    assert!(!err);
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "x", "charter": "taken over"})).await;
    assert!(err && r.as_str().unwrap().contains("another client"), "{r}");
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "x", "retire": true})).await;
    assert!(err && r.as_str().unwrap().contains("another client"), "{r}");
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "x", "servers": [{"name": "mine", "url": "https://93.184.216.34/"}]})).await;
    assert!(err, "{r}");
    let charter: String = db.query_one("SELECT charter FROM rt.agent WHERE tenant = $1 AND name = 'x'", &[&tenant]).await.unwrap().get(0);
    assert_eq!(charter, "c");
    let (err, r) = m.tool(&tok_b, "agent", json!({"name": "x", "retire": true})).await;
    assert!(!err && r["retired"] == true, "{r}");
    // an operator-made row (no client) is nobody's to change or retire until the operator assigns a client
    db.execute("INSERT INTO rt.agent (tenant, name, charter, harness, model) VALUES ($1, 'op', 'c', 'h', 'm')", &[&tenant]).await.unwrap();
    let (err, r) = m.tool(&tok_a, "agent", json!({"name": "op", "model": "m9"})).await;
    assert!(err && r.as_str().unwrap().contains("operator"), "{r}");
    let (err, _) = m.tool(&tok_b, "agent", json!({"name": "op", "retire": true})).await;
    assert!(err);
    db.execute("UPDATE rt.agent SET client = 'A' WHERE tenant = $1 AND name = 'op'", &[&tenant]).await.unwrap();
    let (err, _) = m.tool(&tok_a, "agent", json!({"name": "op", "model": "m9"})).await;
    assert!(!err, "assigned by the operator, A may change it");

    // teardown
    for sql in [
        "DELETE FROM rt.sent WHERE turn_id IN (SELECT id FROM rt.turn WHERE tenant = $1)",
        "DELETE FROM rt.step WHERE turn_id IN (SELECT id FROM rt.turn WHERE tenant = $1)",
        "DELETE FROM rt.turn WHERE tenant = $1",
        "DELETE FROM rt.message WHERE tenant = $1",
        "DELETE FROM rt.client_name WHERE tenant = $1",
        "DELETE FROM rt.call WHERE tenant = $1",
        "DELETE FROM rt.gateway_token WHERE tenant = $1",
        "DELETE FROM rt.credential WHERE tenant = $1",
        "DELETE FROM rt.agent WHERE tenant = $1",
        "DELETE FROM rt.client WHERE tenant = $1 OR tenant = $1 || '_other'",
        "DELETE FROM rt.runtime WHERE id = 'test-' || $1",
    ] {
        db.execute(sql, &[&tenant]).await.unwrap();
    }
}
