//! Harness processes, one per (tenant, pool, harness, model), each hosting one ACP session per agent.
//! A session is created on an agent's first turn in that process; the agent's hub token is minted then.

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
}

pub struct Sess {
    pub id: String,
    /// set while a prompt is in flight; a busy session is never handed to a second turn (review R5)
    pub in_flight: Arc<std::sync::atomic::AtomicBool>,
}

pub struct Proc {
    pub client: Client,
    /// agent → its session in this process
    pub sessions: Mutex<HashMap<String, Sess>>,
}

pub struct Pool {
    specs: HashMap<String, HarnessSpec>,
    procs: Mutex<HashMap<ProcKey, Arc<Proc>>>,
    hub_url: String,
}

impl Pool {
    pub fn new(specs: HashMap<String, HarnessSpec>, hub_url: String) -> Self {
        Pool { specs, procs: Mutex::default(), hub_url }
    }

    pub fn has(&self, harness: &str) -> bool {
        self.specs.contains_key(harness)
    }

    pub fn streams(&self, harness: &str) -> bool {
        self.specs.get(harness).map_or(true, |s| s.streams)
    }

    async fn proc_for(&self, key: &ProcKey, cwd: &str) -> acp::Result<Arc<Proc>> {
        if let Some(p) = self.procs.lock().await.get(key) {
            return Ok(p.clone());
        }
        let spec = self.specs.get(&key.harness).ok_or_else(|| format!("no harness spec '{}'", key.harness))?;
        let mut env: Vec<(String, String)> = spec.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        for k in &spec.pass {
            if let Ok(v) = std::env::var(k) {
                env.push((k.clone(), v));
            }
        }
        if let Some(name) = spec.model_via.strip_prefix("env:") {
            env.push((name.to_string(), key.model.clone()));
        }
        if !env.iter().any(|(k, _)| k == "PATH") {
            env.push(("PATH".into(), std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into())));
        }
        let client = Client::spawn(&spec.argv, cwd, &env, acp::allow_once).await?;
        eprintln!(
            "pool: {}/{} up for {}:{} (loadSession={}, mcp={})",
            key.harness, key.model, key.tenant, key.pool,
            client.caps.get("loadSession").and_then(Value::as_bool).unwrap_or(false),
            client.caps.get("mcpCapabilities").map(|m| m.to_string()).unwrap_or_default()
        );
        let p = Arc::new(Proc { client, sessions: Mutex::default() });
        // a second task may have raced us: keep the first, drop ours
        let mut procs = self.procs.lock().await;
        Ok(procs.entry(key.clone()).or_insert(p).clone())
    }

    /// The agent's session in its process, created on first use. `on_create` runs (and must succeed) before a new
    /// session is opened: that is where the token the session will present is recorded. Returns (proc, sessionId, created_now).
    pub async fn session_with<F, Fut>(&self, key: &ProcKey, agent: &str, workspace: &str, token: &str, servers: Option<&Value>, on_create: F) -> acp::Result<(Arc<Proc>, String, Arc<std::sync::atomic::AtomicBool>, bool)>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = std::result::Result<(), String>>,
    {
        let p = self.proc_for(key, workspace).await?;
        if let Some(s) = p.sessions.lock().await.get(agent) {
            if s.in_flight.load(std::sync::atomic::Ordering::Acquire) {
                return Err("session busy: a previous prompt is still in flight".into());
            }
            return Ok((p.clone(), s.id.clone(), s.in_flight.clone(), false));
        }
        on_create().await?;
        let mcp = mcp_servers(&self.hub_url, token, servers);
        let (sid, options) = p.client.new_session(workspace, mcp).await?;
        if self.specs[&key.harness].model_via == "option" {
            p.client.set_model(&sid, &options, &key.model).await?;
        }
        let in_flight = Arc::new(std::sync::atomic::AtomicBool::new(false));
        p.sessions.lock().await.insert(agent.to_string(), Sess { id: sid.clone(), in_flight: in_flight.clone() });
        Ok((p.clone(), sid, in_flight, true))
    }

    /// Forget an agent's session (after a failed turn the next one starts clean).
    pub async fn drop_session(&self, key: &ProcKey, agent: &str) {
        if let Some(p) = self.procs.lock().await.get(key) {
            p.sessions.lock().await.remove(agent);
        }
    }

    /// Kill a process whose harness stopped answering; its sessions are rebuilt on demand.
    pub async fn drop_proc(&self, key: &ProcKey) {
        if let Some(p) = self.procs.lock().await.remove(key) {
            p.client.kill();
        }
    }
}

/// The ACP `mcpServers` for a session: the hub first (the agent's own token), then the client's servers for this agent
/// as stored on rt.agent (`[{name, url, headers: {k: v}}]`), converted to ACP's `headers: [{name, value}]`. Entries
/// without a name or url are dropped. The harness calls these servers directly; the runtime is not in that path.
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
