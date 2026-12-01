//! `arun doctor`: read-only checks of what `arun run` needs. One `ok`/`FAIL` line per check on stdout; the exit
//! status is 1 when any check failed. It writes nothing: the database is only read, a port is probed by binding it
//! for an instant (or, when taken, by asking whoever holds it whether it is arun).

use crate::pgdesign::{self, Verdict};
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
    roots(&mut r);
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
        r.skip("server", "not checked (no database)");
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
    match recorded(&db).await {
        Ok(None) => r.fail("schema", "no rt schema: run `arun migrate`"),
        Err(e) => r.fail("schema", &format!("could not read the catalog: {e}")),
        Ok(Some(recorded)) => match schema_verdict(recorded.as_deref(), env!("CARGO_PKG_VERSION")) {
            Ok(m) => r.ok("schema", &m),
            Err(m) => r.fail("schema", &m),
        },
    }
    server(r, &db, &cfg.dsn).await;
}

impl Report {
    fn verdict(&mut self, what: &str, v: Verdict) {
        match v {
            Verdict::Ok(m) => self.ok(what, &m),
            Verdict::Fail(m) => self.fail(what, &m),
            Verdict::NotChecked(m) => self.skip(what, &format!("not checked: {m}")),
        }
    }
}

/// The server against its declared design (infra/pg): the extensions it offers, its `-c` settings, that it listens on
/// loopback alone, and, when it is the runtime's own container (ARUN_PG_CONTAINER), exactly the declared bindings, its
/// compose project and the image it runs. ARUN_PG_JUDGE (comma-separated databases, a client's own on the shared
/// server) judges the extension versions installed there instead of only reporting them. Read-only.
async fn server(r: &mut Report, db: &arun::pg::Client, dsn: &str) {
    let cfg: Option<tokio_postgres::Config> = dsn.parse().ok();
    let port = cfg.as_ref().and_then(|c| c.get_ports().first().copied()).unwrap_or(5432);
    let want = match crate::pgdesign::declared(port) {
        Ok(d) => d,
        Err(e) => return r.fail("design", &format!("infra/pg compiled into this binary does not parse: {e}")),
    };
    let judge: Vec<String> = crate::var("ARUN_PG_JUDGE").map(|v| v.split(',').map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect()).unwrap_or_default();
    // extensions: offered by the server, installed at that version here; another database's version is reported
    let names: Vec<String> = want.extensions.iter().map(|(n, _)| n.clone()).collect();
    let q = "SELECT name, default_version, installed_version FROM pg_available_extensions WHERE name = ANY($1)";
    let avail: Vec<(String, Option<String>, Option<String>)> = match db.query(q, &[&names]).await {
        Ok(rows) => rows.iter().map(|row| (row.get(0), row.get(1), row.get(2))).collect(),
        Err(e) => return r.fail("ext", &format!("could not read pg_available_extensions: {e}")),
    };
    let (elsewhere, unread) = installed_elsewhere(db, dsn, &names).await;
    for (name, v) in &want.extensions {
        let a = avail.iter().find(|(n, _, _)| n == name);
        let other: Vec<(String, String)> =
            elsewhere.iter().filter(|(d, e, ver)| e == name && ver != v && !judge.contains(d)).map(|(d, _, ver)| (d.clone(), ver.clone())).collect();
        r.verdict("ext", pgdesign::extension(name, v, a.and_then(|x| x.1.as_deref()), a.and_then(|x| x.2.as_deref()), &other));
        for (d, _, ver) in elsewhere.iter().filter(|(d, e, _)| e == name && judge.contains(d)) {
            r.verdict("ext", pgdesign::judged(name, v, d, ver));
        }
    }
    // a named database that does not exist is a FAIL (a typo must not pass as "nothing to judge"); one that holds none
    // of the declared extensions has nothing to judge
    let here = db.query_one("SELECT current_database()", &[]).await.map(|row| row.get::<_, String>(0)).ok();
    let exists: Vec<String> = match db.query("SELECT datname FROM pg_database WHERE datname = ANY($1)", &[&judge]).await {
        Ok(rows) => rows.iter().map(|r| r.get(0)).collect(),
        Err(e) => {
            r.fail("ext", &format!("ARUN_PG_JUDGE: could not read pg_database: {e}"));
            judge.clone()
        }
    };
    for d in judge.iter().filter(|d| !elsewhere.iter().any(|(e, _, _)| e == *d)) {
        if here.as_deref() == Some(d.as_str()) {
            continue;   // ARUN_DSN's own database: the ext lines above judge it already
        }
        if !exists.contains(d) {
            r.fail("ext", &format!("{d} is named in ARUN_PG_JUDGE but no such database exists on this server"));
        } else if unread.contains(d) {
            r.fail("ext", &format!("{d} is named in ARUN_PG_JUDGE but could not be read: its extensions were not judged"));
        } else {
            r.skip("ext", &format!("{d} (ARUN_PG_JUDGE) holds none of the declared extensions: nothing to judge"));
        }
    }
    let unread: Vec<String> = unread.into_iter().filter(|d| !judge.contains(d)).collect();
    if !unread.is_empty() {
        r.skip("ext", &format!("not checked: installed versions in {} (could not connect)", unread.join(", ")));
    }
    for (k, v) in &want.settings {
        let got = db.query_opt("SELECT setting, source FROM pg_settings WHERE name = $1", &[k]).await.ok().flatten();
        let got = got.as_ref().map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)));
        r.verdict("setting", pgdesign::setting(k, v, got.as_ref().map(|(a, b)| (a.as_str(), b.as_str()))));
    }
    // where it listens, and what it runs: from docker when it is the runtime's own container, else from the server
    let host = match cfg.as_ref().and_then(|c| c.get_hosts().first().cloned()) {
        Some(tokio_postgres::config::Host::Tcp(h)) => h,
        Some(tokio_postgres::config::Host::Unix(p)) => p.display().to_string(),
        None => "/run/postgresql".into(),
    };
    if crate::var("ARUN_PG_CONTAINER").is_none() {
        let row = db.query_one("SELECT current_setting('listen_addresses'), host(inet_server_addr())", &[]).await;
        match row {
            Ok(row) => r.verdict("listen", pgdesign::listening(&row.get::<_, String>(0), row.get::<_, Option<String>>(1).as_deref(), &host)),
            Err(e) => r.skip("listen", &format!("not checked: {e}")),
        }
        return r.skip("image", "not checked: ARUN_PG_CONTAINER is unset, so the server is not the runtime's own container (install.sh records it when it starts one)");
    }
    let c = &want.container;
    let inspect = match docker(&["inspect", c]).await {
        Ok(out) => serde_json::from_str::<serde_json::Value>(&out).ok().and_then(|v| v.get(0).cloned()),
        Err(e) => {
            r.skip("listen", &format!("not checked: docker inspect {c}: {e}"));
            return r.skip("image", &format!("not checked: docker inspect {c}: {e}"));
        }
    };
    let Some(inspect) = inspect else {
        r.skip("listen", &format!("not checked: docker inspect {c} did not parse"));
        return r.skip("image", &format!("not checked: docker inspect {c} did not parse"));
    };
    let mut published = Vec::new();
    if let Some(ports) = inspect.pointer("/HostConfig/PortBindings").and_then(|v| v.as_object()) {
        for b in ports.values().filter_map(|v| v.as_array()).flatten() {
            let ip = b.get("HostIp").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or("0.0.0.0");
            published.push((ip.to_string(), b.get("HostPort").and_then(|v| v.as_str()).unwrap_or("").to_string()));
        }
    }
    r.verdict("listen", pgdesign::bindings(c, &want.ports, &published, port));
    let s = |p: &str| inspect.pointer(p).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let label = |k: &str| inspect.pointer("/Config/Labels").and_then(|l| l.get(k)).and_then(|v| v.as_str()).map(str::to_string);
    let mount = inspect.pointer("/Mounts").and_then(|v| v.as_array()).and_then(|m| m.iter().find(|m| m.get("Destination").and_then(|d| d.as_str()) == Some("/var/lib/postgresql")));
    let field = |k: &str| mount.and_then(|m| m.get(k)).and_then(|v| v.as_str()).unwrap_or("");
    let requested = crate::var("ARUN_PG_DATA");
    r.verdict("data", pgdesign::data(c, requested.as_deref(), mount.map(|_| (field("Type"), field("Name"), field("Source")))));
    r.verdict("compose", pgdesign::compose_tie(c, &want.project, label("com.docker.compose.project").as_deref(), label("com.docker.compose.service").as_deref()));
    let tag = docker(&["image", "inspect", &want.image]).await.ok().and_then(|o| serde_json::from_str::<serde_json::Value>(&o).ok()).and_then(|v| v.get(0).cloned());
    let tag_id = tag.as_ref().and_then(|t| t.get("Id")).and_then(|v| v.as_str());
    let labels = tag.as_ref().and_then(|t| t.pointer("/Config/Labels")).and_then(|v| v.as_object()).map(pgdesign::labels).unwrap_or_default();
    r.verdict("image", pgdesign::image(c, &want.image, &s("/Config/Image"), &s("/Image"), tag_id));
    if tag_id.is_some() {
        r.verdict("image", pgdesign::provenance(&want.image, &want.extensions, &labels));
    }
}

