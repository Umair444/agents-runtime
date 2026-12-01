//! `arun init`: set this host up to run arun, idempotently. The database (created when missing, from the server's
//! maintenance database), its schema, the runtime's home with a default harnesses file (kept when one exists), the
//! environment file the configuration lives in (0600: the DSN may carry a password), and a systemd unit that reads
//! it. It never runs anything as root: the unit's install command is printed for the operator.

use crate::{die, home, usage_err, var, ENV_FILE};
use serde_json::json;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The ACP adapter the default harnesses run (Claude Code over ACP), and how to install it.
pub const CLAUDE_ACP: &str = "claude-agent-acp";
pub const CLAUDE_ACP_INSTALL: &str = "npm install -g @agentclientprotocol/claude-agent-acp";

/// The settings `arun init` records in arun.env because a flag gave them.
#[derive(Default)]
pub struct Set {
    pub gateway: Option<String>,
    pub hub: Option<String>,
    pub workspace_roots: Option<String>,
}

pub async fn run(dsn: String, set: Set, force: bool) {
    if let Some(bad) = set.workspace_roots.as_deref().and_then(|r| r.split(':').find(|d| !d.starts_with('/') || d.len() < 2)) {
        usage_err(&format!("--workspace-roots: '{bad}' is not an absolute directory below / (':'-separated absolute paths)"));
    }
    let home = home();
    let say = |what: &str, msg: &str| eprintln!("arun init: {what:<10} {msg}");

    // the database, then its schema
    let db = arun::pg::db_name(&dsn).unwrap_or_else(|e| usage_err(&format!("ARUN_DSN does not parse: {e}")));
    say("database", &format!("{db} {}", if ensure_database(&dsn, &db).await { "created" } else { "exists" }));
    let client = arun::pg::connect(&dsn).await.unwrap_or_else(|e| die(&format!("db: {e}")));
    crate::migrate(&client, force).await.unwrap_or_else(|e| die(&e));
    say("schema", &format!("applied ({})", env!("CARGO_PKG_VERSION")));

    // the home and its files
    mkdir(&home);
    let harnesses = var("ARUN_HARNESSES").map(PathBuf::from).unwrap_or_else(|| home.join("harnesses.json"));
    if harnesses.exists() {
        crate::load_harnesses(&harnesses).unwrap_or_else(|e| usage_err(&format!("{e}: fix it or move it aside, then run `arun init` again")));
        say("harnesses", &format!("{} kept", harnesses.display()));
    } else {
        let text = serde_json::to_string_pretty(&default_harnesses()).expect("json") + "\n";
        write(&harnesses, &text, 0o644);
        say("harnesses", &format!("{} written", harnesses.display()));
    }
    let env_file = home.join(ENV_FILE);
    write(&env_file, &env_text(std::fs::read_to_string(&env_file).ok().as_deref(), &dsn, &set), 0o600);
    say("config", &format!("{} written (0600)", env_file.display()));
    let unit = home.join("arun.service");
    let unit_ok = match unit_text(&home, &env_file, unit_user(var("ARUN_UNIT_USER"))) {
        Ok(text) => {
            write(&unit, &text, 0o644);
            say("unit", &format!("{} written", unit.display()));
            true
        }
        Err(why) => {
            say("unit", &format!("NOT written: {why}"));
            false
        }
    };

    eprintln!();
    if which(CLAUDE_ACP).is_none() {
        eprintln!("note: the default harnesses run `{CLAUDE_ACP}`, which is not on PATH: {CLAUDE_ACP_INSTALL}, then `arun init` again");
    }
    eprintln!("next: arun doctor                       check what init set up");
    eprintln!("      arun database <name>              a client's own database on this server (its DSN on stdout)");
    eprintln!("      arun client <tenant> <name>       mint a client token (stdout)");
    if unit_ok {
        eprintln!("      sudo install -m 644 {} /etc/systemd/system/arun.service && sudo systemctl daemon-reload && sudo systemctl enable --now arun", unit.display());
    }
    eprintln!("      (or, in the foreground: ARUN_HOME={} arun run)", home.display());
}

/// Make sure database `db` exists on the server `dsn` reaches (as `dsn`'s user): true when it was created now. A
/// missing one is created from the server's maintenance database.
pub async fn ensure_database(dsn: &str, db: &str) -> bool {
    match arun::pg::connect_to(dsn, db).await {
        Ok(_) => return false,
        Err(e) if e.code() == Some(&tokio_postgres::error::SqlState::INVALID_CATALOG_NAME) => {}
        Err(e) => die(&format!("db: {} (check ARUN_DSN and that Postgres is running)", crate::doctor::chain(&e))),
    }
    let mut last = String::new();
    for maint in ["postgres", "template1"] {
        match arun::pg::connect_to(dsn, maint).await {
            Ok(c) => {
                let q = format!("CREATE DATABASE \"{}\"", db.replace('"', "\"\""));
                c.batch_execute(&q).await.unwrap_or_else(|e| {
                    die(&format!("cannot create database {db}: {} (create it as a superuser: createdb {db})", crate::doctor::chain(&e)))
                });
                return true;
            }
            Err(e) => last = crate::doctor::chain(&e),
        }
    }
    die(&format!("database {db} does not exist and the server's maintenance database is unreachable: {last} (create it: createdb {db})"))
}

