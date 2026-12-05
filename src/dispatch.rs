//! The dispatcher: poll the wire for conversations with unread rows and no live lease, claim up to the free slots, run
//! one turn each. A conversation is an agent's mail (one conversation), or one thread of it when the agent runs its
//! threads apart (rt.agent.threads > 1: up to that many turns at once, each in its own session); mail that arrives for
//! a conversation whose turn is running is put into that turn when the harness takes a follow-up mid-turn (steering). The turn row is the lease. Its lease is extended only while the harness keeps producing events, never
//! past the hard ceiling; a turn whose lease ended is fenced (it can write nothing) and its session is cancelled; a
//! span that fails max_attempts times is quarantined, visibly, and the agent wakes on the rest.

use crate::acp::Usage;
use crate::lifecycle::{self, Decision, Keep};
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
    /// an agent with no `keep` of its own stays warm this long after its last turn (ARUN_KEEP_IDLE_S)
    pub keep_idle: Duration,
    /// how many turns one tenant may run at once unless rt.tenant says otherwise (ARUN_TENANT_SLOTS; 0 = no limit)
    pub tenant_slots: i64,
}

/// An agent's workspace when it names none: `workspaces/<agent>` for the `default` tenant (as ever), and
/// `workspaces/<tenant>/<agent>` for every other, so two tenants' agents of the same name never share a folder.
pub fn default_workspace(cfg: &Cfg, tenant: &str, agent: &str) -> PathBuf {
    if tenant == "default" {
        cfg.workspaces.join(agent)
    } else {
        cfg.workspaces.join(tenant).join(agent)
    }
}

