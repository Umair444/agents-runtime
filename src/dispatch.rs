//! The dispatcher: poll the wire for agents with unread rows and no live lease, claim up to the free slots, run one
//! turn each. The turn row is the lease. Its lease is extended only while the harness keeps producing events, never
//! past the hard ceiling; a turn whose lease ended is fenced (it can write nothing) and its session is cancelled; a
//! span that fails max_attempts times is quarantined, visibly, and the agent wakes on the rest.

use crate::acp::Usage;
use crate::pool::{Pool, ProcKey};
use crate::{pg, rebuild};
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::sync::mpsc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use std::collections::HashMap;
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;

/// turn id → its task; a lease whose task is gone (panic, double DB failure) is ended by the sweep (review T1)
type Live = Arc<std::sync::Mutex<HashMap<i64, JoinHandle<()>>>>;

#[derive(Clone)]
pub struct Cfg {
    pub dsn: String,
    pub workspaces: PathBuf,
    pub slots: usize,
    pub lease: Duration,
    pub max_turn: Duration,
    pub max_attempts: i64,
    pub poll: Duration,
    /// this runtime instance; the owner of every lease it takes
    pub owner: String,
    /// how long a cancelled harness prompt may take to acknowledge before its process is killed (review R4)
    pub cancel_grace: Duration,
    /// a lease whose owner has not beaten for this long is an orphan the SQL expiry may end (review R3)
    pub orphan: Duration,
}

#[derive(Clone)]
struct Claim {
    turn_id: i64,
    token_cap: Option<i64>,
    key: ProcKey,
    agent: String,
    lo: i64,
    hi: i64,
}