fn mkdir(p: &Path) {
    std::fs::create_dir_all(p).unwrap_or_else(|e| die(&format!("{}: {e}", p.display())));
}

/// Write a whole file at `mode` (re-applied when it already exists), through a temporary file and a rename.
fn write(p: &Path, text: &str, mode: u32) {
    let tmp = p.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let r = std::fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp).and_then(|mut f| {
        f.write_all(text.as_bytes())?;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        f.sync_all()
    });
    r.and_then(|_| std::fs::rename(&tmp, p)).unwrap_or_else(|e| die(&format!("{}: {e}", p.display())));
}

/// The environment file: its existing lines, with ARUN_DSN and what a flag set (ARUN_GATEWAY, ARUN_HUB,
/// ARUN_WORKSPACE_ROOTS) put in. Nothing is copied from the environment: a setting reaches this file by a flag, or by
/// the operator editing it.
fn env_text(existing: Option<&str>, dsn: &str, set: &Set) -> String {
    let mut vars: std::collections::BTreeMap<String, String> = existing.map(crate::env_lines).unwrap_or_default().into_iter().collect();
    vars.insert("ARUN_DSN".into(), dsn.into());
    for (k, v) in [("ARUN_GATEWAY", &set.gateway), ("ARUN_HUB", &set.hub), ("ARUN_WORKSPACE_ROOTS", &set.workspace_roots)] {
        if let Some(v) = v {
            vars.insert(k.into(), v.clone());
        }
    }
    let mut s = String::from("# arun's configuration (`arun init` keeps your lines; `arun help run` lists the settings). The environment wins over this file.\n");
    for (k, v) in vars {
        s.push_str(&format!("{k}={v}\n"));
    }
    s
}

/// The account the unit runs as: ARUN_UNIT_USER when the operator names one, else USER/LOGNAME, else the system's
/// answer for this process. None when nothing names it.
fn unit_user(explicit: Option<String>) -> Option<String> {
    explicit.or_else(|| var("USER")).or_else(|| var("LOGNAME")).or_else(|| {
        std::process::Command::new("id").arg("-un").output().ok().filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    }).filter(|u| !u.is_empty())
}

/// The systemd unit, or why not. FAILS CLOSED: a unit that would run the runtime as root (no account named, or root
/// itself) is refused unless the operator asked for root by name (ARUN_UNIT_USER=root): a missing line in a unit file
/// means root, and so does `sudo arun init` beside the sudo install line.
fn unit_text(home: &Path, env_file: &Path, user: Option<String>) -> Result<String, String> {
    let user = match user {
        None => return Err("no account to run it as (set ARUN_UNIT_USER=<account>)".into()),
        Some(u) if u == "root" && var("ARUN_UNIT_USER").as_deref() != Some("root") =>
            return Err("it would run as root (run `arun init` as the account that runs the runtime, or set ARUN_UNIT_USER)".into()),
        Some(u) => u,
    };
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "arun".into());
    // a server in a container starts with docker: the runtime waits for it at boot
    let after = if var("ARUN_PG_CONTAINER").is_some() { " docker.service" } else { "" };
    Ok(format!(
        "[Unit]\nDescription=arun, the agents runtime\nWants=network-online.target\nAfter=network-online.target{after}\n\n\
         [Service]\nUser={user}\nWorkingDirectory={h}\nEnvironment=ARUN_HOME={h}\nEnvironmentFile={e}\nExecStart={exe} run\n\
         KillMode=control-group\nRestart=always\nRestartSec=5\n\n[Install]\nWantedBy=multi-user.target\n",
        h = home.display(),
        e = env_file.display(),
    ))
}

