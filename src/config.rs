//! The runtime's settings, one authority: every ARUN_* setting arun reads, its default, and where its value came from
//! (the environment, `$ARUN_HOME/arun.env`, or the default). `arun config` lists them; `arun config get <KEY>` is the
//! one way a client reads one, defaults included, so no client keeps a copy of arun's defaults.

use crate::{home, var, DEFAULT_HUB, SUPPLIED};

/// (key, what it is). The order is `arun config`'s.
pub const SETTINGS: &[(&str, &str)] = &[
    ("ARUN_HOME", "the runtime's directory, holding arun.env"),
    ("ARUN_DSN", "the runtime's Postgres (no default); its password comes from ~/.pgpass (or PGPASSFILE)"),
    ("ARUN_HUB", "hub listen address"),
    ("ARUN_HUB_URL", "the hub URL harnesses and clients are given"),
    ("ARUN_GATEWAY", "gateway listen address for `arun run`; unset = no gateway"),
    ("ARUN_HARNESSES", "the harnesses file"),
    ("ARUN_WORKSPACES", "agents' working directories"),
    ("ARUN_WORKSPACE_ROOTS", "':'-separated roots an agent's own workspace may lie under"),
    ("ARUN_SLOTS", "turns run at once"),
    ("ARUN_LEASE_S", "a turn's lease in seconds"),
    ("ARUN_MAX_TURN_S", "a turn's ceiling in seconds"),
    ("ARUN_MAX_ATTEMPTS", "attempts before a span of mail is quarantined"),
    ("ARUN_POLL_MS", "dispatcher poll interval in ms"),
    ("ARUN_CANCEL_GRACE_S", "wait for a harness to acknowledge a cancel, in seconds"),
    ("ARUN_ORPHAN_S", "a runtime unseen this long has its leases ended, in seconds"),
    ("ARUN_KEEP_IDLE_S", "an idle session is kept this long, in seconds"),
    ("ARUN_TENANT_SLOTS", "turns one tenant runs at once unless `arun tenant` sets its own (0 = no limit)"),
    ("ARUN_TURN_SEND_CAP", "sends one turn attempt may make"),
    ("ARUN_ALLOW_PRIVATE_SERVERS", "set = an agent's MCP servers may be private addresses"),
    ("ARUN_HARNESS_STDERR", "set = harness stderr joins the runtime's log"),
    ("ARUN_PG_CONTAINER", "the database server's container (install.sh's default; doctor judges it only when recorded)"),
    ("ARUN_PG_IMAGE", "the image that container runs"),
    ("ARUN_PG_PROJECT", "that container's compose project"),
    ("ARUN_PG_PORT", "that container's loopback port"),
    ("ARUN_PG_DATA", "that container's data dir (a bind); unset = the named volume <container>-data"),
    ("ARUN_PG_ENV_FILE", "the compose env file holding the server's password (a secret: 0600)"),
    ("ARUN_PG_JUDGE", "databases (comma-separated) whose extension versions doctor judges"),
];

pub const DEFAULT_SLOTS: usize = 4;
pub const DEFAULT_LEASE_S: u64 = 60;
pub const DEFAULT_MAX_TURN_S: u64 = 900;
pub const DEFAULT_MAX_ATTEMPTS: i64 = 3;
pub const DEFAULT_POLL_MS: u64 = 100;
pub const DEFAULT_CANCEL_GRACE_S: u64 = 20;
pub const DEFAULT_ORPHAN_S: u64 = 15;
pub const DEFAULT_KEEP_IDLE_S: u64 = 900;

