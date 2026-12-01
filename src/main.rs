//! arun: a wire, a record, and bodies on demand for swarms of agents. The command line is `arun --help`; every
//! command's own text (`arun help <command>`) lists the environment it reads. Configuration is the environment, then
//! `$ARUN_HOME/arun.env` (`arun config` shows each setting and where it came from).
//! Exit status: 0 ok, 1 a failure while running, 2 a usage or configuration error (nothing was attempted).

mod config;
mod doctor;
mod init;
mod pgdesign;

use arun::{dispatch, gateway, hub, pg, pool};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const SCHEMA: &str = include_str!("../sql/rt.sql");
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Exit status of a run that failed (a database error, a port taken, a doctor check).
const FAIL: i32 = 1;
/// Exit status of a bad invocation or missing configuration: nothing was attempted.
const USAGE: i32 = 2;

pub const DEFAULT_HUB: &str = "127.0.0.1:8470";
pub const DEFAULT_GATEWAY: &str = "127.0.0.1:8480";
/// The configuration file in the runtime's home that `arun init` writes; every command reads what the environment
/// leaves unset from it.
pub const ENV_FILE: &str = "arun.env";

/// One subcommand: what `arun help <name>` prints. `args` is (min, max) positional arguments.
struct Cmd {
    name: &'static str,
    synopsis: &'static str,
    about: &'static str,
    detail: &'static str,
    args: (usize, usize),
    /// options that take a value (`--dsn <dsn>` or `--dsn=<dsn>`)
    flags: &'static [&'static str],
    /// options that take none (`--force`)
    switches: &'static [&'static str],
    env: &'static [&'static str],
}

const DSN: &str = "ARUN_DSN              the runtime's Postgres (required); its password comes from ~/.pgpass (or PGPASSFILE)";
const HUB: &str = "ARUN_HUB              hub listen address (default 127.0.0.1:8470)";
const GATEWAY_RUN: &str = "ARUN_GATEWAY          gateway listen address; unset = no gateway (credentialed agents are skipped)";
const LEASE: &str = "ARUN_LEASE_S          a turn's lease, extended while it shows progress (default 60)";
const MAX_TURN: &str = "ARUN_MAX_TURN_S       a turn's ceiling (default 900)";
const PRIVATE: &str = "ARUN_ALLOW_PRIVATE_SERVERS  set = an agent's MCP servers may be private addresses";
const ROOTS: &str = "ARUN_WORKSPACE_ROOTS  ':'-separated roots an agent's own workspace may lie under";
const SEND_CAP: &str = "ARUN_TURN_SEND_CAP    sends one turn attempt may make (default 32)";
const HOME: &str = "ARUN_HOME             the runtime's directory, holding arun.env (default ~/.arun)";
const HARNESSES: &str = "ARUN_HARNESSES        the harnesses file (default $ARUN_HOME/harnesses.json)";

