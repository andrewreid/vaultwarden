//! The steps that bring a database to a usable state. They take all that they need as arguments and never read `CONFIG`,
//! so they can run before the shared config is loaded. See docs/ha/DB-02-database-bootstrap.md.
//!
//! In order: `connect`, `verify_deployment`, `migrate`, and then, once that connection is closed, `DbPool::open`.
//! `DbPool::from_config` runs them for a standalone server, which has no deployment to verify.

use diesel::{Connection, ConnectionError};

use super::{DbConnInner, DbConnType};

/// Opens a single connection. SQLite creates the database if it doesn't exist, unless the URL says otherwise. How long it
/// may take is up to the URL and the driver.
pub(crate) fn connect(conn_type: &DbConnType, url: &str) -> Result<DbConnInner, ConnectionError> {
    match conn_type {
        #[cfg(mysql)]
        DbConnType::Mysql => diesel::mysql::MysqlConnection::establish(&super::mysql_url(url)).map(DbConnInner::Mysql),
        #[cfg(postgresql)]
        DbConnType::Postgresql => diesel::pg::PgConnection::establish(url).map(DbConnInner::Postgresql),
        #[cfg(sqlite)]
        DbConnType::Sqlite => diesel::sqlite::SqliteConnection::establish(url).map(DbConnInner::Sqlite),
    }
}

/// What precedes the ID of the deployment in the comment of a PostgreSQL database. Provisional, DB-03 decides.
#[cfg(postgresql)]
#[allow(dead_code, reason = "pending provider integration")]
const DEPLOYMENT_COMMENT: &str = "vaultwarden deployment ";

/// Reads the comment of the database that the session is connected to, as one nullable text. Every session that compares
/// its deployment uses this and `classify_deployment`, whatever its driver is.
#[cfg(postgresql)]
pub(crate) const DEPLOYMENT_QUERY: &str = "SELECT pg_catalog.shobj_description(oid, 'pg_database') \
    FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database()";

#[allow(dead_code, reason = "the driver's error is for the caller, and nothing reports it yet")]
#[derive(Debug)]
pub(crate) enum DeploymentError {
    /// Only PostgreSQL databases can belong to a deployment.
    Unsupported,
    /// The database didn't answer the question.
    Unavailable(diesel::result::Error),
    /// The database has no deployment. This is never a reason to initialize it.
    Missing,
    /// The database belongs to another deployment.
    Mismatch,
}

/// Without what the driver said, as that can name the host and the user.
impl std::fmt::Display for DeploymentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unsupported => "only a PostgreSQL database can have a deployment identity",
            Self::Unavailable(_) => "the deployment identity of the database can't be read",
            Self::Missing => "the database has no deployment identity",
            Self::Mismatch => "the database belongs to another deployment",
        })
    }
}

impl std::error::Error for DeploymentError {}

/// Compares what `DEPLOYMENT_QUERY` returned with the ID of this deployment, byte by byte.
#[cfg(postgresql)]
pub(crate) fn classify_deployment(comment: Option<&str>, expected: &str) -> Result<(), DeploymentError> {
    match comment.and_then(|comment| comment.strip_prefix(DEPLOYMENT_COMMENT)) {
        Some(id) if id == expected => Ok(()),
        Some(_) => Err(DeploymentError::Mismatch),
        None => Err(DeploymentError::Missing),
    }
}

/// Checks that the database belongs to this deployment. It only reads, and needs neither a table nor a migration.
#[cfg_attr(not(postgresql), allow(unused_variables, clippy::needless_pass_by_ref_mut))]
pub(crate) fn verify_deployment(conn: &mut DbConnInner, deployment_id: &str) -> Result<(), DeploymentError> {
    match conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(_) => Err(DeploymentError::Unsupported),
        #[cfg(postgresql)]
        DbConnInner::Postgresql(conn) => {
            use diesel::{
                RunQueryDsl,
                sql_types::{Nullable, Text},
            };

            let comment = diesel::dsl::sql::<Nullable<Text>>(DEPLOYMENT_QUERY)
                .get_result::<Option<String>>(conn)
                .map_err(DeploymentError::Unavailable)?;
            classify_deployment(comment.as_deref(), deployment_id)
        }
        #[cfg(sqlite)]
        DbConnInner::Sqlite(_) => Err(DeploymentError::Unsupported),
    }
}

