//! The command line's contract: help, version, exit codes, and which stream says what. Needs no database, except
//! `init_then_doctor_is_green`, which runs when ARUN_TEST_DSN is set (a URL; it creates and drops its own database).
//! Every run gets a home of its own: a developer's ~/.arun/arun.env is never read.

use std::process::{Command, Output};

fn arun(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_arun"));
    c.args(args).env_remove("ARUN_DSN").env("ARUN_HOME", "/nonexistent/arun-test-home");
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn version_on_stdout() {
    for f in ["--version", "-V"] {
        let o = arun(&[f], &[]);
        assert_eq!(o.status.code(), Some(0));
        assert_eq!(text(&o.stdout), format!("arun {}\n", env!("CARGO_PKG_VERSION")));
        assert!(o.stderr.is_empty());
    }
}

#[test]
fn help_on_stdout_names_every_command() {
    for a in [&["--help"][..], &["-h"], &["help"]] {
        let o = arun(a, &[]);
        assert_eq!(o.status.code(), Some(0));
        let s = text(&o.stdout);
        for c in ["init", "run", "hub", "gateway", "migrate", "client", "credential", "config", "doctor", "help"] {
            assert!(s.contains(&format!("\n  {c} ")), "{c} missing from help:\n{s}");
        }
    }
}

#[test]
fn command_help_lists_its_environment() {
    for a in [&["help", "run"][..], &["run", "--help"], &["run", "-h"]] {
        let o = arun(a, &[]);
        assert_eq!(o.status.code(), Some(0));
        let s = text(&o.stdout);
        assert!(s.contains("Usage: arun run") && s.contains("ARUN_DSN") && s.contains("ARUN_HARNESSES"), "{s}");
    }
}

#[test]
fn no_arguments_is_help_as_an_error() {
    let o = arun(&[], &[]);
    assert_eq!(o.status.code(), Some(2));
    assert!(o.stdout.is_empty());
    assert!(text(&o.stderr).contains("Usage: arun <command>"));
}

#[test]
fn usage_errors_exit_2_on_stderr() {
    for a in [&["frobnicate"][..], &["--frobnicate"], &["help", "frobnicate"], &["client", "only-tenant"], &["run", "extra"], &["migrate", "--frobnicate"]] {
        let o = arun(a, &[("ARUN_DSN", "postgres://nobody@127.0.0.1:1/x")]);
        assert_eq!(o.status.code(), Some(2), "{a:?}");
        assert!(o.stdout.is_empty(), "{a:?}");
        assert!(text(&o.stderr).starts_with("arun: "), "{a:?}");
    }
}

#[test]
fn a_missing_dsn_is_one_line_naming_the_fix() {
    for c in [&["init"][..], &["migrate"], &["run"], &["hub"], &["gateway"], &["client", "t", "n"]] {
        let o = arun(c, &[]);
        assert_eq!(o.status.code(), Some(2), "{c:?}");
        let e = text(&o.stderr);
        assert_eq!(e.lines().count(), 1, "{e}");
        assert!(e.contains("ARUN_DSN is not set") && e.contains(&format!("arun help {}", c[0])), "{e}");
    }
}

#[test]
fn run_without_a_harnesses_file_is_a_configuration_error() {
    let o = arun(&["run"], &[("ARUN_DSN", "postgres://nobody@127.0.0.1:1/x"), ("ARUN_HARNESSES", "/nonexistent/harnesses.json")]);
    assert_eq!(o.status.code(), Some(2));
    assert!(text(&o.stderr).contains("harnesses file /nonexistent/harnesses.json"));
}

#[test]
fn an_unreachable_database_is_a_failure_not_a_usage_error() {
    let o = arun(&["migrate"], &[("ARUN_DSN", "postgres://nobody@127.0.0.1:1/x")]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o.stderr).starts_with("arun: db: "));
}

#[test]
fn doctor_reports_each_failure_and_exits_1() {
    let o = arun(&["doctor"], &[("ARUN_HARNESSES", "/nonexistent/harnesses.json"), ("ARUN_HUB", "127.0.0.1:0")]);
    assert_eq!(o.status.code(), Some(1));
    let s = text(&o.stdout);
    assert!(s.contains("FAIL  database  ARUN_DSN is not set"), "{s}");
    assert!(s.contains("FAIL  harnesses"), "{s}");
    assert!(s.contains("ok    hub"), "{s}");
}

