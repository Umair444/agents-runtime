//! `arun doctor`: read-only checks of what `arun run` needs. One `ok`/`FAIL` line per check on stdout; the exit
//! status is 1 when any check failed. It writes nothing: the database is only read, a port is probed by binding it
//! for an instant (or, when taken, by asking whoever holds it whether it is arun).

use crate::{load_harnesses, Cfg};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const TIMEOUT: Duration = Duration::from_secs(5);

struct Report {
    failed: usize,
}

impl Report {
    fn ok(&mut self, what: &str, msg: &str) {
        println!("ok    {what:<9} {msg}");
    }
    fn fail(&mut self, what: &str, msg: &str) {
        self.failed += 1;
        println!("FAIL  {what:<9} {msg}");
    }
    fn skip(&mut self, what: &str, msg: &str) {
        println!("--    {what:<9} {msg}");
    }
}

pub async fn run(cfg: &Cfg, have_dsn: bool) -> i32 {
    let mut r = Report { failed: 0 };
    println!("arun {} doctor", env!("CARGO_PKG_VERSION"));
    config(&mut r);
    database(&mut r, cfg, have_dsn).await;
    harnesses(&mut r, &cfg.harnesses);
    port(&mut r, "hub", &cfg.hub_addr, Probe::Hub).await;
    match &cfg.gateway_addr {
        Some(a) => port(&mut r, "gateway", a, Probe::Gateway).await,
        None => r.skip("gateway", "ARUN_GATEWAY unset: `arun run` starts no gateway (credentialed agents are skipped)"),
    }
    if r.failed == 0 {
        println!("all checks passed");
        0
    } else {
        println!("{} check{} failed", r.failed, if r.failed == 1 { "" } else { "s" });
        1
    }
}

/// The configuration file `arun init` writes: when present, readable by its owner alone (it holds the DSN).
fn config(r: &mut Report) {
    use std::os::unix::fs::PermissionsExt;
    let f = crate::home().join(crate::ENV_FILE);
    match std::fs::metadata(&f) {
        Ok(m) if m.permissions().mode() & 0o077 == 0 => {
            let keys = crate::SUPPLIED.get().map(|k| k.join(", ")).filter(|k| !k.is_empty());
            r.ok("config", &format!("{} supplies {}", f.display(), keys.as_deref().unwrap_or("nothing (the environment sets every key it holds)")))
        }
        Ok(m) => r.fail("config", &format!("{} is mode {:o}, readable by others: chmod 600 {}", f.display(), m.permissions().mode() & 0o777, f.display())),
        Err(_) => r.skip("config", &format!("no {} (the environment alone; `arun init` writes one)", f.display())),
    }
}

async fn database(r: &mut Report, cfg: &Cfg, have_dsn: bool) {
    if !have_dsn {
        r.fail("database", "ARUN_DSN is not set: export ARUN_DSN=postgres://user@127.0.0.1:5432/arun");
        r.skip("schema", "not checked (no database)");
        return;
    }
    let db = match tokio::time::timeout(TIMEOUT, arun::pg::connect(&cfg.dsn)).await {
        Ok(Ok(db)) => db,
        Ok(Err(e)) => return fail_db(r, &chain(&e)),
        Err(_) => return fail_db(r, &format!("no answer in {}s", TIMEOUT.as_secs())),
    };
    let ver = db.query_one("SHOW server_version", &[]).await.map(|row| row.get::<_, String>(0));
    match ver {
        Ok(v) => r.ok("database", &format!("reachable (PostgreSQL {v})")),
        Err(e) => return fail_db(r, &e.to_string()),
    }
    let recorded = match recorded(&db).await {
        Ok(None) => return r.fail("schema", "no rt schema: run `arun migrate`"),
        Ok(Some(c)) => c,
        Err(e) => return r.fail("schema", &format!("could not read the catalog: {e}")),
    };
    match schema_verdict(recorded.as_deref(), env!("CARGO_PKG_VERSION")) {
        Ok(m) => r.ok("schema", &m),
        Err(m) => r.fail("schema", &m),
    }
}

/// The comment `arun migrate` writes on the rt schema: None = no rt schema; Some(None) = a schema without one.
pub async fn recorded(db: &arun::pg::Client) -> Result<Option<Option<String>>, arun::pg::Error> {
    let q = "SELECT d.description FROM pg_namespace n LEFT JOIN pg_description d \
             ON d.objoid = n.oid AND d.classoid = 'pg_namespace'::regclass WHERE n.nspname = 'rt'";
    Ok(db.query_opt(q, &[]).await?.map(|row| row.get::<_, Option<String>>(0)))
}

/// The recorded version (`arun <version>`) and how it compares with `mine`, numerically; None = none recorded.
pub fn stamp_order(recorded: Option<&str>, mine: &str) -> Option<(String, std::cmp::Ordering)> {
    let parse = |v: &str| v.split('.').map(|p| p.parse::<u64>().ok()).collect::<Option<Vec<u64>>>();
    let theirs = recorded?.strip_prefix("arun ")?.trim();
    Some((theirs.to_string(), parse(theirs)?.cmp(&parse(mine).unwrap_or_default())))
}

/// The schema's recorded version against this binary's: what doctor says.
fn schema_verdict(recorded: Option<&str>, mine: &str) -> Result<String, String> {
    match stamp_order(recorded, mine) {
        None => Err("no version recorded: run `arun migrate`".into()),
        Some((t, o)) => match o {
            std::cmp::Ordering::Equal => Ok(format!("migrated to {mine}")),
            std::cmp::Ordering::Less => Err(format!("migrated to {t}, this binary is {mine}: run `arun migrate`")),
            std::cmp::Ordering::Greater => Err(format!("migrated to {t} by a newer arun: this binary ({mine}) is older than the database")),
        },
    }
}

