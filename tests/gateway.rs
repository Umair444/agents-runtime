//! The gateway against a FAKE upstream: metering, attribution, the per-turn cap and the daily cap, with zero spend.
//! Skipped unless ARUN_TEST_DSN is set. Run: ARUN_TEST_DSN=… cargo test --test gateway

use arun::{gateway, pg};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// A provider that answers every chat completion with 11 prompt and 4 completion tokens (streamed if asked), and
/// records the Authorization header it saw.
async fn fake_upstream(seen: Arc<std::sync::Mutex<Vec<String>>>) -> String {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (s, _) = l.accept().await.unwrap();
            let seen = seen.clone();
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut r = BufReader::new(r);
                let mut line = String::new();
                r.read_line(&mut line).await.unwrap();
                let (mut len, mut auth) = (0usize, String::new());
                loop {
                    let mut h = String::new();
                    r.read_line(&mut h).await.unwrap();
                    let h = h.trim_end();
                    if h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        match k.to_ascii_lowercase().as_str() {
                            "content-length" => len = v.trim().parse().unwrap(),
                            "authorization" => auth = v.trim().to_string(),
                            _ => {}
                        }
                    }
                }
                let mut body = vec![0u8; len];
                r.read_exact(&mut body).await.unwrap();
                let req_model = serde_json::from_slice::<Value>(&body).ok().and_then(|v| v.get("model").and_then(Value::as_str).map(str::to_string)).unwrap_or_default();
                seen.lock().unwrap().push(format!("{auth} model={req_model}"));
                let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                if line.contains("/v1/embeddings") {
                    let b = json!({"data": [{"embedding": [0.1, 0.2, 0.3]}], "model": req["model"], "usage": {"prompt_tokens": 8, "total_tokens": 8}}).to_string();
                    w.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}", b.len()).as_bytes()).await.unwrap();
                    return;
                }
                if req.get("stream").and_then(Value::as_bool) == Some(true) {
                    let include = req.pointer("/stream_options/include_usage").and_then(Value::as_bool) == Some(true);
                    let mut sse = String::from("data: {\"choices\":[{\"delta\":{\"content\":\"Ear\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"th\"}}]}\n\n");
                    if include {
                        sse.push_str("data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":4}}\n\n");
                    }
                    sse.push_str("data: [DONE]\n\n");
                    w.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{sse}", sse.len()).as_bytes()).await.unwrap();
                } else {
                    let b = json!({"id": "x", "choices": [{"message": {"role": "assistant", "content": "Earth"}}], "usage": {"prompt_tokens": 11, "completion_tokens": 4}}).to_string();
                    w.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{b}", b.len()).as_bytes()).await.unwrap();
                }
            });
        }
    });
    addr
}

async fn call(gw: &str, token: &str, body: &Value) -> (u16, String) {
    call_path(gw, token, "/v1/chat/completions", body).await
}

