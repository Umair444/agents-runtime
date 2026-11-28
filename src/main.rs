//! arun: a wire, a record, and bodies on demand for swarms of agents.
//!   arun migrate                 apply sql/rt.sql (idempotent)
//!   arun run                     the dispatcher and the hub in one process
//!   arun hub                     the hub alone
//!   arun client <tenant> <name>  mint a client token (printed once, never stored in clear anywhere else)
//! Configuration is the environment (see `Cfg::from_env`).

use arun::{dispatch, hub, pg, pool};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const SCHEMA: &str = include_str!("../sql/rt.sql");

struct Cfg {
    dsn: String,
    hub_addr: String,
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
            hub_addr,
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
        "hub" => {
            let l = hub::bind(&cfg.hub_addr).await.unwrap_or_else(|e| die(&format!("hub: {e}")));
            hub::serve(l, cfg.hub()).await.unwrap_or_else(|e| die(&format!("hub: {e}")));
        }
        "run" => {
            let text = std::fs::read_to_string(&cfg.harnesses).unwrap_or_else(|e| die(&format!("{}: {e}", cfg.harnesses.display())));
            let specs: HashMap<String, pool::HarnessSpec> = serde_json::from_str(&text).unwrap_or_else(|e| die(&format!("harnesses.json: {e}")));
            let pool = Arc::new(pool::Pool::new(specs, format!("http://{}/mcp", cfg.hub_addr)));
            let l = hub::bind(&cfg.hub_addr).await.unwrap_or_else(|e| die(&format!("hub: {e}")));
            let h = cfg.hub();
            tokio::spawn(async move {
                if let Err(e) = hub::serve(l, h).await {
                    die(&format!("hub: {e}"));
                }
            });
            dispatch::run(cfg.dispatch, pool).await;
        }
        _ => die("usage: arun migrate | run | hub | client <tenant> <name>"),
    }
}

fn die(msg: &str) -> ! {
    eprintln!("arun: {msg}");
    std::process::exit(1)
}
