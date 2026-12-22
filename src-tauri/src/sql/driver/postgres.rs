//! `PostgreSQL`, and the servers that speak its protocol (`CockroachDB`, Amazon Redshift, Greenplum), through tokio-postgres.

use super::{Driver, Results, RowSink, Stopper};
use crate::connect::tls::Tls;
use crate::error::{Error, Result};
use crate::sql::db::{Dialect, Options};
use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};
use std::any::Any;

pub struct Postgres {
    client: tokio_postgres::Client,
    dialect: Dialect,
    greenplum: bool,
}

/// A Postgres parameter sent as text, which the server parses as the target column's type, exactly as it
/// would a quoted literal. Lets one code path bind values for every column type.
#[derive(Debug)]
struct PgText<'a>(Option<&'a str>);

impl tokio_postgres::types::ToSql for PgText<'_> {
    fn to_sql(
        &self,
        _: &tokio_postgres::types::Type,
        out: &mut bytes::BytesMut,
    ) -> std::result::Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        use tokio_postgres::types::IsNull;
        Ok(match self.0 {
            Some(s) => {
                out.extend_from_slice(s.as_bytes());
                IsNull::No
            }
            None => IsNull::Yes,
        })
    }

    fn accepts(_: &tokio_postgres::types::Type) -> bool {
        true
    }

    fn encode_format(&self, _: &tokio_postgres::types::Type) -> tokio_postgres::types::Format {
        tokio_postgres::types::Format::Text
    }

    tokio_postgres::types::to_sql_checked!();
}

/// The name and version of a server that speaks Postgres's protocol, from `select version()`: "`CockroachDB` 25.1.0" from
/// "`CockroachDB` CCL v25.1.0 (…)", "Greenplum 7.1.0" from "PostgreSQL 12.12 (Greenplum Database 7.1.0 build …) on …",
/// "Redshift 1.0.12103" from "PostgreSQL 8.0.2 on …, Redshift 1.0.12103". None for Postgres itself.
pub fn compatible_version(version: &str) -> Option<String> {
    if let Some(rest) = version.strip_prefix("CockroachDB ") {
        let v = rest.split_whitespace().find_map(|w| w.strip_prefix('v')).unwrap_or_default();
        return Some(format!("CockroachDB {v}"));
    }
    [("(Greenplum Database ", "Greenplum"), (", Redshift ", "Redshift")].into_iter().find_map(|(mark, name)| {
        let (_, rest) = version.split_once(mark)?;
        let v = rest.split([' ', ')']).next().unwrap_or_default();
        Some(format!("{name} {v}"))
    })
}

/// The config for dialling `url` through a local tunnel port. `host` stays the real name, so TLS is checked against
/// it, while `hostaddr` sends the connection to 127.0.0.1.
fn tunnelled_config(url: &str, tunnel_port: u16) -> Result<tokio_postgres::Config> {
    let mut u = url::Url::parse(url)?;
    // The URL's port is replaced, not added to: tokio-postgres fills in 5432 for a URL without one, so adding the
    // tunnel's port with `Config::port` would leave two ports for one host, which it refuses.
    let _ = u.set_port(Some(tunnel_port)); // Err only for URLs that can't have a port, which parse() then reports
    let mut cfg: tokio_postgres::Config = u.as_str().parse()?;
    cfg.hostaddr(std::net::Ipv4Addr::LOCALHOST.into());
    Ok(cfg)
}

#[cfg(not(unix))]
fn socket_config(_url: &str, _socket: &str) -> Result<tokio_postgres::Config> {
    Err(Error::Invalid("Unix sockets work on macOS and Linux only"))
}

/// The URL's user and database, reached through a Unix socket instead of its host: `socket` is the socket's folder
/// (`/tmp`), or the socket itself (`/tmp/.s.PGSQL.5432`), whose name gives the port.
#[cfg(unix)]
fn socket_config(url: &str, socket: &str) -> Result<tokio_postgres::Config> {
    let from: tokio_postgres::Config = url.parse()?;
    let path = std::path::Path::new(socket);
    let named_port = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(".s.PGSQL."))
        .and_then(|p| p.parse().ok());
    let (dir, port) = match named_port {
        Some(port) => (path.parent().unwrap_or(path), port),
        None => (path, from.get_ports().first().copied().unwrap_or(5432)),
    };
    let mut cfg = tokio_postgres::Config::new();
    cfg.host_path(dir);
    cfg.port(port);
    if let Some(user) = from.get_user() {
        cfg.user(user);
    }
    if let Some(db) = from.get_dbname() {
        cfg.dbname(db);
    }
    cfg.connect_timeout(crate::sql::db::CONNECT_TIMEOUT);
    Ok(cfg)
}

