//! One connection per task, loopback, no TLS: the runtime sits beside its database.

pub use tokio_postgres::{Client, Error};

pub async fn connect(dsn: &str) -> Result<Client, Error> {
    connect_cfg(config(dsn)?).await
}

/// Connect to another database on the server `dsn` names, as its user (`arun init` creates the runtime's database
/// from the server's maintenance database).
pub async fn connect_to(dsn: &str, db: &str) -> Result<Client, Error> {
    let mut cfg = config(dsn)?;
    cfg.dbname(db);
    connect_cfg(cfg).await
}

/// The database `dsn` names: its dbname, else (as libpq) its user's name.
pub fn db_name(dsn: &str) -> Result<String, Error> {
    let cfg: tokio_postgres::Config = dsn.parse()?;
    Ok(cfg_db(&cfg))
}

/// The user a DSN connects as: its own, else (as libpq) the login's.
fn cfg_user(cfg: &tokio_postgres::Config) -> String {
    cfg.get_user().map(str::to_string).or_else(|| std::env::var("USER").ok()).unwrap_or_default()
}

/// The database a DSN connects to: its own, else (as libpq) the user's name.
fn cfg_db(cfg: &tokio_postgres::Config) -> String {
    cfg.get_dbname().map(str::to_string).unwrap_or_else(|| cfg_user(cfg))
}

/// `dsn` with its database replaced by `db`, in the form it was written (a URL, or libpq's key=value words).
pub fn with_db(dsn: &str, db: &str) -> String {
    for scheme in ["postgresql://", "postgres://"] {
        if let Some(rest) = dsn.strip_prefix(scheme) {
            let (rest, query) = rest.split_once('?').map_or((rest, None), |(r, q)| (r, Some(q)));
            let authority = rest.split_once('/').map_or(rest, |(a, _)| a);
            return format!("{scheme}{authority}/{db}{}", query.map(|q| format!("?{q}")).unwrap_or_default());
        }
    }
    let mut words: Vec<String> = dsn.split_whitespace().filter(|w| !w.starts_with("dbname=")).map(str::to_string).collect();
    words.push(format!("dbname={db}"));
    words.join(" ")
}

/// The parsed DSN, with its password from the password file when it carries none (the DSNs here carry none by design).
fn config(dsn: &str) -> Result<tokio_postgres::Config, Error> {
    let mut cfg: tokio_postgres::Config = dsn.parse()?;
    if cfg.get_application_name().is_none() {
        cfg.application_name("arun");                // pg_stat_activity names the runtime's own connections
    }
    if cfg.get_password().is_none() {
        let path = match std::env::var_os("PGPASSFILE") {
            Some(p) => std::path::PathBuf::from(p),
            None => match std::env::var_os("HOME") {
                Some(h) => std::path::PathBuf::from(h).join(".pgpass"),
                None => return Ok(cfg),
            },
        };
        if let Some(pw) = pgpass(&path, &cfg) {
            cfg.password(pw);
        }
    }
    Ok(cfg)
}

/// libpq's password file: `host:port:database:user:password`, `*` matches anything, the first matching line wins,
/// `\:` and `\\` stand for `:` and `\` in any field. Like libpq, a file group or others can read is ignored (with one
/// warning), and a unix-socket host matches `localhost`.
fn pgpass(path: &std::path::Path, cfg: &tokio_postgres::Config) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    if meta.permissions().mode() & 0o077 != 0 {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| eprintln!("pg: password file {} has group or world access; ignored (chmod 0600 it)", path.display()));
        return None;
    }
    let host = match cfg.get_hosts().first() {
        Some(tokio_postgres::config::Host::Tcp(h)) => h.clone(),
        _ => "localhost".to_string(),
    };
    let port = cfg.get_ports().first().copied().unwrap_or(5432).to_string();
    pgpass_lookup(&std::fs::read_to_string(path).ok()?, &host, &port, &cfg_db(cfg), &cfg_user(cfg))
}

fn pgpass_lookup(text: &str, host: &str, port: &str, db: &str, user: &str) -> Option<String> {
    text.lines().filter(|l| !l.starts_with('#')).find_map(|l| {
        let f = pgpass_fields(l);
        let m = |i: usize, v: &str| f[i] == "*" || f[i] == v;
        (f.len() == 5 && m(0, host) && m(1, port) && m(2, db) && m(3, user)).then(|| f[4].clone())
    })
}

