use super::*;

fn backend(url: &str) -> Result<DbConnType, String> {
    DbConnType::from_url(url).map_err(|e| e.message().to_owned())
}

#[test]
fn backends_of_urls() {
    for (url, feature, name) in [
        ("mysql://user@host/db", "mysql", "MySQL"),
        ("mysql:", "mysql", "MySQL"),
        ("mariadb://user@host/db", "mysql", "MySQL"),
        ("postgresql://user@host/db", "postgresql", "PostgreSQL"),
        ("postgres://user@host/db", "postgresql", "PostgreSQL"),
        ("sqlite://data/db.sqlite3", "sqlite", "SQLite"),
        ("sqlite::memory:", "sqlite", "SQLite"),
    ] {
        let enabled = match feature {
            #[cfg(mysql)]
            "mysql" => Some(DbConnType::Mysql),
            #[cfg(postgresql)]
            "postgresql" => Some(DbConnType::Postgresql),
            #[cfg(sqlite)]
            "sqlite" => Some(DbConnType::Sqlite),
            _ => None,
        };
        let disabled = format!("`DATABASE_URL` is a {name} URL, but the '{feature}' feature is not enabled");
        assert!(backend(url) == enabled.ok_or(disabled), "{url}");
    }

    for url in ["", "MySQL://host/db", "\"postgresql://host/db\"", "postgresql", "missing/db.sqlite3"] {
        let error = backend(url).err().unwrap();
        assert!(error.starts_with("`DATABASE_URL` does not match any known database scheme"), "{url}: {error}");
        assert_eq!(error.contains(&format!("no existing SQLite database was found at '{url}'")), cfg!(sqlite), "{url}");
    }

    // The path of a file that exists is SQLite as well
    #[cfg(sqlite)]
    assert!(backend("Cargo.toml") == Ok(DbConnType::Sqlite));
}

#[cfg(mysql)]
#[test]
fn urls_for_the_mysql_driver() {
    assert_eq!(mysql_url("mysql://host/mariadb:"), "mysql://host/mariadb:");
    assert_eq!(mysql_url("mariadb://user@host/db?ssl_mode=required"), "mysql://user@host/db?ssl_mode=required");
}

mod admission {
    use std::{fs, path::PathBuf};

    use super::bootstrap::{
        InputError, WriterUrl,
        admission::{LIBPQ_VARIABLES, PARAMETERS, REFUSED_PARAMETERS},
        check_libpq_environment,
    };

    /// A folder with PEM files, of which only the form counts.
    struct Files(PathBuf);

    impl Files {
        fn new() -> Self {
            let pem = |label: &str, header: &str| {
                format!("-----BEGIN {label}-----\n{header}MAMCAQA=\n-----END {label}-----\n")
            };
            let folder = std::env::temp_dir().join(format!("vaultwarden-admission-{}", crate::util::get_uuid()));
            fs::create_dir(&folder).unwrap();
            let certificate = pem("CERTIFICATE", "");
            for (name, content) in [
                ("ca.pem", format!("{certificate}{certificate}")),
                ("key.pem", pem("PRIVATE KEY", "")),
                ("encrypted.pem", pem("ENCRYPTED PRIVATE KEY", "")),
                (
                    "legacy.pem",
                    pem(
                        "RSA PRIVATE KEY",
                        "Proc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,000102030405060708090A0B0C0D0E0F\n\n",
                    ),
                ),
                ("text.pem", "marker".to_owned()),
                ("broken.pem", format!("{certificate}-----BEGIN CERTIFICATE-----\n")),
            ] {
                fs::write(folder.join(name), content).unwrap();
            }
            Self(folder)
        }