async fn call_path(gw: &str, token: &str, path: &str, body: &Value) -> (u16, String) {
    let mut s = tokio::net::TcpStream::connect(gw).await.unwrap();
    let b = body.to_string();
    s.write_all(format!("POST {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len()).as_bytes()).await.unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.unwrap();
    let text = String::from_utf8_lossy(&out).into_owned();
    let status: u16 = text.split_whitespace().nth(1).unwrap().parse().unwrap();
    (status, text.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default())
}

#[tokio::test]
async fn metering_attribution_and_caps() {
    let Ok(dsn) = std::env::var("ARUN_TEST_DSN") else {
        eprintln!("ARUN_TEST_DSN not set: gateway test skipped");
        return;
    };
    let db = pg::connect(&dsn).await.unwrap();
    db.batch_execute(include_str!("../sql/rt.sql")).await.unwrap();
    let tenant = format!("g_{}", &pg::token()[..8]);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let upstream = fake_upstream(seen.clone()).await;
    db.execute("INSERT INTO rt.credential (tenant, name, base_url, secret, daily_token_cap) VALUES ($1, 'key1', $2, 'sk-real-secret', 40)", &[&tenant, &upstream]).await.unwrap();
    db.execute("INSERT INTO rt.agent (tenant, name, charter, harness, model, credential, turn_token_cap) VALUES ($1, 'bot', 'c', 'h', 'm', 'key1', 20)", &[&tenant]).await.unwrap();
    let token = format!("g_{}", pg::token());
    db.execute("INSERT INTO rt.gateway_token (token, tenant, pool, harness, model, credential, pgid) VALUES ($1, $2, 'shared', 'h', 'm', 'key1', 4242)", &[&token, &tenant]).await.unwrap();
    let l = gateway::bind("127.0.0.1:0").await.unwrap();
    let gw = l.local_addr().unwrap().to_string();
    tokio::spawn(gateway::serve(l, Arc::new(gateway::Gateway::new(dsn.clone()))));
    let chat = json!({"model": "m", "messages": [{"role": "user", "content": "planet?"}]});

    // no token / wrong token
    assert_eq!(call(&gw, "nope", &chat).await.0, 401);
    assert_eq!(call(&gw, "g_unknown", &chat).await.0, 401);

    // only allowlisted paths, and the host can never move
    assert_eq!(call_path(&gw, &token, "/v1/files", &chat).await.0, 404);
    assert_eq!(call_path(&gw, &token, "@evil.com/v1/chat/completions", &chat).await.0, 404);
    assert_eq!(call_path(&gw, &token, "/v1/chat/completions/../../files", &chat).await.0, 404);
    // embeddings: real usage (no completion field), never an estimate
    let (st, _) = call_path(&gw, &token, "/v1/embeddings", &json!({"model": "m", "input": "x"})).await;
    assert_eq!(st, 200);
    let r = db.query_one("SELECT tokens_in, tokens_out, estimated FROM rt.call WHERE tenant = $1 ORDER BY id DESC LIMIT 1", &[&tenant]).await.unwrap();
    assert_eq!((r.get::<_, Option<i64>>(0), r.get::<_, Option<i64>>(1), r.get::<_, bool>(2)), (Some(8), Some(0), false));
    // no live turn: the call passes, is metered against the process, attributed to no turn; the model is forced to the token's
    let (st, body) = call(&gw, &token, &json!({"model": "someone-elses-model", "messages": []})).await;
    assert_eq!(st, 200);
    assert!(body.contains("Earth"));
    assert_eq!(seen.lock().unwrap().last().map(String::as_str), Some("Bearer sk-real-secret model=m"), "the real key reaches the provider, the token does not; the model is the token's");
    let r = db.query_one("SELECT turn_id, shared, tokens_in, tokens_out, status FROM rt.call WHERE tenant = $1 ORDER BY id DESC LIMIT 1", &[&tenant]).await.unwrap();
    assert_eq!((r.get::<_, Option<i64>>(0), r.get::<_, bool>(1), r.get::<_, Option<i64>>(2), r.get::<_, Option<i64>>(3), r.get::<_, i32>(4)), (None, false, Some(11), Some(4), 200));

    // one live turn in that process: attributed, spent accumulates, streaming usage is read from the injected final chunk
    // the synthetic leases have a live owner (a runtime sharing this database would otherwise sweep them as orphans)
    let owner = format!("test-{tenant}");
    db.execute("INSERT INTO rt.runtime (id) VALUES ($1)", &[&owner]).await.unwrap();
    let turn: i64 = db
        .query_one("INSERT INTO rt.turn (tenant, agent, harness, model, from_msg_id, to_msg_id, lease_until, owner, harness_pgid) VALUES ($1, 'bot', 'h', 'm', 1, 1, now() + interval '60 s', $2, 4242) RETURNING id", &[&tenant, &owner])
        .await
        .unwrap()
        .get(0);
    let stream = json!({"model": "m", "stream": true, "messages": []});
    let (st, body) = call(&gw, &token, &stream).await;
    assert_eq!(st, 200);
    assert!(body.contains("Ear") && body.contains("[DONE]"), "{body}");
    let (tid, ti, to): (Option<i64>, Option<i64>, Option<i64>) = {
        let r = db.query_one("SELECT turn_id, tokens_in, tokens_out FROM rt.call WHERE tenant = $1 ORDER BY id DESC LIMIT 1", &[&tenant]).await.unwrap();
        (r.get(0), r.get(1), r.get(2))
    };
    assert_eq!((tid, ti, to), (Some(turn), Some(11), Some(4)));
    let pg: Option<i32> = db.query_one("SELECT pgid FROM rt.call WHERE tenant = $1 ORDER BY id DESC LIMIT 1", &[&tenant]).await.unwrap().get(0);
    assert_eq!(pg, Some(4242), "every call carries the calling process, which is what credits shared calls to a turn of the same process only");
    let spent: i64 = db.query_one("SELECT spent FROM rt.turn WHERE id = $1", &[&turn]).await.unwrap().get(0);
    assert_eq!(spent, 15);
    // the turn cap is 20: the second call passes (15 < 20) and brings spent to 30; the third is refused with 402 and recorded
    assert_eq!(call(&gw, &token, &chat).await.0, 200);
    let (st, body) = call(&gw, &token, &chat).await;
    assert_eq!(st, 402, "{body}");
    assert!(body.contains("turn token cap"));
    let refused: i64 = db.query_one("SELECT count(*) FROM rt.call WHERE turn_id = $1 AND status = 402 AND note = 'turn_cap'", &[&turn]).await.unwrap().get(0);
    assert_eq!(refused, 1);
    let spent: i64 = db.query_one("SELECT spent FROM rt.turn WHERE id = $1", &[&turn]).await.unwrap().get(0);
    assert_eq!(spent, 30, "a refused call adds nothing");

    // two live turns in one process: the call passes (the daily cap, 40, is not yet reached: 15+15+15 = 45 > 40 → refused!)
    db.execute("UPDATE rt.turn SET ended_at = now(), stop_reason = 'end_turn' WHERE id = $1", &[&turn]).await.unwrap();
    let used: i64 = db.query_one("SELECT coalesce(sum(coalesce(tokens_in,0)+coalesce(tokens_out,0)),0)::bigint FROM rt.call WHERE tenant = $1", &[&tenant]).await.unwrap().get(0);
    assert_eq!(used, 53, "8 embeddings + 3 × 15");
    let (st, body) = call(&gw, &token, &chat).await;
    assert_eq!(st, 402, "{body}");
    assert!(body.contains("daily token cap"));
    let note: String = db.query_one("SELECT note FROM rt.call WHERE tenant = $1 ORDER BY id DESC LIMIT 1", &[&tenant]).await.unwrap().get(0);
    assert_eq!(note, "daily_cap");
    // raise the daily cap; two live turns → shared attribution, no turn_id
    db.execute("UPDATE rt.credential SET daily_token_cap = NULL WHERE tenant = $1", &[&tenant]).await.unwrap();
    for a in ["bot", "bot2"] {
        db.execute("INSERT INTO rt.agent (tenant, name, charter, harness, model, credential) VALUES ($1, $2, 'c', 'h', 'm', 'key1') ON CONFLICT DO NOTHING", &[&tenant, &a]).await.unwrap();
        db.execute("INSERT INTO rt.turn (tenant, agent, harness, model, from_msg_id, to_msg_id, lease_until, owner, harness_pgid) VALUES ($1, $2, 'h', 'm', 1, 1, now() + interval '60 s', $3, 4242)", &[&tenant, &a, &owner]).await.unwrap();
    }
    assert_eq!(call(&gw, &token, &chat).await.0, 200);
    let r = db.query_one("SELECT turn_id, shared FROM rt.call WHERE tenant = $1 ORDER BY id DESC LIMIT 1", &[&tenant]).await.unwrap();
    assert_eq!((r.get::<_, Option<i64>>(0), r.get::<_, bool>(1)), (None, true));
    // a revoked token is refused
    db.execute("UPDATE rt.gateway_token SET revoked_at = now() WHERE token = $1", &[&token]).await.unwrap();
    assert_eq!(call(&gw, &token, &chat).await.0, 401);

    // the bypass predicate on rows (review L1/M1): two live turns of one (tenant, harness, model) in two processes;
    // the gateway saw a shared call from process A only. A is clean; B bypassed. Then the check with a dead connection
    // fails CLOSED: B-like text naming the failed check, and an alert row for the span's sender.
    db.execute("DELETE FROM rt.call WHERE tenant = $1", &[&tenant]).await.unwrap();
    db.execute("DELETE FROM rt.turn WHERE tenant = $1", &[&tenant]).await.unwrap();
    db.execute("INSERT INTO rt.message (tenant, from_agent, to_agent, body) VALUES ($1, 'alice', 'bot', 'q1'), ($1, 'bob', 'bot2', 'q2')", &[&tenant]).await.unwrap();
    let (m1, m2): (i64, i64) = {
        let r = db.query("SELECT id FROM rt.message WHERE tenant = $1 ORDER BY id", &[&tenant]).await.unwrap();
        (r[0].get(0), r[1].get(0))
    };
    let ta: i64 = db.query_one("INSERT INTO rt.turn (tenant, agent, harness, model, from_msg_id, to_msg_id, lease_until, owner, harness_pgid) VALUES ($1, 'bot', 'h', 'm', $2, $2, now() + interval '60 s', $3, 5001) RETURNING id", &[&tenant, &m1, &owner]).await.unwrap().get(0);
    let tb: i64 = db.query_one("INSERT INTO rt.turn (tenant, agent, harness, model, from_msg_id, to_msg_id, lease_until, owner, harness_pgid) VALUES ($1, 'bot2', 'h', 'm', $2, $2, now() + interval '60 s', $3, 5002) RETURNING id", &[&tenant, &m2, &owner]).await.unwrap().get(0);
    db.execute("INSERT INTO rt.call (tenant, pool, harness, model, credential, turn_id, shared, path, status, tokens_in, tokens_out, pgid) VALUES ($1, 'shared', 'h', 'm', 'key1', NULL, true, '/v1/chat/completions', 200, 11, 4, 5001)", &[&tenant]).await.unwrap();
    assert_eq!(arun::dispatch::bypass_check(&db, ta, 1, 15).await, None, "A's process made the shared call: clean");
    let b = arun::dispatch::bypass_check(&db, tb, 1, 15).await.expect("B's process made no call: bypass");
    assert!(b.contains("no gateway call at all"), "{b}");
    arun::dispatch::alert_bypass(&db, &tenant, "bot2", tb, "key1", m2, m2, &b).await;
    let (err, alerts): (String, i64) = {
        let r = db.query_one("SELECT error, (SELECT count(*) FROM rt.message WHERE tenant = $1 AND from_agent = 'arun' AND to_agent = 'bob' AND thread = 'arun-bypass-bot2' AND reply_to = $2) FROM rt.turn WHERE id = $3", &[&tenant, &m2, &tb]).await.unwrap();
        (r.get(0), r.get(1))
    };
    assert!(err.starts_with("BYPASS") && alerts == 1, "{err} / {alerts}");
    // M1: a check that cannot run fails closed
    let dead = pg::connect(&dsn).await.unwrap();
    let _ = dead.batch_execute("BEGIN; SELECT 1/0").await;   // an aborted transaction: every statement after it fails
    let m = arun::dispatch::bypass_check(&dead, ta, 1, 15).await.expect("a check that cannot run fails closed");
    assert!(m.contains("could not read rt.call"), "{m}");

    for sql in [
        "DELETE FROM rt.call WHERE tenant = $1",
        "DELETE FROM rt.gateway_token WHERE tenant = $1",
        "DELETE FROM rt.turn WHERE tenant = $1",
        "DELETE FROM rt.message WHERE tenant = $1",
        "DELETE FROM rt.agent WHERE tenant = $1",
        "DELETE FROM rt.credential WHERE tenant = $1",
        "DELETE FROM rt.runtime WHERE id = 'test-' || $1",
    ] {
        db.execute(sql, &[&tenant]).await.unwrap();
    }
}