/// (database, extension, installed version) for every other database this user may connect to; and those it could not.
async fn installed_elsewhere(db: &arun::pg::Client, dsn: &str, names: &[String]) -> (Vec<(String, String, String)>, Vec<String>) {
    let q = "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate AND has_database_privilege(datname, 'CONNECT') \
             AND datname <> current_database() ORDER BY 1";
    let dbs: Vec<String> = db.query(q, &[]).await.map(|rows| rows.iter().map(|r| r.get(0)).collect()).unwrap_or_default();
    let (mut got, mut unread) = (Vec::new(), Vec::new());
    for d in dbs {
        let c = match tokio::time::timeout(TIMEOUT, arun::pg::connect_to(dsn, &d)).await {
            Ok(Ok(c)) => c,
            _ => {
                unread.push(d);
                continue;
            }
        };
        match c.query("SELECT extname, extversion FROM pg_extension WHERE extname = ANY($1)", &[&names]).await {
            Ok(rows) => got.extend(rows.iter().map(|r| (d.clone(), r.get(0), r.get(1)))),
            Err(_) => unread.push(d),
        }
    }
    (got, unread)
}

/// A docker command's stdout, or why there is none.
async fn docker(args: &[&str]) -> Result<String, String> {
    let run = tokio::process::Command::new("docker").args(args).stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    match tokio::time::timeout(Duration::from_secs(20), run).await {
        Ok(Ok(o)) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(Ok(o)) => Err(String::from_utf8_lossy(&o.stderr).trim().lines().next().unwrap_or("failed").to_string()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("no answer in 20s".into()),
    }
}

/// The roots an agent's own workspace may lie under (ARUN_WORKSPACE_ROOTS): each an absolute, existing directory.
fn roots(r: &mut Report) {
    let Some(roots) = crate::var("ARUN_WORKSPACE_ROOTS") else {
        return r.skip("roots", "ARUN_WORKSPACE_ROOTS unset: an agent's own workspace is refused (each runs under ARUN_WORKSPACES)");
    };
    for root in roots.split(':').filter(|s| !s.is_empty()) {
        if !root.starts_with('/') || root.len() < 2 {
            r.fail("roots", &format!("{root}: not an absolute path below / (the runtime ignores it)"));
        } else if Path::new(root).is_dir() {
            r.ok("roots", &format!("{root}"));
        } else {
            r.fail("roots", &format!("{root}: no such directory"));
        }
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
    r.skip("server", "not checked (no database)");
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
