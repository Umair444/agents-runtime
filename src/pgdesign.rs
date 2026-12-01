//! The database server's declared design, read from infra/pg itself (compiled in: the binary judges by the design of
//! the source it was built from, and there is no second copy to drift), and the verdicts `arun doctor` draws from it.
//!
//!   Dockerfile          LABEL arun.pg.<extension>_version="<v>"   the extension versions the image carries
//!   docker-compose.yml  image / container_name                     the runtime's own server (ARUN_PG_IMAGE / _CONTAINER)
//!                       command: [..., "-c", "<name>=<value>"]    the server settings it runs with
//!                       ports: ["<host ip>:<port>:5432"]          where it is published (loopback only)
//!
//! Each verdict is Ok, Fail, or NotChecked (a fact doctor could not observe, and why): never ok without observing.

pub const DOCKERFILE: &str = include_str!("../infra/pg/Dockerfile");
pub const COMPOSE: &str = include_str!("../infra/pg/docker-compose.yml");

#[derive(Debug, PartialEq)]
pub enum Verdict {
    Ok(String),
    Fail(String),
    NotChecked(String),
}
use Verdict::*;

#[derive(Debug, PartialEq)]
pub struct Design {
    /// (extension, version), as the Dockerfile's labels declare them
    pub extensions: Vec<(String, String)>,
    /// (name, value) of every `-c name=value` on the compose command line
    pub settings: Vec<(String, String)>,
    /// the host addresses the compose file publishes the server on
    pub host_ips: Vec<String>,
    /// the image and container name, with the variables that override them resolved
    pub image: String,
    pub container: String,
}

/// The design, from the two files' text; `env` resolves `${NAME:-default}` (the image and container overrides).
pub fn parse(dockerfile: &str, compose: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Design, String> {
    let mut extensions = Vec::new();
    for (i, _) in dockerfile.match_indices("arun.pg.") {
        let rest = &dockerfile[i + "arun.pg.".len()..];
        let Some((name, rest)) = rest.split_once("_version=\"") else { continue };
        let Some((v, _)) = rest.split_once('"') else { continue };
        if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            extensions.push((name.to_string(), v.to_string()));
        }
    }
    if extensions.is_empty() {
        return Err("the Dockerfile declares no arun.pg.<extension>_version label".into());
    }
    let key = |k: &str| compose.lines().find_map(|l| l.trim().strip_prefix(k).map(|v| interpolate(v.trim().trim_matches('"'), env)));
    let image = key("image:").ok_or("the compose file names no image")?;
    let container = key("container_name:").ok_or("the compose file names no container_name")?;
    let mut settings = Vec::new();
    if let Some(cmd) = compose.lines().find_map(|l| l.trim().strip_prefix("command:")) {
        let argv: Vec<String> = serde_json::from_str(cmd.split(" #").next().unwrap_or("").trim()).map_err(|e| format!("the compose command: {e}"))?;
        for w in argv.windows(2).filter(|w| w[0] == "-c") {
            let (k, v) = w[1].split_once('=').ok_or_else(|| format!("the compose command: -c {} has no '='", w[1]))?;
            settings.push((k.to_string(), v.to_string()));
        }
    }
    // the items of the `ports:` list: "<ip>:<host port>:<container port>" (no ip = every address)
    let mut host_ips = Vec::new();
    let mut lines = compose.lines().skip_while(|l| l.trim() != "ports:").skip(1);
    while let Some(item) = lines.next().and_then(|l| l.trim().strip_prefix("- ")) {
        let p = interpolate(item.split(" #").next().unwrap_or("").trim().trim_matches('"'), env);
        let parts: Vec<&str> = p.split(':').collect();
        host_ips.push(if parts.len() >= 3 { parts[..parts.len() - 2].join(":").trim_matches(['[', ']']).to_string() } else { "0.0.0.0".into() });
    }
    if host_ips.is_empty() {
        return Err("the compose file publishes no port".into());
    }
    std::result::Result::Ok(Design { extensions, settings, host_ips, image, container })
}