pub async fn run(cfg: Cfg, pool: Arc<Pool>) {
    let sem = Arc::new(Semaphore::new(cfg.slots));
    let live: Live = Arc::default();
    let skipped: Skipped = Arc::default();
    let mut db = loop {
        match pg::connect(&cfg.dsn).await {
            Ok(c) => break c,
            Err(e) => {
                eprintln!("dispatch: db: {e}; retrying");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    };
    eprintln!("dispatch: owner {}, {} slots, lease {:?}, ceiling {:?}, poll {:?}", cfg.owner, cfg.slots, cfg.lease, cfg.max_turn, cfg.poll);
    // the instance's own heartbeat: what makes its leases non-orphans. Written once BEFORE the first tick (a claim on
    // the first tick must never be swept as an orphan), then on its cadence.
    let _ = db.execute("INSERT INTO rt.runtime (id, heartbeat_at) VALUES ($1, now()) ON CONFLICT (id) DO UPDATE SET heartbeat_at = now()", &[&cfg.owner]).await;
    tokio::spawn({
        let (dsn, owner, every) = (cfg.dsn.clone(), cfg.owner.clone(), cfg.orphan / 5);
        async move {
            loop {
                if let Ok(db) = pg::connect(&dsn).await {
                    while db
                        .execute("INSERT INTO rt.runtime (id, heartbeat_at) VALUES ($1, now()) ON CONFLICT (id) DO UPDATE SET heartbeat_at = now()", &[&owner])
                        .await
                        .is_ok()
                    {
                        tokio::time::sleep(every).await;
                    }
                }
                tokio::time::sleep(every).await;
            }
        }
    });
    loop {
        if let Err(e) = tick(&mut db, &cfg, &pool, &sem, &live, &skipped).await {
            eprintln!("dispatch: {e}");
            if let Ok(c) = pg::connect(&cfg.dsn).await {
                db = c;
            }
        }
        tokio::time::sleep(cfg.poll).await;
    }
}

/// (tenant/agent/harness) combinations this runtime has said it cannot serve, so the log says it once
type Skipped = Arc<std::sync::Mutex<std::collections::HashSet<String>>>;

async fn tick(db: &mut pg::Client, cfg: &Cfg, pool: &Arc<Pool>, sem: &Arc<Semaphore>, live: &Live, skipped: &Skipped) -> Result<(), pg::Error> {
    // 0. self-orphan sweep (review T1): my open leases whose task no longer exists end as 'infra' (not the message's fault)
    let mine: Vec<i64> = db.query("SELECT id FROM rt.turn WHERE owner = $1 AND ended_at IS NULL", &[&cfg.owner]).await?.iter().map(|r| r.get(0)).collect();
    let dead: Vec<i64> = {
        let mut l = live.lock().unwrap();
        l.retain(|_, h| !h.is_finished());
        mine.into_iter().filter(|id| !l.contains_key(id)).collect()
    };
    for id in dead {
        db.execute("UPDATE rt.turn SET ended_at = now(), stop_reason = 'infra', error = 'task gone (self-orphan sweep)' WHERE id = $1 AND ended_at IS NULL", &[&id]).await?;
        eprintln!("dispatch: turn {id}: task gone; lease ended");
    }
    // 1. orphan cleanup only (review R2/R3): a live owner ends its own expired leases after the harness acknowledges the
    //    cancel; SQL ends a lease only when its owner's heartbeat is stale, i.e. that runtime is gone (and with it,
    //    by PDEATHSIG, every prompt it had running)
    let orphan_s = cfg.orphan.as_secs_f64();
    let orphans = db
        .query(
            "SELECT t.id, t.harness_pgid, t.harness_start FROM rt.turn t WHERE t.ended_at IS NULL AND t.owner <> $2 \
               AND NOT EXISTS (SELECT 1 FROM rt.runtime r WHERE r.id = t.owner AND r.heartbeat_at > now() - make_interval(secs => $1))",
            &[&orphan_s, &cfg.owner],
        )
        .await?;
    for r in &orphans {
        let (id, pgid, start): (i64, Option<i32>, Option<i64>) = (r.get(0), r.get(1), r.get(2));
        // the dead attempt's harness group goes first (review W2/X1): the leader is usually already dead (PDEATHSIG) and
        // /proc/<pgid> absent, which is exactly when the group's survivors must be killed; the kernel never reuses a pid
        // that is still some live process's pgid, so kill(-pgid) is safe then. A present leader is checked by
        // starttime, never by name.
        if let Some(g) = pgid.filter(|g| *g > 1) {
            let safe = match proc_starttime(g) {
                None => true,
                Some(now_start) => Some(now_start) == start,
            };
            if safe {
                unsafe { libc::kill(-g, libc::SIGKILL) };
            }
        }
        db.execute("UPDATE rt.turn SET ended_at = now(), stop_reason = 'expired', error = 'owner gone' WHERE id = $1 AND ended_at IS NULL", &[&id]).await?;
    }
    if !orphans.is_empty() {
        eprintln!("dispatch: {} orphaned lease(s) ended, their harness groups killed", orphans.len());
    }
    // 1b. a dead runtime's processes, lease or no lease (review J1): PDEATHSIG reaches only the direct child, idle
    //     processes have no lease, and a surviving gateway-mode binary would keep a live token
    let dead_procs = db
        .query(
            "SELECT p.owner, p.pgid, p.starttime FROM rt.proc p WHERE p.owner <> $2 \
               AND NOT EXISTS (SELECT 1 FROM rt.runtime r WHERE r.id = p.owner AND r.heartbeat_at > now() - make_interval(secs => $1))",
            &[&orphan_s, &cfg.owner],
        )
        .await?;
    for r in &dead_procs {
        let (owner, pgid, start): (String, i32, Option<i64>) = (r.get(0), r.get(1), r.get(2));
        if pgid > 1 {
            let safe = match proc_starttime(pgid) {
                None => true,
                Some(now_start) => Some(now_start) == start,
            };
            if safe {
                unsafe { libc::kill(-pgid, libc::SIGKILL) };
            }
        }
        db.execute("UPDATE rt.gateway_token SET revoked_at = now() WHERE owner = $1 AND pgid = $2 AND revoked_at IS NULL", &[&owner, &pgid]).await?;
        db.execute("DELETE FROM rt.proc WHERE owner = $1 AND pgid = $2", &[&owner, &pgid]).await?;
    }
    if !dead_procs.is_empty() {
        eprintln!("dispatch: dead runtime left {} harness group(s): killed, their gateway tokens revoked", dead_procs.len());
    }
    let free = sem.available_permits() as i64;
    if free == 0 {
        return Ok(());
    }
    // 2. claim, driven from the inbox index: only agents WITH pending mail are read and locked (review Q6)
    let tx = db.transaction().await?;
    let rows = tx
        .query(
            "WITH inbox AS ( \
               SELECT tenant, to_agent, min(id) AS lo, max(id) AS hi FROM rt.message \
               WHERE status = 'pending' GROUP BY tenant, to_agent) \
             SELECT a.tenant, a.name, a.harness, a.model, a.pool, i.lo, i.hi, a.turn_token_cap, a.credential \
             FROM inbox i JOIN rt.agent a ON a.tenant = i.tenant AND a.name = i.to_agent \
             WHERE NOT EXISTS (SELECT 1 FROM rt.turn t WHERE t.tenant = a.tenant AND t.agent = a.name AND t.ended_at IS NULL) \
               AND NOT EXISTS (SELECT 1 FROM rt.turn t WHERE t.tenant = a.tenant AND t.agent = a.name AND t.stop_reason = 'infra' AND t.ended_at > now() - interval '30 seconds') \
               AND NOT EXISTS (SELECT 1 FROM rt.turn t WHERE t.tenant = a.tenant AND t.agent = a.name AND t.stop_reason = 'held' AND t.ended_at > now() - interval '10 minutes') \
             ORDER BY i.lo LIMIT $1 FOR UPDATE OF a SKIP LOCKED",
            &[&free],
        )
        .await?;
    let mut claims = Vec::new();
    for r in rows {
        let (tenant, agent, harness, model, pname): (String, String, String, String, String) = (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4));
        let (lo, hi): (i64, i64) = (r.get(5), r.get(6));
        let token_cap: Option<i64> = r.get(7);
        let credential: String = r.get(8);
        // a harness this runtime lacks may exist on another runtime sharing the database: the row is left for it, and
        // said once per agent, not once per poll
        if !pool.has(&harness) {
            if skipped.lock().unwrap().insert(format!("{tenant}/{agent}/{harness}")) {
                eprintln!("dispatch: {agent}: no harness '{harness}' configured here; its mail waits for a runtime that has it");
            }
            continue;
        }
        if !credential.is_empty() && !pool.gated(&harness) {
            if skipped.lock().unwrap().insert(format!("{tenant}/{agent}/{harness}/{credential}")) {
                eprintln!("dispatch: {agent}: credential '{credential}' needs a gateway and a harness with a gateway mapping; its mail waits");
            }
            continue;
        }
        // attempts are keyed on the span's START: the oldest pending id holds still while attempts fail (review Q1)
        // attempts on this span: a model/harness failure counts once, and so does a budget stop (measured: a span
        // retried after a budget stop burns up to the cap again on every retry, so it must end in quarantine and the
        // sender told); an `infra` failure (ours, or a provider error the harness surfaced as one) counts a third, so
        // a span that fails the same way every 30 s is still given up, at 3 × max_attempts (the proof run retried 8 times)
        let (attempts, infra): (i64, i64) = {
            let r = tx
                .query_one(
                    "SELECT count(*) FILTER (WHERE stop_reason IN ('expired','error','timeout','budget')), count(*) FILTER (WHERE stop_reason = 'infra') \
                     FROM rt.turn WHERE tenant = $1 AND agent = $2 AND from_msg_id = $3",
                    &[&tenant, &agent, &lo],
                )
                .await?;
            (r.get(0), r.get(1))
        };
        if attempts >= cfg.max_attempts || infra >= 3 * cfg.max_attempts {
            quarantine(&tx, &tenant, &agent, &harness, &model, lo, hi, attempts + infra).await?;
            continue;
        }
        let lease_s = cfg.lease.as_secs_f64();
        let id: i64 = tx
            .query_one(
                "INSERT INTO rt.turn (tenant, agent, harness, model, from_msg_id, to_msg_id, lease_until, owner) \
                 VALUES ($1, $2, $3, $4, $5, $6, now() + make_interval(secs => $7), $8) RETURNING id",
                &[&tenant, &agent, &harness, &model, &lo, &hi, &lease_s, &cfg.owner],
            )
            .await?
            .get(0);
        claims.push(Claim { turn_id: id, token_cap, key: ProcKey { tenant, pool: pname, harness, model, credential }, agent, lo, hi });
    }
    tx.commit().await?;
    for c in claims {
        let Ok(permit) = sem.clone().acquire_owned().await else { break };
        let (cfg, pool, id) = (cfg.clone(), pool.clone(), c.turn_id);
        let h = tokio::spawn(async move { turn(cfg, pool, c, permit).await });
        live.lock().unwrap().insert(id, h);
    }
    Ok(())
}

/// Poison input (review P1/Q5): the span is consumed and MARKED on each row, a turn row says so, and whoever sent the span
/// is told which ids, so a quarantined message is never mistaken for an answered one.
async fn quarantine(tx: &tokio_postgres::Transaction<'_>, tenant: &str, agent: &str, harness: &str, model: &str, lo: i64, hi: i64, attempts: i64) -> Result<(), pg::Error> {
    let turn_id: i64 = tx
        .query_one(
            "INSERT INTO rt.turn (tenant, agent, harness, model, from_msg_id, to_msg_id, lease_until, ended_at, stop_reason, error) \
             VALUES ($1, $2, $3, $4, $5, $6, now(), now(), 'quarantined', $7) RETURNING id",
            &[&tenant, &agent, &harness, &model, &lo, &hi, &format!("{attempts} failed attempts on messages {lo}..{hi}")],
        )
        .await?
        .get(0);
    let mark = serde_json::json!({"quarantined": turn_id});
    let rows = tx
        .query(
            "UPDATE rt.message SET status = 'delivered', delivered_at = now(), delivery = coalesce(delivery, '{}'::jsonb) || $5::jsonb \
             WHERE to_agent = $1 AND tenant = $2 AND status = 'pending' AND id BETWEEN $3 AND $4 RETURNING id, from_agent",
            &[&agent, &tenant, &lo, &hi, &mark],
        )
        .await?;
    let ids: Vec<i64> = rows.iter().map(|r| r.get(0)).collect();
    let mut senders: Vec<String> = rows.iter().map(|r| r.get(1)).collect();
    senders.sort();
    senders.dedup();
    let body = format!("QUARANTINED: your message(s) {ids:?} to {agent} failed {attempts} turn attempts on {harness}/{model} (rt.turn {turn_id}). They are marked delivered with delivery.quarantined; nobody answered them.");
    for s in senders.iter().filter(|s| s.as_str() != "arun") {
        tx.execute(
            "INSERT INTO rt.message (tenant, from_agent, to_agent, thread, reply_to, body) VALUES ($1, 'arun', $2, $3, $4, $5)",
            &[&tenant, s, &format!("arun-quarantine-{agent}"), &lo, &body],
        )
        .await?;
    }
    eprintln!("dispatch: {agent}: QUARANTINED messages {lo}..{hi} after {attempts} attempts (turn {turn_id})");
    Ok(())
}

async fn turn(cfg: Cfg, pool: Arc<Pool>, c: Claim, _permit: OwnedSemaphorePermit) {
    let t0 = std::time::Instant::now();
    match turn_inner(&cfg, &pool, &c).await {
        Ok((stop, usage, session, n)) => {
            match close_ok(&cfg.dsn, &c, &stop, usage.clone(), &session).await {
                Ok(true) => {
                    eprintln!("turn {}: {} on {}/{}: {stop}, {n} steps, {:.1}s", c.turn_id, c.agent, c.key.harness, c.key.model, t0.elapsed().as_secs_f64());
                    // the bypass belt (review K2): a credentialed turn that produced model output without ONE gateway
                    // call reached a model by another route; the gateway cannot stop that (egress rules can), but it is
                    // never silent
                    if !c.key.credential.is_empty() && (n > 0 || usage.is_some()) {
                        if let Ok(db) = pg::connect(&cfg.dsn).await {
                            // calls attributed to this turn, or recorded as SHARED by this turn's OWN process while it ran (two live
                            // turns in one process cannot be told apart: the stated attribution limit, not a bypass; a sibling
                            // process's calls credit nothing here, review L1)
                            let (calls, metered): (i64, i64) = db
                                .query_one(
                                    "SELECT count(*), coalesce(sum(coalesce(c.tokens_in, 0) + coalesce(c.tokens_out, 0)), 0)::bigint FROM rt.call c, rt.turn t \
                                     WHERE t.id = $1 AND c.status < 400 AND (c.turn_id = t.id \
                                        OR (c.shared AND c.turn_id IS NULL AND c.tenant = t.tenant AND c.pgid = t.harness_pgid AND c.at BETWEEN t.started_at AND coalesce(t.ended_at, now()) + interval '5 seconds'))",
                                    &[&c.turn_id],
                                )
                                .await
                                .map(|r| (r.get(0), r.get(1)))
                                .unwrap_or_else(|e| {
                                    eprintln!("turn {}: bypass check could not read rt.call: {}", c.turn_id, e.as_db_error().map(|d| d.message().to_string()).unwrap_or_else(|| e.to_string()));   // a silent detector is no detector
                                    (-1, 0)
                                });
                            // (review K2a) a turn with no gateway call, or one whose harness-reported usage exceeds what the gateway
                            // metered by a quarter (estimates are bytes/4), reached a model the gateway did not see
                            let reported = usage.as_ref().map(|u| u.input + u.output).unwrap_or(0);
                            let why = if calls < 0 {
                                // (review M1) a check that cannot run fails CLOSED: the turn is marked and the sender told, same as a hit
                                Some("the bypass check itself could not read rt.call (see the runtime log); treat this turn as unmetered".to_string())
                            } else if calls == 0 {
                                Some(format!("no gateway call at all ({n} steps, harness-reported {reported} tokens)"))
                            } else if metered > 0 && reported > metered + metered / 4 {
                                Some(format!("harness-reported {reported} tokens against {metered} metered by the gateway over {calls} call(s)"))
                            } else {
                                None
                            };
                            if let Some(why) = why {
                                let note = format!("BYPASS: the harness reached a model by another route: {why}");
                                let _ = db.execute("UPDATE rt.turn SET error = $2 WHERE id = $1", &[&c.turn_id, &note]).await;
                                // (review K2b) a containment breach is said on the wire, to whoever sent the span, like a quarantine
                                let _ = db
                                    .execute(
                                        "INSERT INTO rt.message (tenant, from_agent, to_agent, thread, reply_to, body) \
                                         SELECT DISTINCT $1::text, 'arun', m.from_agent, 'arun-bypass-' || $2::text, $3::bigint, $4::text FROM rt.message m WHERE m.tenant = $1 AND m.to_agent = $2 AND m.id BETWEEN $3 AND $5::bigint AND m.from_agent <> 'arun'",
                                        &[&c.key.tenant, &c.agent, &c.lo, &format!("{note} (agent {}, rt.turn {}, credential '{}'). Its reply, if any, was produced outside the gateway: unmetered, uncapped, and sent to a provider the credential does not name.", c.agent, c.turn_id, c.key.credential), &c.hi],
                                    )
                                    .await;
                                eprintln!("turn {}: {}: {note} (credential '{}'; containment: egress rules on the harness process)", c.turn_id, c.agent, c.key.credential);
                            }
                        }
                    }
                }
                Ok(false) => {
                    // fenced: the lease ended under us; the row already says why, and nothing of ours was written
                    pool.drop_session(&c.key, &c.agent).await;
                    eprintln!("turn {}: {}: finished after its lease ended; discarded", c.turn_id, c.agent);
                }
                Err(e) => {
                    // the record could not be written; the lease must still end, or the agent never wakes again
                    let detail = format!("close failed: {}", e.as_db_error().map(|d| d.message().to_string()).unwrap_or_else(|| e.to_string()));
                    if let Ok(db) = pg::connect(&cfg.dsn).await {
                        let _ = db
                            .execute("UPDATE rt.turn SET ended_at = now(), stop_reason = 'infra', error = $2 WHERE id = $1 AND ended_at IS NULL", &[&c.turn_id, &detail])
                            .await;
                    }
                    pool.drop_session(&c.key, &c.agent).await;
                    eprintln!("turn {}: {}: {detail}", c.turn_id, c.agent);
                }
            }
        }
        Err((reason, detail)) => {
            if let Ok(db) = pg::connect(&cfg.dsn).await {
                // what the GATEWAY refused on this turn decides the stop (review K1): a TURN cap is the span's own doing
                // and ends `budget`, which counts; a DAILY cap is state outside the span and ends `held`, which never
                // counts and is retried after a pause, so healthy mail is not quarantined for a credential's bad day
                let (turn_cap, daily_cap): (i64, i64) = db
                    .query_one("SELECT count(*) FILTER (WHERE note = 'turn_cap'), count(*) FILTER (WHERE note = 'daily_cap') FROM rt.call WHERE turn_id = $1 AND status = 402", &[&c.turn_id])
                    .await
                    .map(|r| (r.get(0), r.get(1)))
                    .unwrap_or((0, 0));
                let reason = if turn_cap > 0 { "budget" } else if daily_cap > 0 { "held" } else { reason };
                let detail = match (turn_cap, daily_cap) {
                    (0, 0) => detail.clone(),
                    (t, 0) => format!("{detail}; the gateway refused {t} call(s): turn token cap"),
                    (_, d) => format!("{detail}; the gateway refused {d} call(s): the credential's daily cap; the mail waits"),
                };
                let _ = db
                    .execute("UPDATE rt.turn SET ended_at = now(), stop_reason = $2, error = $3 WHERE id = $1 AND ended_at IS NULL", &[&c.turn_id, &reason, &detail])
                    .await;
            }
            pool.drop_session(&c.key, &c.agent).await;
            if detail.contains("harness exited") || detail.contains("stdin closed") {
                pool.drop_proc(&c.key).await;
            }
            eprintln!("turn {}: {}: {reason}: {detail}", c.turn_id, c.agent);
        }
    }
}

/// (stop reason, usage, session id, steps written)
type TurnOk = (String, Option<Usage>, String, i32);

async fn turn_inner(cfg: &Cfg, pool: &Arc<Pool>, c: &Claim) -> Result<TurnOk, (&'static str, String)> {
    let db = pg::connect(&cfg.dsn).await.map_err(|e| ("infra", format!("db: {e}")))?;
    let rows = db
        .query(
            "SELECT id, from_agent, thread, reply_to, body FROM rt.message \
             WHERE to_agent = $1 AND tenant = $2 AND status = 'pending' AND id BETWEEN $3 AND $4 ORDER BY id",
            &[&c.agent, &c.key.tenant, &c.lo, &c.hi],
        )
        .await
        .map_err(|e| ("infra", format!("read inbox: {e}")))?;
    let msgs: Vec<rebuild::WireMsg> = rows
        .iter()
        .map(|r| rebuild::WireMsg { id: r.get(0), from: r.get(1), thread: r.get::<_, Option<String>>(2).unwrap_or_default(), reply_to: r.get(3), body: r.get(4) })
        .collect();
    // what earlier attempts on an overlapping span already sent (review P2/Q1): the wire is the record, the model is told
    let prior = db
        .query(
            "SELECT m.to_agent, m.thread, m.body FROM rt.sent s JOIN rt.turn t ON t.id = s.turn_id JOIN rt.message m ON m.id = s.msg_id \
             WHERE t.tenant = $1 AND t.agent = $2 AND t.id <> $3 AND t.from_msg_id <= $5 AND t.to_msg_id >= $4 ORDER BY s.msg_id",
            &[&c.key.tenant, &c.agent, &c.turn_id, &c.lo, &c.hi],
        )
        .await
        .map_err(|e| ("infra", format!("read prior sends: {e}")))?;
    // identity is the row: charter and memory are text on rt.agent, never a path (a client without a filesystem is a client)
    let who = db
        .query_one("SELECT charter, memory, servers, session_id FROM rt.agent WHERE tenant = $1 AND name = $2", &[&c.key.tenant, &c.agent])
        .await
        .map_err(|e| ("infra", format!("read agent: {e}")))?;
    let (charter, memory, servers, expected): (String, Option<String>, Option<Value>, Option<String>) = (who.get(0), who.get(1), who.get(2), who.get(3));
    let ws = cfg.workspaces.join(&c.agent);
    std::fs::create_dir_all(&ws).map_err(|e| ("infra", format!("workspace: {e}")))?;
    let ws = ws.to_string_lossy().into_owned();

    // the hub token rides in the session's MCP headers, so it is minted only when a session is created; the session
    // id is recorded beside it once known, and a send is fenced to that pair (review Q3)
    let token = pg::token();
    let (proc_, sid, in_flight, created) = pool
        .session_with(&c.key, &c.agent, &ws, &token, servers.as_ref(), expected.as_deref(), || async {
            db.execute("UPDATE rt.agent SET token = $3, session_id = NULL WHERE tenant = $1 AND name = $2", &[&c.key.tenant, &c.agent, &token])
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| ("infra", e))?;
    if created {
        db.execute("UPDATE rt.agent SET session_id = $3 WHERE tenant = $1 AND name = $2", &[&c.key.tenant, &c.agent, &sid])
            .await
            .map_err(|e| ("infra", format!("record session: {e}")))?;
    }
    // a fresh session gets the wire's recent history with this agent (both directions): the wire is the record,
    // so a rebuild on any harness starts from what the agent was told and what it said
    let history = if created {
        db.query(
            "SELECT id, from_agent, to_agent, thread, reply_to, body FROM rt.message \
             WHERE tenant = $2 AND (to_agent = $1 OR from_agent = $1) AND id < $3 ORDER BY id DESC LIMIT 40",
            &[&c.agent, &c.key.tenant, &c.lo],
        )
        .await
        .map_err(|e| ("infra", format!("read history: {e}")))?
        .into_iter()
        .rev()
        .map(|r| rebuild::HistMsg { id: r.get(0), from: r.get(1), to: r.get(2), thread: r.get::<_, Option<String>>(3).unwrap_or_default(), reply_to: r.get(4), body: r.get(5) })
        .collect()
    } else {
        Vec::new()
    };
    let mut text = rebuild::prompt(&c.agent, &charter, memory.as_deref(), &history, &msgs, created);
    if !prior.is_empty() {
        // a1 W1(b): the earlier attempt's sends are shown as this agent's OWN past tool calls, not as an instruction
        // block; an instruction failed both ways on the bench (told not to resend: resent 2/2; told "sent": stopped 1/1)
        text.push_str("<your_previous_actions note=\"this turn was interrupted and resumed; these tool calls of yours already happened and were delivered\">\n");
        for r in &prior {
            let (to, thread, body): (String, Option<String>, String) = (r.get(0), r.get(1), r.get(2));
            text.push_str(&format!("send(to={:?}, thread={:?}, body={:?}) -> delivered\n", to, thread.unwrap_or_default(), body.trim_end()));
        }
        text.push_str("</your_previous_actions>\nContinue from there: do what is still undone and send what is still owed.\n");
    }
    let pgid = proc_.client.pid().map(|p| p as i32);
    let start = pgid.and_then(proc_starttime);
    let _ = db.execute("UPDATE rt.turn SET session_id = $2, harness_pgid = $3, harness_start = $4 WHERE id = $1 AND ended_at IS NULL", &[&c.turn_id, &sid, &pgid, &start]).await;

    // heartbeat (review P1/Q2/R2): one statement per tick. The lease moves only if the harness produced an event since
    // the last beat, never past the ceiling. The row stays LIVE until this owner ends it: when the beat sees the lease
    // behind the clock (or the row gone), the prompt is cancelled, the harness's acknowledgement awaited, and only
    // then does the turn end, so no second turn can overlap this one on any session.
    let beats = Arc::new(AtomicU64::new(0));
    let spent = Arc::new(AtomicU64::new(0));
    let (fence_tx, fence_rx) = oneshot::channel::<&'static str>();
    let streams = pool.streams(&c.key.harness);   // a1 S1: no progress lease for a harness that emits nothing mid-turn
    let cap = c.token_cap.map(|n| n.max(0) as u64);
    let hb = {
        let (beats, spent, dsn, every, lease_s, ceiling_s, turn_id) =
            (beats.clone(), spent.clone(), cfg.dsn.clone(), cfg.lease / 3, cfg.lease.as_secs_f64(), cfg.max_turn.as_secs_f64(), c.turn_id);
        tokio::spawn(async move {
            let Ok(db) = pg::connect(&dsn).await else { return };
            let mut seen = 0;
            let fast = Duration::from_millis(250);               // the cap is checked often; the DB beat keeps its cadence
            let per_beat = (every.as_millis() / fast.as_millis()).max(1);
            loop {
                for _ in 0..per_beat {
                    tokio::time::sleep(fast).await;
                    if let Some(cap) = cap {
                        if spent.load(Ordering::Relaxed) > cap {   // a1 Y2/Z1: the per-turn token cap, from streamed usage
                            let _ = fence_tx.send("budget");
                            return;
                        }
                    }
                }
                let now = beats.load(Ordering::Relaxed);
                let advanced = now != seen || !streams;
                seen = now;
                let r = db
                    .query_opt(
                        "UPDATE rt.turn SET heartbeat_at = now(), \
                           lease_until = CASE WHEN $4 THEN least(now() + make_interval(secs => $2), started_at + make_interval(secs => $3)) ELSE lease_until END \
                         WHERE id = $1 AND ended_at IS NULL RETURNING lease_until < now(), coalesce(spent, 0)",
                        &[&turn_id, &lease_s, &ceiling_s, &advanced],
                    )
                    .await;
                let verdict = match r {
                    Ok(None) => Some("ended elsewhere"),
                    Ok(Some(row)) if row.get::<_, bool>(0) => Some("lease expired"),
                    Ok(Some(row)) if cap.map_or(false, |c| row.get::<_, i64>(1) as u64 > c) => Some("budget"),   // what the gateway attributed
                    Ok(Some(_)) => None,
                    Err(_) => None, // a DB blip is not a fence; the next beat decides
                };
                if let Some(v) = verdict {
                    let _ = fence_tx.send(v);
                    return;
                }
            }
        })
    };
    in_flight.store(true, Ordering::Release);
    // the collector: every ACP update, as it arrives, becomes a beat, a step row (written through, guarded by the
    // live lease) and, for usage, the spent counter. It ends when the prompt's sink is dropped.
    let (sink, rx) = mpsc::unbounded_channel::<Value>();
    let collector = tokio::spawn(collect(rx, cfg.dsn.clone(), c.turn_id, beats, spent));
    let sid_p = sid.clone();
    let prompt = proc_.client.prompt(&sid_p, &text, sink);
    tokio::pin!(prompt);
    let backstop = cfg.max_turn + cfg.lease;
    let res = tokio::select! {
        r = tokio::time::timeout(backstop, &mut prompt) => r,
        why = fence_rx => {
            // cancel, then wait for the harness to answer the prompt (ACP: stopReason cancelled); past the grace, kill it
            let _ = proc_.client.notify("session/cancel", json!({"sessionId": sid})).await;
            let acked = tokio::time::timeout(cfg.cancel_grace, &mut prompt).await.is_ok();
            if !acked {
                pool.drop_proc(&c.key).await;
            }
            proc_.client.forget(&sid);
            in_flight.store(false, Ordering::Release);
            hb.abort();
            collector.abort();
            let why = why.unwrap_or("fenced");
            let reason = if why == "budget" { "budget" } else { "expired" };   // both count as attempts on the span
            return Err((reason, format!("{why}; cancel {}", if acked { "acknowledged" } else { "not acknowledged: harness killed" })));
        }
    };
    in_flight.store(false, Ordering::Release);
    hb.abort();
    match res {
        Ok(Ok((stop, usage))) => {
            // the sink was dropped when the prompt returned; the collector flushes and reports what it saw
            let (streamed, steps) = match tokio::time::timeout(Duration::from_secs(5), collector).await {
                Ok(Ok(r)) => r,
                _ => (None, 0),
            };
            Ok((stop, usage.or(streamed), sid, steps))
        }
        Ok(Err(e)) => {
            collector.abort();
            Err(("infra", e))
        }
        Err(_) => {
            let _ = proc_.client.notify("session/cancel", json!({"sessionId": sid})).await;
            let acked = tokio::time::timeout(cfg.cancel_grace, &mut prompt).await.is_ok();
            if !acked {
                pool.drop_proc(&c.key).await;
            }
            proc_.client.forget(&sid);
            collector.abort();
            Err(("timeout", format!("no end within {backstop:?}; cancel {}", if acked { "acknowledged" } else { "not acknowledged: harness killed" })))
        }
    }
}

/// The step writer. Text chunks accumulate into one 'response' row per segment (inserted on the first chunk, its
/// content re-written at most every `FLUSH`, and once more when the segment closes); a tool_call opens a 'tool' row
/// holding the raw update; each tool_call_update is merged into that row's `update`. Every write is guarded by the
/// live lease, so a fenced turn writes nothing after its fence. Returns (streamed usage, steps written).
const FLUSH: Duration = Duration::from_millis(250);

async fn collect(mut rx: mpsc::UnboundedReceiver<Value>, dsn: String, turn_id: i64, beats: Arc<AtomicU64>, spent: Arc<AtomicU64>) -> (Option<Usage>, i32) {
    let Ok(db) = pg::connect(&dsn).await else {
        // without a record the turn still runs: beats and spent are kept so the lease and the cap work
        while let Some(u) = rx.recv().await {
            beats.fetch_add(1, Ordering::Relaxed);
            if let Some(us) = usage_of(&u) {
                spent.store((us.input + us.output) as u64, Ordering::Relaxed);
            }
        }
        return (None, 0);
    };
    let guard_insert = "INSERT INTO rt.step (turn_id, seq, kind, content, update) SELECT $1, $2, $3, $4, $5 WHERE EXISTS (SELECT 1 FROM rt.turn WHERE id = $1 AND ended_at IS NULL)";
    let mut seq = 0i32;
    let mut text = String::new();
    let mut text_seq: Option<i32> = None;
    let mut dirty_since: Option<std::time::Instant> = None;
    let mut tools: HashMap<String, i32> = HashMap::new();
    let mut usage = None;
    loop {
        let next = match dirty_since {
            Some(t) => match tokio::time::timeout(FLUSH.saturating_sub(t.elapsed()), rx.recv()).await {
                Ok(u) => u,
                Err(_) => {
                    if let Some(s) = text_seq {
                        let _ = db.execute("UPDATE rt.step SET content = $3 WHERE turn_id = $1 AND seq = $2 AND EXISTS (SELECT 1 FROM rt.turn WHERE id = $1 AND ended_at IS NULL)", &[&turn_id, &s, &text]).await;
                    }
                    dirty_since = None;
                    continue;
                }
            },
            None => rx.recv().await,
        };
        let Some(u) = next else { break };
        beats.fetch_add(1, Ordering::Relaxed);
        match u.get("sessionUpdate").and_then(Value::as_str) {
            Some("agent_message_chunk") => {
                if let Some(t) = u.pointer("/content/text").and_then(Value::as_str) {
                    text.push_str(t);
                    if text_seq.is_none() {
                        seq += 1;
                        text_seq = Some(seq);
                        let _ = db.execute(guard_insert, &[&turn_id, &seq, &"response", &"", &None::<Value>]).await;
                    }
                    dirty_since.get_or_insert_with(std::time::Instant::now);
                }
            }
            Some("tool_call") => {
                if let Some(s) = text_seq.take() {
                    let _ = db.execute("UPDATE rt.step SET content = $3 WHERE turn_id = $1 AND seq = $2 AND EXISTS (SELECT 1 FROM rt.turn WHERE id = $1 AND ended_at IS NULL)", &[&turn_id, &s, &text]).await;
                    text.clear();
                    dirty_since = None;
                }
                seq += 1;
                let name = u.get("name").and_then(Value::as_str).or_else(|| u.get("title").and_then(Value::as_str)).unwrap_or("tool").to_string();
                if let Some(id) = u.get("toolCallId").and_then(Value::as_str) {
                    tools.insert(id.to_string(), seq);
                }
                let _ = db.execute(guard_insert, &[&turn_id, &seq, &"tool", &name, &Some(u.clone())]).await;
            }
            Some("tool_call_update") => {
                if let Some(s) = u.get("toolCallId").and_then(Value::as_str).and_then(|id| tools.get(id)) {
                    let mut patch = u.clone();
                    if let Some(o) = patch.as_object_mut() {
                        o.remove("sessionUpdate");
                    }
                    let _ = db
                        .execute("UPDATE rt.step SET update = coalesce(update, '{}'::jsonb) || $3 WHERE turn_id = $1 AND seq = $2 AND EXISTS (SELECT 1 FROM rt.turn WHERE id = $1 AND ended_at IS NULL)", &[&turn_id, s, &patch])
                        .await;
                }
            }
            Some("usage_update") => {
                if let Some(us) = usage_of(&u) {
                    spent.store((us.input + us.output) as u64, Ordering::Relaxed);
                    usage = Some(us);
                }
            }
            _ => {}
        }
    }
    if let Some(s) = text_seq {
        let _ = db.execute("UPDATE rt.step SET content = $3 WHERE turn_id = $1 AND seq = $2 AND EXISTS (SELECT 1 FROM rt.turn WHERE id = $1 AND ended_at IS NULL)", &[&turn_id, &s, &text]).await;
    }
    (usage, seq)
}

fn usage_of(u: &Value) -> Option<Usage> {
    (u.get("sessionUpdate").and_then(Value::as_str) == Some("usage_update")).then(|| Usage::from_acp(u)).flatten()
}

/// The close, one transaction: the lease row ends (fenced: zero rows → nothing is written, Ok(false)) and the span's
/// rows are delivered. The steps were written while the turn ran.
async fn close_ok(dsn: &str, c: &Claim, stop: &str, usage: Option<Usage>, session: &str) -> Result<bool, pg::Error> {
    let mut db = pg::connect(dsn).await?;
    let tx = db.transaction().await?;
    let (ti, to, tc) = match &usage {
        Some(u) => (Some(u.input), Some(u.output), Some(u.cached)),
        None => (None, None, None),
    };
    let fenced = tx
        .execute(
            "UPDATE rt.turn SET ended_at = now(), stop_reason = $2, tokens_in = $3, tokens_out = $4, tokens_cached = $5, session_id = $6 WHERE id = $1 AND ended_at IS NULL",
            &[&c.turn_id, &stop, &ti, &to, &tc, &session],
        )
        .await?
        == 0;
    if fenced {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.execute(
        "UPDATE rt.message SET status = 'delivered', delivered_at = now() WHERE to_agent = $1 AND tenant = $2 AND status = 'pending' AND id BETWEEN $3 AND $4",
        &[&c.agent, &c.key.tenant, &c.lo, &c.hi],
    )
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Field 22 of /proc/<pid>/stat: the process start time in clock ticks since boot; the identity of a pid across reuse.
pub fn proc_starttime(pid: i32) -> Option<i64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = &s[s.rfind(')')? + 2..];
    after.split_whitespace().nth(19)?.parse().ok()
}