/// An error with its causes: tokio-postgres says "error connecting to server" and keeps the why in its source.
pub fn chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        s.push_str(&format!(": {c}"));
        src = c.source();
    }
    s
}

fn fail_db(r: &mut Report, e: &str) {
    r.fail("database", &format!("unreachable: {e} (check ARUN_DSN and that Postgres is running)"));
    r.skip("schema", "not checked (no database)");
}

/// The harnesses file parses, and every harness's program is found the way the runtime will start it: on the PATH
/// its spec gives it, or the runtime's own PATH.
fn harnesses(r: &mut Report, path: &Path) {
    let specs = match load_harnesses(path) {
        Ok(s) => s,
        Err(e) => return r.fail("harnesses", &format!("{e} (set ARUN_HARNESSES or ARUN_HOME)")),
    };
    if specs.is_empty() {
        return r.fail("harnesses", &format!("{}: no harness defined", path.display()));
    }
    r.ok("harnesses", &format!("{}: {} defined", path.display(), specs.len()));
    let mut names: Vec<&String> = specs.keys().collect();
    names.sort();
    for name in names {
        let spec = &specs[name];
        let Some(prog) = spec.argv.first().filter(|p| !p.is_empty()) else {
            r.fail("harness", &format!("{name}: argv is empty"));
            continue;
        };
        let path_var = spec.env.get("PATH").cloned().or_else(|| std::env::var("PATH").ok()).unwrap_or_else(|| "/usr/bin:/bin".into());
        match resolve(prog, &path_var) {
            Some(p) => r.ok("harness", &format!("{name}: {}", p.display())),
            None if prog.contains('/') => r.fail("harness", &format!("{name}: {prog} is not an executable file")),
            None if prog == crate::init::CLAUDE_ACP => r.fail("harness", &format!("{name}: `{prog}` not found on PATH: {}", crate::init::CLAUDE_ACP_INSTALL)),
            None => r.fail("harness", &format!("{name}: `{prog}` not found on PATH")),
        }
    }
}

pub fn resolve(prog: &str, path_var: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let exec = |p: &Path| std::fs::metadata(p).map_or(false, |m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if prog.contains('/') {
        let p = PathBuf::from(prog);
        return exec(&p).then_some(p);
    }
    std::env::split_paths(path_var).map(|d| d.join(prog)).find(|p| exec(p))
}

#[derive(Clone, Copy)]
enum Probe {
    Hub,
    Gateway,
}

/// A listen address is fine when it is free, or when arun already answers on it.
async fn port(r: &mut Report, what: &str, addr: &str, probe: Probe) {
    match std::net::TcpListener::bind(addr) {
        Ok(_) => r.ok(what, &format!("{addr} is free")),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => match tokio::time::timeout(TIMEOUT, identify(addr, probe)).await {
            Ok(Some(who)) => r.ok(what, &format!("{addr}: {who} already serving")),
            _ => r.fail(what, &format!("{addr} is in use by something that is not arun")),
        },
        Err(e) => r.fail(what, &format!("{addr}: cannot listen: {e}")),
    }
}

/// Ask the holder of `addr` whether it is arun's hub (MCP `initialize`, which needs no token and touches nothing) or
/// gateway (an unauthenticated model list, refused in the gateway's own words).
async fn identify(addr: &str, probe: Probe) -> Option<String> {
    let mut s = tokio::net::TcpStream::connect(addr).await.ok()?;
    let req = match probe {
        Probe::Hub => {
            let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"arun-doctor","version":"0"}}}"#;
            format!("POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
        }
        Probe::Gateway => format!("GET /v1/models HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
    };
    s.write_all(req.as_bytes()).await.ok()?;
    let mut buf = Vec::new();
    let _ = (&mut s).take(64 * 1024).read_to_end(&mut buf).await;
    let text = String::from_utf8_lossy(&buf);
    let body = text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    match probe {
        Probe::Hub => {
            let v: serde_json::Value = serde_json::from_str(body).ok()?;
            let info = v.pointer("/result/serverInfo")?;
            (info.get("name")?.as_str()? == "arun-hub").then(|| format!("arun hub {}", info.get("version").and_then(|v| v.as_str()).unwrap_or("?")))
        }
        Probe::Gateway => body.contains("\"arun_gateway\"").then(|| "arun gateway".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_version_is_compared_with_this_binary() {
        assert_eq!(schema_verdict(Some("arun 1.6.1"), "1.6.1"), Ok("migrated to 1.6.1".into()));
        for older in [None, Some("a comment someone wrote"), Some("arun 1.6.0"), Some("arun 1.5.10")] {
            assert!(schema_verdict(older, "1.6.1").unwrap_err().contains("run `arun migrate`"), "{older:?}");
        }
        assert!(schema_verdict(Some("arun 1.10.0"), "1.6.1").unwrap_err().contains("older than the database"), "numeric, not lexical");
    }

    #[test]
    fn resolve_finds_programs_on_the_given_path() {
        assert!(resolve("sh", "/nonexistent:/bin:/usr/bin").is_some());
        assert!(resolve("sh", "/nonexistent").is_none());
        assert!(resolve("/bin/sh", "").is_some());
        assert!(resolve("/nonexistent/x", "/bin").is_none());
    }
}