const COMMANDS: &[Cmd] = &[
    Cmd {
        name: "init",
        synopsis: "arun init [--dsn <dsn>] [--gateway <addr>] [--hub <addr>] [--workspace-roots <dir:dir>] [--force]",
        about: "set this host up: database, schema, harnesses, config, systemd unit (idempotent)",
        detail: "Creates the database when missing (through the server's maintenance database), applies the schema,\n  \
                 and writes into ARUN_HOME: harnesses.json (a default, kept if present), arun.env (0600) and\n  \
                 arun.service, whose install command it prints. Never runs sudo.\n  \
                 arun.env holds ARUN_DSN and only what a flag sets (--gateway: ARUN_GATEWAY, --hub: ARUN_HUB,\n  \
                 --workspace-roots: ARUN_WORKSPACE_ROOTS, ':'-separated absolute directories), keeping its other\n  \
                 lines; nothing else is copied from the environment. --dsn overrides ARUN_DSN (prefer the variable: a\n  \
                 command line is visible to other users). --force: as for `arun migrate`.",
        args: (0, 0),
        flags: &["--dsn", "--gateway", "--hub", "--workspace-roots"],
        switches: &["--force"],
        env: &[DSN, HOME, HARNESSES],
    },
    Cmd {
        name: "run",
        synopsis: "arun run",
        about: "the dispatcher and the hub in one process (and the gateway, when ARUN_GATEWAY is set)",
        detail: "Runs until stopped. Needs the schema (`arun migrate`) and a harnesses file.",
        args: (0, 0),
        flags: &[],
        switches: &[],
        env: &[
            DSN,
            HOME,
            HARNESSES,
            "ARUN_WORKSPACES       agents' working directories (default $ARUN_HOME/workspaces)",
            HUB,
            "ARUN_HUB_URL          the hub URL harnesses are given (default http://$ARUN_HUB/mcp)",
            GATEWAY_RUN,
            "ARUN_SLOTS            turns run at once (default 4)",
            LEASE,
            MAX_TURN,
            "ARUN_MAX_ATTEMPTS     attempts before a span of mail is quarantined (default 3)",
            "ARUN_POLL_MS          dispatcher poll interval in ms (default 100)",
            "ARUN_CANCEL_GRACE_S   wait for a harness to acknowledge a cancel (default 20)",
            "ARUN_ORPHAN_S         a runtime unseen this long has its leases ended (default 15)",
            "ARUN_KEEP_IDLE_S      an idle session is kept this long (default 900)",
            "ARUN_TENANT_SLOTS     turns one tenant runs at once, 0 = no limit (default 0; `arun tenant` per tenant)",
            PRIVATE,
            ROOTS,
            SEND_CAP,
            "ARUN_HARNESS_STDERR   set = harness stderr joins the runtime's log",
        ],
    },
    Cmd {
        name: "hub",
        synopsis: "arun hub",
        about: "the hub alone: the MCP endpoint clients and agents speak to",
        detail: "Runs until stopped. Turns run only where `arun run` runs.",
        args: (0, 0),
        flags: &[],
        switches: &[],
        env: &[DSN, HUB, LEASE, MAX_TURN, PRIVATE, ROOTS, SEND_CAP, HARNESSES],
    },
    Cmd {
        name: "gateway",
        synopsis: "arun gateway",
        about: "the model gateway alone (it also runs inside `arun run` when ARUN_GATEWAY is set)",
        detail: "Runs until stopped.",
        args: (0, 0),
        flags: &[],
        switches: &[],
        env: &[DSN, "ARUN_GATEWAY          listen address (default 127.0.0.1:8480)"],
    },
    Cmd {
        name: "migrate",
        synopsis: "arun migrate [--force]",
        about: "apply the rt schema to the database (idempotent, additive) and record this version on it",
        detail: "Safe to repeat; run it after every upgrade. A database a newer arun migrated is refused (exit 2,\n  \
                 left as it is) unless --force.",
        args: (0, 0),
        flags: &[],
        switches: &["--force"],
        env: &[DSN],
    },
    Cmd {
        name: "client",
        synopsis: "arun client <tenant> <name>",
        about: "mint a client token, printed once on stdout",
        detail: "Repeating it for the same tenant and name rotates the token.",
        args: (2, 2),
        flags: &[],
        switches: &[],
        env: &[DSN],
    },
    Cmd {
        name: "database",
        synopsis: "arun database <name>",
        about: "create a client's own database on the runtime's server; print its DSN on stdout",
        detail: "Idempotent: an existing database is left as it is. The DSN is ARUN_DSN with the database replaced\n  \
                 (no password in it: the password file serves the new database as it does the runtime's).",
        args: (1, 1),
        flags: &[],
        switches: &[],
        env: &[DSN],
    },
    Cmd {
        name: "tenant",
        synopsis: "arun tenant <tenant> <slots|->",
        about: "set how many turns one tenant runs at once ('-' = the runtime's ARUN_TENANT_SLOTS)",
        detail: "Over its limit a tenant's mail waits; other tenants carry on. 0 = no limit for this tenant.",
        args: (2, 2),
        flags: &[],
        switches: &[],
        env: &[DSN],
    },
    Cmd {
        name: "credential",
        synopsis: "arun credential <tenant> <name> <base_url|login> [daily_token_cap|-] [shared]",
        about: "store a model provider key, or a harness login, read from stdin (never printed)",
        detail: "daily_token_cap: input+output tokens per UTC day; '-' = no cap.\n  shared: every client of the tenant may bind it; without it the key is operator-only.\n  login in place of a base_url: the secret is a harness login (a Claude token from `claude setup-token`), handed to\n  the harness process in its spec's login_env, never through the gateway.\n  Example: printf %s \"$KEY\" | arun credential default openai https://api.openai.com - shared",
        args: (3, 5),
        flags: &[],
        switches: &[],
        env: &[DSN],
    },
    Cmd {
        name: "config",
        synopsis: "arun config [get <KEY>]",
        about: "the runtime's settings: each one's value and where it came from (env, arun.env, default)",
        detail: "`arun config` lists every setting arun reads as KEY=value  # source: what it is (a password in\n  \
                 ARUN_DSN is shown as ***). `arun config get <KEY>` prints one value on stdout, its default when\n  \
                 nothing sets it: the way a client reads a runtime setting (the hub address, the database container,\n  \
                 its image) instead of keeping a copy of arun's defaults. A key arun does not read: exit 2; one unset\n  \
                 with no default (ARUN_DSN, ARUN_GATEWAY, ...): nothing on stdout, exit 1. Reads no database.",
        args: (0, 2),
        flags: &[],
        switches: &[],
        env: &[HOME, "ARUN_*                every runtime setting, from the environment, else $ARUN_HOME/arun.env"],
    },
    Cmd {
        name: "doctor",
        synopsis: "arun doctor",
        about: "read-only checks: database, schema, server design, harnesses, workspace roots, ports",
        detail: "Prints one ok/FAIL line per check; exits 1 if any check fails. Writes nothing.\n  \
                 The server is judged against infra/pg (compiled in): the extensions it offers at the declared versions,\n  \
                 its -c settings, loopback-only listening, and, for the runtime's own container (ARUN_PG_CONTAINER),\n  \
                 exactly the declared port bindings, the data it runs on (ARUN_PG_DATA, else its named volume), its\n  \
                 compose project, and the image it runs (provenance from the image's arun.pg.* labels; an image\n  \
                 without them is said to be unchecked). A fact doctor cannot observe is a `--` line saying why, never ok.",
        args: (0, 0),
        flags: &[],
        switches: &[],
        env: &[
            DSN,
            HOME,
            HARNESSES,
            HUB,
            "ARUN_GATEWAY          gateway address to check; unset = no gateway",
            ROOTS,
            "ARUN_PG_CONTAINER     the runtime's own database container (install.sh records it); unset = not judged by docker",
            "ARUN_PG_IMAGE         the image that container should run (default: infra/pg's, arun/pg:18)",
            "ARUN_PG_PROJECT       the compose project that container belongs to (default arun-pg)",
            "ARUN_PG_PORT          the declared host port; unset, the declared port is the one ARUN_DSN reaches",
            "ARUN_PG_DATA          the data dir that container runs on (a bind); unset = its named volume <container>-data",
            "ARUN_PG_JUDGE         databases (comma-separated) whose installed extension versions are judged, not only reported",
        ],
    },
];

