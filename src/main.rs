//! arun: a wire, a record, and bodies on demand for swarms of agents.
//!   arun migrate                 apply sql/rt.sql (idempotent)
//!   arun run                     the dispatcher and the hub in one process
//!   arun hub                     the hub alone
//!   arun gateway                 the model gateway alone (it also runs inside `arun run` when ARUN_GATEWAY is set)
//!   arun client <tenant> <name>  mint a client token (printed once)
//!   arun credential <tenant> <name> <base_url> [daily_token_cap]   store a provider key read from STDIN
//! Configuration is the environment (see `Cfg::from_env`).

use arun::{dispatch, gateway, hub, pg, pool};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const SCHEMA: &str = include_str!("../sql/rt.sql");

struct Cfg {
    dsn: String,
    hub_addr: String,
    /// the URL harnesses are given for the hub (ARUN_HUB_URL); defaults to http://<ARUN_HUB>/mcp. Set it when the
    /// hub is reached through another address (a proxy, TLS)
    hub_url: String,
    /// the gateway's listen address; unset = no gateway, credentialed agents are skipped
    gateway_addr: Option<String>,
    harnesses: PathBuf,
    allow_private_servers: bool,
    dispatch: dispatch::Cfg,
}

impl Cfg {
    fn from_env() -> Result<Self, String> {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let dsn = var("ARUN_DSN").ok_or("ARUN_DSN is required")?;
        // the runtime's own directory (harnesses.json, workspaces/), made absolute: a harness gets a workspace as its session cwd
        let home = std::env::current_dir().map_err(|e| e.to_string())?.join(var("ARUN_HOME").unwrap_or_else(|| ".".into()));
        let secs = |k: &str, d: u64| var(k).and_then(|v| v.parse().ok()).unwrap_or(d);
        let hub_addr = var("ARUN_HUB").unwrap_or_else(|| "127.0.0.1:8470".into());
        Ok(Cfg {
            dsn: dsn.clone(),
            hub_url: var("ARUN_HUB_URL").unwrap_or_else(|| format!("http://{hub_addr}/mcp")),
            hub_addr,
            gateway_addr: var("ARUN_GATEWAY"),
            harnesses: PathBuf::from(var("ARUN_HARNESSES").unwrap_or_else(|| home.join("harnesses.json").to_string_lossy().into_owned())),
            allow_private_servers: var("ARUN_ALLOW_PRIVATE_SERVERS").is_some(),
            dispatch: dispatch::Cfg {
                dsn,
                workspaces: var("ARUN_WORKSPACES").map(PathBuf::from).unwrap_or_else(|| home.join("workspaces")),
                slots: var("ARUN_SLOTS").and_then(|v| v.parse().ok()).unwrap_or(4),
                lease: Duration::from_secs(secs("ARUN_LEASE_S", 60)),
                max_turn: Duration::from_secs(secs("ARUN_MAX_TURN_S", 900)),
                max_attempts: var("ARUN_MAX_ATTEMPTS").and_then(|v| v.parse().ok()).unwrap_or(3),
                poll: Duration::from_millis(secs("ARUN_POLL_MS", 100)),
                owner: format!("{}-{}-{}", std::fs::read_to_string("/etc/hostname").map(|h| h.trim().to_string()).unwrap_or_else(|_| "host".into()), std::process::id(), &pg::token()[..8]),
                cancel_grace: Duration::from_secs(secs("ARUN_CANCEL_GRACE_S", 20)),
                orphan: Duration::from_secs(secs("ARUN_ORPHAN_S", 15)),
                keep_idle: Duration::from_secs(secs("ARUN_KEEP_IDLE_S", 900)),
            },
        })
    }

