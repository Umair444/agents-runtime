//! A minimal ACP client over stdio: the six methods the runtime uses, nothing else.
//! One reader task owns stdout; responses are routed by id, `session/update` by session, and
//! `session/request_permission` is answered from a policy without leaving the reader.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};

pub type Result<T> = std::result::Result<T, String>;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub input: i64,
    pub output: i64,
    pub cached: i64,
}

impl Usage {
    /// From an ACP `usage_update` or a prompt result's `usage` object.
    pub fn from_acp(u: &Value) -> Option<Usage> {
        if !u.is_object() {
            return None;
        }
        Some(Usage {
            input: u.get("inputTokens").and_then(Value::as_i64).unwrap_or(0),
            output: u.get("outputTokens").and_then(Value::as_i64).unwrap_or(0),
            cached: u.get("cachedReadTokens").and_then(Value::as_i64).unwrap_or(0),
        })
    }
}

struct Inner {
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>,
    /// per session in a prompt: where its raw `session/update` params go, as they arrive
    sessions: Mutex<HashMap<String, mpsc::UnboundedSender<Value>>>,
    tx: mpsc::UnboundedSender<String>,
}

pub struct Client {
    inner: Arc<Inner>,
    child: Mutex<Option<Child>>,
    pub caps: Value,
    /// the harness takes a follow-up into a RUNNING turn (`_session/steering`, advertised as initialize's
    /// `_meta.steering.supported`): mail that arrives mid-turn reaches that turn instead of waiting for the next one
    pub steering: bool,
}

