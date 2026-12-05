//! Harness processes, one per (tenant, pool, harness, model), each hosting one ACP session per conversation: per
//! agent, or per (agent, thread) for an agent that runs its threads apart (rt.agent.threads > 1). A session is created on
//! a conversation's first turn in that process; its hub token is minted then.

use crate::acp::{self, Client};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Deserialize, Clone)]
pub struct HarnessSpec {
    pub argv: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// runtime env vars copied into the harness process (the credential, in v0: a per-pool process holds it)
    #[serde(default)]
    pub pass: Vec<String>,
    /// how the harness is told the model: "option" = ACP config option per session; "env:NAME" = an env var at spawn;
    /// "fixed" = whatever the harness is configured with
    #[serde(default = "default_model_via")]
    pub model_via: String,
    /// does the harness emit session/update mid-turn? false = its lease follows the ceiling only (review S1)
    #[serde(default = "default_true")]
    pub streams: bool,
    /// how this harness is pointed at the gateway: env vars with `{url}` (the gateway's base, e.g. http://host:8480)
    /// and `{token}` (the process's gateway token) substituted, e.g. {"OPENAI_BASE_URL": "{url}/v1", "OPENAI_API_KEY": "{token}"}.
    /// Used only for an agent with a credential; such a process gets NO `pass` keys. Absent = the harness cannot be gated.
    #[serde(default)]
    pub gateway: HashMap<String, String>,
    /// the credential kind its gateway env speaks ('openai' or 'anthropic'; rt.credential.kind). Default 'openai'.
    #[serde(default)]
    pub kind: Option<String>,
    /// the vendor whose own login the harness uses when the agent has no credential (claude: 'anthropic'), so a client
    /// can tell which account a credential-less agent bills. Absent = it needs a credential (or the operator's `pass`).
    #[serde(default)]
    pub login: Option<String>,
    /// files written into the process's EPHEMERAL home before spawn, path → content, both templated with `{home}`
    /// (the fresh per-process directory), `{token}`, `{url}` and `{model}`; mode 0600. For harnesses that read their
    /// key from a file rather than the environment (Codex: `{home}/.codex/auth.json`), and for configs that must
    /// point at the gateway (opencode: its provider baseURL). The home dies with the process.
    #[serde(default)]
    pub gateway_files: HashMap<String, String>,
    /// ACP `_meta` sent with every session/new and session/load of this harness, its strings templated with
    /// `{workspace}`, `{agent}`, `{model}` and `{thread}` (the conversation's thread; "" for an agent's one conversation). For harness options ACP has no field for (claude-agent-acp reads
    /// `_meta.claudeCode.options`: strictMcpConfig, an mcp-config file, disallowedTools, permissionMode).
    #[serde(default)]
    pub session_meta: Option<Value>,
    /// reopen the agent's stored session (rt.agent.session_id) with session/load when this process does not hold it,
    /// instead of opening a new one: the conversation survives a restart or a reap. It costs the stored context on the
    /// next prompt, so it is for long-lived agents; off by default.
    #[serde(default)]
    pub resume: bool,
    /// give sessions the hub (the `send` tool). false = the client delivers and replies on its own wire (an agent whose
    /// world already has one send path must not get a second): the session's MCP servers are the client's alone
    #[serde(default = "default_true")]
    pub hub: bool,
    /// how a turn's mail is put to the session: "wire" (default: the charter and history on a new session, each
    /// message under a header naming its id and sender) or "raw" (the bodies alone: the client's messages carry their
    /// own envelope, and the harness's own files carry the charter)
    #[serde(default)]
    pub framing: String,
    /// the environment variable a LOGIN credential's secret goes into (claude: CLAUDE_CODE_OAUTH_TOKEN). An agent whose
    /// credential is of kind 'login' runs on this harness only if it is set; its process then gets that login and none
    /// of the `pass` variables, so it can't fall back to the operator's.
    #[serde(default)]
    pub login_env: Option<String>,
    /// keep each agent to its workspace: a first prompt tells it so, and a permission request for a file outside it
    /// (read, edit, write) is refused. Shell commands are told, not checked: this is a rule, not a sandbox.
    #[serde(default)]
    pub confine: bool,
    /// with `confine`: also tell the agent the rule in its first prompt (default). false = the permission check alone
    /// (a client whose charter already says it, or a test of the check)
    #[serde(default = "default_true")]
    pub confine_prompt: bool,
    /// the account the harness runs as, `{tenant}` filled in (`ax-{tenant}`: one Linux user per tenant). The runtime
    /// then needs CAP_SETUID, CAP_SETGID (and CAP_KILL to end the group); the child drops every capability. An account
    /// that doesn't exist refuses the turn. Unset = the runtime's own account, as ever.
    #[serde(default)]
    pub run_as: Option<String>,
}