    fn hub(&self) -> Arc<hub::Hub> {
        Arc::new(hub::Hub::new(self.dsn.clone(), self.dispatch.lease.as_secs_f64(), self.dispatch.max_turn.as_secs_f64(), self.allow_private_servers))
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("");
    let cfg = match Cfg::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("arun: {e}");
            std::process::exit(2);
        }
    };
    match cmd {
        "migrate" => {
            let db = pg::connect(&cfg.dsn).await.unwrap_or_else(|e| die(&format!("db: {e}")));
            db.batch_execute(SCHEMA).await.unwrap_or_else(|e| die(&format!("migrate: {e}")));
            eprintln!("arun: rt schema applied");
        }
        "client" => {
            let (Some(tenant), Some(name)) = (args.get(2), args.get(3)) else { die("usage: arun client <tenant> <name>") };
            let db = pg::connect(&cfg.dsn).await.unwrap_or_else(|e| die(&format!("db: {e}")));
            let token = format!("{}{}", hub::CLIENT_PREFIX, pg::token());
            db.execute("INSERT INTO rt.client (tenant, name, token) VALUES ($1, $2, $3) ON CONFLICT (tenant, name) DO UPDATE SET token = EXCLUDED.token", &[tenant, name, &token])
                .await
                .unwrap_or_else(|e| die(&format!("client: {e}")));
            println!("{token}");
            eprintln!("arun: client {name} of tenant {tenant}: token printed above (a repeat of this command rotates it)");
        }
        "credential" => {
            let (Some(tenant), Some(name), Some(base)) = (args.get(2), args.get(3), args.get(4)) else { die("usage: arun credential <tenant> <name> <base_url> [daily_token_cap|-] [shared]  (the secret is read from stdin)") };
            let cap: Option<i64> = args.get(5).and_then(|v| v.parse().ok());
            let shared = args.get(6).map_or(false, |v| v == "shared");
            let mut secret = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut secret).unwrap_or_else(|e| die(&format!("stdin: {e}")));
            let secret = secret.trim().to_string();
            if secret.is_empty() {
                die("no secret on stdin");
            }
            let db = pg::connect(&cfg.dsn).await.unwrap_or_else(|e| die(&format!("db: {e}")));
            db.execute(
                "INSERT INTO rt.credential (tenant, name, base_url, secret, daily_token_cap, shared) VALUES ($1, $2, $3, $4, $5, $6) \
                 ON CONFLICT (tenant, name) DO UPDATE SET base_url = EXCLUDED.base_url, secret = EXCLUDED.secret, daily_token_cap = EXCLUDED.daily_token_cap, shared = EXCLUDED.shared",
                &[tenant, name, base, &secret, &cap, &shared],
            )
            .await
            .unwrap_or_else(|e| die(&format!("credential: {e}")));
            eprintln!("arun: credential {name} of tenant {tenant} stored ({} chars, never printed){}", secret.len(), if shared { ", shared with every client of the tenant" } else { ", operator-only until shared" });
        }
        "gateway" => {
            let addr = cfg.gateway_addr.clone().unwrap_or_else(|| "127.0.0.1:8480".into());
            let l = gateway::bind(&addr).await.unwrap_or_else(|e| die(&format!("gateway: {e}")));
            gateway::serve(l, Arc::new(gateway::Gateway::new(cfg.dsn.clone()))).await.unwrap_or_else(|e| die(&format!("gateway: {e}")));
        }
        "hub" => {
            let l = hub::bind(&cfg.hub_addr).await.unwrap_or_else(|e| die(&format!("hub: {e}")));
            hub::serve(l, cfg.hub()).await.unwrap_or_else(|e| die(&format!("hub: {e}")));
        }
        "run" => {
            let text = std::fs::read_to_string(&cfg.harnesses).unwrap_or_else(|e| die(&format!("{}: {e}", cfg.harnesses.display())));
            let specs: HashMap<String, pool::HarnessSpec> = serde_json::from_str(&text).unwrap_or_else(|e| die(&format!("harnesses.json: {e}")));
            let gw = match &cfg.gateway_addr {
                Some(addr) => {
                    let l = gateway::bind(addr).await.unwrap_or_else(|e| die(&format!("gateway: {e}")));
                    let g = Arc::new(gateway::Gateway::new(cfg.dsn.clone()));
                    tokio::spawn(async move {
                        if let Err(e) = gateway::serve(l, g).await {
                            die(&format!("gateway: {e}"));
                        }
                    });
                    Some((format!("http://{addr}"), cfg.dsn.clone()))
                }
                None => None,
            };
            let pool = Arc::new(pool::Pool::new(specs, cfg.hub_url.clone(), gw, cfg.dispatch.owner.clone(), cfg.dsn.clone()));
            let l = hub::bind(&cfg.hub_addr).await.unwrap_or_else(|e| die(&format!("hub: {e}")));
            let h = cfg.hub();
            tokio::spawn(async move {
                if let Err(e) = hub::serve(l, h).await {
                    die(&format!("hub: {e}"));
                }
            });
            dispatch::run(cfg.dispatch, pool).await;
        }
        _ => die("usage: arun migrate | run | hub | gateway | client <tenant> <name> | credential <tenant> <name> <base_url> [daily_token_cap]"),
    }
}

fn die(msg: &str) -> ! {
    eprintln!("arun: {msg}");
    std::process::exit(1)
}