impl Postgres {
    pub async fn open(
        url: &str,
        password: Option<&SecretString>,
        tls: &Tls,
        options: &Options,
        tunnel_port: Option<u16>,
    ) -> Result<Postgres> {
        let mut cfg: tokio_postgres::Config = match tunnel_port {
            Some(port) => tunnelled_config(url, port)?,
            None if !options.socket.is_empty() => socket_config(url, &options.socket)?,
            None => url.parse()?,
        };
        if let Some(password) = password {
            cfg.password(password.expose_secret());
        }
        let (mode, connector) = tls.postgres()?;
        // A Unix socket never leaves the machine, and the server offers no TLS on one.
        let on_socket = tunnel_port.is_none() && !options.socket.is_empty();
        cfg.ssl_mode(if on_socket { tokio_postgres::config::SslMode::Disable } else { mode });
        if options.direct_tls {
            cfg.ssl_negotiation(tokio_postgres::config::SslNegotiation::Direct);
        }
        if options.no_channel_binding {
            cfg.channel_binding(tokio_postgres::config::ChannelBinding::Disable);
        }
        let (client, connection) = cfg.connect(connector).await?;
        tauri::async_runtime::spawn(connection); // drives the socket; ends when the client is dropped
        // Redshift and Greenplum differ in ways the app must know before it reads or changes a row.
        let version = client.simple_query("select version()").await?.into_iter().find_map(|m| match m {
            tokio_postgres::SimpleQueryMessage::Row(r) => r.get(0).and_then(compatible_version),
            _ => None,
        });
        let is = |name: &str| version.as_ref().is_some_and(|v| v.starts_with(name));
        let dialect = if is("Redshift") { Dialect::Red } else { Dialect::Pg };
        Ok(Postgres { client, dialect, greenplum: is("Greenplum") })
    }
}

/// `params` as the text parameters the driver wants.
fn texts<'a>(params: &[Option<&'a str>]) -> Vec<PgText<'a>> {
    params.iter().copied().map(PgText).collect()
}

#[async_trait]
impl Driver for Postgres {
    fn dialect(&self) -> Dialect {
        self.dialect
    }

    fn greenplum(&self) -> bool {
        self.greenplum
    }

    async fn batch(&mut self, sql: &str) -> Result<()> {
        Ok(self.client.batch_execute(sql).await?)
    }

    // The simple-query (text) protocol renders every Postgres type as text, so no per-type decoding.
    async fn run(&mut self, sql: &str, out: &mut Results) -> Result<()> {
        use futures_util::StreamExt;
        use tokio_postgres::SimpleQueryMessage as M;
        let stream = self.client.simple_query_raw(sql).await?;
        futures_util::pin_mut!(stream);
        while let Some(msg) = stream.next().await {
            match msg? {
                M::RowDescription(cols) => out.begin(cols.iter().map(|c| c.name().to_string()).collect()),
                M::Row(row) if out.keep() => {
                    out.push((0..row.len()).map(|i| row.get(i).map(String::from)).collect());
                }
                M::CommandComplete(n) => out.end(n),
                _ => {}
            }
        }
        Ok(())
    }

    async fn execute_with(&mut self, sql: &str, params: &[Option<&str>]) -> Result<u64> {
        let params = texts(params);
        let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            params.iter().map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
        Ok(self.client.execute(sql, &refs).await?)
    }

