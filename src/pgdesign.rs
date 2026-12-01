//! The database server's declared design, read from infra/pg itself (compiled in: the binary judges by the design of
//! the source it was built from, and there is no second copy to drift), and the verdicts `arun doctor` draws from it.
//!
//!   Dockerfile          LABEL arun.pg.<extension>_version="<v>"   the extension versions the image carries
//!   docker-compose.yml  image / container_name                     the runtime's own server (ARUN_PG_IMAGE / _CONTAINER)
//!                       command: [..., "-c", "<name>=<value>"]    the server settings it runs with
//!                       ports: ["<host ip>:<port>:5432"]          where it is published: exactly there, loopback only
//!                       name: ${ARUN_PG_PROJECT:-..}              the compose project the container must belong to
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
    /// (host address, host port) of every binding the compose file publishes the server on
    pub ports: Vec<(String, String)>,
    /// the image, container name and compose project, with the variables that override them resolved
    pub image: String,
    pub container: String,
    pub project: String,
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
    let project = compose.lines().find_map(|l| l.strip_prefix("name:").map(|v| interpolate(v.trim().trim_matches('"'), env))).ok_or("the compose file names no project (a top-level name:)")?;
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
    let mut ports = Vec::new();
    let mut lines = compose.lines().skip_while(|l| l.trim() != "ports:").skip(1);
    while let Some(item) = lines.next().and_then(|l| l.trim().strip_prefix("- ")) {
        let p = interpolate(item.split(" #").next().unwrap_or("").trim().trim_matches('"'), env);
        let parts: Vec<&str> = p.split(':').collect();
        let (ip, host) = match parts.len() {
            n if n >= 3 => (parts[..n - 2].join(":").trim_matches(['[', ']']).to_string(), parts[n - 2].to_string()),
            2 => ("0.0.0.0".to_string(), parts[0].to_string()),
            _ => return Err(format!("the compose port {p:?} names no host port (docker would pick one)")),
        };
        ports.push((ip, host));
    }
    if ports.is_empty() {
        return Err("the compose file publishes no port".into());
    }
    std::result::Result::Ok(Design { extensions, settings, ports, image, container, project })
}