/// A setting's default on this host (some follow ARUN_HOME or ARUN_HUB), or None: unset means "none".
pub fn default(k: &str) -> Option<String> {
    let h = || home().to_string_lossy().into_owned();
    let pg = || crate::pgdesign::parse(crate::pgdesign::DOCKERFILE, crate::pgdesign::COMPOSE, &|_| None).ok();
    Some(match k {
        "ARUN_HOME" => h(),
        "ARUN_HUB" => DEFAULT_HUB.into(),
        "ARUN_HUB_URL" => format!("http://{}/mcp", get("ARUN_HUB")?),
        "ARUN_HARNESSES" => format!("{}/harnesses.json", h()),
        "ARUN_WORKSPACES" => format!("{}/workspaces", h()),
        "ARUN_SLOTS" => DEFAULT_SLOTS.to_string(),
        "ARUN_LEASE_S" => DEFAULT_LEASE_S.to_string(),
        "ARUN_MAX_TURN_S" => DEFAULT_MAX_TURN_S.to_string(),
        "ARUN_MAX_ATTEMPTS" => DEFAULT_MAX_ATTEMPTS.to_string(),
        "ARUN_POLL_MS" => DEFAULT_POLL_MS.to_string(),
        "ARUN_CANCEL_GRACE_S" => DEFAULT_CANCEL_GRACE_S.to_string(),
        "ARUN_ORPHAN_S" => DEFAULT_ORPHAN_S.to_string(),
        "ARUN_KEEP_IDLE_S" => DEFAULT_KEEP_IDLE_S.to_string(),
        "ARUN_TENANT_SLOTS" => "0".into(),
        "ARUN_TURN_SEND_CAP" => arun::hub::DEFAULT_TURN_SEND_CAP.to_string(),
        "ARUN_PG_CONTAINER" => pg()?.container,
        "ARUN_PG_IMAGE" => pg()?.image,
        "ARUN_PG_PROJECT" => pg()?.project,
        "ARUN_PG_PORT" => pg()?.ports.first()?.1.clone(),
        "ARUN_PG_ENV_FILE" => format!("{}/pg.env", h()),
        _ => return None,
    })
}

/// A setting's value: the environment (arun.env already loaded into it), else its default.
pub fn get(k: &str) -> Option<String> {
    var(k).or_else(|| default(k))
}

/// Where a setting's value comes from.
pub fn source(k: &str) -> &'static str {
    if var(k).is_some() {
        if SUPPLIED.get().map_or(false, |s| s.iter().any(|x| x == k)) {
            "arun.env"
        } else {
            "env"
        }
    } else if default(k).is_some() {
        "default"
    } else {
        "unset"
    }
}

/// A DSN with any password replaced, for display.
fn redact(dsn: &str) -> String {
    if let Some((scheme, rest)) = dsn.split_once("://") {
        if let Some((cred, host)) = rest.split_once('@') {
            if let Some((user, _)) = cred.split_once(':') {
                return format!("{scheme}://{user}:***@{host}");
            }
        }
    }
    dsn.split_whitespace().map(|w| if w.starts_with("password=") { "password=***" } else { w }).collect::<Vec<_>>().join(" ")
}

/// `arun config`: every setting, `KEY=value  # source`, one per line; unset ones as `# KEY unset`.
pub fn list() -> String {
    let mut s = String::new();
    for (k, about) in SETTINGS {
        match get(k) {
            Some(v) => {
                let v = if *k == "ARUN_DSN" { redact(&v) } else { v };
                s.push_str(&format!("{k}={v}  # {}: {about}\n", source(k)));
            }
            None => s.push_str(&format!("# {k} unset: {about}\n")),
        }
    }
    s
}

/// `arun config get <KEY>`: Ok(value), or Err((exit status, message)): 2 for a key arun does not read, 1 for one
/// that is unset and has no default.
pub fn get_one(k: &str) -> Result<String, (i32, String)> {
    let Some((_, about)) = SETTINGS.iter().find(|(s, _)| *s == k) else {
        return Err((2, format!("config: {k} is not a runtime setting (`arun config` lists them)")));
    };
    get(k).ok_or_else(|| (1, format!("config: {k} is unset and has no default ({about})")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redaction_hides_only_the_password() {
        assert_eq!(redact("postgres://arun@127.0.0.1:5432/arun"), "postgres://arun@127.0.0.1:5432/arun");
        assert_eq!(redact("postgres://arun:s3cret@127.0.0.1/arun"), "postgres://arun:***@127.0.0.1/arun");
        assert_eq!(redact("host=x user=u password=s3cret dbname=d"), "host=x user=u password=*** dbname=d");
    }

    #[test]
    fn every_listed_setting_is_named_once() {
        let mut k: Vec<&str> = SETTINGS.iter().map(|(k, _)| *k).collect();
        k.sort();
        let n = k.len();
        k.dedup();
        assert_eq!(n, k.len());
        assert!(k.iter().all(|k| k.starts_with("ARUN_")));
    }
}