        /// Parses `url` with the path of this folder for `{}`, and returns the error.
        fn parse(&self, url: &str) -> Result<(), String> {
            let url = url.replace("{}", self.0.to_str().unwrap());
            WriterUrl::parse(&url).map(|parsed| assert_eq!(parsed.as_str(), url)).map_err(|e| e.to_string())
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    const TLS: &str = "sslmode=verify-full&sslrootcert=system";

    #[test]
    fn accepted_urls() {
        let files = Files::new();
        for url in [
            "postgresql://user:marker@db.example.com/vault?{tls}",
            "postgres://user:marker@db.example.com:6432/vault?{tls}",
            "postgresql://user:marker@db_1/vault?{tls}",
            "postgresql://user:marker@192.0.2.1/vault?{tls}",
            "postgresql://user:marker@[2001:db8::1]:5432/vault?{tls}",
            "postgresql://user:marker@localhost/vault?{tls}",
            // What the drivers take as it is, and what has to be encoded
            "postgresql://us%40er:m#a:r%2F%3F%25ker@db/va%20ult?{tls}",
            "postgresql://user:marker@db/vault?sslmode=verify-full&sslrootcert={}/ca.pem",
            "postgresql://user:marker@db/vault?sslmode=verify-full&sslrootcert=system&sslcert={}/ca.pem&sslkey={}/key.pem",
            "postgresql://user@db/vault?sslmode=verify-full&sslrootcert=system&sslcert={}/ca.pem&sslkey={}/key.pem",
            "postgresql://user:@db/vault?sslmode=verify-full&sslrootcert={}/ca.pem&sslcert={}/ca.pem&sslkey={}/key.pem",
            "postgresql://user:marker@localhost/vault?sslmode=disable",
            "postgresql://user:marker@127.0.0.1:5432/vault?sslmode=disable",
            "postgresql://user:marker@[::1]/vault?sslmode=disable",
            "postgresql://user:marker@%2Fvar%2Frun%2Fpostgresql/vault?sslmode=disable",
            // libpq decodes the names as well
            "postgresql://user:marker@localhost/vault?ssl%6Dode=disable",
        ] {
            assert_eq!(files.parse(&url.replace("{tls}", TLS)), Ok(()), "{url}");
        }
    }

    /// The whole text is compared, here and in `refused_parameters`, so nothing of the URL can be in it.
    #[test]
    fn refused_urls() {
        const USER: &str = "must have a user, and a password that is percent-encoded";
        const AT: &str = "has more than one @ before the database, those of a password have to be percent-encoded";
        const HOST: &str = "must have a host name, an IP address or the folder of a Unix socket";
        const HOSTS: &str = "must have exactly one host";
        const SPACE: &str = "has whitespace or control characters, which have to be percent-encoded";
        const PASSWORD: &str = "must have a password or a client certificate";
        const UNKNOWN: &str = "has an unknown parameter";

        let files = Files::new();
        for (url, error) in [
            ("", "must be a postgresql:// or postgres:// URL"),
            ("marker", "must be a postgresql:// or postgres:// URL"),
            ("postgresql:marker", "must be a postgresql:// or postgres:// URL"),
            ("PostgreSQL://user:marker@db/vault?{tls}", "must be a postgresql:// or postgres:// URL"),
            ("mysql://user:marker@db/vault", "must be a postgresql:// or postgres:// URL"),
            ("sqlite://marker.sqlite3", "must be a postgresql:// or postgres:// URL"),
            ("host=db user=marker", "must be a postgresql:// or postgres:// URL"),
            ("postgresql://user:marker@db/vault?{tls}\n", SPACE),
            ("postgresql://user:mar ker@db/vault?{tls}", SPACE),
            // User, password and database
            ("postgresql://db/vault?{tls}", USER),
            ("postgresql://db?application_name=user:marker@db", USER),
            ("postgresql://user:mar/ker@db/vault?{tls}", USER),
            ("postgresql://user:mar?ker@db/vault?{tls}", USER),
            ("postgresql://:marker@db/vault?{tls}", "must have a user"),
            ("postgresql://us%4zer:marker@db/vault?{tls}", "must have a user"),
            ("postgresql://user:mar@ker@db/vault?{tls}", AT),
            ("postgresql://user:mar%zzker@db/vault?{tls}", "has a password with an invalid percent-encoding"),
            ("postgresql://user:marker%00@db/vault?{tls}", "has a password with an invalid percent-encoding"),
            ("postgresql://user:marker%ff@db/vault?{tls}", "has a password with an invalid percent-encoding"),
            ("postgresql://user@db/vault?{tls}", PASSWORD),
            ("postgresql://user:@db/vault?{tls}", PASSWORD),
            ("postgresql://user@%2Fmarker/vault?sslmode=disable", PASSWORD),
            ("postgresql://user:marker@db?{tls}", "must have a database"),
            ("postgresql://user:marker@db/?{tls}", "must have a database"),
            // Host
            ("postgresql://user:marker@/vault?{tls}", HOST),
            ("postgresql://user:marker@:5432/vault?{tls}", HOST),
            ("postgresql://user:marker@mar!ker/vault?{tls}", HOST),
            ("postgresql://user:marker@%40marker/vault?sslmode=disable", HOST),
            ("postgresql://user:marker@[marker]/vault?{tls}", HOST),
            ("postgresql://user:marker@[::1/vault?{tls}", HOST),
            ("postgresql://user:marker@[::1]5432/vault?{tls}", HOST),
            ("postgresql://user:marker@db1,db2/vault?{tls}", HOSTS),
            ("postgresql://user:marker@db1%2Cdb2/vault?{tls}", HOSTS),
            ("postgresql://user:marker@db1:5432,db2:5432/vault?{tls}", HOSTS),
            ("postgresql://user:marker@localhost,db2/vault?sslmode=disable", HOSTS),
            ("postgresql://user:marker@%2Frun,%2Ftmp/vault?sslmode=disable", HOSTS),
            ("postgresql://user:marker@db:/vault?{tls}", "has an invalid port"),
            ("postgresql://user:marker@db:0/vault?{tls}", "has an invalid port"),
            ("postgresql://user:marker@db:+5432/vault?{tls}", "has an invalid port"),
            ("postgresql://user:marker@db:65536/vault?{tls}", "has an invalid port"),
            ("postgresql://user:marker@::1/vault?{tls}", "has an invalid port"),
            // The form of the parameters
            ("postgresql://user:marker@db/vault?{tls}&marker=1", UNKNOWN),
            ("postgresql://user:marker@db/vault?{tls}&SSLMODE=disable", UNKNOWN),
            ("postgresql://user:marker@db/vault?{tls}&%zz=1", UNKNOWN),
            ("postgresql://user:marker@db/vault?{tls}&", "has a parameter without a value"),
            ("postgresql://user:marker@db/vault?marker", "has a parameter without a value"),
        ] {
            let found = files.parse(&url.replace("{tls}", TLS));
            assert_eq!(found, Err(format!("DATABASE_URL {error}")), "{url}");
        }
    }

    #[test]
    fn refused_parameters() {
        const FULL: &str = "must be verify-full";
        const ENCODED: &str = "is empty or not percent-encoded correctly";
        const ABSOLUTE: &str = "must be an absolute path";
        const CERTIFICATE: &str = "must be a readable PEM file with a certificate";
        const KEY: &str = "must be a readable PEM file with an unencrypted private key";

        let files = Files::new();
        for (host, query, name, error) in [
            ("db", "", "sslmode", FULL),
            ("db", "sslrootcert=system", "sslmode", FULL),
            ("localhost", "", "sslmode", FULL),
            ("db", "sslmode=require&sslrootcert=system", "sslmode", FULL),
            ("db", "sslmode=verify-ca&sslrootcert=system", "sslmode", FULL),
            ("db", "sslmode=prefer", "sslmode", FULL),
            ("db", "sslmode=marker", "sslmode", FULL),
            ("localhost", "sslmode=require", "sslmode", FULL),
            ("db", "sslmode=disable", "sslmode", FULL),
            ("localhost.example.com", "sslmode=disable", "sslmode", FULL),
            ("192.0.2.1", "sslmode=disable", "sslmode", FULL),
            ("[2001:db8::1]", "sslmode=disable", "sslmode", FULL),
            ("%2Frun", "sslmode=verify-full&sslrootcert=system", "sslmode", "must be disable for a Unix socket"),
            ("db", "sslmode=verify-full&sslrootcert=system&sslmode=disable", "sslmode", "is there more than once"),
            ("db", "sslmode=", "sslmode", ENCODED),
            ("db", "sslmode=verify%2", "sslmode", ENCODED),
            ("db", "sslmode==verify-full", "sslmode", ENCODED),
            ("db", "{tls}&application_name=marker%00", "application_name", ENCODED),
            ("db", "sslmode=verify-full", "sslrootcert", "is required, as system or as the path of a PEM file"),
            ("db", "sslmode=verify-full&sslrootcert=marker.pem", "sslrootcert", ABSOLUTE),
            ("db", "sslmode=verify-full&sslrootcert={}/marker.pem", "sslrootcert", CERTIFICATE),
            ("db", "sslmode=verify-full&sslrootcert={}", "sslrootcert", CERTIFICATE),
            ("db", "sslmode=verify-full&sslrootcert={}/text.pem", "sslrootcert", CERTIFICATE),
            ("db", "sslmode=verify-full&sslrootcert={}/key.pem", "sslrootcert", CERTIFICATE),
            ("db", "sslmode=verify-full&sslrootcert={}/broken.pem", "sslrootcert", CERTIFICATE),
            ("db", "{tls}&sslcert={}/ca.pem", "sslkey", "is required with sslcert"),
            ("db", "{tls}&sslkey={}/key.pem", "sslcert", "is required with sslkey"),
            ("db", "{tls}&sslcert=ca.pem&sslkey={}/key.pem", "sslcert", ABSOLUTE),
            ("db", "{tls}&sslcert={}/text.pem&sslkey={}/key.pem", "sslcert", CERTIFICATE),
            ("db", "{tls}&sslcert={}/ca.pem&sslkey=key.pem", "sslkey", ABSOLUTE),
            ("db", "{tls}&sslcert={}/ca.pem&sslkey={}/ca.pem", "sslkey", KEY),
            ("db", "{tls}&sslcert={}/ca.pem&sslkey={}/encrypted.pem", "sslkey", KEY),
            ("db", "{tls}&sslcert={}/ca.pem&sslkey={}/legacy.pem", "sslkey", KEY),
            ("localhost", "sslmode=disable&sslrootcert=system", "sslrootcert", "needs sslmode=verify-full"),
            (
                "localhost",
                "sslmode=disable&sslcert={}/ca.pem&sslkey={}/key.pem",
                "sslcert",
                "needs sslmode=verify-full",
            ),
            ("db", "{tls}&target_session_attrs=any", "target_session_attrs", "must be read-write"),
            ("db", "{tls}&target_session_attrs=read-only", "target_session_attrs", "must be read-write"),
            ("db", "{tls}&channel_binding=marker", "channel_binding", "must be disable, prefer or require"),
            ("db", "{tls}&connect_timeout=-1", "connect_timeout", "must be a number"),
            ("db", "{tls}&keepalives=marker", "keepalives", "must be a number"),
            ("db", "{tls}&tcp_user_timeout=2147483648", "tcp_user_timeout", "must be a number"),
        ] {
            let url = format!("postgresql://user:marker@{host}/vault?{}", query.replace("{tls}", TLS));
            assert_eq!(files.parse(&url), Err(format!("DATABASE_URL parameter {name} {error}")), "{url}");
        }
    }

    /// A parameter that is added has to be one that libpq and `tokio-postgres` take with these values.
    #[test]
    fn known_parameters() {
        let files = Files::new();
        let values = [
            ("application_name", "vault%20warden"),
            ("channel_binding", "require"),
            ("connect_timeout", "10"),
            ("keepalives", "1"),
            ("keepalives_idle", "30"),
            ("keepalives_interval", "10"),
            ("sslcert", "{}/ca.pem"),
            ("sslkey", "{}/key.pem"),
            ("sslmode", "verify-full"),
            ("sslrootcert", "{}/ca.pem"),
            ("target_session_attrs", "read-write"),
            ("tcp_user_timeout", "30000"),
        ];
        assert_eq!(values.map(|(name, _)| name), PARAMETERS);
        let query = values.map(|(name, value)| format!("{name}={value}")).join("&");
        assert_eq!(files.parse(&format!("postgresql://user:marker@db/vault?{query}")), Ok(()));

        for name in REFUSED_PARAMETERS {
            let found = files.parse(&format!("postgresql://user:marker@db/vault?{TLS}&{name}=marker"));
            assert_eq!(found, Err(format!("DATABASE_URL parameter {name} is not supported")));
        }
    }

    #[test]
    fn a_url_is_not_shown() {
        let url = WriterUrl::parse("postgresql://user:marker@localhost/vault?sslmode=disable").unwrap();
        assert_eq!(format!("{url:?}"), "WriterUrl(***)");
    }

    #[test]
    fn variables_of_libpq() {
        // Those that lead to another server, or that weaken the connection
        for name in [
            "PGDATABASE",
            "PGHOST",
            "PGHOSTADDR",
            "PGOPTIONS",
            "PGPASSFILE",
            "PGPASSWORD",
            "PGPORT",
            "PGSERVICE",
            "PGSSLMODE",
            "PGSSLROOTCERT",
            "PGUSER",
        ] {
            assert!(LIBPQ_VARIABLES.contains(&name), "{name}");
        }
        for name in LIBPQ_VARIABLES {
            let error = check_libpq_environment(["HOME", name]).unwrap_err();
            assert_eq!(error, InputError::Environment(name));
            assert_eq!(
                error.to_string(),
                format!("{name} must not be set, as only DATABASE_URL may describe the connection")
            );
        }
        // The last are of other programs, and of Kubernetes for a service with the name pg
        let others = ["DATABASE_URL", "PATH", "pghost", "PG", "PGID", "PGDATA", "PG_PORT", "PG_SERVICE_HOST"];
        assert_eq!(check_libpq_environment(others), Ok(()));
        assert_eq!(check_libpq_environment([""; 0]), Ok(()));
    }

    #[cfg(postgresql)]
    #[test]
    fn comments_of_deployments() {
        use super::bootstrap::{DeploymentError, classify_deployment};

        assert!(matches!(classify_deployment(Some("vaultwarden deployment a-1"), "a-1"), Ok(())));
        for comment in
            [None, Some(""), Some("a-1"), Some(" vaultwarden deployment a-1"), Some("Vaultwarden deployment a-1")]
        {
            assert!(matches!(classify_deployment(comment, "a-1"), Err(DeploymentError::Missing)), "{comment:?}");
        }
        for id in ["", "a-2", "a-11", "a-", "A-1", "a-1 ", " a-1", "a-1\n"] {
            let comment = format!("vaultwarden deployment {id}");
            assert!(matches!(classify_deployment(Some(&comment), "a-1"), Err(DeploymentError::Mismatch)), "{id:?}");
        }
    }

    #[cfg(postgresql)]
    #[test]
    fn a_server_that_never_answers() {
        use std::{net::TcpListener, time::Instant};

        use super::{
            DbConnType, Duration,
            bootstrap::{ConnectError, connect_within},
        };

        // The system accepts the connection, and nothing reads from it
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("postgresql://user:marker@{}/vault?sslmode=disable", listener.local_addr().unwrap());
        let started = Instant::now();
        let result = connect_within(DbConnType::Postgresql, &url, Duration::from_millis(300));
        assert_eq!(result.err(), Some(ConnectError::TimedOut));
        let elapsed = started.elapsed();
        assert!((Duration::from_millis(300)..Duration::from_secs(10)).contains(&elapsed), "{elapsed:?}");

        drop(listener);
        let result = connect_within(DbConnType::Postgresql, &url, Duration::from_secs(30));
        assert_eq!(result.err(), Some(ConnectError::Failed));
    }
}

/// The statements that `options` runs on a new connection, and whether the pool may use that.
fn acquire(conn_type: &DbConnType, url: &str, options: &PoolConnOptions) -> (Vec<String>, Result<(), String>) {
    use diesel::{Connection, connection::InstrumentationEvent};

    let mut conn = bootstrap::connect(conn_type, url).unwrap();
    let statements = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&statements);
    conn.set_instrumentation(move |event: InstrumentationEvent<'_>| {
        if let InstrumentationEvent::StartQuery {
            query,
            ..
        } = event
        {
            recorded.lock().unwrap().push(query.to_string());
        }
    });
    let result = options.on_acquire(&mut conn).map_err(|e| e.to_string());
    drop(conn);
    let statements = statements.lock().unwrap().clone();
    (statements, result)
}