/// Runs the migrations that the database doesn't have yet. Panics if one fails.
///
/// This changes settings of the connection that requests rely on, so it must not serve any. `sqlite_wal` turns the
/// write-ahead log of SQLite on, which the database keeps.
pub(crate) fn migrate(conn: &mut DbConnInner, #[cfg_attr(not(sqlite), allow(unused_variables))] sqlite_wal: bool) {
    // The runners are in the parent module, as the source file is part of the message of their panics
    match conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(conn) => super::mysql_migrations::run_migrations(conn),
        #[cfg(postgresql)]
        DbConnInner::Postgresql(conn) => super::postgresql_migrations::run_migrations(conn),
        #[cfg(sqlite)]
        DbConnInner::Sqlite(conn) => super::sqlite_migrations::run_migrations(conn, sqlite_wal),
    }
}

#[allow(unused_imports, reason = "pending provider integration")]
pub(crate) use admission::{ConnectError, InputError, WriterUrl, check_libpq_environment, connect_within};

/// What an independent bootstrap accepts as its database, before and while it connects. A standalone server uses none of it.
#[allow(dead_code, reason = "pending provider integration")]
pub(crate) mod admission {
    use std::{
        collections::BTreeMap,
        ffi::OsStr,
        fmt,
        net::{IpAddr, Ipv6Addr},
        path::Path,
        sync::mpsc,
        thread,
        time::Duration,
    };