#[derive(Clone)]
struct Claim {
    turn_id: i64,
    token_cap: Option<i64>,
    key: ProcKey,
    agent: String,
    /// the conversation: None = all of the agent's mail; Some(thread) = that thread ('' = thread-less mail)
    thread: Option<String>,
    lo: i64,
    hi: i64,
    /// the agent's own ceiling, else the runtime's
    max_turn: Duration,
    /// its credential is a harness LOGIN (in the process, no gateway): the gateway bypass check does not apply
    login: bool,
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
    let mut reconciled = std::time::Instant::now() - Duration::from_secs(60);
    loop {
        if reconciled.elapsed() >= Duration::from_secs(1) {
            reconciled = std::time::Instant::now();
            if let Err(e) = reconcile(&db, &cfg, &pool).await {
                eprintln!("lifecycle: {e}");
            }
        }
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
    hand_mid_turn(db, pool).await?;
    let free = sem.available_permits() as i64;
    if free == 0 {
        return Ok(());
    }
    // 2. claim, driven from the inbox index: only agents WITH pending mail are read and locked (review Q6)
    let tx = db.transaction().await?;
    // one inbox row per CONVERSATION: an agent's mail, or one thread of it for an agent with threads > 1
    let rows = tx
        .query(
            "WITH inbox AS ( \
               SELECT m.tenant, m.to_agent, CASE WHEN coalesce(a.threads, 1) > 1 THEN coalesce(m.thread, '') END AS thread, \
                      min(m.id) AS lo, max(m.id) AS hi \
               FROM rt.message m JOIN rt.agent a ON a.tenant = m.tenant AND a.name = m.to_agent \
               WHERE m.status = 'pending' AND NOT EXISTS (SELECT 1 FROM rt.turn g WHERE g.id = m.given_to AND g.ended_at IS NULL) GROUP BY 1, 2, 3) \
             SELECT a.tenant, a.name, a.harness, a.model, a.pool, i.lo, i.hi, a.turn_token_cap, rt.agent_credential(a.tenant, a.credential), a.max_turn_s, i.thread, \
                    coalesce(a.threads, 1)::int8, (SELECT count(*) FROM rt.turn t WHERE t.tenant = a.tenant AND t.agent = a.name AND t.ended_at IS NULL), \
                    (SELECT c.kind FROM rt.credential c WHERE c.tenant = a.tenant AND c.name = rt.agent_credential(a.tenant, a.credential)) \
             FROM inbox i JOIN rt.agent a ON a.tenant = i.tenant AND a.name = i.to_agent \
             WHERE a.stopped_at IS NULL \
               AND (a.warm_by IS NULL OR a.warm_by = $2 OR NOT EXISTS (SELECT 1 FROM rt.runtime r WHERE r.id = a.warm_by AND r.heartbeat_at > now() - make_interval(secs => $3))) \
               AND NOT EXISTS (SELECT 1 FROM rt.turn t WHERE t.tenant = a.tenant AND t.agent = a.name AND t.ended_at IS NULL \
                                 AND (i.thread IS NULL OR t.thread IS NULL OR t.thread = i.thread)) \
               AND NOT EXISTS (SELECT 1 FROM rt.turn t WHERE t.tenant = a.tenant AND t.agent = a.name AND t.stop_reason = 'infra' AND t.ended_at > now() - interval '30 seconds') \
               AND NOT EXISTS (SELECT 1 FROM rt.turn t WHERE t.tenant = a.tenant AND t.agent = a.name AND t.stop_reason = 'held' AND t.ended_at > now() - interval '10 minutes') \
             ORDER BY i.lo LIMIT $1 FOR UPDATE OF a SKIP LOCKED",
            &[&(free * 4 + 16), &cfg.owner, &cfg.orphan.as_secs_f64()],
        )
        .await?;
    let mut claims = Vec::new();
    // live turns per agent, counting this pass's claims: an agent runs at most `threads` conversations at once
    let mut running: HashMap<(String, String), i64> = HashMap::new();
    // live turns per TENANT, and each tenant's limit: a tenant at its limit waits, the others carry on. Rows are
    // over-fetched above so a busy tenant's mail does not crowd out the rest; claims still stop at the free slots.
    let mut by_tenant: HashMap<String, i64> = HashMap::new();
    let mut limits: HashMap<String, Option<i32>> = HashMap::new();
    if cfg.tenant_slots > 0 || !rows.is_empty() {
        for r in tx.query("SELECT tenant, count(*) FROM rt.turn WHERE ended_at IS NULL GROUP BY tenant", &[]).await? {
            by_tenant.insert(r.get(0), r.get(1));
        }
        for r in tx.query("SELECT tenant, slots FROM rt.tenant", &[]).await? {
            limits.insert(r.get(0), r.get(1));
        }
    }
    for r in rows {
        if claims.len() as i64 >= free {
            break;
        }
        let (tenant, agent, harness, model, pname): (String, String, String, String, String) = (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4));
        let thread: Option<String> = r.get(10);
        let (cap, live): (i64, i64) = (r.get(11), r.get(12));
        let n = running.entry((tenant.clone(), agent.clone())).or_insert(live);
        if *n >= cap {
            continue;
        }
        let limit = limits.get(&tenant).copied().flatten().map(i64::from).unwrap_or(cfg.tenant_slots);
        let t_live = by_tenant.entry(tenant.clone()).or_insert(0);
        if limit > 0 && *t_live >= limit {
            continue;
        }
        let (lo, hi): (i64, i64) = (r.get(5), r.get(6));
        let token_cap: Option<i64> = r.get(7);
        let credential: String = r.get(8);
        let max_turn = r.get::<_, Option<i32>>(9).map_or(cfg.max_turn, |s| Duration::from_secs(s.max(30) as u64));
        // a harness this runtime lacks may exist on another runtime sharing the database: the row is left for it, and
        // said once per agent, not once per poll
        if !pool.has(&harness) {
            if skipped.lock().unwrap().insert(format!("{tenant}/{agent}/{harness}")) {
                eprintln!("dispatch: {agent}: no harness '{harness}' configured here; its mail waits for a runtime that has it");
            }
            continue;
        }
        // a forever agent whose session is being warmed right now: its mail waits a pass, or the turn would open a second
        // session beside the warm one and the two openers would overwrite each other's hub token (measured: lab F2)
        if thread.is_none() && pool.warming.lock().unwrap().contains(&(tenant.clone(), agent.clone())) {
            continue;
        }
        let kind: Option<String> = r.get(13);
        let login = kind.as_deref() == Some("login");
        if !credential.is_empty() {
            let why = match kind.as_deref() {
                None => Some(format!("credential '{credential}' does not exist in its tenant")),
                Some("login") if !pool.takes_login(&harness) => Some(format!("credential '{credential}' is a login, and harness '{harness}' takes none (login_env)")),
                Some("login") => None,
                _ if !pool.gated(&harness) => Some(format!("credential '{credential}' needs a gateway and a harness with a gateway mapping")),
                _ => None,
            };
            if let Some(why) = why {
                if skipped.lock().unwrap().insert(format!("{tenant}/{agent}/{harness}/{credential}")) {
                    eprintln!("dispatch: {agent}: {why}; its mail waits");
                }
                continue;
            }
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
            quarantine(&tx, &tenant, &agent, thread.as_deref(), &harness, &model, lo, hi, attempts + infra).await?;
            continue;
        }
        let lease_s = cfg.lease.as_secs_f64();
        let id: i64 = tx
            .query_one(
                "INSERT INTO rt.turn (tenant, agent, harness, model, from_msg_id, to_msg_id, lease_until, owner, thread) \
                 VALUES ($1, $2, $3, $4, $5, $6, now() + make_interval(secs => $7), $8, $9) RETURNING id",
                &[&tenant, &agent, &harness, &model, &lo, &hi, &lease_s, &cfg.owner, &thread],
            )
            .await?
            .get(0);
        // the turn's inbox: exactly these rows are GIVEN to it (and so delivered by it); the span is their range, for the record
        tx.execute(
            &format!("WITH g AS (UPDATE rt.message m SET given_to = $1 WHERE m.tenant = $2 AND m.to_agent = $3 AND m.status = 'pending' \
                        AND m.id <= $4 AND {} AND {} RETURNING m.id) \
                      UPDATE rt.turn SET from_msg_id = (SELECT min(id) FROM g), to_msg_id = (SELECT max(id) FROM g) WHERE id = $1 AND EXISTS (SELECT 1 FROM g)",
                     in_conv_on("m", 5), "NOT EXISTS (SELECT 1 FROM rt.turn g WHERE g.id = m.given_to AND g.ended_at IS NULL)"),
            &[&id, &tenant, &agent, &hi, &thread],
        )
        .await?;
        *n += 1;
        *by_tenant.get_mut(&tenant).unwrap() += 1;
        claims.push(Claim { turn_id: id, token_cap, key: ProcKey { tenant, pool: pname, harness, model, credential }, agent, thread, lo, hi, max_turn, login });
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
#[allow(clippy::too_many_arguments)]
async fn quarantine(tx: &tokio_postgres::Transaction<'_>, tenant: &str, agent: &str, thread: Option<&str>, harness: &str, model: &str, lo: i64, hi: i64, attempts: i64) -> Result<(), pg::Error> {
    let turn_id: i64 = tx
        .query_one(
            "INSERT INTO rt.turn (tenant, agent, harness, model, from_msg_id, to_msg_id, lease_until, ended_at, stop_reason, error, thread) \
             VALUES ($1, $2, $3, $4, $5, $6, now(), now(), 'quarantined', $7, $8) RETURNING id",
            &[&tenant, &agent, &harness, &model, &lo, &hi, &format!("{attempts} failed attempts on messages {lo}..{hi}"), &thread],
        )
        .await?
        .get(0);
    let mark = serde_json::json!({"quarantined": turn_id});
    let rows = tx
        .query(
            &format!("UPDATE rt.message SET status = 'delivered', delivered_at = now(), delivery = coalesce(delivery, '{{}}'::jsonb) || $5::jsonb \
                      WHERE to_agent = $1 AND tenant = $2 AND status = 'pending' AND id BETWEEN $3 AND $4 AND {} RETURNING id, from_agent", in_conv(6)),
            &[&agent, &tenant, &lo, &hi, &mark, &thread],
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

/// The conversation filter on rt.message, its thread at parameter `$n`: all of the agent's mail (NULL), or one thread.
fn in_conv(n: usize) -> String {
    format!("(${n}::text IS NULL OR coalesce(thread, '') = ${n})")
}

fn in_conv_on(alias: &str, n: usize) -> String {
    format!("(${n}::text IS NULL OR coalesce({alias}.thread, '') = ${n})")
}

async fn turn(cfg: Cfg, pool: Arc<Pool>, c: Claim, _permit: OwnedSemaphorePermit) {
    let t0 = std::time::Instant::now();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let slot = (c.key.tenant.clone(), crate::pool::slot(&c.agent, c.thread.as_deref()));
    pool.stops.lock().unwrap().insert(slot.clone(), stop.clone());
    turn_outcome(&cfg, &pool, &c, t0, stop).await;
    pool.stops.lock().unwrap().remove(&slot);
}

async fn turn_outcome(cfg: &Cfg, pool: &Arc<Pool>, c: &Claim, t0: std::time::Instant, stop: Arc<std::sync::atomic::AtomicBool>) {
    let (cfg, pool, c) = (cfg.clone(), pool.clone(), c.clone());
    match turn_inner(&cfg, &pool, &c, stop).await {
        Ok((stop, usage, session, n)) => {
            match close_ok(&cfg.dsn, &c, &stop, usage.clone(), &session).await {
                Ok(true) => {
                    eprintln!("turn {}: {} on {}/{}: {stop}, {n} steps, {:.1}s", c.turn_id, c.agent, c.key.harness, c.key.model, t0.elapsed().as_secs_f64());
                    // the bypass belt (review K2/L1/M1): a credentialed turn that produced model output without a gateway
                    // call its own process made reached a model by another route; the gateway cannot stop that (egress rules
                    // can), but it is never silent, and a check that cannot run fails closed
                    if !c.key.credential.is_empty() && !c.login && (n > 0 || usage.is_some()) {
                        if let Ok(db) = pg::connect(&cfg.dsn).await {
                            let reported = usage.as_ref().map(|u| u.input + u.output).unwrap_or(0);
                            if let Some(note) = bypass_check(&db, c.turn_id, n, reported).await {
                                alert_bypass(&db, &c.key.tenant, &c.agent, c.turn_id, &c.key.credential, c.lo, c.hi, &note).await;
                                eprintln!("turn {}: {}: {note} (credential '{}'; containment: egress rules on the harness process)", c.turn_id, c.agent, c.key.credential);
                            }
                        }
                    }
                }
                Ok(false) => {
                    // fenced: the lease ended under us; the row already says why, and nothing of ours was written
                    pool.drop_session(&c.key, &crate::pool::slot(&c.agent, c.thread.as_deref())).await;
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
                    pool.drop_session(&c.key, &crate::pool::slot(&c.agent, c.thread.as_deref())).await;
                    eprintln!("turn {}: {}: {detail}", c.turn_id, c.agent);
                }
            }
        }
        Err((reason, detail)) => {
            if let Ok(db) = pg::connect(&cfg.dsn).await {
                // what the GATEWAY refused on this turn decides the stop (review K1): a TURN cap is the span's own doing
                // and ends `budget`, which counts; a DAILY cap is state outside the span and ends `held`, which never
                // counts and is retried after a pause, so healthy mail is not quarantined for a credential's bad day
                let (turn_cap, daily_cap, midstream): (i64, i64, i64) = db
                    .query_one(
                        "SELECT count(*) FILTER (WHERE note = 'turn_cap' AND status = 402), count(*) FILTER (WHERE note = 'daily_cap' AND status = 402), \
                                count(*) FILTER (WHERE note = 'midstream') FROM rt.call WHERE turn_id = $1",
                        &[&c.turn_id],
                    )
                    .await
                    .map(|r| (r.get(0), r.get(1), r.get(2)))
                    .unwrap_or((0, 0, 0));
                // a stored session that could not be resumed is state outside the span (a transcript, HOME), like the daily
                // cap: `held`, never an attempt; the mail waits for the operator's fix (review pass 17, R7)
                // a provider that broke its stream mid-answer failed the infrastructure, not the span: infra (review V4)
                let reason = if reason == "stopped" { reason } else if detail.starts_with(crate::pool::RESUME_FAILED) || outside_span(&detail) { "held" } else if turn_cap > 0 { "budget" } else if daily_cap > 0 { "held" } else if midstream > 0 { "infra" } else { reason };
                let detail = match (turn_cap, daily_cap) {
                    (0, 0) => detail.clone(),
                    (t, 0) => format!("{detail}; the gateway refused {t} call(s): turn token cap"),
                    (_, d) => format!("{detail}; the gateway refused {d} call(s): the credential's daily cap; the mail waits"),
                };
                let detail = if midstream > 0 && reason == "infra" { format!("{detail}; the provider broke {midstream} stream(s) mid-answer") } else { detail };
                let _ = db
                    .execute("UPDATE rt.turn SET ended_at = now(), stop_reason = $2, error = $3 WHERE id = $1 AND ended_at IS NULL", &[&c.turn_id, &reason, &detail])
                    .await;
            }
            pool.drop_session(&c.key, &crate::pool::slot(&c.agent, c.thread.as_deref())).await;
            if detail.contains("harness exited") || detail.contains("stdin closed") {
                pool.drop_proc(&c.key).await;
            }
            eprintln!("turn {}: {}: {reason}: {detail}", c.turn_id, c.agent);
        }
    }
}

/// A harness failure whose cause is the account, not the mail (claude-agent-acp's error `data.errorKind`: a usage or
/// rate limit, an overloaded provider, a failed sign-in, billing): the turn ends `held`, never an attempt, and the span is
/// retried after the hold, as a tmux body simply waits for its window (measured need: the 5-hour window ran out mid-pilot)
pub fn outside_span(detail: &str) -> bool {
    const KINDS: [&str; 5] = ["rate_limit", "overloaded", "authentication_failed", "billing_error", "oauth_org_not_allowed"];
    let compact: String = detail.chars().filter(|c| !c.is_whitespace()).collect();
    KINDS.iter().any(|k| compact.contains(&format!("\"errorKind\":\"{k}\"")))
}

/// (stop reason, usage, session id, steps written)
type TurnOk = (String, Option<Usage>, String, i32);

/// Mid-turn mail into the running turn (the harness's steering), on the turn's own connection: `injected` grows the
/// span to cover it. Returns whether the turn still takes mail (false once the harness says the turn is over).
async fn put_in(db: &pg::Client, client: &crate::acp::Client, sid: &str, c: &Claim, raw: bool, new: Vec<rebuild::WireMsg>) -> bool {
    let (lo, top) = (new[0].id, new.iter().map(|m| m.id).max().unwrap_or(0));
    let text = if raw { rebuild::raw(&new) } else { rebuild::prompt(&c.agent, "", None, None, &[], &new, false) };
    match client.steer(sid, &text).await.as_deref() {
        Ok("injected") => {
            let ids: Vec<i64> = new.iter().map(|m| m.id).collect();
            let given = db
                .query_one(
                    // never mail another live turn holds (a belt: the ids come from this turn's own pick); the count of
                    // rows the give took comes back, so a belt that fired is said, not silent
                    "WITH g AS (UPDATE rt.message SET given_to = $1 WHERE id = ANY($2) AND status = 'pending' \
                     AND NOT EXISTS (SELECT 1 FROM rt.turn g WHERE g.id = rt.message.given_to AND g.ended_at IS NULL AND g.id <> $1) RETURNING id), \
                     t AS (UPDATE rt.turn SET to_msg_id = greatest(to_msg_id, (SELECT max(id) FROM g)) WHERE id = $1 AND ended_at IS NULL RETURNING id) \
                     SELECT (SELECT count(*) FROM g), (SELECT count(*) FROM t)",
                    &[&c.turn_id, &ids],
                )
                .await
                .map(|r| (r.get::<_, i64>(0), r.get::<_, i64>(1)));
            match given {
                Ok((n, _)) if (n as usize) < ids.len() => eprintln!(
                    "turn {}: {}: messages {lo}..{top} put into the running turn, but only {n} of {} were given to it: the rest \
                     were no longer pending or another live turn holds them (the harness has them; the record does not)",
                    c.turn_id,
                    c.agent,
                    ids.len()
                ),
                Ok(_) => eprintln!("turn {}: {}: messages {lo}..{top} put into the running turn", c.turn_id, c.agent),
                // the harness has it, the record does not: it stays pending and the next turn sees it again (said, not hidden)
                Err(e) => eprintln!("turn {}: {}: messages {lo}..{top} put in, but the span could not grow ({e}): they will come again", c.turn_id, c.agent),
            }
            true
        }
        _ => false,   // the turn is ending (or the harness refused): the mail waits for the next turn
    }
}

/// A running turn registered for mid-turn mail (pool.steers) while its prompt runs; dropping it unregisters, so the
/// dispatcher stops handing it mail the moment the prompt ends, is fenced, or fails.
struct Steering(Arc<Pool>, i64);

impl Drop for Steering {
    fn drop(&mut self) {
        self.0.steers.lock().unwrap().remove(&self.1);
    }
}

fn wire_msg(r: &tokio_postgres::Row, at: usize) -> rebuild::WireMsg {
    rebuild::WireMsg { id: r.get(at), from: r.get(at + 1), thread: r.get::<_, Option<String>>(at + 2).unwrap_or_default(), reply_to: r.get(at + 3), body: r.get(at + 4) }
}

/// The mail given to this turn at its claim, oldest first.
async fn inbox(db: &pg::Client, c: &Claim) -> Result<Vec<rebuild::WireMsg>, pg::Error> {
    let rows = db
        .query("SELECT id, from_agent, thread, reply_to, body FROM rt.message WHERE given_to = $1 AND status = 'pending' ORDER BY id", &[&c.turn_id])
        .await?;
    Ok(rows.iter().map(|r| wire_msg(r, 0)).collect())
}

/// Mid-turn mail, from the tick and its connection (one query, only while some turn here takes it): each running
/// steering turn is handed its conversation's pending mail that no live turn was given and it was not handed already
/// (by id, never by range: an id may commit after a higher one). The turn puts it in, and only then is it given.
async fn hand_mid_turn(db: &pg::Client, pool: &Pool) -> Result<(), pg::Error> {
    let ids: Vec<i64> = pool.steers.lock().unwrap().keys().copied().collect();
    if ids.is_empty() {
        return Ok(());
    }
    let rows = db
        .query(
            "SELECT t.id, m.id, m.from_agent, m.thread, m.reply_to, m.body FROM rt.turn t \
             JOIN rt.message m ON m.tenant = t.tenant AND m.to_agent = t.agent AND m.status = 'pending' AND NOT EXISTS (SELECT 1 FROM rt.turn g WHERE g.id = m.given_to AND g.ended_at IS NULL) \
                              AND (t.thread IS NULL OR coalesce(m.thread, '') = t.thread) \
             WHERE t.id = ANY($1) AND t.ended_at IS NULL ORDER BY t.id, m.id",
            &[&ids],
        )
        .await?;
    let mut batches: HashMap<i64, Vec<rebuild::WireMsg>> = HashMap::new();
    for r in &rows {
        batches.entry(r.get(0)).or_default().push(wire_msg(r, 1));
    }
    let mut steers = pool.steers.lock().unwrap();
    for (turn, msgs) in batches {
        if let Some((handed, tx)) = steers.get_mut(&turn) {
            let fresh: Vec<_> = msgs.into_iter().filter(|m| !handed.contains(&m.id)).collect();
            let ids: Vec<i64> = fresh.iter().map(|m| m.id).collect();
            if !fresh.is_empty() && tx.send(fresh).is_ok() {
                handed.extend(ids);
            }
        }
    }
    Ok(())
}

async fn turn_inner(cfg: &Cfg, pool: &Arc<Pool>, c: &Claim, stop: Arc<std::sync::atomic::AtomicBool>) -> Result<TurnOk, (&'static str, String)> {
    let db = pg::connect(&cfg.dsn).await.map_err(|e| ("infra", format!("db: {e}")))?;
    let msgs = inbox(&db, c).await.map_err(|e| ("infra", format!("read inbox: {e}")))?;
    // what earlier attempts on an overlapping span of this conversation already sent (review P2/Q1): the wire is the
    // record, the model is told
    let prior = db
        .query(
            "SELECT m.to_agent, m.thread, m.body FROM rt.sent s JOIN rt.turn t ON t.id = s.turn_id JOIN rt.message m ON m.id = s.msg_id \
             WHERE t.tenant = $1 AND t.agent = $2 AND t.id <> $3 AND t.from_msg_id <= $5 AND t.to_msg_id >= $4 \
               AND coalesce(t.thread, '') = coalesce($6::text, '') ORDER BY s.msg_id",
            &[&c.key.tenant, &c.agent, &c.turn_id, &c.lo, &c.hi, &c.thread],
        )
        .await
        .map_err(|e| ("infra", format!("read prior sends: {e}")))?;
    // identity is the row: charter and memory are text on rt.agent, never a path (a client without a filesystem is a client)
    let who = db
        .query_one("SELECT charter, memory FROM rt.agent WHERE tenant = $1 AND name = $2", &[&c.key.tenant, &c.agent])
        .await
        .map_err(|e| ("infra", format!("read agent: {e}")))?;
    let (charter, memory): (String, Option<String>) = (who.get(0), who.get(1));
    let h = open(cfg, pool, &db, &c.key, &c.agent, c.thread.as_deref()).await.map_err(|e| ("infra", e))?;
    let rule = pool.confines(&c.key.harness).then(|| rebuild::workspace_rule(&h.workspace));
    let (proc_, sid, in_flight, primed, used) = (h.proc_, h.sid, h.in_flight, h.primed, h.used);
    // a session not yet given its charter (new, or warmed before any mail) gets it and the wire's history now
    let created = !primed.load(Ordering::Acquire);
    // a fresh session gets the wire's recent history with this agent (both directions): the wire is the record,
    // so a rebuild on any harness starts from what the agent was told and what it said. A conversation's history is its
    // own thread's: one person's words never reach another's conversation.
    let history = if created {
        db.query(
            "SELECT id, from_agent, to_agent, thread, reply_to, body FROM rt.message \
             WHERE tenant = $2 AND (to_agent = $1 OR from_agent = $1) AND id < $3 \
               AND ($4::text IS NULL OR coalesce(thread, '') = $4) ORDER BY id DESC LIMIT 40",
            &[&c.agent, &c.key.tenant, &c.lo, &c.thread],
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
    let mut text = if pool.raw(&c.key.harness) { rebuild::raw(&msgs) } else { rebuild::prompt(&c.agent, &charter, rule.as_deref(), memory.as_deref(), &history, &msgs, created) };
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
        let stop = stop.clone();
        let (beats, spent, dsn, every, lease_s, ceiling_s, turn_id) =
            (beats.clone(), spent.clone(), cfg.dsn.clone(), cfg.lease / 3, cfg.lease.as_secs_f64(), c.max_turn.as_secs_f64(), c.turn_id);
        tokio::spawn(async move {
            let Ok(db) = pg::connect(&dsn).await else { return };
            let mut seen = 0;
            let fast = Duration::from_millis(250);               // the cap is checked often; the DB beat keeps its cadence
            let per_beat = (every.as_millis() / fast.as_millis()).max(1);
            loop {
                for _ in 0..per_beat {
                    tokio::time::sleep(fast).await;
                    if stop.load(Ordering::Acquire) {           // stopped by its client or the operator (lifecycle)
                        let _ = fence_tx.send("stopped");
                        return;
                    }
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
    // mid-turn mail: a harness that takes a follow-up into a running turn is registered for it; the dispatcher's tick
    // hands it this conversation's new mail (hand_mid_turn), the select below puts it in, and the span grows to cover it
    // (to_msg_id), so it is delivered with this turn and never claimed again
    let (steer_tx, mut steer_rx) = mpsc::unbounded_channel::<Vec<rebuild::WireMsg>>();
    let mut steering = proc_.client.steering;
    let registered = steering.then(|| {
        pool.steers.lock().unwrap().insert(c.turn_id, (Default::default(), steer_tx));
        Steering(pool.clone(), c.turn_id)
    });
    // the collector: every ACP update, as it arrives, becomes a beat, a step row (written through, guarded by the
    // live lease) and, for usage, the spent counter. It ends when the prompt's sink is dropped.
    let (sink, rx) = mpsc::unbounded_channel::<Value>();
    let collector = tokio::spawn(collect(rx, cfg.dsn.clone(), c.turn_id, beats, spent));
    let sid_p = sid.clone();
    let prompt = proc_.client.prompt(&sid_p, &text, sink);
    tokio::pin!(prompt);
    let backstop = c.max_turn + cfg.lease;
    let deadline = tokio::time::sleep(backstop);
    tokio::pin!(deadline);
    let mut fence_rx = fence_rx;
    let res = loop { tokio::select! {
        r = &mut prompt => break Some(r),
        _ = &mut deadline => break None,
        got = steer_rx.recv(), if steering => match got {
            Some(new) => steering = put_in(&db, &proc_.client, &sid, c, pool.raw(&c.key.harness), new).await,
            None => steering = false,
        },
        why = &mut fence_rx => {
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
            // budget and expired count as attempts on the span; stopped never does, and its mail stays pending
            let reason = match why { "budget" => "budget", "stopped" => "stopped", _ => "expired" };
            return Err((reason, format!("{why}; cancel {}", if acked { "acknowledged" } else { "not acknowledged: harness killed" })));
        }
    } };
    drop(registered);   // the prompt is over: nothing more is handed to it; what was handed and not put in stays pending
    in_flight.store(false, Ordering::Release);
    *used.lock().unwrap() = std::time::Instant::now();
    hb.abort();
    match res {
        Some(Ok((stop, usage))) => {
            // the sink was dropped when the prompt returned; the collector flushes and reports what it saw
            let (streamed, steps) = match tokio::time::timeout(Duration::from_secs(5), collector).await {
                Ok(Ok(r)) => r,
                _ => (None, 0),
            };
            primed.store(true, Ordering::Release);
            Ok((stop, usage.or(streamed), sid, steps))
        }
        Some(Err(e)) => {
            collector.abort();
            Err(("infra", e))
        }
        None => {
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
/// The agent's session in its process, opened if it has none: shared by a turn and a warm. The hub token rides in the
/// session's MCP headers, so it is minted only when a session is created; the session id is recorded beside it once
/// known, and a send is fenced to that pair (review Q3).
/// A conversation of a threads > 1 agent keeps its token and session in rt.session; the one conversation, on rt.agent.
async fn open(cfg: &Cfg, pool: &Arc<Pool>, db: &pg::Client, key: &ProcKey, agent: &str, thread: Option<&str>) -> Result<crate::pool::Handle, String> {
    let who = db
        .query_one(
            "SELECT a.servers, CASE WHEN $3::text IS NULL THEN a.session_id ELSE s.session_id END, a.workspace FROM rt.agent a \
             LEFT JOIN rt.session s ON s.tenant = a.tenant AND s.agent = a.name AND s.thread = $3 WHERE a.tenant = $1 AND a.name = $2",
            &[&key.tenant, &agent, &thread],
        )
        .await
        .map_err(|e| format!("read agent: {e}"))?;
    let (servers, expected, own): (Option<Value>, Option<String>, Option<String>) = (who.get(0), who.get(1), who.get(2));
    // an agent's own workspace, re-checked against THIS runtime's roots (the hub that accepted it may be another process)
    let ws = match own {
        Some(w) if crate::lifecycle::workspace_allowed(&w, &std::env::var("ARUN_WORKSPACE_ROOTS").unwrap_or_default()) => PathBuf::from(w),
        Some(w) => return Err(format!("workspace '{w}' is not under this runtime's ARUN_WORKSPACE_ROOTS")),
        None => default_workspace(cfg, &key.tenant, agent),
    };
    std::fs::create_dir_all(&ws).map_err(|e| format!("workspace: {e}"))?;
    let ws = ws.to_string_lossy().into_owned();
    let token = pg::token();
    let h = pool
        .session_with(key, agent, thread, &ws, &token, servers.as_ref(), expected.as_deref(), || async {
            match thread {
                None => db.execute("UPDATE rt.agent SET token = $3, session_id = NULL WHERE tenant = $1 AND name = $2", &[&key.tenant, &agent, &token]).await,
                Some(t) => db
                    .execute(
                        "INSERT INTO rt.session (tenant, agent, thread, token) VALUES ($1, $2, $3, $4) \
                         ON CONFLICT (tenant, agent, thread) DO UPDATE SET token = EXCLUDED.token, session_id = NULL",
                        &[&key.tenant, &agent, &t, &token],
                    )
                    .await,
            }
            .map(|_| ())
            .map_err(|e| e.to_string())
        })
        .await?;
    if h.created {
        match thread {
            None => db.execute("UPDATE rt.agent SET session_id = $3 WHERE tenant = $1 AND name = $2", &[&key.tenant, &agent, &h.sid]).await,
            Some(t) => db.execute("UPDATE rt.session SET session_id = $4 WHERE tenant = $1 AND agent = $2 AND thread = $3", &[&key.tenant, &agent, &t, &h.sid]).await,
        }
        .map_err(|e| format!("record session: {e}"))?;
    }
    Ok(h)
}

/// The lifecycle pass (once a second): every session this runtime holds is judged by its agent's `keep` (lifecycle::
/// decide) and released when let go; a stopped agent's live turn is fenced; empty and dead processes are reaped; every
/// `forever` agent with no session anywhere live is warmed here (a process and a session, no prompt: zero tokens).
async fn reconcile(db: &pg::Client, cfg: &Cfg, pool: &Arc<Pool>) -> Result<(), pg::Error> {
    pool.reap_dead().await;
    forget(db).await?;
    let host = lifecycle::Host::read();
    let views = pool.snapshot().await;
    // every session is one conversation; its keep is its agent's, its idleness its own (pool: last used)
    let (tenants, names): (Vec<String>, Vec<String>) = views.iter().map(|v| (v.key.tenant.clone(), crate::pool::unslot(&v.slot).0.to_string())).unzip();
    let rows = db
        .query(
            "SELECT a.tenant, a.name, a.keep, a.stopped_at IS NOT NULL, a.harness, a.model, a.pool, rt.agent_credential(a.tenant, a.credential), \
                    EXISTS (SELECT 1 FROM rt.turn t WHERE t.tenant = a.tenant AND t.agent = a.name AND t.ended_at IS NULL), \
                    a.warm_by IS NULL OR a.warm_by = $3 OR NOT EXISTS (SELECT 1 FROM rt.runtime r WHERE r.id = a.warm_by AND r.heartbeat_at > now() - make_interval(secs => $4)), \
                    coalesce(a.threads, 1) > 1 \
             FROM rt.agent a \
             WHERE a.keep = 'forever' OR a.stopped_at IS NOT NULL OR (a.tenant, a.name) IN (SELECT * FROM unnest($1::text[], $2::text[]))",
            &[&tenants, &names, &cfg.owner, &cfg.orphan.as_secs_f64()],
        )
        .await?;
    let mut by: HashMap<(String, String), &tokio_postgres::Row> = HashMap::new();
    for r in &rows {
        by.insert((r.get(0), r.get(1)), r);
    }
    for v in &views {
        let (agent, thread) = crate::pool::unslot(&v.slot);
        let Some(r) = by.get(&(v.key.tenant.clone(), agent.to_string())) else {
            pool.release(&v.key, &v.slot).await;   // retired: nothing will ever prompt this session again
            continue;
        };
        let (keep, stopped): (Option<String>, bool) = (r.get(2), r.get(3));
        let now_key = ProcKey { tenant: r.get(0), pool: r.get(6), harness: r.get(4), model: r.get(5), credential: r.get(7) };
        let keep = Keep::parse(keep.as_deref(), cfg.keep_idle);
        let decision = if !v.busy && now_key != v.key {
            Decision::Drop("its harness, model, pool or credential changed")
        } else if !v.busy && thread.is_some() != r.get::<_, bool>(10) {
            Decision::Drop("its threads setting changed")
        } else {
            lifecycle::decide(&keep, lifecycle::Sess { busy: v.busy, idle: v.idle, stopped }, host, cfg.keep_idle)
        };
        if let Decision::Drop(why) = decision {
            pool.release(&v.key, &v.slot).await;
            if thread.is_none() && (keep == Keep::Forever || stopped) {
                db.execute("UPDATE rt.agent SET warm_by = NULL WHERE tenant = $1 AND name = $2 AND warm_by = $3", &[&v.key.tenant, &agent, &cfg.owner]).await?;
            }
            let who = thread.map_or(agent.to_string(), |t| format!("{agent} ({t:?})"));
            eprintln!("lifecycle: {who} released ({why}; idle {:.0}s, keep {keep:?})", v.idle.as_secs_f64());
        }
    }
    // a stopped agent's live turns here: raise their flags, each turn's fast loop fences within a quarter second
    let stopped: std::collections::HashSet<(String, String)> = rows.iter().filter(|r| r.get::<_, bool>(3) && r.get::<_, bool>(8)).map(|r| (r.get(0), r.get(1))).collect();
    for ((tenant, slot), f) in pool.stops.lock().unwrap().iter() {
        if stopped.contains(&(tenant.clone(), crate::pool::unslot(slot).0.to_string())) {
            f.store(true, Ordering::Release);
        }
    }
    // the grace covers opening a session: on a busy host (several residents warming at once, each starting its MCP
    // servers) that takes well past 10 s, and a process reaped mid-open fails the warm, which retries into the same load
    let reaped = pool.reap_empty(Duration::from_secs(120)).await;
    if reaped > 0 {
        eprintln!("lifecycle: {reaped} harness process(es) with no kept session reaped");
    }
    // warm: forever, not stopped, no live turn, no session here, no other live runtime warming it, a harness we serve.
    // An agent that runs its threads apart opens each conversation's session on its first turn: nothing to warm.
    for r in &rows {
        let (tenant, name, keep, stopped): (String, String, Option<String>, bool) = (r.get(0), r.get(1), r.get(2), r.get(3));
        let (harness, credential): (String, String) = (r.get(4), r.get(7));
        if keep.as_deref() != Some("forever") || stopped || r.get::<_, bool>(8) || !r.get::<_, bool>(9) || r.get::<_, bool>(10) {
            continue;
        }
        if !pool.has(&harness) || (!credential.is_empty() && !pool.gated(&harness) && !pool.takes_login(&harness)) || pool.holds(&tenant, &name).await {
            continue;
        }
        if !pool.warming.lock().unwrap().insert((tenant.clone(), name.clone())) {
            continue;   // a warm is already under way
        }
        let claimed = db
            .execute(
                "UPDATE rt.agent a SET warm_by = $3 WHERE tenant = $1 AND name = $2 AND keep = 'forever' AND stopped_at IS NULL                    AND (warm_by IS NULL OR warm_by = $3 OR NOT EXISTS (SELECT 1 FROM rt.runtime r WHERE r.id = a.warm_by AND r.heartbeat_at > now() - make_interval(secs => $4)))",
                &[&tenant, &name, &cfg.owner, &cfg.orphan.as_secs_f64()],
            )
            .await?;
        if claimed == 0 {
            pool.warming.lock().unwrap().remove(&(tenant, name));
            continue;
        }
        let key = ProcKey { tenant: tenant.clone(), pool: r.get(6), harness, model: r.get(5), credential };
        let (cfg, pool) = (cfg.clone(), pool.clone());
        tokio::spawn(async move {
            let t0 = std::time::Instant::now();
            let r = match pg::connect(&cfg.dsn).await {
                Ok(db) => open(&cfg, &pool, &db, &key, &name, None).await.map(|_| ()),
                Err(e) => Err(format!("db: {e}")),
            };
            match r {
                Ok(()) => eprintln!("lifecycle: {name} warm on {}/{} (forever) in {:.1}s", key.harness, key.model, t0.elapsed().as_secs_f64()),
                Err(e) => eprintln!("lifecycle: {name}: warm failed: {e}; retried next pass"),
            }
            pool.warming.lock().unwrap().remove(&(tenant, name));
        });
    }
    Ok(())
}

/// retain = 'none' (1.4): once a turn is done with its words, keep only a hash and a length. Delivered mail to or from
/// such an agent, and the steps of its ended turns. Pending mail keeps its body (a turn still needs it). Once a minute.
async fn forget(db: &pg::Client) -> Result<(), pg::Error> {
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap();
        if last.map_or(false, |t| t.elapsed() < Duration::from_secs(60)) {
            return Ok(());
        }
        *last = Some(std::time::Instant::now());
    }
    let m = db
        .execute(
            "UPDATE rt.message m SET body_sha = encode(sha256(convert_to(m.body, 'UTF8')), 'hex'), body_len = length(m.body), body = '' \
             FROM rt.agent a WHERE a.retain = 'none' AND m.tenant = a.tenant AND (m.to_agent = a.name OR m.from_agent = a.name) \
               AND m.status = 'delivered' AND m.body <> ''",
            &[],
        )
        .await?;
    let s = db
        .execute(
            "UPDATE rt.step s SET content = '', update = NULL FROM rt.turn t JOIN rt.agent a ON a.tenant = t.tenant AND a.name = t.agent \
             WHERE a.retain = 'none' AND s.turn_id = t.id AND t.ended_at IS NOT NULL AND (s.content <> '' OR s.update IS NOT NULL)",
            &[],
        )
        .await?;
    if m + s > 0 {
        eprintln!("lifecycle: retain=none: {m} message body(ies) and {s} step(s) emptied (hash and length kept)");
    }
    Ok(())
}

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
    // exactly the mail given to it (its inbox and every follow-up put in mid-turn), never an id range
    tx.execute("UPDATE rt.message SET status = 'delivered', delivered_at = now() WHERE given_to = $1 AND status = 'pending'", &[&c.turn_id])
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

/// The bypass predicate (review K2/L1/M1), on rows alone so it can be tested without a harness. `steps` and
/// `reported` are what the harness produced; the calls counted are those attributed to the turn, plus calls recorded
/// as SHARED by the turn's OWN process while it ran (two live turns in one process cannot be told apart). Returns the
/// reason when the turn reached a model the gateway did not see, or when the check itself could not run (fail closed).
pub async fn bypass_check(db: &pg::Client, turn_id: i64, steps: i32, reported: i64) -> Option<String> {
    let r = db
        .query_one(
            "SELECT count(*), coalesce(sum(coalesce(c.tokens_in, 0) + coalesce(c.tokens_out, 0)), 0)::bigint FROM rt.call c, rt.turn t \
             WHERE t.id = $1 AND c.status < 400 AND (c.turn_id = t.id \
                OR (c.shared AND c.turn_id IS NULL AND c.tenant = t.tenant AND c.pgid = t.harness_pgid AND c.at BETWEEN t.started_at AND coalesce(t.ended_at, now()) + interval '5 seconds'))",
            &[&turn_id],
        )
        .await;
    let (calls, metered): (i64, i64) = match r {
        Ok(row) => (row.get(0), row.get(1)),
        Err(e) => {
            let msg = e.as_db_error().map(|d| d.message().to_string()).unwrap_or_else(|| e.to_string());
            eprintln!("turn {turn_id}: bypass check could not read rt.call: {msg}");
            return Some(format!("BYPASS: the bypass check itself could not read rt.call ({msg}); treat this turn as unmetered"));
        }
    };
    if calls == 0 {
        Some(format!("BYPASS: the harness reached a model by another route: no gateway call at all ({steps} steps, harness-reported {reported} tokens)"))
    } else if metered > 0 && reported > metered + metered / 4 {
        Some(format!("BYPASS: the harness reached a model by another route: harness-reported {reported} tokens against {metered} metered by the gateway over {calls} call(s)"))
    } else {
        None
    }
}

/// A containment breach is said on the wire, to whoever sent the span, like a quarantine (review K2b), and on the turn.
pub async fn alert_bypass(db: &pg::Client, tenant: &str, agent: &str, turn_id: i64, credential: &str, lo: i64, hi: i64, note: &str) {
    let _ = db.execute("UPDATE rt.turn SET error = $2 WHERE id = $1", &[&turn_id, &note]).await;
    let body = format!("{note} (agent {agent}, rt.turn {turn_id}, credential '{credential}'). Its reply, if any, was produced outside the gateway: unmetered, uncapped, and sent to a provider the credential does not name.");
    let _ = db
        .execute(
            "INSERT INTO rt.message (tenant, from_agent, to_agent, thread, reply_to, body) \
             SELECT DISTINCT $1::text, 'arun', m.from_agent, 'arun-bypass-' || $2::text, $3::bigint, $4::text FROM rt.message m WHERE m.tenant = $1 AND m.to_agent = $2 AND m.id BETWEEN $3 AND $5::bigint AND m.from_agent <> 'arun'",
            &[&tenant, &agent, &lo, &body, &hi],
        )
        .await;
}

#[cfg(test)]
mod tests {
    #[test]
    fn account_failures_hold() {
        assert!(super::outside_span(r#"{"code":-32603,"message":"limit","data":{"errorKind":"rate_limit","rateLimit":{"resetsAt":1}}}"#));
        assert!(super::outside_span(r#"{"data": {"errorKind": "overloaded"}}"#));
        assert!(super::outside_span(r#"{"data":{"errorKind":"authentication_failed"}}"#));
        assert!(!super::outside_span(r#"{"data":{"errorKind":"invalid_request"}}"#), "the span's own fault still counts");
        assert!(!super::outside_span("harness exited"));
    }
}