#[test]
fn init_then_doctor_is_green() {
    let Ok(base) = std::env::var("ARUN_TEST_DSN") else {
        eprintln!("ARUN_TEST_DSN not set: init test skipped");
        return;
    };
    // a database of its own on the test server: the URL's path replaced
    let db = format!("arun_init_test_{}", std::process::id());
    let (head, query) = base.split_once('?').map_or((base.as_str(), ""), |(h, q)| (h, q));
    let root = head.rsplit_once('/').map(|(r, _)| r).filter(|r| !r.ends_with('/')).expect("ARUN_TEST_DSN as a URL with a database");
    let dsn = format!("{root}/{db}{}{query}", if query.is_empty() { "" } else { "?" });
    let home = std::env::temp_dir().join(format!("arun-init-test-{}", std::process::id()));
    let h = home.to_str().unwrap();
    let bin = std::env::temp_dir().join(format!("arun-init-test-bin-{}", std::process::id()));
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink("/bin/sh", bin.join("claude-agent-acp")).unwrap();
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let env = [("ARUN_HOME", h), ("ARUN_HUB", "127.0.0.1:0"), ("ARUN_GATEWAY", "127.0.0.1:0"), ("PATH", path.as_str())];

    let run = |args: &[&str], with_dsn: bool| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_arun"));
        c.args(args).envs(env);
        for k in ["ARUN_DSN", "ARUN_HARNESSES", "ARUN_WORKSPACE_ROOTS", "ARUN_PG_CONTAINER", "ARUN_PG_IMAGE", "ARUN_PG_PROJECT", "ARUN_PG_PORT", "ARUN_PG_JUDGE"] {
            c.env_remove(k);
        }
        if with_dsn {
            c.env("ARUN_DSN", &dsn);
        }
        c.output().unwrap()
    };
    let first = run(&["init", "--gateway", "127.0.0.1:0"], true);
    let e = text(&first.stderr);
    assert_eq!(first.status.code(), Some(0), "{e}");
    assert!(e.contains(&format!("{db} created")) && e.contains("harnesses.json written") && e.contains("next:"), "{e}");
    assert!(first.stdout.is_empty());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(home.join("arun.env")).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(!std::fs::read_to_string(home.join("arun.service")).unwrap().contains(&dsn), "the DSN stays out of the unit");
    let file = std::fs::read_to_string(home.join("arun.env")).unwrap();
    assert!(file.contains("ARUN_GATEWAY=127.0.0.1:0\n") && file.contains("ARUN_DSN="), "the flag and the DSN are recorded");
    assert!(!file.contains("ARUN_HUB"), "the shell's ARUN_HUB is not copied: {file}");

    // again, the DSN now coming from arun.env alone: nothing is re-created, the harnesses file is kept; the hub and
    // the workspace roots a client passes are recorded
    let (w1, w2) = (home.join("w1"), home.join("w2"));
    std::fs::create_dir_all(&w1).unwrap();
    std::fs::create_dir_all(&w2).unwrap();
    let roots = format!("{}:{}", w1.display(), w2.display());
    let again = run(&["init", "--hub", "127.0.0.1:0", "--workspace-roots", &roots], false);
    let e = text(&again.stderr);
    assert_eq!(again.status.code(), Some(0), "{e}");
    assert!(e.contains(&format!("{db} exists")) && e.contains("harnesses.json kept"), "{e}");
    let file = std::fs::read_to_string(home.join("arun.env")).unwrap();
    assert!(file.contains("ARUN_HUB=127.0.0.1:0\n") && file.contains(&format!("ARUN_WORKSPACE_ROOTS={roots}\n")) && file.contains("ARUN_GATEWAY="), "{file}");
    let bad = run(&["init", "--workspace-roots", "relative:/x"], false);
    assert_eq!(bad.status.code(), Some(2), "a relative root is a usage error: {}", text(&bad.stderr));

    let doc = run(&["doctor"], false);
    let out = text(&doc.stdout);
    assert_eq!(doc.status.code(), Some(0), "{out}");
    assert!(out.contains("ok    schema") && out.contains("ok    harness   claude:") && out.contains("ok    config"), "{out}");
    assert!(out.lines().any(|l| l.starts_with("ok    config") && l.contains("supplies ARUN_DSN")), "{out}");
    for w in [&w1, &w2] {
        assert!(out.contains(&format!("ok    roots     {}\n", w.display())), "{out}");
    }
    // the server against infra/pg (ARUN_TEST_DSN is a server of that design): its extensions and settings are judged;
    // with no ARUN_PG_CONTAINER the image is not, and says so
    for ext in ["vector", "postgis", "age"] {
        assert!(out.lines().any(|l| l.starts_with(&format!("ok    ext       {ext} "))), "{ext}: {out}");
    }
    assert!(out.contains("ok    setting   max_connections=300 "), "{out}");
    assert!(out.lines().any(|l| l.starts_with("--    image     not checked: ARUN_PG_CONTAINER is unset")), "{out}");
    assert!(out.lines().any(|l| l.contains("listen")), "{out}");
    eprintln!("doctor on the test server:\n{out}");
    // a container doctor cannot inspect is "not checked", never ok; a missing root fails
    let mut c = Command::new(env!("CARGO_BIN_EXE_arun"));
    c.arg("doctor").envs(env).env_remove("ARUN_HARNESSES").env("ARUN_PG_CONTAINER", "arun-doctor-test-no-such-container");
    c.env("ARUN_WORKSPACE_ROOTS", format!("{roots}:{}/missing", home.display()));
    let o = c.output().unwrap();
    let out = text(&o.stdout);
    assert_eq!(o.status.code(), Some(1), "{out}");
    for what in ["listen", "image"] {
        assert!(out.lines().any(|l| l.starts_with(&format!("--    {what:<9} not checked: docker inspect arun-doctor-test-no-such-container"))), "{what}: {out}");
    }
    assert!(out.contains(&format!("FAIL  roots     {}/missing: no such directory", home.display())), "{out}");

    // the recorded version against this binary's: older, newer, then `arun migrate` records this one again
    let psql = |sql: &str| assert!(Command::new("psql").arg(&dsn).args(["-wXAtqc", sql]).stdin(std::process::Stdio::null()).status().unwrap().success());
    let schema_line = || text(&run(&["doctor"], false).stdout).lines().find(|l| l.contains("schema")).unwrap_or("").to_string();
    psql("COMMENT ON SCHEMA rt IS 'arun 0.1.0'");
    assert!(schema_line().starts_with("FAIL") && schema_line().contains("run `arun migrate`"), "{}", schema_line());
    psql("COMMENT ON SCHEMA rt IS 'arun 999.0.0'");
    assert!(schema_line().starts_with("FAIL") && schema_line().contains("older than the database"), "{}", schema_line());
    // a newer database is refused, untouched, by migrate and init alike; --force applies
    let comment = || {
        let o = Command::new("psql").arg(&dsn).args(["-wXAtqc", "SELECT obj_description('rt'::regnamespace, 'pg_namespace')"]).stdin(std::process::Stdio::null()).output().unwrap();
        text(&o.stdout).trim().to_string()
    };
    for args in [&["migrate"][..], &["init"]] {
        let o = run(args, false);
        assert_eq!(o.status.code(), Some(2), "{args:?}: {}", text(&o.stderr));
        assert!(text(&o.stderr).contains("newer than this binary"), "{}", text(&o.stderr));
        assert_eq!(comment(), "arun 999.0.0", "{args:?} left the stamp alone");
    }
    assert_eq!(run(&["migrate", "--force"], false).status.code(), Some(0));
    assert_eq!(comment(), format!("arun {}", env!("CARGO_PKG_VERSION")));
    psql("COMMENT ON SCHEMA rt IS 'arun 0.1.0'");
    assert_eq!(run(&["migrate"], false).status.code(), Some(0));
    assert!(schema_line().starts_with("ok") && schema_line().contains(&format!("migrated to {}", env!("CARGO_PKG_VERSION"))), "{}", schema_line());

    let tok = run(&["client", "t", "n"], false);
    assert_eq!(tok.status.code(), Some(0));
    assert!(text(&tok.stdout).trim().len() > 16 && !text(&tok.stderr).contains(&text(&tok.stdout).trim().to_string()));

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&bin);
    let drop = Command::new("psql").arg(&base).args(["-XAtqc", &format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)")]).status();
    assert!(drop.map_or(false, |s| s.success()), "could not drop {db}");
}