/// A line's fields, split at unescaped colons (the fifth takes the rest), each unescaped.
fn pgpass_fields(line: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    out.last_mut().unwrap().push(n);
                }
            }
            ':' if out.len() < 5 => out.push(String::new()),
            c => out.last_mut().unwrap().push(c),
        }
    }
    out
}

async fn connect_cfg(cfg: tokio_postgres::Config) -> Result<Client, Error> {
    let (client, conn) = cfg.connect(tokio_postgres::NoTls).await?;
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            eprintln!("pg: connection ended: {e}");
        }
    });
    Ok(client)
}

/// A LISTEN connection: every NOTIFY payload on `channel`, in order, until the connection ends (the receiver then
/// yields None and the caller reconnects; a NOTIFY sent while no LISTEN is open is gone, by Postgres' design).
pub async fn listen(dsn: &str, channel: &str) -> Result<tokio::sync::mpsc::UnboundedReceiver<String>, Error> {
    use futures_util::StreamExt;
    let (client, mut conn) = config(dsn)?.connect(tokio_postgres::NoTls).await?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut stream = futures_util::stream::poll_fn(move |cx| conn.poll_message(cx));
    let fwd = tx.clone();
    let (ended, gone) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        while let Some(Ok(m)) = stream.next().await {
            if let tokio_postgres::AsyncMessage::Notification(n) = m {
                if fwd.send(n.payload().to_string()).is_err() {
                    break;
                }
            }
        }
        drop(ended); // the connection is over: the keeper lets go too, so the receiver sees the end (review pass 24, Y1)
    });
    client.batch_execute(&format!("LISTEN {channel}")).await?;
    // the client handle keeps the connection open; it is dropped when the receiver is, or when the connection ends.
    // Holding `tx` here only until one of those: a keeper that outlived the connection kept the receiver open forever.
    tokio::spawn(async move {
        tokio::select! {
            _ = tx.closed() => {}
            _ = gone => {}
        }
        drop(client);
    });
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(dsn: &str) -> tokio_postgres::Config {
        dsn.parse().unwrap()
    }

    fn file(name: &str, text: &str, mode: u32) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = std::env::temp_dir().join(format!("arun-pgpass-{}-{name}", std::process::id()));
        std::fs::write(&p, text).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    #[test]
    fn pgpass_unescapes_colons_and_backslashes() {
        let p = file("esc", "127.0.0.1:5432:db:u:pa\\:ss\n127.0.0.1:5433:db:u:back\\\\slash\n", 0o600);
        assert_eq!(pgpass(&p, &cfg("postgres://u@127.0.0.1:5432/db")).as_deref(), Some("pa:ss"));
        assert_eq!(pgpass(&p, &cfg("postgres://u@127.0.0.1:5433/db")).as_deref(), Some("back\\slash"));
        assert_eq!(pgpass_lookup("h\\:x:*:*:*:pw\n", "h:x", "1", "d", "u").as_deref(), Some("pw"), "an escaped colon in a host field");
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn pgpass_database_defaults_to_the_user() {
        let p = file("nodb", "127.0.0.1:5432:other:u:no\n127.0.0.1:5432:u:u:yes\n", 0o600);
        assert_eq!(pgpass(&p, &cfg("host=127.0.0.1 user=u")).as_deref(), Some("yes"));
        assert_eq!(db_name("host=127.0.0.1 user=u").unwrap(), "u");
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn pgpass_readable_by_others_is_ignored() {
        let p = file("open", "*:*:*:*:pw\n", 0o644);
        assert_eq!(pgpass(&p, &cfg("postgres://u@127.0.0.1/db")), None);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn pgpass_a_socket_host_matches_localhost() {
        let p = file("sock", "localhost:5432:db:u:pw\n", 0o600);
        assert_eq!(pgpass(&p, &cfg("host=/run/postgresql user=u dbname=db")).as_deref(), Some("pw"));
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn with_db_keeps_the_form() {
        assert_eq!(with_db("postgres://u@h:5432/arun", "x"), "postgres://u@h:5432/x");
        assert_eq!(with_db("postgresql://u@h/arun?sslmode=disable", "x"), "postgresql://u@h/x?sslmode=disable");
        assert_eq!(with_db("postgres://u@h", "x"), "postgres://u@h/x");
        assert_eq!(with_db("host=h user=u dbname=arun", "x"), "host=h user=u dbname=x");
    }
}

/// 128 random bits as hex, from the kernel.
pub fn token() -> String {
    use std::io::Read;
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("/dev/urandom");
    b.iter().map(|x| format!("{x:02x}")).collect()
}