/// The design compiled into this binary, its image, container, project and port as this environment names them. The
/// port: ARUN_PG_PORT when set, else `dsn_port` (the port ARUN_DSN reaches), never a default the host did not choose.
pub fn declared(dsn_port: u16) -> Result<Design, String> {
    parse(DOCKERFILE, COMPOSE, &|k| crate::var(k).or_else(|| (k == "ARUN_PG_PORT").then(|| dsn_port.to_string())))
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

/// The runtime's own container: its published bindings are EXACTLY the declared ones (`declared`, from the compose
/// ports), every one on a loopback address, and the DSN's port is one of them.
pub fn bindings(container: &str, declared: &[(String, String)], published: &[(String, String)], dsn_port: u16) -> Verdict {
    let show = |v: &[(String, String)]| v.iter().map(|(ip, p)| format!("{ip}:{p}")).collect::<Vec<_>>().join(", ");
    if published.is_empty() {
        return Fail(format!("{container} publishes no port"));
    }
    let wide: Vec<(String, String)> = published.iter().filter(|(ip, _)| !loopback(ip)).cloned().collect();
    if !wide.is_empty() {
        return Fail(format!("{container} is published beyond loopback: {}", show(&wide)));
    }
    let (mut got, mut want) = (published.to_vec(), declared.to_vec());
    got.sort();
    got.dedup();
    want.sort();
    want.dedup();
    if got != want {
        return Fail(format!("{container} is published on {}, declared {} (infra/pg ports, ARUN_PG_PORT)", show(&got), show(&want)));
    }
    if !published.iter().any(|(_, p)| p.parse() == std::result::Result::Ok(dsn_port)) {
        let l: Vec<&str> = published.iter().map(|(_, p)| p.as_str()).collect();
        return Fail(format!("ARUN_DSN reaches port {dsn_port}, but {container} is published on {}: ARUN_DSN is another server", l.join(", ")));
    }
    Ok(format!("{container} published exactly as declared, loopback only ({})", show(&got)))
}

/// The container is the one this compose file manages: docker's compose labels name the declared project (ARUN_PG_PROJECT)
/// and the service `pg`. Another project's container of the same name is another recipe's server; None = not a compose one.
pub fn compose_tie(container: &str, project: &str, got_project: Option<&str>, got_service: Option<&str>) -> Verdict {
    match (got_project, got_service) {
        (None, _) => Fail(format!("{container} was not started by docker compose (no project label): infra/pg does not manage it")),
        (Some(p), _) if p != project => Fail(format!("{container} belongs to compose project {p}, declared {project} (ARUN_PG_PROJECT={p} if that server is this one)")),
        (_, Some(s)) if s != "pg" => Fail(format!("{container} is compose service {s} in {project}, declared pg")),
        (_, None) => Fail(format!("{container} is in compose project {project} but carries no service label: not a container this file made")),
        _ => Ok(format!("{container} is service pg of compose project {project}")),
    }
}

/// The runtime's own container runs on the data the config records: `requested` = ARUN_PG_DATA (None = the named
/// volume `<container>-data`), `mount` = (type, volume name, source) of what docker mounts at /var/lib/postgresql.
/// The same predicate install.sh applies before it lets compose touch an existing container: equal, or no.
pub fn data(container: &str, requested: Option<&str>, mount: Option<(&str, &str, &str)>) -> Verdict {
    let trim = |p: &str| if p.len() > 1 { p.trim_end_matches('/').to_string() } else { p.to_string() };
    let volume = format!("{container}-data");
    let Some((kind, name, source)) = mount else {
        return Fail(format!("{container} mounts nothing at /var/lib/postgresql: its data is not where infra/pg puts it"));
    };
    match requested {
        Some(r) if kind == "bind" && trim(r) == trim(source) => Ok(format!("{container} runs on {source}, as ARUN_PG_DATA records")),
        Some(r) => Fail(format!("ARUN_PG_DATA is {r}, but {container} runs on {kind} {}: the config and the server disagree", if kind == "bind" { source } else { name })),
        None if kind == "volume" && name == volume => Ok(format!("{container} runs on its named volume {volume}")),
        None if kind == "bind" => Fail(format!("{container} runs on {source} but ARUN_PG_DATA is unset: record ARUN_PG_DATA={source} in arun.env (a re-install would otherwise start it on an empty volume)")),
        None => Fail(format!("{container} runs on {kind} {name}, not its named volume {volume}, and ARUN_PG_DATA is unset")),
    }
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

/// Which recipe built the image, judged by what the image says of itself, never by which file built it: `labels` =
/// its (extension, version) from its arun.pg.* labels. Present, they must be the declared ones. Absent (an image built
/// from another recipe, such as a client's older copy) provenance is NOT CHECKED, never ok; what the server actually
/// carries is judged by the ext lines (the versions it offers and holds).
pub fn provenance(want: &str, declared: &[(String, String)], labels: &[(String, String)]) -> Verdict {
    if labels.is_empty() {
        return NotChecked(format!("provenance of {want}: it carries no arun.pg.* labels (built from another recipe); the ext lines judge what it serves"));
    }
    let mut bad = Vec::new();
    for (n, v) in declared {
        match labels.iter().find(|(l, _)| l == n) {
            Some((_, lv)) if lv != v => bad.push(format!("{n} {lv} (declared {v})")),
            None => bad.push(format!("{n} unlabelled (declared {v})")),
            _ => {}
        }
    }
    if bad.is_empty() {
        Ok(format!("{want} is labelled as infra/pg declares"))
    } else {
        Fail(format!("{want}'s labels say {}: built from another revision of infra/pg", bad.join(", ")))
    }
}

/// An extension installed in a database whose versions are judged (ARUN_PG_JUDGE: a client's own databases on the
/// shared server): its installed version is the declared one.
pub fn judged(name: &str, want: &str, db: &str, got: &str) -> Verdict {
    if got == want {
        Ok(format!("{name} {got} in {db}"))
    } else {
        Fail(format!("{name} in {db} is {got}, declared {want} (ALTER EXTENSION {name} UPDATE there)"))
    }
}

/// The image's arun.pg.<extension>_version labels, from `docker image inspect`'s Config.Labels.
pub fn labels(l: &serde_json::Map<String, serde_json::Value>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = l
        .iter()
        .filter_map(|(k, v)| Some((k.strip_prefix("arun.pg.")?.strip_suffix("_version")?.to_string(), v.as_str()?.to_string())))
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn the_data_is_the_recorded_data_or_a_fail() {
        let bind = Some(("bind", "", "/srv/pg"));
        assert!(matches!(data("c", Some("/srv/pg"), bind), Ok(_)));
        assert!(matches!(data("c", Some("/srv/pg/"), bind), Ok(_)));
        assert!(matches!(data("c", Some("/srv/other"), bind), Fail(_)));
        assert!(matches!(data("c", None, bind), Fail(m) if m.contains("ARUN_PG_DATA=/srv/pg")));
        let vol = Some(("volume", "c-data", "/var/lib/docker/volumes/c-data/_data"));
        assert!(matches!(data("c", None, vol), Ok(_)));
        assert!(matches!(data("c", Some("/var/lib/docker/volumes/c-data/_data"), vol), Fail(_)));
        assert!(matches!(data("c", None, Some(("volume", "x-data", "/v"))), Fail(_)));
        assert!(matches!(data("c", None, None), Fail(_)));
    }

    #[test]
    fn the_shipped_files_declare_the_design() {
        let d = parse(DOCKERFILE, COMPOSE, &none).unwrap();
        let mut ext: Vec<&str> = d.extensions.iter().map(|(n, _)| n.as_str()).collect();
        ext.sort();
        assert_eq!(ext, ["age", "postgis", "vector"]);
        assert_eq!(d.settings, [("max_connections".to_string(), "300".to_string())]);
        assert_eq!(d.ports, [("127.0.0.1".to_string(), "5432".to_string())]);
        assert_eq!((d.image.as_str(), d.container.as_str(), d.project.as_str()), ("arun/pg:18", "arun-pg", "arun-pg"));
        // a client's existing server (e.g. a container named client-pg): every name it already has is an override, none is derived
        let over = |k: &str| match k {
            "ARUN_PG_IMAGE" => Some("x/pg:1".to_string()),
            "ARUN_PG_CONTAINER" => Some("c1".to_string()),
            "ARUN_PG_PROJECT" => Some("pg".to_string()),
            "ARUN_PG_PORT" => Some("5544".to_string()),
            _ => None,
        };
        let d = parse(DOCKERFILE, COMPOSE, &over).unwrap();
        assert_eq!((d.image.as_str(), d.container.as_str(), d.project.as_str()), ("x/pg:1", "c1", "pg"));
        assert_eq!(d.ports, [("127.0.0.1".to_string(), "5544".to_string())]);
    }

    #[test]
    fn the_shipped_compose_runs_on_an_existing_server() {
        // a client's existing server is run by THIS file through overrides alone: its data dir (a bind; unset, the named
        // volume a fresh install starts empty), a fixed project (never the container's or the directory's name), its
        // bootstrap role and database, and a healthcheck that asks for those, not for arun's
        assert!(COMPOSE.contains("- ${ARUN_PG_DATA:-data}:/var/lib/postgresql"), "the data dir");
        assert!(COMPOSE.contains("\nvolumes:\n  data:\n    name: ${ARUN_PG_CONTAINER:-arun-pg}-data"), "a fresh install's volume keeps its name");
        assert!(COMPOSE.lines().any(|l| l == "name: ${ARUN_PG_PROJECT:-arun-pg}"), "the project");
        assert!(COMPOSE.contains("POSTGRES_USER: ${POSTGRES_USER:-arun}") && COMPOSE.contains("POSTGRES_DB: ${POSTGRES_DB:-arun}"));
        let health = COMPOSE.lines().find(|l| l.contains("pg_isready")).unwrap();
        assert!(health.contains("$${POSTGRES_USER}") && health.contains("$${POSTGRES_DB}") && !health.contains("-U arun"), "{health}");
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
        let c = "name: ${PROJ:-proj}\nservices:\n  pg:\n    image: ${IMG:-a/b:1}\n    container_name: pgx\n    command: [\"postgres\", \"-c\", \"max_connections=50\", \"-c\", \"shared_buffers=1GB\"]   # why\n    ports:\n      - \"5432:5432\"\n      - \"[::1]:${P:-5}:5432\"\n    volumes:\n      - data:/x\n";
        let d = parse(df, c, &|k| (k == "P").then(|| "9".to_string())).unwrap();
        assert_eq!(d.extensions, [("vector".into(), "1.0".into()), ("age".into(), "2.0".into())]);
        assert_eq!(d.settings.len(), 2);
        let pp = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        assert_eq!(d.ports, pp(&[("0.0.0.0", "5432"), ("::1", "9")]), "a bare port is every address");
        assert_eq!((d.image.as_str(), d.project.as_str()), ("a/b:1", "proj"));
        assert!(parse("FROM x\n", c, &none).is_err(), "no labels: no design");
        assert!(parse(df, "name: p\nservices:\n  pg:\n    image: x\n    container_name: y\n", &none).is_err(), "no ports");
        assert!(parse(df, &c.replace("name: ${PROJ:-proj}\n", ""), &none).is_err(), "no project name: compose would derive one from the directory");
        assert!(parse(df, &c.replace("\"5432:5432\"", "\"5432\""), &none).is_err(), "a container port alone: docker picks the host port");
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
        let lo = b(&[("127.0.0.1", "5432")]);
        assert!(matches!(bindings("c", &lo, &lo, 5432), Ok(m) if m.contains("exactly as declared")));
        assert!(matches!(bindings("c", &lo, &b(&[("0.0.0.0", "5432")]), 5432), Fail(m) if m.contains("beyond loopback")));
        assert!(matches!(bindings("c", &lo, &b(&[("127.0.0.1", "5432"), ("192.168.1.5", "5432")]), 5432), Fail(_)));
        // loopback, but not what the compose file declares: an extra binding, another port, another loopback address
        assert!(matches!(bindings("c", &lo, &b(&[("127.0.0.1", "5432"), ("::1", "5432")]), 5432), Fail(m) if m.contains("declared 127.0.0.1:5432")));
        assert!(matches!(bindings("c", &lo, &b(&[("127.0.0.1", "5432"), ("127.0.0.1", "6000")]), 5432), Fail(m) if m.contains("declared")));
        assert!(matches!(bindings("c", &lo, &b(&[("127.0.0.2", "5432")]), 5432), Fail(m) if m.contains("declared")));
        let two = b(&[("127.0.0.1", "5432"), ("::1", "5432")]);
        assert!(matches!(bindings("c", &two, &b(&[("::1", "5432"), ("127.0.0.1", "5432")]), 5432), Ok(_)), "order is not drift");
        let other = b(&[("127.0.0.1", "5433")]);
        assert!(matches!(bindings("c", &other, &other, 5432), Fail(m) if m.contains("another server")));
        assert!(matches!(bindings("c", &lo, &[], 5432), Fail(_)));
    }

    #[test]
    fn compose_tie_verdicts() {
        assert!(matches!(compose_tie("client-pg", "pg", Some("pg"), Some("pg")), Ok(_)));
        assert!(matches!(compose_tie("client-pg", "arun-pg", Some("pg"), Some("pg")), Fail(m) if m.contains("ARUN_PG_PROJECT=pg")));
        assert!(matches!(compose_tie("c", "p", None, None), Fail(m) if m.contains("not started by docker compose")));
        assert!(matches!(compose_tie("c", "p", Some("p"), Some("db")), Fail(m) if m.contains("service db")));
        assert!(matches!(compose_tie("c", "p", Some("p"), None), Fail(m) if m.contains("no service label")));
    }

    #[test]
    fn judged_verdicts() {
        assert!(matches!(judged("age", "1.8.0", "clientdb", "1.8.0"), Ok(_)));
        assert!(matches!(judged("vector", "0.8.6", "clientdb", "0.8.4"), Fail(m) if m.contains("clientdb is 0.8.4")));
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

    #[test]
    fn provenance_verdicts() {
        let v = |x: &[(&str, &str)]| x.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        let want = v(&[("age", "1.8.0"), ("vector", "0.8.6")]);
        assert!(matches!(provenance("a/pg:18", &want, &want), Ok(_)));
        assert!(matches!(provenance("a/pg:18", &want, &v(&[("age", "1.7.0"), ("vector", "0.8.6")])), Fail(m) if m.contains("age 1.7.0")));
        assert!(matches!(provenance("a/pg:18", &want, &v(&[("vector", "0.8.6")])), Fail(m) if m.contains("age unlabelled")));
        // another recipe (no arun.pg.* labels, such as a client's own prefix): never ok, said to be unchecked
        assert!(matches!(provenance("a/pg:18", &want, &[]), NotChecked(m) if m.contains("no arun.pg.* labels")));
    }

    #[test]
    fn image_labels_are_read_by_their_prefix() {
        let l: serde_json::Value = serde_json::json!({"arun.pg.age_version": "1.8.0", "org.client.pg.vector_version": "0.8.6",
                                                     "arun.pg.vector_version": "0.8.6", "maintainer": "x"});
        assert_eq!(labels(l.as_object().unwrap()), [("age".to_string(), "1.8.0".to_string()), ("vector".to_string(), "0.8.6".to_string())]);
    }
}