/// A standalone server asks nothing about a deployment.
fn assert_statements_of_new_connections(conn_type: &DbConnType, url: &str) {
    let mut options = PoolConnOptions {
        deployment_id: None,
        options: DbConnOptions {
            init_stmts: String::new(),
        },
    };
    assert_eq!(acquire(conn_type, url, &options), (vec![], Ok(())));
    options.options.init_stmts = "SELECT 1".to_owned();
    assert_eq!(acquire(conn_type, url, &options), (vec!["SELECT 1".to_owned()], Ok(())));

    // The configured statements don't run on a database that isn't the expected
    options.deployment_id = Some("synthetic-1".to_owned());
    let (statements, result) = acquire(conn_type, url, &options);
    if url.starts_with("postgres") {
        #[cfg(postgresql)]
        assert!(matches!(&statements[..], [query] if query.starts_with(bootstrap::DEPLOYMENT_QUERY)), "{statements:?}");
        assert_eq!(result, Err("the database has no deployment identity".to_owned()));
    } else {
        assert_eq!(statements, [""; 0]);
        assert_eq!(result, Err("only a PostgreSQL database can have a deployment identity".to_owned()));
    }
}

/// `comment` sets the comment of the database, which is that of the deployment `synthetic-1` at first.
#[cfg(postgresql)]
fn assert_pool_checks_deployment(url: &str, mut comment: impl FnMut(&str)) {
    let open = |deployment_id: Option<&str>| {
        Pool::builder()
            .max_size(2)
            .min_idle(Some(0))
            .connection_timeout(Duration::from_secs(1))
            .connection_customizer(Box::new(PoolConnOptions {
                deployment_id: deployment_id.map(str::to_owned),
                options: DbConnOptions {
                    init_stmts: String::new(),
                },
            }))
            .build(DbConnManager::new(url))
            .unwrap()
    };
    let refused = |pool: &Pool<DbConnManager>, reason: &str| {
        let error = pool.get().err().unwrap().to_string();
        assert!(error.contains(reason), "{error}");
        assert_eq!(pool.state().idle_connections, 0);
    };

    let pool = open(Some("synthetic-1"));
    let first = pool.get().unwrap();
    comment("''vaultwarden deployment synthetic-2''");
    // The one that it has was checked before, and a new one isn't used
    refused(&pool, "the database belongs to another deployment");
    drop(first);
    pool.get().unwrap().batch_execute("SELECT 1").unwrap();
    open(Some("synthetic-2")).get().unwrap();

    refused(&open(Some("synthetic-1")), "the database belongs to another deployment");
    open(None).get().unwrap();
    comment("NULL");
    refused(&open(Some("synthetic-1")), "the database has no deployment identity");
    open(None).get().unwrap();
}