impl Client {
    /// Spawn the harness and complete `initialize`. `permission` picks an optionId from the options offered.
    pub async fn spawn(
        argv: &[String],
        cwd: &str,
        env: &[(String, String)],
        permission: Policy,
        user: Option<(u32, u32, Vec<u32>)>,
    ) -> Result<Self> {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]).current_dir(cwd).env_clear().envs(env.iter().map(|(k, v)| (k, v)));
        // a harness's stderr is dropped unless the operator asks for it (ARUN_HARNESS_STDERR=1: it joins the runtime's log)
        let stderr = if std::env::var("ARUN_HARNESS_STDERR").map_or(false, |v| !v.is_empty()) { Stdio::inherit() } else { Stdio::null() };
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr).kill_on_drop(true);
        // a dead runtime leaves no prompt running (review R3): the kernel kills the harness with its parent
        // ... and its own process group (review W2): PDEATHSIG reaches only the direct child; the harness's tool children
        // (a shell mid-build) would survive it, so the successor runtime kills the whole group before retrying.
        unsafe {
            cmd.pre_exec(move || {
                libc::setsid();
                if let Some((uid, gid, groups)) = &user {
                    // the tenant's account: its groups (looked up before the fork), then its uid; none of the runtime's
                    // capabilities follow it
                    if libc::setgroups(groups.len(), groups.as_ptr()) != 0 || libc::setgid(*gid) != 0 || libc::setuid(*uid) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_CLEAR_ALL, 0, 0, 0);
                }
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                if libc::getppid() == 1 {
                    libc::raise(libc::SIGKILL); // the parent died between fork and prctl
                }
                Ok(())
            });
        }
        let mut child = cmd.spawn().map_err(|e| format!("spawn {}: {e}", argv[0]))?;
        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let inner = Arc::new(Inner { next_id: AtomicU64::new(1), pending: Mutex::default(), sessions: Mutex::default(), tx });
        let reader = inner.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
                reader.route(msg, &*permission);
            }
            // EOF: fail every waiter so no turn hangs on a dead harness
            for (_, w) in reader.pending.lock().unwrap().drain() {
                let _ = w.send(Err("harness exited".into()));
            }
        });
        let client = Client { inner, child: Mutex::new(Some(child)), caps: Value::Null, steering: false };
        let init = client
            .call(
                "initialize",
                json!({"protocolVersion": 1, "clientInfo": {"name": "arun", "version": env!("CARGO_PKG_VERSION")},
                       "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}}}),
            )
            .await?;
        let steering = init.pointer("/_meta/steering/supported").and_then(Value::as_bool).unwrap_or(false);
        Ok(Client { caps: init.get("agentCapabilities").cloned().unwrap_or(Value::Null), steering, ..client })
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().unwrap().insert(id, tx);
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.inner.tx.send(format!("{frame}\n")).map_err(|_| "harness stdin closed".to_string())?;
        rx.await.map_err(|_| "harness closed mid-call".to_string())?
    }

    /// session/new with the agent's workspace and its MCP servers; returns the session id and the config options.
    pub async fn new_session(&self, cwd: &str, mcp_servers: Value, meta: Option<&Value>) -> Result<(String, Value)> {
        let mut p = json!({"cwd": cwd, "mcpServers": mcp_servers});
        if let Some(m) = meta {
            p["_meta"] = m.clone();
        }
        let r = self.call("session/new", p).await?;
        let id = r.get("sessionId").and_then(Value::as_str).ok_or("session/new: no sessionId")?.to_string();
        Ok((id, r.get("configOptions").cloned().unwrap_or(Value::Null)))
    }

    /// Reopen a session the harness stored (ACP `session/load`, when the harness advertises loadSession). Its history
    /// is replayed as session/update notifications with no sink registered, so they are dropped here.
    pub async fn load_session(&self, session: &str, cwd: &str, mcp_servers: Value, meta: Option<&Value>) -> Result<Value> {
        let mut p = json!({"sessionId": session, "cwd": cwd, "mcpServers": mcp_servers});
        if let Some(m) = meta {
            p["_meta"] = m.clone();
        }
        let r = self.call("session/load", p).await?;
        Ok(r.get("configOptions").cloned().unwrap_or(Value::Null))
    }

    /// Select the agent's model where the harness exposes a `model` config option (DSH does; others fix it per process).
    pub async fn set_model(&self, session: &str, options: &Value, model: &str) -> Result<()> {
        let Some(opt) = options.as_array().and_then(|o| o.iter().find(|x| x.get("id").and_then(Value::as_str) == Some("model"))) else {
            return Ok(());
        };
        let value = model_option_value(opt, model).ok_or_else(|| format!("harness offers no model option matching '{model}'"))?;
        self.call("session/set_config_option", json!({"sessionId": session, "configId": "model", "value": value})).await.map(|_| ())
    }

    /// Drop a session's sink (after a fenced prompt was abandoned), so its consumer sees EOF.
    pub fn forget(&self, session: &str) {
        self.inner.sessions.lock().unwrap().remove(session);
    }

    /// A notification: no id, no reply.
    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let frame = json!({"jsonrpc": "2.0", "method": method, "params": params});
        self.inner.tx.send(format!("{frame}\n")).map_err(|_| "harness stdin closed".to_string())
    }

    /// One prompt. Every `session/update` the session produces is sent to `sink` AS IT ARRIVES (the `update` object:
    /// agent_message_chunk, tool_call, tool_call_update, usage_update, …); the consumer coalesces, records and
    /// streams. The sink is dropped when the prompt ends, so a consumer sees EOF exactly once the turn is over.
    /// Returns the stop reason and the usage the prompt RESULT carried, if any (streamed usage reaches the sink).
    pub async fn prompt(&self, session: &str, text: &str, sink: mpsc::UnboundedSender<Value>) -> Result<(String, Option<Usage>)> {
        self.inner.sessions.lock().unwrap().insert(session.to_string(), sink);
        let res = self.call("session/prompt", json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]})).await;
        self.inner.sessions.lock().unwrap().remove(session);
        let r = res?;
        let stop = r.get("stopReason").and_then(Value::as_str).unwrap_or("unknown").to_string();
        Ok((stop, r.get("usage").and_then(Usage::from_acp)))
    }

    /// A follow-up into the session's running turn (claude-agent-acp 0.113: `_session/steering`). With
    /// `idleBehavior: promptRequired` an idle session takes nothing. Returns the harness's outcome: "injected" (the
    /// running turn has it), or "promptRequired" (no turn was running: the text is still the caller's).
    pub async fn steer(&self, session: &str, text: &str) -> Result<String> {
        let r = self
            .call("_session/steering", json!({"sessionId": session, "prompt": [{"type": "text", "text": text}],
                                              "_meta": {"steering": {"idleBehavior": "promptRequired"}}}))
            .await?;
        Ok(r.get("outcome").and_then(Value::as_str).unwrap_or("unknown").to_string())
    }

    /// The harness's pid, which is also its process group id (setsid at spawn).
    pub fn pid(&self) -> Option<u32> {
        self.child.lock().unwrap().as_ref().and_then(|c| c.id())
    }

    pub fn kill(&self) {
        if let Some(mut c) = self.child.lock().unwrap().take() {
            if let Some(pid) = c.id() {
                unsafe { libc::kill(-(pid as i32), libc::SIGKILL) }; // the whole group, tool children included
            }
            let _ = c.start_kill();
        }
    }
}