/// The design compiled into this binary, its image and container as this environment names them.
pub fn declared() -> Result<Design, String> {
    parse(DOCKERFILE, COMPOSE, &crate::var)
}

/// Compose's `${NAME:-default}` and `${NAME:?message}` (the message is dropped: the value is empty).
fn interpolate(s: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        let Some(j) = rest[i..].find('}') else { break };
        let inner = &rest[i + 2..i + j];
        let (name, default) = match inner.split_once(":-") {
            Some((n, d)) => (n, d),
            None => (inner.split_once(":?").map_or(inner, |(n, _)| n), ""),
        };
        out.push_str(&env(name).unwrap_or_else(|| default.to_string()));
        rest = &rest[i + j + 1..];
    }
    out.push_str(rest);
    out
}

pub fn loopback(ip: &str) -> bool {
    ip == "localhost" || ip.parse::<std::net::IpAddr>().map_or(false, |a| a.is_loopback())
}

/// An extension: the version the server offers (pg_available_extensions.default_version, None = not offered) is the
/// declared one. `elsewhere` = (database, installed version) where an installed version differs: reported, not judged
/// (what a database holds is its owner's; `ALTER EXTENSION .. UPDATE` there is theirs to run).
pub fn extension(name: &str, want: &str, available: Option<&str>, mine: Option<&str>, elsewhere: &[(String, String)]) -> Verdict {
    let others = if elsewhere.is_empty() {
        String::new()
    } else {
        let l: Vec<String> = elsewhere.iter().map(|(d, v)| format!("{v} in {d}")).collect();
        format!("; installed at another version, not judged: {} (ALTER EXTENSION {name} UPDATE there)", l.join(", "))
    };
    match (available, mine) {
        (None, _) => Fail(format!("{name}: the server does not offer it, declared {want} (not the infra/pg image?)")),
        (Some(a), _) if a != want => Fail(format!("{name}: the server offers {a}, declared {want}{others}")),
        (_, Some(m)) if m != want => Fail(format!("{name}: {want} offered, but this database has {m} (ALTER EXTENSION {name} UPDATE){others}")),
        _ => Ok(format!("{name} {want}{others}")),
    }
}

/// A `-c` setting: the server's effective value (pg_settings: value, source) is the declared one.
pub fn setting(name: &str, want: &str, got: Option<(&str, &str)>) -> Verdict {
    match got {
        None => NotChecked(format!("{name}: not readable on this server")),
        Some((v, src)) if v == want => Ok(format!("{name}={v} (from {src})")),
        Some((v, src)) => Fail(format!("{name} is {v} (from {src}), declared {want}")),
    }
}

/// The runtime's own container: every published binding is on a loopback address, and the DSN's port is one of them.
pub fn bindings(container: &str, published: &[(String, String)], dsn_port: u16) -> Verdict {
    if published.is_empty() {
        return Fail(format!("{container} publishes no port"));
    }
    let wide: Vec<String> = published.iter().filter(|(ip, _)| !loopback(ip)).map(|(ip, p)| format!("{ip}:{p}")).collect();
    if !wide.is_empty() {
        return Fail(format!("{container} is published beyond loopback: {}", wide.join(", ")));
    }
    if !published.iter().any(|(_, p)| p.parse() == std::result::Result::Ok(dsn_port)) {
        let l: Vec<&str> = published.iter().map(|(_, p)| p.as_str()).collect();
        return Fail(format!("ARUN_DSN reaches port {dsn_port}, but {container} is published on {}: ARUN_DSN is another server", l.join(", ")));
    }
    let l: Vec<String> = published.iter().map(|(ip, p)| format!("{ip}:{p}")).collect();
    Ok(format!("{container} published on loopback only ({})", l.join(", ")))
}

