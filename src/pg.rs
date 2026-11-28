//! One connection per task, loopback, no TLS: the runtime sits beside its database.

pub use tokio_postgres::{Client, Error};

pub async fn connect(dsn: &str) -> Result<Client, Error> {
    let mut cfg: tokio_postgres::Config = dsn.parse()?;
    if cfg.get_password().is_none() {
        if let Some(pw) = pgpass(&cfg) {
            cfg.password(pw);
        }
    }
    let (client, conn) = cfg.connect(tokio_postgres::NoTls).await?;
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            eprintln!("pg: connection ended: {e}");
        }
    });
    Ok(client)
}

/// libpq's ~/.pgpass: `host:port:db:user:password`, `*` matches anything, first match wins. The DSNs here carry no
/// password by design, so this is where it comes from.
fn pgpass(cfg: &tokio_postgres::Config) -> Option<String> {
    let path = match std::env::var("PGPASSFILE") {
        Ok(p) => std::path::PathBuf::from(p),
        Err(_) => std::path::PathBuf::from(std::env::var("HOME").ok()?).join(".pgpass"),
    };
    let text = std::fs::read_to_string(path).ok()?;
    let host = cfg.get_hosts().first().map(|h| match h {
        tokio_postgres::config::Host::Tcp(s) => s.clone(),
        #[cfg(unix)]
        tokio_postgres::config::Host::Unix(p) => p.to_string_lossy().into_owned(),
    })?;
    let port = cfg.get_ports().first().copied().unwrap_or(5432).to_string();
    let (db, user) = (cfg.get_dbname().unwrap_or(""), cfg.get_user().unwrap_or(""));
    let m = |pat: &str, v: &str| pat == "*" || pat == v;
    text.lines().filter(|l| !l.starts_with('#')).find_map(|l| {
        let f: Vec<&str> = l.splitn(5, ':').collect();
        (f.len() == 5 && m(f[0], &host) && m(f[1], &port) && m(f[2], db) && m(f[3], user)).then(|| f[4].to_string())
    })
}

/// 128 random bits as hex, from the kernel.
pub fn token() -> String {
    use std::io::Read;
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("/dev/urandom");
    b.iter().map(|x| format!("{x:02x}")).collect()
}