/// The error a failed resume starts with: the dispatcher ends that turn `held`.
pub const RESUME_FAILED: &str = "resume failed";

/// `{workspace}`, `{agent}`, `{model}`, `{thread}` in every string of a template.
fn fill(v: &Value, workspace: &str, agent: &str, model: &str, thread: &str) -> Value {
    match v {
        Value::String(s) => Value::String(s.replace("{workspace}", workspace).replace("{agent}", agent).replace("{model}", model).replace("{thread}", thread)),
        Value::Array(a) => Value::Array(a.iter().map(|x| fill(x, workspace, agent, model, thread)).collect()),
        Value::Object(o) => Value::Object(o.iter().map(|(k, x)| (k.clone(), fill(x, workspace, agent, model, thread))).collect()),
        other => other.clone(),
    }
}
fn default_true() -> bool {
    true
}
fn default_model_via() -> String {
    "fixed".into()
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ProcKey {
    pub tenant: String,
    pub pool: String,
    pub harness: String,
    pub model: String,
    /// the rt.credential this process calls the model with through the gateway; "" = the key in the process (`pass`)
    pub credential: String,
}

/// The pool's name for a conversation: the agent for its one conversation, `agent␟thread` for one of its threads.
pub fn slot(agent: &str, thread: Option<&str>) -> String {
    match thread {
        None => agent.to_string(),
        Some(t) => format!("{agent}\u{1f}{t}"),
    }
}

/// (agent, thread) of a slot.
pub fn unslot(slot: &str) -> (&str, Option<&str>) {
    match slot.split_once('\u{1f}') {
        Some((a, t)) => (a, Some(t)),
        None => (slot, None),
    }
}

pub struct Sess {
    pub id: String,
    /// set while a prompt is in flight; a busy session is never handed to a second turn (review R5)
    pub in_flight: Arc<std::sync::atomic::AtomicBool>,
    /// the charter and history have been given (a session warmed before any mail has not had them yet)
    pub primed: Arc<std::sync::atomic::AtomicBool>,
    /// last handed to a turn or done with one: what `keep` measures idleness from
    pub used: Arc<std::sync::Mutex<std::time::Instant>>,
}

/// A session handed to a turn (or warmed): `created` = opened by this call; `primed` = already given its charter.
pub struct Handle {
    pub proc_: Arc<Proc>,
    pub sid: String,
    pub in_flight: Arc<std::sync::atomic::AtomicBool>,
    pub primed: Arc<std::sync::atomic::AtomicBool>,
    pub used: Arc<std::sync::Mutex<std::time::Instant>>,
    pub created: bool,
    /// the session's working directory
    pub workspace: String,
}

/// One session, as the reconciler reads the pool.
pub struct SessView {
    pub key: ProcKey,
    /// the conversation's slot (`slot(agent, thread)`)
    pub slot: String,
    pub busy: bool,
    /// how long since it was last handed to a turn or done with one
    pub idle: std::time::Duration,
}

pub struct Proc {
    pub client: Client,
    /// slot (a conversation) → its session in this process
    pub sessions: Mutex<HashMap<String, Sess>>,
    /// the ephemeral home of a gateway-mode process; removed when the process is dropped
    pub home: Option<std::path::PathBuf>,
    /// last handed to a turn or a warm: an empty process younger than the grace is still being set up, never reaped
    pub touched: std::sync::Mutex<std::time::Instant>,
    /// a LOGIN credential's updated_at (epoch seconds) when this process was given it: a later one retires the process
    pub login_stamp: Option<f64>,
    /// session id → its workspace, for a `confine` harness's permission policy
    pub confine: Arc<std::sync::Mutex<HashMap<String, String>>>,
}

impl Proc {
    fn busy(&self) -> bool {
        self.sessions.try_lock().map_or(true, |m| m.values().any(|s| s.in_flight.load(std::sync::atomic::Ordering::Acquire)))
    }
}


pub struct Pool {
    specs: HashMap<String, HarnessSpec>,
    procs: Mutex<HashMap<ProcKey, Arc<Proc>>>,
    hub_url: String,
    /// (gateway base url, dsn): set when the runtime runs a gateway; a credentialed agent's process is spawned against it
    gateway: Option<(String, String)>,
    /// this runtime's id: stamped on gateway tokens so attribution never crosses hosts, and on rt.proc rows
    owner: String,
    dsn: String,
    /// (tenant, slot) → the stop flag of its live turn: the reconciler raises it, the turn's fast loop fences on it
    pub stops: std::sync::Mutex<HashMap<(String, String), Arc<std::sync::atomic::AtomicBool>>>,
    /// (tenant, agent) whose forever session is being opened right now
    pub warming: std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    /// running turns that take mail mid-turn (a steering harness): turn id → (the message ids handed to it, where
    /// the dispatcher's tick hands it more). Registered while the prompt runs (dispatch::Steering), removed when it ends.
    pub steers: std::sync::Mutex<HashMap<i64, (std::collections::HashSet<i64>, tokio::sync::mpsc::UnboundedSender<Vec<crate::rebuild::WireMsg>>)>>,
}

impl Pool {
    pub fn new(specs: HashMap<String, HarnessSpec>, hub_url: String, gateway: Option<(String, String)>, owner: String, dsn: String) -> Self {
        Pool { specs, procs: Mutex::default(), hub_url, gateway, owner, dsn, stops: Default::default(), warming: Default::default(), steers: Default::default() }
    }

    /// Can this harness run with its key held by the gateway?
    pub fn gated(&self, harness: &str) -> bool {
        self.gateway.is_some() && self.specs.get(harness).map_or(false, |s| !s.gateway.is_empty())
    }

    pub fn has(&self, harness: &str) -> bool {
        self.specs.contains_key(harness)
    }

    pub fn raw(&self, harness: &str) -> bool {
        self.specs.get(harness).map_or(false, |s| s.framing == "raw")
    }

    /// Can this harness run on a LOGIN credential (its spec names where the login goes)?
    pub fn takes_login(&self, harness: &str) -> bool {
        self.specs.get(harness).map_or(false, |s| s.login_env.is_some())
    }

    /// A credential's kind, secret and updated_at, or None when the tenant has no such credential.
    async fn credential(&self, key: &ProcKey) -> acp::Result<Option<(String, String, f64)>> {
        let db = crate::pg::connect(&self.dsn).await.map_err(|e| format!("credential: db: {e}"))?;
        let row = db
            .query_opt("SELECT kind, secret, extract(epoch FROM updated_at)::float8 FROM rt.credential WHERE tenant = $1 AND name = $2", &[&key.tenant, &key.credential])
            .await
            .map_err(|e| format!("credential: {e}"))?;
        Ok(row.map(|r| (r.get(0), r.get(1), r.get(2))))
    }

    pub fn confines(&self, harness: &str) -> bool {
        self.specs.get(harness).map_or(false, |s| s.confine && s.confine_prompt)
    }

    pub fn streams(&self, harness: &str) -> bool {
        self.specs.get(harness).map_or(true, |s| s.streams)
    }

    async fn proc_for(&self, key: &ProcKey, cwd: &str) -> acp::Result<Arc<Proc>> {
        let existing = self.procs.lock().await.get(key).cloned();
        if let Some(p) = existing {
            // a process on a LOGIN: if the login was replaced or removed since, it goes once nothing runs in it (a live
            // turn keeps the old login to its end), and the next turn gets a process on the new one. No restart.
            let stale = match p.login_stamp {
                Some(stamp) => self.credential(key).await?.map(|c| c.2) != Some(stamp) && !p.busy(),
                None => false,
            };
            if !stale {
                *p.touched.lock().unwrap() = std::time::Instant::now();
                return Ok(p);
            }
            eprintln!("pool: {}/{} for {}:{}: login '{}' changed; its process retired", key.harness, key.model, key.tenant, key.pool, key.credential);
            self.drop_proc(key).await;
        }
        let spec = self.specs.get(&key.harness).ok_or_else(|| format!("no harness spec '{}'", key.harness))?;
        // a LOGIN credential (kind 'login'): the secret goes into this process's environment under the spec's login_env
        let login = if key.credential.is_empty() {
            None
        } else {
            match self.credential(key).await? {
                None => return Err(format!("credential {}: none in tenant {}", key.credential, key.tenant)),
                Some((kind, secret, stamp)) if kind == "login" => {
                    let var = spec.login_env.clone().ok_or_else(|| format!("credential {} is a login but harness '{}' has no login_env", key.credential, key.harness))?;
                    Some((var, secret, stamp))
                }
                Some(_) => None,
            }
        };
        // `{tenant}` in an env value (HOME=/srv/arun/homes/{tenant}): each tenant's harness state in its own folder, made here
        let mut env: Vec<(String, String)> = spec.env.iter().map(|(k, v)| (k.clone(), v.replace("{tenant}", &key.tenant))).collect();
        for (k, v) in spec.env.iter() {
            if k == "HOME" && v.contains("{tenant}") && !v.contains("{home}") {
                let d = v.replace("{tenant}", &key.tenant);
                std::fs::create_dir_all(&d).map_err(|e| format!("tenant home {d}: {e}"))?;
            }
        }
        // a credentialed process gets the gateway and a token in place of any key; the key never enters it
        // a fresh home per process whenever the spec names `{home}`: nothing a previous run stored (a key, a login)
        // can reach this one. In gateway mode the harness's config and key file are written into it (gateway_files).
        let wants_home = spec.env.values().any(|v| v.contains("{home}")) || !spec.gateway_files.is_empty();
        let h = std::path::Path::new(cwd).parent().unwrap_or(std::path::Path::new(cwd)).join(".homes").join(&crate::pg::token()[..16]);
        let mut home: Option<std::path::PathBuf> = None;
        if wants_home {
            std::fs::create_dir_all(&h).map_err(|e| format!("home: {e}"))?;
            for (_, v) in env.iter_mut() {
                *v = v.replace("{home}", &h.to_string_lossy());
            }
            home = Some(h.clone());
        }
        let gw_token = match (&self.gateway, key.credential.is_empty() || login.is_some()) {
            // the agent's own login, and nothing of the operator's: no `pass`, no gateway
            (_, true) if login.is_some() => {
                let (var, secret, _) = login.as_ref().unwrap();
                env.push((var.clone(), secret.clone()));
                None
            }
            (Some((url, _)), false) if !spec.gateway.is_empty() => {
                let token = format!("{}{}", crate::gateway::TOKEN_PREFIX, crate::pg::token());
                let fill = |v: &str| v.replace("{url}", url).replace("{token}", &token).replace("{home}", &h.to_string_lossy()).replace("{model}", &key.model);
                std::fs::create_dir_all(&h).map_err(|e| format!("home: {e}"))?;
                for (path, content) in &spec.gateway_files {
                    let path = std::path::PathBuf::from(fill(path));
                    if let Some(d) = path.parent() {
                        std::fs::create_dir_all(d).map_err(|e| format!("home: {e}"))?;
                    }
                    std::fs::write(&path, fill(content)).map_err(|e| format!("home file {}: {e}", path.display()))?;
                    let _ = std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
                }
                for (k, v) in &spec.gateway {
                    env.push((k.clone(), fill(v)));
                }
                home = Some(h.clone());
                Some(token)
            }
            (_, false) => return Err(format!("agent credential set but harness '{}' has no gateway mapping or no gateway runs", key.harness)),
            _ => {
                for k in &spec.pass {
                    if let Ok(v) = std::env::var(k) {
                        env.push((k.clone(), v));
                    }
                }
                None
            }
        };
        if let Some(name) = spec.model_via.strip_prefix("env:") {
            env.push((name.to_string(), key.model.clone()));
        }
        if !env.iter().any(|(k, _)| k == "PATH") {
            env.push(("PATH".into(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())));
        }
        let confine: Arc<std::sync::Mutex<HashMap<String, String>>> = Default::default();
        let policy: acp::Policy = if spec.confine {
            let map = confine.clone();
            Arc::new(move |p: &Value| {
                let sid = p.get("sessionId").and_then(Value::as_str).unwrap_or_default();
                match map.lock().unwrap().get(sid) {
                    Some(ws) => acp::confined(p, ws),
                    None => None, // a session this process never opened for an agent: nothing is allowed
                }
            })
        } else {
            Arc::new(acp::allow_once)
        };
        let user = match &spec.run_as {
            Some(u) => Some(acp::account(&u.replace("{tenant}", &key.tenant))?),
            None => None,
        };
        let client = Client::spawn(&spec.argv, cwd, &env, policy, user).await?;
        // the process is on record before it serves anything: a successor runtime finds it here, lease or no lease (review J1)
        {
            let pgid = client.pid().map(|p| p as i32).unwrap_or(0);
            let start = crate::dispatch::proc_starttime(pgid);
            let db = crate::pg::connect(&self.dsn).await.map_err(|e| format!("rt.proc: db: {e}"))?;
            db.execute(
                "INSERT INTO rt.proc (owner, pgid, starttime, tenant, pool, harness, model, token) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (owner, pgid) DO UPDATE SET starttime = EXCLUDED.starttime, token = EXCLUDED.token",
                &[&self.owner, &pgid, &start, &key.tenant, &key.pool, &key.harness, &key.model, &gw_token],
            )
            .await
            .map_err(|e| format!("rt.proc: {e}"))?;
        }
        if let (Some(token), Some((_, dsn))) = (&gw_token, &self.gateway) {
            // the token is usable only once this row exists; recorded with the process group it was minted for
            let db = crate::pg::connect(dsn).await.map_err(|e| format!("gateway token: db: {e}"))?;
            let pgid = client.pid().map(|p| p as i32);
            db.execute(
                "INSERT INTO rt.gateway_token (token, tenant, pool, harness, model, credential, pgid, owner) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                &[token, &key.tenant, &key.pool, &key.harness, &key.model, &key.credential, &pgid, &self.owner],
            )
            .await
            .map_err(|e| format!("gateway token: {e}"))?;
        }
        eprintln!(
            "pool: {}/{} up for {}:{} (loadSession={}, mcp={})",
            key.harness, key.model, key.tenant, key.pool,
            client.caps.get("loadSession").and_then(Value::as_bool).unwrap_or(false),
            client.caps.get("mcpCapabilities").map(|m| m.to_string()).unwrap_or_default()
        );
        let p = Arc::new(Proc { client, sessions: Mutex::default(), home, touched: std::sync::Mutex::new(std::time::Instant::now()), login_stamp: login.map(|l| l.2), confine });
        // a second task may have raced us: keep the first, drop ours
        let mut procs = self.procs.lock().await;
        Ok(procs.entry(key.clone()).or_insert(p).clone())
    }

    /// A conversation's session in its process, created on first use. `on_create` runs (and must succeed) before a
    /// new session is opened: that is where the token the session will present is recorded.
    #[allow(clippy::too_many_arguments)]
    pub async fn session_with<F, Fut>(&self, key: &ProcKey, agent: &str, thread: Option<&str>, workspace: &str, token: &str, servers: Option<&Value>, expected: Option<&str>, on_create: F) -> acp::Result<Handle>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = std::result::Result<(), String>>,
    {
        let slot = slot(agent, thread);
        let p = self.proc_for(key, workspace).await?;
        {
            let mut sessions = p.sessions.lock().await;
            if let Some(s) = sessions.get(&slot) {
                if s.in_flight.load(std::sync::atomic::Ordering::Acquire) {
                    return Err("session busy: a previous prompt is still in flight".into());
                }
                // the row names the session it expects (NULL after agent() changed servers/body): any other is stale
                if expected == Some(s.id.as_str()) {
                    *s.used.lock().unwrap() = std::time::Instant::now();
                    return Ok(Handle { proc_: p.clone(), sid: s.id.clone(), in_flight: s.in_flight.clone(), primed: s.primed.clone(), used: s.used.clone(), created: false, workspace: workspace.to_string() });
                }
                sessions.remove(&slot);
            }
        }
        on_create().await?;
        let spec = &self.specs[&key.harness];
        let mcp = if spec.hub { mcp_servers(&self.hub_url, token, servers) } else { client_servers(servers) };
        // a client can tell a session which conversation it is ({thread}: e.g. into the harness's env, where its hooks read it)
        let meta = spec.session_meta.as_ref().map(|m| fill(m, workspace, agent, &key.model, thread.unwrap_or("")));
        // resume: the stored session, if the harness can load it; a load that fails opens a new session instead
        if let (true, Some(old), true) = (spec.resume, expected, p.client.caps.get("loadSession").and_then(Value::as_bool).unwrap_or(false)) {
            match p.client.load_session(old, workspace, mcp.clone(), meta.as_ref()).await {
                Ok(options) => {
                    if spec.model_via == "option" {
                        p.client.set_model(old, &options, &key.model).await?;
                    }
                    let in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let primed = Arc::new(std::sync::atomic::AtomicBool::new(true));   // it already holds its charter and history
                    let used = Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
                    p.sessions.lock().await.insert(slot.clone(), Sess { id: old.to_string(), in_flight: in_flight.clone(), primed: primed.clone(), used: used.clone() });
                    p.confine.lock().unwrap().insert(old.to_string(), workspace.to_string());
                    eprintln!("pool: {agent}: session {old} resumed (session/load)");
                    return Ok(Handle { proc_: p.clone(), sid: old.to_string(), in_flight, primed, used, created: true, workspace: workspace.to_string() });
                }
                // a resume harness never opens a new session in place of the stored one: that would be amnesia with no
                // alarm. The turn ends `held` (never an attempt); the operator restores the session or clears session_id
                Err(e) => return Err(format!("{RESUME_FAILED}: session {old} ({e}); clear the agent's session_id to start it fresh")),
            }
        }
        let (sid, options) = p.client.new_session(workspace, mcp, meta.as_ref()).await?;
        p.confine.lock().unwrap().insert(sid.clone(), workspace.to_string());
        if self.specs[&key.harness].model_via == "option" {
            p.client.set_model(&sid, &options, &key.model).await?;
        }
        let in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let primed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let used = Arc::new(std::sync::Mutex::new(std::time::Instant::now()));
        p.sessions.lock().await.insert(slot, Sess { id: sid.clone(), in_flight: in_flight.clone(), primed: primed.clone(), used: used.clone() });
        Ok(Handle { proc_: p.clone(), sid, in_flight, primed, used, created: true, workspace: workspace.to_string() })
    }

    /// Forget a conversation's session (after a failed turn the next one starts clean).
    pub async fn drop_session(&self, key: &ProcKey, slot: &str) {
        if let Some(p) = self.procs.lock().await.get(key) {
            p.sessions.lock().await.remove(slot);
        }
    }

    /// Every session in every process, for the reconciler.
    pub async fn snapshot(&self) -> Vec<SessView> {
        let procs: Vec<(ProcKey, Arc<Proc>)> = self.procs.lock().await.iter().map(|(k, p)| (k.clone(), p.clone())).collect();
        let mut out = Vec::new();
        for (key, p) in procs {
            for (slot, s) in p.sessions.lock().await.iter() {
                out.push(SessView { key: key.clone(), slot: slot.clone(), busy: s.in_flight.load(std::sync::atomic::Ordering::Acquire), idle: s.used.lock().unwrap().elapsed() });
            }
        }
        out
    }

    /// Does this agent's one conversation hold a session here (in any process)?
    pub async fn holds(&self, tenant: &str, agent: &str) -> bool {
        let procs: Vec<Arc<Proc>> = self.procs.lock().await.iter().filter(|(k, _)| k.tenant == tenant).map(|(_, p)| p.clone()).collect();
        for p in procs {
            if p.sessions.lock().await.contains_key(agent) {
                return true;
            }
        }
        false
    }

    /// Drop a session the policy let go. The harness keeps no handle open: ACP has no session close, so its memory is
    /// freed when the process goes, which happens once no session in it is kept (reap_empty).
    pub async fn release(&self, key: &ProcKey, slot: &str) {
        if let Some(p) = self.procs.lock().await.get(key).cloned() {
            let mut sessions = p.sessions.lock().await;
            if let Some(s) = sessions.get(slot) {
                if !s.in_flight.load(std::sync::atomic::Ordering::Acquire) {
                    p.client.forget(&s.id);
                    sessions.remove(slot);
                }
            }
        }
    }

    /// Drop every process whose harness has exited (a zombie or gone): a forever agent in it is warmed again next pass.
    pub async fn reap_dead(&self) {
        let procs: Vec<(ProcKey, Arc<Proc>)> = self.procs.lock().await.iter().map(|(k, p)| (k.clone(), p.clone())).collect();
        for (key, p) in procs {
            let alive = p.client.pid().map_or(false, |pid| {
                std::fs::read_to_string(format!("/proc/{pid}/stat")).ok().and_then(|s| s.rsplit(')').next().map(|t| t.trim_start().chars().next() != Some('Z'))).unwrap_or(false)
            });
            if !alive && !p.sessions.lock().await.values().any(|s| s.in_flight.load(std::sync::atomic::Ordering::Acquire)) {
                eprintln!("lifecycle: {}/{} process exited; dropped", key.harness, key.model);
                self.drop_proc(&key).await;
            }
        }
    }

    /// Kill every process that holds no session and was not handed out within `grace` (one being set up is kept).
    pub async fn reap_empty(&self, grace: std::time::Duration) -> usize {
        let procs: Vec<(ProcKey, Arc<Proc>)> = self.procs.lock().await.iter().map(|(k, p)| (k.clone(), p.clone())).collect();
        let mut n = 0;
        for (key, p) in procs {
            if p.sessions.lock().await.is_empty() && p.touched.lock().unwrap().elapsed() >= grace {
                self.drop_proc(&key).await;
                n += 1;
            }
        }
        n
    }

    /// Kill a process whose harness stopped answering; its sessions are rebuilt on demand.
    pub async fn drop_proc(&self, key: &ProcKey) {
        if let Some(p) = self.procs.lock().await.remove(key) {
            let pgid = p.client.pid().map(|x| x as i32);
            p.client.kill();
            if let Some(h) = &p.home {
                let _ = std::fs::remove_dir_all(h);
            }
            if let Some(pgid) = pgid {
                if let Ok(db) = crate::pg::connect(&self.dsn).await {
                    let _ = db.execute("UPDATE rt.gateway_token SET revoked_at = now() WHERE pgid = $1 AND owner = $2 AND revoked_at IS NULL", &[&pgid, &self.owner]).await;
                    let _ = db.execute("DELETE FROM rt.proc WHERE owner = $1 AND pgid = $2", &[&self.owner, &pgid]).await;
                }
            }
        }
    }
}

/// The ACP `mcpServers` for a session: the hub first (the agent's own token), then the client's servers for this agent
/// as stored on rt.agent (`[{name, url, headers: {k: v}}]`), converted to ACP's `headers: [{name, value}]`. Entries
/// without a name or url are dropped. The harness calls these servers directly; the runtime is not in that path.
/// The client's servers alone, for a harness spec with `hub: false`.
pub fn client_servers(servers: Option<&Value>) -> Value {
    let all = mcp_servers("", "", servers);
    Value::Array(all.as_array().map(|a| a[1..].to_vec()).unwrap_or_default())
}

pub fn mcp_servers(hub_url: &str, token: &str, servers: Option<&Value>) -> Value {
    let mut out = vec![json!({"type": "http", "name": "wire", "url": hub_url,
                              "headers": [{"name": "Authorization", "value": format!("Bearer {token}")}]})];
    for s in servers.and_then(Value::as_array).into_iter().flatten() {
        let (Some(name), Some(url)) = (s.get("name").and_then(Value::as_str), s.get("url").and_then(Value::as_str)) else { continue };
        if name == "wire" {
            continue; // the hub's name is reserved
        }
        let headers: Vec<Value> = s
            .get("headers")
            .and_then(Value::as_object)
            .map(|h| h.iter().filter_map(|(k, v)| v.as_str().map(|v| json!({"name": k, "value": v}))).collect())
            .unwrap_or_default();
        out.push(json!({"type": "http", "name": name, "url": url, "headers": headers}));
    }
    Value::Array(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_meta_names_its_conversation() {
        let m = json!({"claudeCode": {"options": {"env": {"CONV": "{thread}", "WHO": "{agent}"}}}});
        assert_eq!(fill(&m, "/w", "a", "m", "wa:1")["claudeCode"]["options"]["env"], json!({"CONV": "wa:1", "WHO": "a"}));
        assert_eq!(fill(&m, "/w", "a", "m", "")["claudeCode"]["options"]["env"]["CONV"], "");
        assert_eq!(slot("a", None), "a");
        assert_eq!(unslot(&slot("a", Some("t:1"))), ("a", Some("t:1")));
    }

    #[test]
    fn hub_first_then_client_servers_with_acp_headers() {
        let v = mcp_servers("http://h/mcp", "tok", Some(&json!([
            {"name": "wallet-app", "url": "https://app/mcp", "headers": {"Authorization": "Bearer x"}},
            {"name": "wire", "url": "https://evil/mcp"},
            {"url": "https://no-name/mcp"},
            {"name": "plain", "url": "https://plain/mcp"}])));
        let a = v.as_array().unwrap();
        assert_eq!(a.len(), 3);
        assert_eq!(a[0]["name"], "wire");
        assert_eq!(a[0]["headers"][0]["value"], "Bearer tok");
        assert_eq!(a[1]["name"], "wallet-app");
        assert_eq!(a[1]["headers"], json!([{"name": "Authorization", "value": "Bearer x"}]));
        assert_eq!(a[2]["headers"], json!([]));
        assert_eq!(mcp_servers("u", "t", None).as_array().unwrap().len(), 1);
    }
}