fn find(name: &str) -> Option<&'static Cmd> {
    COMMANDS.iter().find(|c| c.name == name)
}

fn top_help() -> String {
    let mut s = format!(
        "arun {VERSION}: agents-runtime, a wire, a record, and bodies on demand for swarms of agents\n\n\
         Usage: arun <command> [args]\n\nCommands:\n"
    );
    for c in COMMANDS {
        s.push_str(&format!("  {:<10} {}\n", c.name, c.about));
    }
    s.push_str(&format!("  {:<10} {}\n", "help", "this text, or one command's (arun help <command>)"));
    s.push_str(
        "\nOptions:\n  -h, --help     print help\n  -V, --version  print the version\n\n\
         Configuration is the environment, then $ARUN_HOME/arun.env: `arun config` shows every setting and its\n\
         source; `arun help <command>` lists what each command reads.\n\
         Exit status: 0 ok, 1 failure, 2 usage or configuration error.\n",
    );
    s
}

fn cmd_help(c: &Cmd) -> String {
    let mut s = format!("arun {}: {}\n\nUsage: {}\n\n  {}\n", c.name, c.about, c.synopsis, c.detail);
    s.push_str("\nEnvironment:\n");
    for e in c.env {
        s.push_str(&format!("  {e}\n"));
    }
    s
}

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Action<'a> {
    Help(Option<&'static str>),
    Version,
    /// no arguments at all: help, as an error
    Bare,
    Usage(String),
    Run(&'static str, Vec<&'a str>, Vec<(&'static str, &'a str)>),
}