/// A server that is not the runtime's own container, judged from what it says of itself: the addresses it listens on
/// (listen_addresses), the address this connection reached (inet_server_addr; None = a Unix socket) and the DSN's host.
pub fn listening(listen_addresses: &str, server_addr: Option<&str>, dsn_host: &str) -> Verdict {
    if !dsn_host.starts_with('/') && !loopback(dsn_host) {
        return Fail(format!("ARUN_DSN reaches the server at {dsn_host}: it listens beyond loopback"));
    }
    let wide: Vec<&str> = listen_addresses.split(',').map(str::trim).filter(|a| !a.is_empty() && !loopback(a)).collect();
    match server_addr {
        Some(a) if !loopback(a) => NotChecked(format!(
            "the server sees this connection arrive at {a} (behind a port mapping, a container's): where that is published \
             is the host's to say (ARUN_PG_CONTAINER names the runtime's own container)"
        )),
        _ if wide.is_empty() => Ok(format!("listen_addresses = '{listen_addresses}'")),
        _ => Fail(format!("listen_addresses = '{listen_addresses}': it listens beyond loopback ({})", wide.join(", "))),
    }
}

/// The runtime's own container runs the declared image (`running` = its Config.Image, `running_id` = its image ID),
/// and the binary under it: the tag's current ID (`tag_id`, None = the tag is not on this host) is the one it runs.
pub fn image(container: &str, want: &str, running: &str, running_id: &str, tag_id: Option<&str>) -> Verdict {
    let short = |s: &str| s.trim_start_matches("sha256:").chars().take(12).collect::<String>();
    match tag_id {
        _ if running != want => Fail(format!("{container} runs {running}, declared {want} (ARUN_PG_IMAGE)")),
        None => NotChecked(format!("{container} runs {want}, but that tag is not on this host: the binary cannot be compared")),
        Some(t) if t != running_id => Fail(format!(
            "{container} runs {} but {want} is now {}: the tag moved after the container was created (a recreate swaps the binary)",
            short(running_id),
            short(t)
        )),
        Some(_) => Ok(format!("{container} runs {want} ({})", short(running_id))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn the_shipped_files_declare_the_design() {
        let d = parse(DOCKERFILE, COMPOSE, &none).unwrap();
        let mut ext: Vec<&str> = d.extensions.iter().map(|(n, _)| n.as_str()).collect();
        ext.sort();
        assert_eq!(ext, ["age", "postgis", "vector"]);
        assert_eq!(d.settings, [("max_connections".to_string(), "300".to_string())]);
        assert_eq!(d.host_ips, ["127.0.0.1"]);
        assert_eq!((d.image.as_str(), d.container.as_str()), ("arun/pg:18", "arun-pg"));
        let over = |k: &str| match k {
            "ARUN_PG_IMAGE" => Some("x/pg:1".to_string()),
            "ARUN_PG_CONTAINER" => Some("c1".to_string()),
            _ => None,
        };
        let d = parse(DOCKERFILE, COMPOSE, &over).unwrap();
        assert_eq!((d.image.as_str(), d.container.as_str()), ("x/pg:1", "c1"));
    }

    #[test]
    fn the_labels_are_the_versions_the_image_installs() {
        // the apt pins (pgvector, postgis) carry the labelled version: a label is never a claim the build does not make
        let d = parse(DOCKERFILE, COMPOSE, &none).unwrap();
        let label = |n: &str| d.extensions.iter().find(|(e, _)| e == n).map(|(_, v)| v.clone()).unwrap();
        assert!(DOCKERFILE.contains(&format!("postgresql-18-pgvector={}-", label("vector"))));
        assert!(DOCKERFILE.contains(&format!("postgresql-18-postgis-3={}+", label("postgis"))));
    }

    #[test]
    fn a_compose_file_is_parsed_by_its_own_rules() {
        let df = "LABEL arun.pg.vector_version=\"1.0\" \\\n      arun.pg.age_version=\"2.0\"\n";
        let c = "services:\n  pg:\n    image: ${IMG:-a/b:1}\n    container_name: pgx\n    command: [\"postgres\", \"-c\", \"max_connections=50\", \"-c\", \"shared_buffers=1GB\"]   # why\n    ports:\n      - \"5432:5432\"\n      - \"[::1]:${P:-5}:5432\"\n    volumes:\n      - data:/x\n";
        let d = parse(df, c, &|k| (k == "P").then(|| "9".to_string())).unwrap();
        assert_eq!(d.extensions, [("vector".into(), "1.0".into()), ("age".into(), "2.0".into())]);
        assert_eq!(d.settings.len(), 2);
        assert_eq!(d.host_ips, ["0.0.0.0", "::1"], "a bare port is every address");
        assert_eq!(d.image, "a/b:1");
        assert!(parse("FROM x\n", c, &none).is_err(), "no labels: no design");
        assert!(parse(df, "services:\n  pg:\n    image: x\n    container_name: y\n", &none).is_err(), "no ports");
    }

    #[test]
    fn extension_verdicts() {
        assert!(matches!(extension("age", "1.8.0", Some("1.8.0"), None, &[]), Ok(_)));
        assert!(matches!(extension("age", "1.8.0", Some("1.8.0"), Some("1.8.0"), &[]), Ok(_)));
        assert!(matches!(extension("age", "1.8.0", None, None, &[]), Fail(m) if m.contains("does not offer")));
        assert!(matches!(extension("age", "1.8.0", Some("1.7.0"), None, &[]), Fail(m) if m.contains("offers 1.7.0")));
        assert!(matches!(extension("age", "1.8.0", Some("1.8.0"), Some("1.7.0"), &[]), Fail(m) if m.contains("this database has 1.7.0")));
        let other = [("db1".to_string(), "0.8.4".to_string())];
        assert!(matches!(extension("vector", "0.8.6", Some("0.8.6"), None, &other), Ok(m) if m.contains("0.8.4 in db1") && m.contains("not judged")));
    }

    #[test]
    fn setting_verdicts() {
        assert!(matches!(setting("max_connections", "300", Some(("300", "command line"))), Ok(m) if m.contains("command line")));
        assert!(matches!(setting("max_connections", "300", Some(("100", "default"))), Fail(m) if m.contains("is 100")));
        assert!(matches!(setting("max_connections", "300", None), NotChecked(_)));
    }

    #[test]
    fn binding_verdicts() {
        let b = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        assert!(matches!(bindings("c", &b(&[("127.0.0.1", "5432")]), 5432), Ok(_)));
        assert!(matches!(bindings("c", &b(&[("127.0.0.1", "5432"), ("::1", "5432")]), 5432), Ok(_)));
        assert!(matches!(bindings("c", &b(&[("0.0.0.0", "5432")]), 5432), Fail(m) if m.contains("beyond loopback")));
        assert!(matches!(bindings("c", &b(&[("127.0.0.1", "5432"), ("192.168.1.5", "5432")]), 5432), Fail(_)));
        assert!(matches!(bindings("c", &b(&[("127.0.0.1", "5433")]), 5432), Fail(m) if m.contains("another server")));
        assert!(matches!(bindings("c", &[], 5432), Fail(_)));
    }

    #[test]
    fn listening_verdicts() {
        assert!(matches!(listening("localhost", Some("127.0.0.1"), "127.0.0.1"), Ok(_)));
        assert!(matches!(listening("127.0.0.1, ::1", None, "/run/postgresql"), Ok(_)));
        assert!(matches!(listening("*", Some("127.0.0.1"), "localhost"), Fail(m) if m.contains("beyond loopback")));
        assert!(matches!(listening("localhost", Some("10.0.0.5"), "db.example.com"), Fail(m) if m.contains("db.example.com")));
        assert!(matches!(listening("*", Some("172.18.0.2"), "127.0.0.1"), NotChecked(m) if m.contains("port mapping")), "a container's view of itself is not the host's");
    }

    #[test]
    fn image_verdicts() {
        assert!(matches!(image("c", "a/pg:18", "a/pg:18", "sha256:aa", Some("sha256:aa")), Ok(_)));
        assert!(matches!(image("c", "a/pg:18", "b/pg:18", "sha256:aa", Some("sha256:aa")), Fail(m) if m.contains("runs b/pg:18")));
        assert!(matches!(image("c", "a/pg:18", "a/pg:18", "sha256:aa", Some("sha256:bb")), Fail(m) if m.contains("tag moved")));
        assert!(matches!(image("c", "a/pg:18", "a/pg:18", "sha256:aa", None), NotChecked(_)));
    }
}