#[test]
fn the_installer_builds_this_version() {
    let sh = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh")).unwrap();
    assert!(sh.contains(&format!("\nARUN_VERSION={} ", env!("CARGO_PKG_VERSION"))), "install.sh's ARUN_VERSION differs from Cargo.toml's");
}

/// A home holding an arun.env with `text`, unique to this test.
fn home_with(name: &str, text: &str) -> String {
    let d = std::env::temp_dir().join(format!("arun-cli-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("arun.env"), text).unwrap();
    d.to_string_lossy().into_owned()
}

#[test]
fn config_get_reads_env_then_arun_env_then_the_default() {
    let h = home_with("get", "# a comment\nARUN_HUB=127.0.0.1:9100\nARUN_HUB=127.0.0.1:9200\nARUN_PG_CONTAINER=srv-pg\n");
    let get = |k: &str, env: &[(&str, &str)]| {
        let mut e = vec![("ARUN_HOME", h.as_str())];
        e.extend_from_slice(env);
        let o = arun(&["config", "get", k], &e);
        (o.status.code(), text(&o.stdout), text(&o.stderr))
    };
    // arun.env (its first line for a key), and what follows from it
    assert_eq!(get("ARUN_HUB", &[]).1, "127.0.0.1:9100\n");
    assert_eq!(get("ARUN_HUB_URL", &[]).1, "http://127.0.0.1:9100/mcp\n");
    assert_eq!(get("ARUN_PG_CONTAINER", &[]).1, "srv-pg\n");
    // the environment wins over arun.env
    assert_eq!(get("ARUN_HUB", &[("ARUN_HUB", "127.0.0.1:9300")]).1, "127.0.0.1:9300\n");
    // defaults: the runtime's own, and the database server's from infra/pg
    assert_eq!(get("ARUN_SLOTS", &[]), (Some(0), "4\n".to_string(), String::new()));
    assert_eq!(get("ARUN_TURN_SEND_CAP", &[]).1, "32\n");
    assert_eq!(get("ARUN_PG_IMAGE", &[]).1, "arun/pg:18\n");
    assert_eq!(get("ARUN_PG_PROJECT", &[]).1, "arun-pg\n");
    assert_eq!(get("ARUN_HARNESSES", &[]).1, format!("{h}/harnesses.json\n"));
    // unset with no default: nothing on stdout, exit 1; not a setting: exit 2
    let (code, out, err) = get("ARUN_GATEWAY", &[]);
    assert_eq!((code, out.as_str()), (Some(1), ""), "{err}");
    assert!(err.contains("ARUN_GATEWAY is unset"), "{err}");
    let (code, out, err) = get("ARUN_NOPE", &[]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    // bad shapes are usage errors
    for a in [&["config", "get"][..], &["config", "list"], &["config", "get", "A", "B"]] {
        assert_eq!(arun(a, &[("ARUN_HOME", &h)]).status.code(), Some(2), "{a:?}");
    }
    let _ = std::fs::remove_dir_all(&h);
}

#[test]
fn config_lists_every_setting_with_its_source_and_hides_a_password() {
    let h = home_with("list", "ARUN_DSN=postgres://u:s3cret@127.0.0.1:5432/arun\nARUN_HUB=127.0.0.1:9100\n");
    let o = arun(&["config"], &[("ARUN_HOME", &h), ("ARUN_SLOTS", "7")]);
    assert_eq!(o.status.code(), Some(0));
    let s = text(&o.stdout);
    assert!(!s.contains("s3cret"), "{s}");
    assert!(s.contains("ARUN_DSN=postgres://u:***@127.0.0.1:5432/arun  # arun.env:"), "{s}");
    assert!(s.contains("ARUN_HUB=127.0.0.1:9100  # arun.env:"), "{s}");
    assert!(s.contains("ARUN_SLOTS=7  # env:"), "{s}");
    assert!(s.contains("ARUN_LEASE_S=60  # default:"), "{s}");
    assert!(s.contains(&format!("ARUN_HOME={h}  # env:")), "{s}");
    assert!(s.contains("# ARUN_GATEWAY unset:"), "{s}");
    for k in ["ARUN_PG_CONTAINER", "ARUN_PG_IMAGE", "ARUN_PG_PROJECT", "ARUN_PG_PORT", "ARUN_PG_DATA", "ARUN_PG_ENV_FILE", "ARUN_WORKSPACES", "ARUN_KEEP_IDLE_S"] {
        assert!(s.contains(&format!("{k}=")) || s.contains(&format!("# {k} unset")), "{k} missing:\n{s}");
    }
    let _ = std::fs::remove_dir_all(&h);
}