fn parse(args: &[String]) -> Action<'_> {
    let Some(first) = args.first() else { return Action::Bare };
    match first.as_str() {
        "-h" | "--help" => return Action::Help(None),
        "-V" | "--version" => return Action::Version,
        "help" => {
            return match args.get(1) {
                None => Action::Help(None),
                Some(n) => match find(n) {
                    Some(c) => Action::Help(Some(c.name)),
                    None if n == "help" => Action::Help(None),
                    None => Action::Usage(format!("no such command: {n}")),
                },
            }
        }
        _ => {}
    }
    let Some(c) = find(first) else {
        return if first.starts_with('-') { Action::Usage(format!("unknown option: {first}")) } else { Action::Usage(format!("no such command: {first}")) };
    };
    let rest = &args[1..];
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return Action::Help(Some(c.name));
    }
    let (mut pos, mut flags) = (Vec::new(), Vec::new());
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if !a.starts_with('-') || a == "-" {
            pos.push(a.as_str());
            continue;
        }
        let (k, v) = match a.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (a.as_str(), None),
        };
        if let Some(sw) = c.switches.iter().find(|f| **f == a.as_str()) {
            flags.push((*sw, ""));
            continue;
        }
        let Some(f) = c.flags.iter().find(|f| **f == k) else {
            return Action::Usage(format!("{}: unknown option {a}\nUsage: {}", c.name, c.synopsis));
        };
        match v.or_else(|| it.next().map(String::as_str)) {
            Some(v) if !v.is_empty() => flags.push((*f, v)),
            _ => return Action::Usage(format!("{}: {f} needs a value\nUsage: {}", c.name, c.synopsis)),
        }
    }
    if pos.len() < c.args.0 || pos.len() > c.args.1 {
        return Action::Usage(format!("{}: expected {} argument{}, got {}\nUsage: {}", c.name, arity(c.args), if c.args.1 == 1 { "" } else { "s" }, pos.len(), c.synopsis));
    }
    Action::Run(c.name, pos, flags)
}

fn arity((lo, hi): (usize, usize)) -> String {
    match (lo, hi) {
        (a, b) if a == b => a.to_string(),
        (a, b) => format!("{a} to {b}"),
    }
}

pub fn var(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

/// A missing required variable: one line saying what and how, then exit 2.
fn need(k: &str, cmd: &str) -> String {
    var(k).unwrap_or_else(|| {
        let how = match k {
            "ARUN_DSN" => "export ARUN_DSN=postgres://user@127.0.0.1:5432/arun",
            _ => "export it",
        };
        usage_err(&format!("{k} is not set: {how} (see `arun help {cmd}`)"))
    })
}

/// The runtime's directory: ARUN_HOME (relative to the current directory), else ~/.arun.
pub fn home() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|e| usage_err(&format!("current directory: {e}")));
    match var("ARUN_HOME") {
        Some(h) => cwd.join(h),
        None => cwd.join(var("HOME").unwrap_or_else(|| ".".into())).join(".arun"),
    }
}