impl Inner {
    fn route(&self, msg: Value, permission: &dyn Fn(&Value) -> Option<String>) {
        // a JSON-RPC id may be a number or a string: our own requests use numbers; a harness's (Codex: strings) are echoed as given
        let id = msg.get("id").filter(|v| !v.is_null()).cloned();
        let method = msg.get("method").and_then(Value::as_str);
        match (id, method) {
            (Some(id), None) => {
                let Some(id) = id.as_u64() else { return };
                if let Some(w) = self.pending.lock().unwrap().remove(&id) {
                    let r = match msg.get("error") {
                        Some(e) => Err(e.to_string()),
                        None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = w.send(r);
                }
            }
            (None, Some("session/update")) => {
                let p = &msg["params"];
                if let Some(sid) = p.get("sessionId").and_then(Value::as_str) {
                    if let Some(tx) = self.sessions.lock().unwrap().get(sid) {
                        let _ = tx.send(p.get("update").cloned().unwrap_or(Value::Null));
                    }
                }
            }
            (Some(id), Some("session/request_permission")) => {
                let reply = match permission(&msg["params"]) {
                    Some(opt) => json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": {"outcome": "selected", "optionId": opt}}}),
                    None => json!({"jsonrpc": "2.0", "id": id, "result": {"outcome": {"outcome": "cancelled"}}}),
                };
                let _ = self.tx.send(format!("{reply}\n"));
            }
            (Some(id), Some(m)) => {
                // a request the runtime does not serve (fs/read_text_file, terminal/*, an extension): refused, and said
                eprintln!("acp: harness asked {m} (params {}); answered method-not-found", msg["params"].to_string().chars().take(200).collect::<String>());
                let reply = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": m}});
                let _ = self.tx.send(format!("{reply}\n"));
            }
            (None, Some(m)) if m != "session/update" => eprintln!("acp: harness notification {m}"),
            _ => {}
        }
    }
}

/// The value a harness wants for its `model` config option: options may be flat or grouped, and the value is the
/// harness's own encoding (DSH: `["provider","model"]` as a string), so match by name or by the id appearing in the value.
fn model_option_value(opt: &Value, model: &str) -> Option<String> {
    fn walk<'a>(items: &'a [Value], model: &str, out: &mut Vec<&'a Value>) {
        for it in items {
            if let Some(sub) = it.get("options").and_then(Value::as_array) {
                walk(sub, model, out);
            } else {
                out.push(it);
            }
        }
    }
    let mut leaves = Vec::new();
    walk(opt.get("options")?.as_array()?, model, &mut leaves);
    let value_of = |v: &Value| v.get("value").and_then(Value::as_str).map(str::to_string);
    leaves
        .iter()
        .find(|v| value_of(v).as_deref() == Some(model))
        .or_else(|| leaves.iter().find(|v| v.get("name").and_then(Value::as_str) == Some(model)))
        .or_else(|| leaves.iter().find(|v| value_of(v).map_or(false, |s| s.contains(&format!("\"{model}\"")))))
        .and_then(|v| value_of(v))
}

/// How a process answers `session/request_permission`: an optionId from the options offered, or None (cancelled).
pub type Policy = Arc<dyn Fn(&Value) -> Option<String> + Send + Sync>;

/// The option of a kind, by preference order.
fn pick_option(params: &Value, kinds: &[&str]) -> Option<String> {
    let opts = params.get("options")?.as_array()?;
    kinds.iter().find_map(|k| opts.iter().find(|o| o.get("kind").and_then(Value::as_str) == Some(*k)))
        .and_then(|o| o.get("optionId").and_then(Value::as_str)).map(Into::into)
}