    use percent_encoding::percent_decode_str;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject};

    use super::{DbConnInner, DbConnType, connect};

    /// The parameters that `DATABASE_URL` may have. libpq knows all of them. Of the driver of the notification listener,
    /// `tokio-postgres`, they are those that it knows too, and the three files, which the listener has to read itself.
    pub(crate) const PARAMETERS: [&str; 12] = [
        "application_name",
        "channel_binding",
        "connect_timeout",
        "keepalives",
        "keepalives_idle",
        "keepalives_interval",
        "sslcert",
        "sslkey",
        "sslmode",
        "sslrootcert",
        "target_session_attrs",
        "tcp_user_timeout",
    ];

    /// Other parameters of the two drivers. This only lets the error name them: what is in neither list is refused as well,
    /// but can be a part of a password that isn't percent-encoded.
    pub(crate) const REFUSED_PARAMETERS: [&str; 41] = [
        "client_encoding",
        "dbname",
        "fallback_application_name",
        "gssdelegation",
        "gssencmode",
        "gsslib",
        "host",
        "hostaddr",
        "keepalives_count",
        "keepalives_retries",
        "krbsrvname",
        "load_balance_hosts",
        "max_protocol_version",
        "min_protocol_version",
        "oauth_ca_file",
        "oauth_client_id",
        "oauth_client_secret",
        "oauth_issuer",
        "oauth_scope",
        "options",
        "passfile",
        "password",
        "port",
        "replication",
        "require_auth",
        "requirepeer",
        "scram_client_key",
        "scram_server_key",
        "service",
        "ssl",
        "ssl_max_protocol_version",
        "ssl_min_protocol_version",
        "sslcertmode",
        "sslcompression",
        "sslcrl",
        "sslcrldir",
        "sslkeylogfile",
        "sslnegotiation",
        "sslpassword",
        "sslsni",
        "user",
    ];

    /// The variables that libpq reads, up to version 19. It uses them for what the URL leaves open, and the driver of the
    /// notification listener doesn't. Not every name with this prefix is one: `PGID` and `PGDATA` are common in containers.
    pub(crate) const LIBPQ_VARIABLES: [&str; 44] = [
        "PGAPPNAME",
        "PGCHANNELBINDING",
        "PGCLIENTENCODING",
        "PGCONNECT_TIMEOUT",
        "PGDATABASE",
        "PGDATESTYLE",
        "PGGEQO",
        "PGGSSDELEGATION",
        "PGGSSENCMODE",
        "PGGSSLIB",
        "PGHOST",
        "PGHOSTADDR",
        "PGKRBSRVNAME",
        "PGLOADBALANCEHOSTS",
        "PGLOCALEDIR",
        "PGMAXPROTOCOLVERSION",
        "PGMINPROTOCOLVERSION",
        "PGOAUTHCAFILE",
        "PGOAUTHDEBUG",
        "PGOPTIONS",
        "PGPASSFILE",
        "PGPASSWORD",
        "PGPORT",
        "PGREQUIREAUTH",
        "PGREQUIREPEER",
        "PGREQUIRESSL",
        "PGSERVICE",
        "PGSERVICEFILE",
        "PGSSLCERT",
        "PGSSLCERTMODE",
        "PGSSLCOMPRESSION",
        "PGSSLCRL",
        "PGSSLCRLDIR",
        "PGSSLKEY",
        "PGSSLMAXPROTOCOLVERSION",
        "PGSSLMINPROTOCOLVERSION",
        "PGSSLMODE",
        "PGSSLNEGOTIATION",
        "PGSSLROOTCERT",
        "PGSSLSNI",
        "PGSYSCONFDIR",
        "PGTARGETSESSIONATTRS",
        "PGTZ",
        "PGUSER",
    ];

    /// Why an input is refused. It only holds texts of this file, so it can't contain anything of the URL.
    #[derive(Debug, Eq, PartialEq)]
    pub(crate) enum InputError {
        Url(&'static str),
        /// The name of the parameter, and what is wrong with it
        Parameter(&'static str, &'static str),
        /// The name of the variable
        Environment(&'static str),
    }

    impl fmt::Display for InputError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Url(problem) => write!(f, "DATABASE_URL {problem}"),
                Self::Parameter(name, problem) => write!(f, "DATABASE_URL parameter {name} {problem}"),
                Self::Environment(name) => {
                    write!(f, "{name} must not be set, as only DATABASE_URL may describe the connection")
                }
            }
        }
    }

    use InputError::{Parameter, Url};

    /// Refuses an environment that changes what libpq connects to. It takes the names of all variables, once the dotenv
    /// file is loaded. An empty variable counts too, as it does for libpq.
    pub(crate) fn check_libpq_environment(names: impl IntoIterator<Item: AsRef<OsStr>>) -> Result<(), InputError> {
        for name in names {
            if let Some(variable) = LIBPQ_VARIABLES.iter().find(|variable| name.as_ref() == **variable) {
                return Err(InputError::Environment(variable));
            }
        }
        Ok(())
    }

    /// A URL that leads to one PostgreSQL server, which has to prove who it is unless it is on this host. libpq and the
    /// notification listener understand it in the same way, so both get it as it is.
    pub(crate) struct WriterUrl(String);

    /// It has the password.
    impl fmt::Debug for WriterUrl {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("WriterUrl(***)")
        }
    }

    impl WriterUrl {
        pub(crate) fn as_str(&self) -> &str {
            &self.0
        }

        /// This reads the files that the URL names. It splits the URL as the drivers do, and refuses it where they differ.
        pub(crate) fn parse(url: &str) -> Result<Self, InputError> {
            let rest = url
                .strip_prefix("postgresql://")
                .or_else(|| url.strip_prefix("postgres://"))
                .ok_or(Url("must be a postgresql:// or postgres:// URL"))?;
            if url.contains(|c: char| c.is_whitespace() || c.is_control()) {
                return Err(Url("has whitespace or control characters, which have to be percent-encoded"));
            }

            let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
            let (authority, database) = rest.split_once('/').unwrap_or((rest, ""));
            let (credentials, address) =
                authority.split_once('@').ok_or(Url("must have a user, and a password that is percent-encoded"))?;
            if address.contains('@') {
                return Err(Url(
                    "has more than one @ before the database, those of a password have to be percent-encoded",
                ));
            }
            let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
            let part = |text, problem| decode(text).filter(|text| !text.is_empty()).ok_or(Url(problem));
            part(user, "must have a user")?;
            part(database, "must have a database")?;
            if !password.is_empty() {
                part(password, "has a password with an invalid percent-encoding")?;
            }
            let host = Host::parse(address)?;

            let parameters = parameters(query)?;
            let has_certificate = check_tls(&parameters, &host)?;
            if password.is_empty() && !has_certificate {
                return Err(Url("must have a password or a client certificate"));
            }
            Ok(Self(url.to_owned()))
        }
    }

    enum Host {
        Socket,
        Loopback,
        Remote,
    }

    impl Host {
        fn parse(address: &str) -> Result<Self, InputError> {
            const INVALID: InputError = Url("must have a host name, an IP address or the folder of a Unix socket");

            let (host, port) = if let Some(rest) = address.strip_prefix('[') {
                let (host, port) = rest.split_once(']').ok_or(INVALID)?;
                host.parse::<Ipv6Addr>().map_err(|_| INVALID)?;
                let port = if port.is_empty() {
                    None
                } else {
                    Some(port.strip_prefix(':').ok_or(INVALID)?)
                };
                (host, port)
            } else {
                address.split_once(':').map_or((address, None), |(host, port)| (host, Some(port)))
            };
            let host = decode(host).ok_or(INVALID)?;
            // libpq splits the host after it decoded it
            if host.contains(',') || address.contains(',') {
                return Err(Url("must have exactly one host"));
            }
            if port.is_some_and(|port| !is_number(port) || !port.parse::<u16>().is_ok_and(|port| port > 0)) {
                return Err(Url("has an invalid port"));
            }

            if host.starts_with('/') {
                return Ok(Self::Socket);
            }
            // The name that the certificate has to be for
            ServerName::try_from(host.as_str()).map_err(|_| INVALID)?;
            if host.eq_ignore_ascii_case("localhost") || host.parse().is_ok_and(|ip: IpAddr| ip.is_loopback()) {
                Ok(Self::Loopback)
            } else {
                Ok(Self::Remote)
            }
        }
    }

    type Parameters = BTreeMap<&'static str, String>;

    fn parameters(query: &str) -> Result<Parameters, InputError> {
        let mut parameters = Parameters::new();
        for parameter in query.split('&').filter(|_| !query.is_empty()) {
            let (name, value) = parameter.split_once('=').ok_or(Url("has a parameter without a value"))?;
            // The drivers decode the name too
            let name = decode(name).unwrap_or_default();
            let Some(name) = PARAMETERS.into_iter().find(|known| *known == name) else {
                return Err(match REFUSED_PARAMETERS.into_iter().find(|known| *known == name) {
                    Some(name) => Parameter(name, "is not supported"),
                    None => Url("has an unknown parameter"),
                });
            };
            let value = decode(value)
                .filter(|decoded| !decoded.is_empty() && !value.contains('='))
                .ok_or(Parameter(name, "is empty or not percent-encoded correctly"))?;
            check_value(name, &value)?;
            if parameters.insert(name, value).is_some() {
                return Err(Parameter(name, "is there more than once"));
            }
        }
        Ok(parameters)
    }

    /// Those that don't depend on others. Each is one that both drivers take.
    fn check_value(name: &'static str, value: &str) -> Result<(), InputError> {
        let problem = match name {
            "target_session_attrs" if value != "read-write" => "must be read-write",
            "channel_binding" if !["disable", "prefer", "require"].contains(&value) => {
                "must be disable, prefer or require"
            }
            "connect_timeout" | "keepalives" | "keepalives_idle" | "keepalives_interval" | "tcp_user_timeout"
                if !is_number(value) || value.parse::<i32>().is_err() =>
            {
                "must be a number"
            }
            _ => return Ok(()),
        };
        Err(Parameter(name, problem))
    }

    /// Returns whether there is a client certificate.
    fn check_tls(parameters: &Parameters, host: &Host) -> Result<bool, InputError> {
        const FILES: [&str; 3] = ["sslrootcert", "sslcert", "sslkey"];

        match (parameters.get("sslmode").map(String::as_str), host) {
            // libpq never uses TLS on a Unix socket, whatever the mode is
            (Some("verify-full"), Host::Socket) => {
                return Err(Parameter("sslmode", "must be disable for a Unix socket"));
            }
            (Some("verify-full"), _) => {}
            (Some("disable"), Host::Socket | Host::Loopback) => {
                // They would have no effect
                return match FILES.into_iter().find(|name| parameters.contains_key(name)) {
                    Some(name) => Err(Parameter(name, "needs sslmode=verify-full")),
                    None => Ok(false),
                };
            }
            _ => return Err(Parameter("sslmode", "must be verify-full")),
        }

        let [roots, certificate, key] = FILES.map(|name| parameters.get(name).map(String::as_str));
        match roots {
            None => return Err(Parameter("sslrootcert", "is required, as system or as the path of a PEM file")),
            Some("system") => {}
            Some(path) => check_certificates("sslrootcert", path)?,
        }
        match (certificate, key) {
            (None, None) => Ok(false),
            (Some(_), None) => Err(Parameter("sslkey", "is required with sslcert")),
            (None, Some(_)) => Err(Parameter("sslcert", "is required with sslkey")),
            (Some(certificate), Some(key)) => {
                check_certificates("sslcert", certificate)?;
                check_absolute("sslkey", key)?;
                PrivateKeyDer::from_pem_file(key)
                    .map_err(|_| Parameter("sslkey", "must be a readable PEM file with an unencrypted private key"))?;
                Ok(true)
            }
        }
    }

    fn check_certificates(name: &'static str, path: &str) -> Result<(), InputError> {
        check_absolute(name, path)?;
        let certificates = CertificateDer::pem_file_iter(path).and_then(Iterator::collect::<Result<Vec<_>, _>>);
        if certificates.is_ok_and(|certificates| !certificates.is_empty()) {
            Ok(())
        } else {
            Err(Parameter(name, "must be a readable PEM file with a certificate"))
        }
    }

    fn check_absolute(name: &'static str, path: &str) -> Result<(), InputError> {
        if Path::new(path).is_absolute() {
            Ok(())
        } else {
            Err(Parameter(name, "must be an absolute path"))
        }
    }

    fn is_number(text: &str) -> bool {
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
    }

    /// As strict as libpq is: each `%` starts a byte in hexadecimal, and none is zero. It has to be UTF-8 in addition.
    fn decode(text: &str) -> Option<String> {
        let is_byte = |rest: &str| rest.len() >= 2 && rest.bytes().take(2).all(|b| b.is_ascii_hexdigit());
        if !text.split('%').skip(1).all(is_byte) {
            return None;
        }
        let text = percent_decode_str(text).decode_utf8().ok()?;
        (!text.contains('\0')).then(|| text.into_owned())
    }

    /// Why there is no connection. What the driver said isn't part of it, as that can name the host and the user.
    #[derive(Debug, Eq, PartialEq)]
    pub(crate) enum ConnectError {
        TimedOut,
        Failed,
    }

    /// Opens a single connection as `connect` does, but waits no longer than `limit` for it. A driver can't be interrupted,
    /// so the thread that is still connecting then stays until the driver gives up, and closes what it got.
    pub(crate) fn connect_within(
        conn_type: DbConnType,
        url: &str,
        limit: Duration,
    ) -> Result<DbConnInner, ConnectError> {
        let (sender, receiver) = mpsc::sync_channel(1);
        let url = url.to_owned();
        thread::Builder::new()
            .name("database-connect".to_owned())
            .spawn(move || drop(sender.send(connect(&conn_type, &url))))
            .map_err(|_| ConnectError::Failed)?;
        match receiver.recv_timeout(limit) {
            Ok(result) => result.map_err(|_| ConnectError::Failed),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(ConnectError::TimedOut),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ConnectError::Failed),
        }
    }
}