/// The keys `<home>/arun.env` supplied because the environment left them unset (`arun doctor` lists them).
pub static SUPPLIED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// The `KEY=value` lines of an env file, comments and blanks skipped.
pub fn env_lines(text: &str) -> Vec<(String, String)> {
    text.lines().map(str::trim).filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// The ARUN_* settings of `<home>/arun.env` that the environment leaves unset. Called before any thread exists.
fn load_env_file(home: &std::path::Path) {
    let mut supplied = Vec::new();
    if let Ok(text) = std::fs::read_to_string(home.join(ENV_FILE)) {
        for (k, v) in env_lines(&text) {
            if k.starts_with("ARUN_") && k != "ARUN_HOME" && var(&k).is_none() {
                std::env::set_var(&k, v);
                supplied.push(k);
            }
        }
    }
    let _ = SUPPLIED.set(supplied);
}

pub struct Cfg {
    dsn: String,
    pub hub_addr: String,
    /// the URL harnesses are given for the hub (ARUN_HUB_URL); defaults to http://<ARUN_HUB>/mcp. Set it when the
    /// hub is reached through another address (a proxy, TLS)
    hub_url: String,
    /// the gateway's listen address; unset = no gateway, credentialed agents are skipped
    pub gateway_addr: Option<String>,
    pub harnesses: PathBuf,
    allow_private_servers: bool,
    dispatch: dispatch::Cfg,
}

impl Cfg {
    /// The configuration from the environment. `dsn` is checked by the caller (only some commands need it).
    pub fn from_env(dsn: String) -> Self {
        // the runtime's own directory (harnesses.json, workspaces/), made absolute: a harness gets a workspace as its session cwd
        let home = home();
        let secs = |k: &str, d: u64| var(k).and_then(|v| v.parse().ok()).unwrap_or(d);
        let hub_addr = var("ARUN_HUB").unwrap_or_else(|| DEFAULT_HUB.into());
        Cfg {
            dsn: dsn.clone(),
            hub_url: var("ARUN_HUB_URL").unwrap_or_else(|| format!("http://{hub_addr}/mcp")),
            hub_addr,
            gateway_addr: var("ARUN_GATEWAY"),
            harnesses: PathBuf::from(var("ARUN_HARNESSES").unwrap_or_else(|| home.join("harnesses.json").to_string_lossy().into_owned())),
            allow_private_servers: var("ARUN_ALLOW_PRIVATE_SERVERS").is_some(),
            dispatch: dispatch::Cfg {
                dsn,
                workspaces: var("ARUN_WORKSPACES").map(PathBuf::from).unwrap_or_else(|| home.join("workspaces")),
                slots: var("ARUN_SLOTS").and_then(|v| v.parse().ok()).unwrap_or(config::DEFAULT_SLOTS),
                lease: Duration::from_secs(secs("ARUN_LEASE_S", config::DEFAULT_LEASE_S)),
                max_turn: Duration::from_secs(secs("ARUN_MAX_TURN_S", config::DEFAULT_MAX_TURN_S)),
                max_attempts: var("ARUN_MAX_ATTEMPTS").and_then(|v| v.parse().ok()).unwrap_or(config::DEFAULT_MAX_ATTEMPTS),
                poll: Duration::from_millis(secs("ARUN_POLL_MS", config::DEFAULT_POLL_MS)),
                owner: format!("{}-{}-{}", std::fs::read_to_string("/etc/hostname").map(|h| h.trim().to_string()).unwrap_or_else(|_| "host".into()), std::process::id(), &pg::token()[..8]),
                cancel_grace: Duration::from_secs(secs("ARUN_CANCEL_GRACE_S", config::DEFAULT_CANCEL_GRACE_S)),
                orphan: Duration::from_secs(secs("ARUN_ORPHAN_S", config::DEFAULT_ORPHAN_S)),
                keep_idle: Duration::from_secs(secs("ARUN_KEEP_IDLE_S", config::DEFAULT_KEEP_IDLE_S)),
                tenant_slots: var("ARUN_TENANT_SLOTS").and_then(|v| v.parse().ok()).unwrap_or(0),
            },
        }
    }

    fn hub(&self) -> Arc<hub::Hub> {
        Arc::new(hub::Hub::new(self.dsn.clone(), self.dispatch.lease.as_secs_f64(), self.dispatch.max_turn.as_secs_f64(), self.allow_private_servers))
    }
}

/// Apply the schema, then record this binary's version on it (what `arun doctor` compares). A database a newer arun
/// migrated is refused, untouched, unless `force`: an older schema file must not be applied over a newer one.
pub async fn migrate(db: &pg::Client, force: bool) -> Result<(), String> {
    let recorded = doctor::recorded(db).await.map_err(|e| format!("migrate: {e}"))?;
    if let Some((theirs, std::cmp::Ordering::Greater)) = doctor::stamp_order(recorded.flatten().as_deref(), VERSION) {
        if !force {
            usage_err(&format!("the database was migrated by arun {theirs}, newer than this binary ({VERSION}): refusing (--force applies this schema anyway)"));
        }
    }
    db.batch_execute(SCHEMA).await.map_err(|e| format!("migrate: {e}"))?;
    db.batch_execute(&format!("COMMENT ON SCHEMA rt IS 'arun {VERSION}'")).await.map_err(|e| format!("migrate: {e}"))
}

/// The harnesses file, parsed: a config error (exit 2) when it is missing or invalid.
pub fn load_harnesses(path: &std::path::Path) -> Result<HashMap<String, pool::HarnessSpec>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("harnesses file {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("harnesses file {}: {e}", path.display()))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (cmd, rest, flags) = match parse(&args) {
        Action::Help(None) => return print!("{}", top_help()),
        Action::Help(Some(n)) => return print!("{}", cmd_help(find(n).expect("a parsed command"))),
        Action::Version => return println!("arun {VERSION}"),
        Action::Bare => {
            eprint!("{}", top_help());
            std::process::exit(USAGE);
        }
        Action::Usage(msg) => usage_err(&format!("{msg}\nTry `arun --help`.")),
        Action::Run(c, rest, flags) => (c, rest, flags),
    };
    if !matches!(cmd, "run" | "hub" | "gateway") {
        // a one-shot command piped into `head` ends quietly, as a Unix tool does (the servers keep Rust's ignored
        // SIGPIPE: a peer that hangs up must be an error on that socket, never the process's death)
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    load_env_file(&home());
    let flag = |f: &str| flags.iter().find(|(k, _)| *k == f).map(|(_, v)| v.to_string());
    let (dsn, force) = (flag("--dsn"), flag("--force").is_some());
    let set = init::Set { gateway: flag("--gateway"), hub: flag("--hub"), workspace_roots: flag("--workspace-roots") };
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap_or_else(|e| die(&format!("runtime: {e}")));
    rt.block_on(command(cmd, rest, dsn, set, force));
}

async fn command(cmd: &str, rest: Vec<&str>, dsn: Option<String>, set: init::Set, force: bool) {
    match cmd {
        "config" => match rest.as_slice() {
            [] => return print!("{}", config::list()),
            ["get", k] => match config::get_one(k) {
                Ok(v) => return println!("{v}"),
                Err((code, m)) => {
                    eprintln!("arun: {m}");
                    std::process::exit(code)
                }
            },
            _ => usage_err(&format!("config: expected nothing or get <KEY>\nUsage: {}", find("config").expect("listed").synopsis)),
        },
        "doctor" => std::process::exit(doctor::run(&Cfg::from_env(var("ARUN_DSN").unwrap_or_default()), var("ARUN_DSN").is_some()).await),
        "init" => return init::run(dsn.unwrap_or_else(|| need("ARUN_DSN", cmd)), set, force).await,
        _ => {}
    }
    let cfg = Cfg::from_env(need("ARUN_DSN", cmd));
    match cmd {
        "migrate" => {
            let db = pg::connect(&cfg.dsn).await.unwrap_or_else(|e| die(&format!("db: {e}")));
            migrate(&db, force).await.unwrap_or_else(|e| die(&e));
            eprintln!("arun: rt schema applied");
        }
        "client" => {
            let (tenant, name) = (rest[0], rest[1]);
            let db = pg::connect(&cfg.dsn).await.unwrap_or_else(|e| die(&format!("db: {e}")));
            let token = format!("{}{}", hub::CLIENT_PREFIX, pg::token());
            db.execute("INSERT INTO rt.client (tenant, name, token) VALUES ($1, $2, $3) ON CONFLICT (tenant, name) DO UPDATE SET token = EXCLUDED.token", &[&tenant, &name, &token])
                .await
                .unwrap_or_else(|e| die(&format!("client: {e}")));
            println!("{token}");
            eprintln!("arun: client {name} of tenant {tenant}: token printed above (a repeat of this command rotates it)");
        }
        "database" => {
            let name = rest[0];
            let ok = name.len() <= 63 && name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_') && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            if !ok {
                usage_err(&format!("database: {name:?} is not a plain name (lowercase letters, digits, _; at most 63)"));
            }
            let created = init::ensure_database(&cfg.dsn, name).await;
            println!("{}", pg::with_db(&cfg.dsn, name));
            eprintln!("arun: database {name} {}; its DSN printed above", if created { "created" } else { "exists" });
        }
        "tenant" => {
            let (tenant, slots) = (rest[0], rest[1]);
            let slots: Option<i32> = if slots == "-" { None } else { Some(slots.parse().ok().filter(|n: &i32| *n >= 0).unwrap_or_else(|| usage_err("slots is a whole number >= 0, or '-'"))) };
            let db = pg::connect(&cfg.dsn).await.unwrap_or_else(|e| die(&format!("db: {e}")));
            db.execute("INSERT INTO rt.tenant (tenant, slots) VALUES ($1, $2) ON CONFLICT (tenant) DO UPDATE SET slots = EXCLUDED.slots", &[&tenant, &slots])
                .await
                .unwrap_or_else(|e| die(&format!("tenant: {e}")));
            eprintln!("arun: tenant {tenant}: {}", slots.map_or("the runtime's ARUN_TENANT_SLOTS".into(), |n| if n == 0 { "no limit".into() } else { format!("{n} turn(s) at once") }));
        }
        "credential" => {
            let (tenant, name, base) = (rest[0], rest[1], rest[2]);
            let cap: Option<i64> = rest.get(3).and_then(|v| v.parse().ok());
            let shared = rest.get(4).map_or(false, |v| *v == "shared");
            let mut secret = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut secret).unwrap_or_else(|e| die(&format!("stdin: {e}")));
            let secret = secret.trim().to_string();
            if secret.is_empty() {
                usage_err("no secret on stdin: pipe the key in, e.g. printf %s \"$KEY\" | arun credential … (see `arun help credential`)");
            }
            let db = pg::connect(&cfg.dsn).await.unwrap_or_else(|e| die(&format!("db: {e}")));
            let (base, kind) = if base == "login" { ("", "login") } else { (base, "openai") };
            db.execute(
                "INSERT INTO rt.credential (tenant, name, base_url, secret, daily_token_cap, shared, kind) VALUES ($1, $2, $3, $4, $5, $6, $7) \
                 ON CONFLICT (tenant, name) DO UPDATE SET base_url = EXCLUDED.base_url, secret = EXCLUDED.secret, daily_token_cap = EXCLUDED.daily_token_cap, shared = EXCLUDED.shared, \
                 kind = CASE WHEN EXCLUDED.kind = 'login' OR rt.credential.kind = 'login' THEN EXCLUDED.kind ELSE rt.credential.kind END, updated_at = now()",
                &[&tenant, &name, &base, &secret, &cap, &shared, &kind],
            )
            .await
            .unwrap_or_else(|e| die(&format!("credential: {e}")));
            eprintln!("arun: credential {name} of tenant {tenant} stored ({} chars, never printed){}", secret.len(), if shared { ", shared with every client of the tenant" } else { ", operator-only until shared" });
        }
        "gateway" => {
            let addr = cfg.gateway_addr.clone().unwrap_or_else(|| DEFAULT_GATEWAY.into());
            let l = gateway::bind(&addr).await.unwrap_or_else(|e| die(&format!("gateway: {addr}: {e}")));
            gateway::serve(l, Arc::new(gateway::Gateway::new(cfg.dsn.clone()))).await.unwrap_or_else(|e| die(&format!("gateway: {e}")));
        }
        "hub" => {
            let l = hub::bind(&cfg.hub_addr).await.unwrap_or_else(|e| die(&format!("hub: {}: {e}", cfg.hub_addr)));
            hub::serve(l, cfg.hub()).await.unwrap_or_else(|e| die(&format!("hub: {e}")));
        }
        "run" => {
            let specs = load_harnesses(&cfg.harnesses).unwrap_or_else(|e| usage_err(&format!("{e} (set ARUN_HARNESSES or ARUN_HOME; see `arun help run`)")));
            let gw = match &cfg.gateway_addr {
                Some(addr) => {
                    let l = gateway::bind(addr).await.unwrap_or_else(|e| die(&format!("gateway: {addr}: {e}")));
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
            let l = hub::bind(&cfg.hub_addr).await.unwrap_or_else(|e| die(&format!("hub: {}: {e}", cfg.hub_addr)));
            let h = cfg.hub();
            tokio::spawn(async move {
                if let Err(e) = hub::serve(l, h).await {
                    die(&format!("hub: {e}"));
                }
            });
            dispatch::run(cfg.dispatch, pool).await;
        }
        _ => unreachable!("every parsed command is matched"),
    }
}

/// A failure while running: one line on stderr, exit 1.
pub fn die(msg: &str) -> ! {
    eprintln!("arun: {msg}");
    std::process::exit(FAIL)
}

/// A usage or configuration error: one line on stderr, exit 2.
pub fn usage_err(msg: &str) -> ! {
    eprintln!("arun: {msg}");
    std::process::exit(USAGE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Action<'static> {
        let v: Vec<String> = a.iter().map(|s| s.to_string()).collect();
        parse(Box::leak(Box::new(v)))
    }

    #[test]
    fn flags_and_help() {
        assert_eq!(p(&[]), Action::Bare);
        assert_eq!(p(&["-V"]), Action::Version);
        assert_eq!(p(&["--version"]), Action::Version);
        assert_eq!(p(&["-h"]), Action::Help(None));
        assert_eq!(p(&["help"]), Action::Help(None));
        assert_eq!(p(&["help", "run"]), Action::Help(Some("run")));
        assert_eq!(p(&["client", "--help"]), Action::Help(Some("client")));
        assert!(matches!(p(&["help", "nope"]), Action::Usage(_)));
        assert!(matches!(p(&["nope"]), Action::Usage(_)));
        assert!(matches!(p(&["--nope"]), Action::Usage(_)));
    }

    #[test]
    fn arity_is_checked_and_valid_calls_pass_through() {
        assert!(matches!(p(&["run"]), Action::Run("run", r, _) if r.is_empty()));
        assert!(matches!(p(&["run", "x"]), Action::Usage(_)));
        assert!(matches!(p(&["client", "t"]), Action::Usage(_)));
        assert!(matches!(p(&["client", "t", "n"]), Action::Run("client", r, _) if r.len() == 2));
        assert!(matches!(p(&["credential", "t", "n", "https://x", "-", "shared"]), Action::Run("credential", r, _) if r == ["t", "n", "https://x", "-", "shared"]));
        assert!(matches!(p(&["credential", "t", "n"]), Action::Usage(_)));
        assert!(matches!(p(&["migrate", "--frobnicate"]), Action::Usage(_)));
        assert!(matches!(p(&["migrate", "--dsn", "x"]), Action::Usage(_)), "--dsn is init's alone");
        assert_eq!(p(&["init", "--dsn", "postgres://h/db"]), Action::Run("init", vec![], vec![("--dsn", "postgres://h/db")]));
        assert_eq!(p(&["init", "--dsn=postgres://h/db"]), Action::Run("init", vec![], vec![("--dsn", "postgres://h/db")]));
        assert!(matches!(p(&["init", "--dsn"]), Action::Usage(_)));
        assert_eq!(p(&["migrate", "--force"]), Action::Run("migrate", vec![], vec![("--force", "")]));
        assert!(matches!(p(&["migrate", "--force=yes"]), Action::Usage(_)));
        assert_eq!(p(&["init", "--gateway", "127.0.0.1:8480"]), Action::Run("init", vec![], vec![("--gateway", "127.0.0.1:8480")]));
        assert_eq!(p(&["init", "--hub", "127.0.0.1:9", "--workspace-roots=/a:/b"]), Action::Run("init", vec![], vec![("--hub", "127.0.0.1:9"), ("--workspace-roots", "/a:/b")]));
        assert!(matches!(p(&["run", "--hub", "x"]), Action::Usage(_)), "--hub is init's alone (run reads ARUN_HUB)");
    }

    #[test]
    fn every_command_has_help() {
        for c in COMMANDS {
            assert!(top_help().contains(c.name));
            assert!(cmd_help(c).contains(c.synopsis) && cmd_help(c).contains("Environment:"));
        }
    }
}