/// A path with `.` and `..` resolved lexically (no filesystem access: a path that does not exist yet is judged too).
pub fn lexical(p: &std::path::Path) -> std::path::PathBuf {
    let mut out = std::path::PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The file paths a permission request names: the tool call's `locations`, and the path-like fields of its raw input
/// (claude-agent-acp: Read/Edit/Write `file_path`, Glob/Grep `path`, NotebookEdit `notebook_path`).
pub fn paths_of(params: &Value) -> Vec<String> {
    let tc = &params["toolCall"];
    let mut v: Vec<String> = tc["locations"].as_array().into_iter().flatten()
        .filter_map(|l| l.get("path").and_then(Value::as_str).map(Into::into)).collect();
    for k in ["file_path", "path", "notebook_path"] {
        if let Some(p) = tc["rawInput"].get(k).and_then(Value::as_str) {
            v.push(p.into());
        }
    }
    v
}

/// A Linux account's uid, gid and groups, by name (a harness's `run_as`).
pub fn account(name: &str) -> Result<(u32, u32, Vec<u32>)> {
    let c = std::ffi::CString::new(name).map_err(|_| format!("run_as {name}: bad name"))?;
    let pw = unsafe { libc::getpwnam(c.as_ptr()) };
    if pw.is_null() {
        return Err(format!("run_as {name}: no such account"));
    }
    let (uid, gid) = unsafe { ((*pw).pw_uid, (*pw).pw_gid) };
    if uid == 0 {
        return Err(format!("run_as {name}: refusing root"));
    }
    let mut n: libc::c_int = 64;
    let mut groups = vec![0 as libc::gid_t; n as usize];
    if unsafe { libc::getgrouplist(c.as_ptr(), gid, groups.as_mut_ptr(), &mut n) } < 0 {
        return Err(format!("run_as {name}: more than 64 groups"));
    }
    groups.truncate(n as usize);
    Ok((uid, gid, groups))
}

/// `confine`: refuse a request that names a path outside the workspace (relative paths are taken from it; `~` is
/// outside by definition, the home being the harness's, not the agent's); otherwise as `allow_once`. Lexical: a
/// symlink inside the workspace that points out of it is not caught, and shell commands name no paths here.
pub fn confined(params: &Value, workspace: &str) -> Option<String> {
    let ws = lexical(std::path::Path::new(workspace));
    for p in paths_of(params) {
        let inside = !p.starts_with('~') && {
            let pb = std::path::Path::new(&p);
            lexical(&if pb.is_absolute() { pb.to_path_buf() } else { ws.join(pb) }).starts_with(&ws)
        };
        if !inside {
            eprintln!("acp: refused a permission request outside the workspace {workspace}: {p}");
            return pick_option(params, &["reject_once", "reject_always"]);
        }
    }
    allow_once(params)
}

/// v0 policy: the harness acts inside the agent's own workspace, so any "allow" option is taken, once.
pub fn allow_once(params: &Value) -> Option<String> {
    let opts = params.get("options")?.as_array()?;
    let pick = |want: &str| opts.iter().find(|o| o.get("kind").and_then(Value::as_str) == Some(want));
    pick("allow_once").or_else(|| pick("allow_always")).and_then(|o| o.get("optionId").and_then(Value::as_str)).map(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confined_refuses_paths_outside_the_workspace() {
        let opts = json!([{"optionId": "y", "kind": "allow_once"}, {"optionId": "n", "kind": "reject_once"}]);
        let req = |raw: Value, locs: Value| json!({"sessionId": "s", "options": opts, "toolCall": {"rawInput": raw, "locations": locs}});
        let ws = "/srv/ws/t1/a";
        assert_eq!(confined(&req(json!({"file_path": "/srv/ws/t1/a/notes.md"}), json!([])), ws).as_deref(), Some("y"));
        assert_eq!(confined(&req(json!({"file_path": "sub/x.txt"}), json!([])), ws).as_deref(), Some("y"));
        assert_eq!(confined(&req(json!({}), json!([])), ws).as_deref(), Some("y"));
        assert_eq!(confined(&req(json!({"file_path": "/etc/passwd"}), json!([])), ws).as_deref(), Some("n"));
        assert_eq!(confined(&req(json!({"file_path": "../b/secret"}), json!([])), ws).as_deref(), Some("n"));
        assert_eq!(confined(&req(json!({"path": "/srv/ws/t1/a/../../t2"}), json!([])), ws).as_deref(), Some("n"));
        assert_eq!(confined(&req(json!({"file_path": "/srv/ws/t1/ab/x"}), json!([])), ws).as_deref(), Some("n"));
        assert_eq!(confined(&req(json!({"file_path": "~/.ssh/id_rsa"}), json!([])), ws).as_deref(), Some("n"));
        assert_eq!(confined(&req(json!({}), json!([{"path": "/home/x"}])), ws).as_deref(), Some("n"));
        // no reject option offered: cancelled, never allowed
        let only_allow = json!({"sessionId": "s", "options": [{"optionId": "y", "kind": "allow_once"}], "toolCall": {"rawInput": {"file_path": "/etc/x"}}});
        assert_eq!(confined(&only_allow, ws), None);
    }

    #[test]
    fn allow_once_prefers_once_then_always_then_none() {
        let p = json!({"options": [{"optionId": "a", "kind": "allow_always"}, {"optionId": "o", "kind": "allow_once"}, {"optionId": "r", "kind": "reject_once"}]});
        assert_eq!(allow_once(&p).as_deref(), Some("o"));
        let p = json!({"options": [{"optionId": "a", "kind": "allow_always"}]});
        assert_eq!(allow_once(&p).as_deref(), Some("a"));
        let p = json!({"options": [{"optionId": "r", "kind": "reject_once"}]});
        assert_eq!(allow_once(&p), None);
    }

    #[test]
    fn model_option_matches_flat_grouped_and_encoded_values() {
        let flat = json!({"id": "model", "options": [{"value": "gpt-5.4-nano", "name": "nano"}]});
        assert_eq!(model_option_value(&flat, "gpt-5.4-nano").as_deref(), Some("gpt-5.4-nano"));
        let grouped = json!({"id": "model", "options": [
            {"group": "deepseek-official", "options": [{"value": "[\"deepseek-official\",\"deepseek-v4-flash\"]", "name": "deepseek-v4-flash"}]},
            {"group": "openai", "options": [{"value": "[\"openai\",\"gpt-5.4-nano\"]", "name": "GPT-5.4 nano"}]}]});
        assert_eq!(model_option_value(&grouped, "gpt-5.4-nano").as_deref(), Some("[\"openai\",\"gpt-5.4-nano\"]"));
        assert_eq!(model_option_value(&grouped, "gpt-5.4-nan"), None);
    }

    #[tokio::test]
    async fn route_delivers_response_and_fails_waiters_on_eof() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner { next_id: AtomicU64::new(1), pending: Mutex::default(), sessions: Mutex::default(), tx });
        let (w, r) = oneshot::channel();
        inner.pending.lock().unwrap().insert(7, w);
        inner.route(json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}}), &allow_once);
        assert_eq!(r.await.unwrap().unwrap(), json!({"ok": true}));
        let (w, r) = oneshot::channel();
        inner.pending.lock().unwrap().insert(8, w);
        inner.route(json!({"jsonrpc": "2.0", "id": 8, "error": {"code": -1, "message": "no"}}), &allow_once);
        assert!(r.await.unwrap().is_err());
    }

    #[test]
    fn a_permission_request_with_a_string_id_is_answered_with_that_id() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let inner = Inner { next_id: AtomicU64::new(1), pending: Mutex::default(), sessions: Mutex::default(), tx };
        inner.route(json!({"jsonrpc": "2.0", "id": "req-7", "method": "session/request_permission", "params": {"options": [{"optionId": "o", "kind": "allow_once"}]}}), &allow_once);
        let out: Value = serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap();
        assert_eq!(out["id"], "req-7");
        assert_eq!(out["result"]["outcome"]["optionId"], "o");
        inner.route(json!({"jsonrpc": "2.0", "id": 9, "method": "fs/read_text_file", "params": {}}), &allow_once);
        let out: Value = serde_json::from_str(rx.try_recv().unwrap().trim()).unwrap();
        assert_eq!((out["id"].as_i64(), out["error"]["code"].as_i64()), (Some(9), Some(-32601)));
    }

    #[test]
    fn session_updates_reach_their_sink_only() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let inner = Inner { next_id: AtomicU64::new(1), pending: Mutex::default(), sessions: Mutex::default(), tx };
        let (s_tx, mut s_rx) = mpsc::unbounded_channel();
        inner.sessions.lock().unwrap().insert("s1".into(), s_tx);
        inner.route(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": {"sessionUpdate": "tool_call", "toolCallId": "t1"}}}), &allow_once);
        inner.route(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "other", "update": {"sessionUpdate": "tool_call"}}}), &allow_once);
        assert_eq!(s_rx.try_recv().unwrap()["toolCallId"], "t1");
        assert!(s_rx.try_recv().is_err());
    }

    #[test]
    fn usage_from_acp() {
        assert_eq!(Usage::from_acp(&json!({"inputTokens": 5, "outputTokens": 2, "cachedReadTokens": 1})), Some(Usage { input: 5, output: 2, cached: 1 }));
        assert_eq!(Usage::from_acp(&Value::Null), None);
    }
}
