//! One connection per task, loopback, no TLS: the runtime sits beside its database.

pub use tokio_postgres::{Client, Error};

pub async fn connect(dsn: &str) -> Result<Client, Error> {
    connect_cfg(config(dsn)?).await
}

/// Connect to another database on the server `dsn` names, as its user (`arun init` creates the runtime's database
/// from the server's maintenance database). The password is looked up for `dsn` itself.
pub async fn connect_to(dsn: &str, db: &str) -> Result<Client, Error> {
    let mut cfg = config(dsn)?;
    cfg.dbname(db);
    connect_cfg(cfg).await
}

/// The database `dsn` names: its dbname, else (as libpq) its user's name.
pub fn db_name(dsn: &str) -> Result<String, Error> {
    let cfg: tokio_postgres::Config = dsn.parse()?;
    Ok(cfg.get_dbname().or(cfg.get_user()).unwrap_or("postgres").to_string())
}

/// The parsed DSN, with its password from ~/.pgpass when it carries none.
fn config(dsn: &str) -> Result<tokio_postgres::Config, Error> {
    let mut cfg: tokio_postgres::Config = dsn.parse()?;
    if cfg.get_password().is_none() {
        if let Some(pw) = pgpass(&cfg) {
            cfg.password(pw);
        }
    }
    Ok(cfg)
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