    async fn fetch_with(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Vec<Vec<Option<String>>>> {
        let params = texts(params);
        let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
            params.iter().map(|p| p as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
        self.client
            .query(sql, &refs)
            .await?
            .iter()
            .map(|row| (0..row.len()).map(|i| row.try_get(i)).collect::<std::result::Result<Vec<_>, _>>())
            .collect::<std::result::Result<_, _>>()
            .map_err(Error::from)
    }

    async fn stream(&mut self, sql: &str, params: &[Option<&str>], sink: &mut dyn RowSink) -> Result<()> {
        use futures_util::StreamExt;
        if params.is_empty() {
            use tokio_postgres::SimpleQueryMessage as M;
            let stream = self.client.simple_query_raw(sql).await?;
            futures_util::pin_mut!(stream);
            let mut described = false;
            while let Some(msg) = stream.next().await {
                match msg? {
                    M::RowDescription(_) if described => {
                        return Err(Error::Invalid("export one statement at a time"));
                    }
                    M::RowDescription(cols) => {
                        described = true;
                        sink.columns(cols.iter().map(|c| c.name().to_string()).collect())?;
                    }
                    M::Row(row) => sink.row((0..row.len()).map(|i| row.get(i).map(String::from)).collect())?,
                    _ => {}
                }
            }
            return Ok(());
        }
        let st = self.client.prepare(sql).await?;
        sink.columns(st.columns().iter().map(|c| c.name().to_string()).collect())?;
        let stream = self.client.query_raw(&st, texts(params)).await?;
        futures_util::pin_mut!(stream);
        while let Some(row) = stream.next().await {
            let row = row?;
            sink.row((0..row.len()).map(|i| row.try_get(i)).collect::<std::result::Result<_, _>>()?)?;
        }
        Ok(())
    }

    async fn ping(&mut self) -> Result<()> {
        self.client.simple_query("").await?;
        Ok(())
    }

    fn stopper(&self) -> Stopper {
        Stopper::Pg(self.client.cancel_token())
    }

    fn lost_by(&self, _err: &Error) -> bool {
        self.client.is_closed()
    }

    fn read_only_bounds(&self) -> (&'static str, &'static str) {
        ("begin read only", "rollback")
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use tokio_postgres::config::Host;

    #[test]
    fn compatible_version_should_name_the_server_and_leave_postgres_alone() {
        let crdb = "CockroachDB CCL v25.1.0 (aarch64-unknown-linux-gnu, built 2025/02/17 13:21:41, go1.22.8 X:nocoverageredesign)";
        assert_eq!(super::compatible_version(crdb).as_deref(), Some("CockroachDB 25.1.0"));
        let red = "PostgreSQL 8.0.2 on i686-pc-linux-gnu, compiled by GCC gcc (GCC) 3.4.2 20041017 (Red Hat 3.4.2-6.fc3), Redshift 1.0.12103";
        assert_eq!(super::compatible_version(red).as_deref(), Some("Redshift 1.0.12103"));
        let gp = "PostgreSQL 12.12 (Greenplum Database 7.1.0 build commit:e7c2b1f) on x86_64-pc-linux-gnu, compiled by gcc, 64-bit";
        assert_eq!(super::compatible_version(gp).as_deref(), Some("Greenplum 7.1.0"));
        assert_eq!(super::compatible_version("PostgreSQL 16.15 on aarch64-unknown-linux-musl"), None);
    }

    #[test]
    fn tunnelled_config_should_have_one_port_whether_or_not_the_url_names_one() {
        for url in ["postgresql://u@db.internal/app", "postgresql://u@db.internal:6543/app"] {
            let cfg = super::tunnelled_config(url, 40_001).unwrap();
            assert_eq!(cfg.get_ports(), [40_001], "{url}");
            assert_eq!(cfg.get_hostaddrs(), [std::net::Ipv4Addr::LOCALHOST]);
            assert!(matches!(cfg.get_hosts(), [Host::Tcp(h)] if h == "db.internal"), "{url}: TLS checks the real name");
        }
    }

    /// A Postgres whose `version()` names Greenplum: rows get no `ctid` identity, and the DDL ends with the distribution.
    #[test]
    #[ignore = "needs a local Postgres"]
    fn local_postgres_standing_in_for_greenplum_should_hide_ctid_and_show_the_distribution() {
        use crate::connect::tls::Tls;
        use crate::sql::db::{Conn, Engine, Options};
        const DB: &str = "tm_greenplum_test";
        tauri::async_runtime::block_on(async {
            let open = |db: &'static str| async move {
                let url = format!("postgres://postgres@127.0.0.1:5432/{db}");
                Conn::open(Engine::Postgres, &url, None, &Tls::default(), &Options::default(), None).await.unwrap()
            };
            let mut admin = open("postgres").await;
            admin.query(&format!("drop database if exists {DB} with (force)")).await.unwrap();
            admin.query(&format!("create database {DB}")).await.unwrap();
            let stand_in = "create table t (id int); create schema gp; \
                 create function gp.version() returns text language sql as \
                 $$select 'PostgreSQL 12.12 (Greenplum Database 7.1.0 build x) on y'::text$$; \
                 create function gp.pg_get_table_distributedby(oid) returns text language sql as \
                 $$select 'DISTRIBUTED BY (id)'::text$$;";
            open(DB).await.query(stand_in).await.unwrap();
            let req = || {
                serde_json::from_value(serde_json::json!({
                    "table": "public.t", "filters": [], "combine": "and", "sort": [], "limit": 10, "offset": 0,
                    "count": true, "identity": true,
                }))
                .unwrap()
            };
            assert!(open(DB).await.select(&req()).await.unwrap().identity, "plain Postgres has it");
            let path = format!("alter database {DB} set search_path = gp, pg_catalog, public");
            admin.query(&path).await.unwrap();
            let mut c = open(DB).await;
            assert_eq!(c.server_version().await.unwrap(), "Greenplum 7.1.0");
            assert!(!c.select(&req()).await.unwrap().identity);
            let ddl = c.ddl("public.t").await.unwrap();
            assert!(ddl.ends_with("\n)\nDISTRIBUTED BY (id);"), "{ddl}");
            drop(c);
            admin.query(&format!("drop database {DB} with (force)")).await.unwrap();
        });
    }
}