/// The steps of an independent bootstrap, which are the same on each backend.
fn assert_bootstraps_without_config(url: &str) {
    use bootstrap::{DeploymentError, connect, migrate, verify_deployment};
    use diesel::{dsl::sql, sql_types::BigInt};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let conn_type = DbConnType::from_url(url).unwrap();
    assert_eq!(conn_type.capabilities(), []);

    assert_statements_of_new_connections(&conn_type, url);

    // The migrations have to succeed. The start stops at the first that doesn't.
    let mut conn = connect(&conn_type, url).unwrap();
    let read_only = match &conn {
        #[cfg(mysql)]
        DbConnInner::Mysql(_) => "SET SESSION TRANSACTION READ ONLY",
        #[cfg(postgresql)]
        DbConnInner::Postgresql(_) => "SET default_transaction_read_only = on",
        #[cfg(sqlite)]
        DbConnInner::Sqlite(_) => "PRAGMA query_only = ON",
    };
    conn.batch_execute(read_only).unwrap();
    let panic = catch_unwind(AssertUnwindSafe(|| migrate(&mut conn, false))).unwrap_err();
    let message = panic.downcast_ref::<String>().unwrap();
    assert!(message.starts_with("Error running migrations: "), "{message}");

    // The deployment is known before anything is migrated
    let limit = Duration::from_secs(30);
    let mut conn = bootstrap::connect_within(DbConnType::from_url(url).unwrap(), url, limit).unwrap();
    #[cfg(postgresql)]
    if conn_type == DbConnType::Postgresql {
        let comment = |conn: &mut DbConnInner, comment: &str| {
            conn.batch_execute(&format!(
                "DO $$ BEGIN EXECUTE format('COMMENT ON DATABASE %I IS {comment}', current_database()); END $$"
            ))
            .unwrap();
        };
        for (text, expected) in [
            ("NULL", "missing"),
            ("''synthetic-1''", "missing"),
            ("''vaultwarden deployment synthetic-2''", "mismatch"),
            ("''vaultwarden deployment synthetic-1 ''", "mismatch"),
            ("''vaultwarden deployment ''", "mismatch"),
            ("''vaultwarden deployment synthetic-1''", "verified"),
        ] {
            comment(&mut conn, text);
            let found = match verify_deployment(&mut conn, "synthetic-1") {
                Ok(()) => "verified",
                Err(DeploymentError::Missing) => "missing",
                Err(DeploymentError::Mismatch) => "mismatch",
                Err(e) => panic!("{e:?}"),
            };
            assert_eq!(found, expected, "{text}");
        }
        assert_pool_checks_deployment(url, |text| comment(&mut conn, text));
        comment(&mut conn, "NULL");

        conn.batch_execute("BEGIN").unwrap();
        conn.batch_execute("NONSENSE").unwrap_err();
        assert!(matches!(verify_deployment(&mut conn, "synthetic-1"), Err(DeploymentError::Unavailable(_))));
        conn.batch_execute("ROLLBACK").unwrap();
    }
    if !url.starts_with("postgres") {
        assert!(matches!(verify_deployment(&mut conn, "synthetic-1"), Err(DeploymentError::Unsupported)));
    }

    // A second time changes nothing
    let count = |conn: &mut DbConnInner| {
        diesel::select(sql::<BigInt>("(SELECT COUNT(*) FROM __diesel_schema_migrations)")).get_result::<i64>(conn)
    };
    migrate(&mut conn, false);
    let applied = count(&mut conn).unwrap();
    assert!(applied > 50, "{applied}");
    migrate(&mut conn, false);
    assert_eq!(count(&mut conn), Ok(applied));
}