/// arun's own default bodies: Claude Code over ACP, run as this user (its Claude login), with this PATH (a unit's
/// PATH is not a login shell's). An operator adds or edits harnesses here; `arun init` never overwrites the file.
fn default_harnesses() -> serde_json::Value {
    let prog = which(CLAUDE_ACP).map(|p| p.display().to_string()).unwrap_or_else(|| CLAUDE_ACP.into());
    let env = json!({"HOME": var("HOME").unwrap_or_else(|| "/".into()), "PATH": var("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into())});
    json!({
        "claude": {
            "_note": format!("Claude Code over ACP ({CLAUDE_ACP_INSTALL}). With no credential it runs on the Claude login of the user arun runs as; with a credential of kind 'anthropic' it calls the model through the gateway, metered, the key never in the process."),
            "argv": [prog],
            "env": env,
            "pass": [],
            "model_via": "option",
            "login": "anthropic",
            "kind": "anthropic",
            "gateway": {"ANTHROPIC_BASE_URL": "{url}", "ANTHROPIC_API_KEY": "{token}"},
            "session_meta": {"claudeCode": {"options": {"env": {"ARUN_THREAD": "{thread}"}}}}
        },
        "claude-resident": {
            "_note": "a long-lived Claude Code with full control of its workspace: bypassPermissions, and no AskUserQuestion (no one is there to answer); a client that wants permission prompts defines its own harness. It resumes its session across restarts, takes its charter from the workspace's CLAUDE.md and its tools from {workspace}/.mcp.json (not the hub), and gets its mail as the bodies alone, for a client whose messages carry their own envelope.",
            "argv": [prog],
            "env": env,
            "pass": [],
            "model_via": "option",
            "login": "anthropic",
            "resume": true,
            "hub": false,
            "framing": "raw",
            "session_meta": {"claudeCode": {"options": {"strictMcpConfig": true, "extraArgs": {"mcp-config": "{workspace}/.mcp.json"},
                "disallowedTools": ["AskUserQuestion"], "permissionMode": "bypassPermissions", "env": {"ARUN_THREAD": "{thread}"}}}}
        }
    })
}

/// A program on this process's PATH.
pub fn which(prog: &str) -> Option<PathBuf> {
    crate::doctor::resolve(prog, &std::env::var("PATH").unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_harnesses_parse_as_specs() {
        let specs: std::collections::HashMap<String, arun::pool::HarnessSpec> = serde_json::from_value(default_harnesses()).unwrap();
        assert!(specs["claude"].gateway.contains_key("ANTHROPIC_API_KEY"));
        assert!(specs["claude-resident"].resume && !specs["claude-resident"].hub);
        // each conversation's session names its thread in Claude Code's env, where the harness's hooks read it (1.7)
        for h in ["claude", "claude-resident"] {
            assert_eq!(specs[h].session_meta.as_ref().unwrap()["claudeCode"]["options"]["env"]["ARUN_THREAD"], "{thread}");
        }
    }

    #[test]
    fn the_env_file_keeps_its_lines_and_takes_only_flags() {
        let set = Set { gateway: Some("127.0.0.1:8480".into()), hub: Some("127.0.0.1:8571".into()), workspace_roots: Some("/srv/a:/srv/b".into()) };
        let t = env_text(Some("# c\nARUN_SLOTS=8\nARUN_DSN=old\nARUN_HUB=127.0.0.1:1\n"), "new", &set);
        assert!(t.contains("ARUN_SLOTS=8\n") && t.contains("ARUN_DSN=new\n") && t.contains("ARUN_GATEWAY=127.0.0.1:8480\n") && !t.contains("old"));
        assert!(t.contains("ARUN_HUB=127.0.0.1:8571\n") && !t.contains("127.0.0.1:1\n") && t.contains("ARUN_WORKSPACE_ROOTS=/srv/a:/srv/b\n"));
        let t = env_text(Some("ARUN_HUB=127.0.0.1:1\n"), "d", &Set::default());
        assert!(t.contains("ARUN_HUB=127.0.0.1:1\n"), "a line no flag names is kept");
        let t = env_text(None, "d", &Set::default());
        assert_eq!(t.lines().filter(|l| !l.starts_with('#')).collect::<Vec<_>>(), ["ARUN_DSN=d"], "nothing unless a flag says so");
    }

    #[test]
    fn the_unit_carries_no_secret() {
        let u = unit_text(Path::new("/srv/arun"), Path::new("/srv/arun/arun.env"), Some("ops".into())).unwrap();
        assert!(u.contains("EnvironmentFile=/srv/arun/arun.env") && u.contains(" run\n") && u.contains("Environment=ARUN_HOME=/srv/arun\n"));
        assert!(!u.contains("ARUN_DSN"));
        // the property: the unit names a NON-root account; root or nobody is refused, never written
        assert!(u.contains("\nUser=ops\n"));
        assert!(unit_text(Path::new("/srv/arun"), Path::new("/srv/arun/arun.env"), Some("root".into())).is_err(), "root by default: refused");
        assert!(unit_text(Path::new("/srv/arun"), Path::new("/srv/arun/arun.env"), None).is_err(), "no account: refused");
    }
}