/// tools/standalone-baseline/bootstrap.test.mjs runs it, with a database and a config that can't be loaded.
#[test]
#[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
fn bootstrap_of_a_database_server_without_config() {
    assert_bootstraps_without_config(&std::env::var("VW_BASELINE_DATABASE_URL").unwrap());
}

#[cfg(sqlite)]
mod sqlite {
    use super::*;

    use diesel::{
        QueryDsl, QueryableByName,
        migration::{Migration, MigrationSource},
        sql_types::{BigInt, Text},
        sqlite::Sqlite,
    };

    const IN_CHILD: &str = "VAULTWARDEN_BOOTSTRAP_TEST";

    /// Runs `test` in a process of its own with this environment, as `CONFIG` is loaded once in each. It starts in an
    /// empty folder with an empty `data`.
    fn isolated(env: &[(&str, &str)], test: impl AsyncFnOnce()) {
        if std::env::var_os(IN_CHILD).is_some() {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            return runtime.block_on(test());
        }
        let folder = std::env::temp_dir().join(format!("vaultwarden-db-{}", crate::util::get_uuid()));
        std::fs::create_dir_all(folder.join("data")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
            .current_dir(&folder)
            .env_clear()
            .env(IN_CHILD, "1")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        std::fs::remove_dir_all(folder).unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed; 0 failed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn bootstrap_without_config() {
        // Loading this config would end the process
        isolated(&[("ICON_CACHE_TTL", "not-a-number"), ("DATABASE_URL", "oracle://host/db")], async || {
            let url = "sqlite://data/other.sqlite3";
            assert_bootstraps_without_config(url);

            // The write-ahead log is an argument, and the database keeps it
            let mut conn = bootstrap::connect(&DbConnType::Sqlite, url).unwrap();
            assert_eq!(journal_mode(&mut conn), "delete");
            bootstrap::migrate(&mut conn, true);
            assert_eq!(journal_mode(&mut conn), "wal");
            // Why this connection must not serve requests
            assert_eq!(pragma(&mut conn, "foreign_keys"), 0);
        });
    }

    #[test]
    fn a_connection_that_fails() {
        for url in ["sqlite://missing-folder/db.sqlite3", "sqlite://missing.sqlite3?mode=rw"] {
            let error = bootstrap::connect(&DbConnType::Sqlite, url).err().unwrap();
            assert_eq!(error, diesel::ConnectionError::BadConnection("unable to open database file".to_owned()));
            // That of the pool has the same cause
            let error = DbConnManager::new(url).establish_connection().err().unwrap();
            assert_eq!(error.to_string(), "unable to open database file");
        }
    }

    #[derive(QueryableByName)]
    struct Count {
        #[diesel(sql_type = BigInt)]
        value: i64,
    }

    #[derive(Debug, PartialEq, QueryableByName)]
    struct Applied {
        #[diesel(sql_type = Text)]
        version: String,
        #[diesel(sql_type = Text)]
        run_on: String,
    }

    fn pragma(conn: &mut DbConnInner, name: &str) -> i64 {
        let sql = format!("SELECT {name} AS value FROM pragma_{name}");
        diesel::sql_query(sql).get_result::<Count>(conn).unwrap().value
    }

    fn journal_mode(conn: &mut DbConnInner) -> String {
        diesel::dsl::sql::<Text>("PRAGMA journal_mode").get_result(conn).unwrap()
    }

    async fn applied(pool: &DbPool) -> Vec<Applied> {
        let sql = "SELECT version, CAST(run_on AS TEXT) AS run_on FROM __diesel_schema_migrations ORDER BY version";
        pool.get().await.unwrap().run(|conn| diesel::sql_query(sql).load(conn)).await.unwrap()
    }

    #[test]
    fn a_new_database_and_the_next_start() {
        isolated(&[], async || {
            let pool = DbPool::from_config().unwrap();
            assert!(ACTIVE_DB_TYPE.get() == Some(&DbConnType::Sqlite));

            let first = applied(&pool).await;
            let migrations: Vec<Box<dyn Migration<Sqlite>>> = sqlite_migrations::MIGRATIONS.migrations().unwrap();
            let versions: Vec<_> = migrations.iter().map(|m| m.name().version().to_string()).collect();
            assert!(first.iter().map(|m| &m.version).eq(versions.iter()), "{first:?}");

            // What the connections of the pool have set. That of the migrations has its foreign keys off, and no timeout.
            pool.get()
                .await
                .unwrap()
                .run(|conn| {
                    assert_eq!(journal_mode(conn), "wal");
                    assert_eq!(pragma(conn, "foreign_keys"), 1);
                    assert_eq!(
                        diesel::dsl::sql::<BigInt>("PRAGMA busy_timeout").get_result::<i64>(conn).unwrap(),
                        5000
                    );
                    assert_eq!(pragma(conn, "synchronous"), 1);
                    // The schema is there
                    let users = schema::users::table.count().get_result::<i64>(conn).unwrap();
                    assert_eq!(users, 0);
                })
                .await;

            let next = DbPool::from_config().unwrap();
            assert_eq!(applied(&next).await, first);
        });
    }

    /// The URL of the pool is the only source of its backend, whatever the config has.
    #[test]
    fn pool_of_another_url_than_the_configured() {
        let configured = if cfg!(postgresql) {
            "postgresql://127.0.0.1:1/fixture"
        } else {
            "sqlite://data/configured.sqlite3"
        };
        isolated(&[("DATABASE_URL", configured)], async || {
            assert_eq!(CONFIG.database_url(), configured);
            let pool = DbPool::open("sqlite://data/other.sqlite3").unwrap();
            assert!(ACTIVE_DB_TYPE.get() == Some(&DbConnType::Sqlite));
            let mut conn = pool.pool.as_ref().unwrap().get().unwrap();
            assert!(matches!(*conn, DbConnInner::Sqlite(_)));
            assert_eq!(pragma(&mut conn, "synchronous"), 1);
            drop(conn);

            let error = DbPool::open("oracle://host/db").err().unwrap();
            assert!(error.message().starts_with("`DATABASE_URL` does not match any known database scheme"));
            assert!(!std::path::Path::new("data/configured.sqlite3").exists());
        });
    }

    /// The pool opens with its first connections, which don't belong to the expected deployment here.
    #[test]
    fn pool_of_a_deployment() {
        isolated(&[("DATABASE_TIMEOUT", "1")], async || {
            let url = "sqlite://data/other.sqlite3";
            let error = DbPool::open_deployment(url, Some("synthetic-1".to_owned())).err().unwrap();
            let error = format!("{error:?}");
            assert!(error.contains("only a PostgreSQL database can have a deployment identity"), "{error}");
            assert!(ACTIVE_DB_TYPE.get().is_none());
            DbPool::open(url).unwrap();
        });
    }

    #[test]
    fn defaults_of_the_pool() {
        isolated(&[], async || {
            let pool = DbPool::from_config().unwrap();
            let inner = pool.pool.as_ref().unwrap();
            assert_eq!((inner.max_size(), inner.min_idle()), (10, Some(2)));
            assert_eq!(inner.idle_timeout(), Some(Duration::from_secs(600)));
            assert_eq!(inner.connection_timeout(), Duration::from_secs(30));
            assert_eq!(inner.max_lifetime(), Some(Duration::from_mins(30)));
            assert!(inner.test_on_check_out());
            assert_eq!(pool.semaphore.available_permits(), 10);
            // It waits for these before it returns
            assert_eq!(inner.state().connections, 2);
        });
    }

    #[test]
    fn configured_pool() {
        let env = [
            ("DATABASE_MAX_CONNS", "7"),
            ("DATABASE_MIN_CONNS", "3"),
            ("DATABASE_IDLE_TIMEOUT", "11"),
            ("DATABASE_TIMEOUT", "13"),
            ("DATABASE_CONN_INIT", "PRAGMA busy_timeout = 1234"),
            ("ENABLE_DB_WAL", "false"),
        ];
        isolated(&env, async || {
            let pool = DbPool::from_config().unwrap();
            let inner = pool.pool.as_ref().unwrap();
            assert_eq!((inner.max_size(), inner.min_idle()), (7, Some(3)));
            assert_eq!(inner.idle_timeout(), Some(Duration::from_secs(11)));
            assert_eq!(inner.connection_timeout(), Duration::from_secs(13));
            assert_eq!(pool.semaphore.available_permits(), 7);
            pool.get()
                .await
                .unwrap()
                .run(|conn| {
                    assert_eq!(journal_mode(conn), "delete");
                    assert_eq!(
                        diesel::dsl::sql::<BigInt>("PRAGMA busy_timeout").get_result::<i64>(conn).unwrap(),
                        1234
                    );
                    // It replaces the default, which sets this as well
                    assert_eq!(pragma(conn, "synchronous"), 2);
                })
                .await;
        });
    }
}
