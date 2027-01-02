use super::*;
use crate::db::models::two_factor_fixtures as fixtures;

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
    use std::{fs, path::PathBuf, time::Duration};

    use aws_lc_rs::{
        encoding::{AsDer, PublicKeyX509Der},
        rand::SystemRandom,
        signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair},
    };

    use super::bootstrap::{
        InputError, WriterUrl,
        admission::{Host, LIBPQ_VARIABLES, PARAMETERS, REFUSED_PARAMETERS, Roots},
        check_libpq_environment,
    };

    fn der(tag: u8, content: &[&[u8]]) -> Vec<u8> {
        let content = content.concat();
        let length = u16::try_from(content.len()).unwrap().to_be_bytes();
        let mut der = vec![tag];
        match content.len() {
            0..128 => der.push(length[1]),
            128..256 => der.extend([0x81, length[1]]),
            _ => der.extend([0x82, length[0], length[1]]),
        }
        der.extend(content);
        der
    }

    fn pem(label: &str, headers: &str, der: &[u8]) -> String {
        let content = data_encoding::BASE64.encode(der);
        let lines: Vec<_> = content.as_bytes().chunks(64).map(|line| str::from_utf8(line).unwrap()).collect();
        format!("-----BEGIN {label}-----\n{headers}{}\n-----END {label}-----\n", lines.join("\n"))
    }

    /// A new key, and a certificate that it signed for itself, both as DER.
    fn certificate() -> (Vec<u8>, Vec<u8>) {
        let key = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_ASN1_SIGNING).unwrap();
        let public_key: PublicKeyX509Der<'_> = key.public_key().as_der().unwrap();
        // 1.2.840.10045.4.3.2 is ecdsa-with-SHA256, and 2.5.4.3 the common name
        let algorithm = der(0x30, &[&der(0x06, &[&[0x2a, 0x86, 0x48, 0xce, 0x3d, 4, 3, 2]])]);
        let name =
            der(0x30, &[&der(0x31, &[&der(0x30, &[&der(0x06, &[&[0x55, 4, 3]]), &der(0x0c, &[b"synthetic"])])])]);
        let validity = der(0x30, &[&der(0x17, &[b"200101000000Z"]), &der(0x17, &[b"491231235959Z"])]);
        let version = der(0xa0, &[&der(0x02, &[&[2]])]);
        let content = [&version, &der(0x02, &[&[1]]), &algorithm, &name, &validity, &name, public_key.as_ref()];
        let content = der(0x30, &content);
        let signature = key.sign(&SystemRandom::new(), &content).unwrap();
        let certificate = der(0x30, &[&content, &algorithm, &der(0x03, &[&[0], signature.as_ref()])]);
        (certificate, key.to_pkcs8v1().unwrap().as_ref().to_vec())
    }

    /// A folder with PEM files.
    struct Files(PathBuf);

    impl Files {
        fn new() -> Self {
            let folder = std::env::temp_dir().join(format!("vaultwarden-admission-{}", crate::util::get_uuid()));
            fs::create_dir(&folder).unwrap();
            let (ca, _) = certificate();
            let (client, key) = certificate();
            let (_, other_key) = certificate();
            let trusted = pem("TRUSTED CERTIFICATE", "", &ca);
            let key_pem = pem("PRIVATE KEY", "", &key);
            let encrypted_key = pem("ENCRYPTED PRIVATE KEY", "", &key);
            let [ca, client] = [ca, client].map(|der| pem("CERTIFICATE", "", &der));
            let garbage = [0x30, 3, 2, 1, 0];
            let encrypted = "Proc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,000102030405060708090A0B0C0D0E0F\n\n";
            for (name, content) in [
                ("ca.pem", ca.clone()),
                ("cas.pem", format!("# Two\n{ca}{client}")),
                ("client.pem", format!("{client}{ca}")),
                ("key.pem", key_pem.clone()),
                // As `openssl ecparam -genkey` writes it
                ("parameters-and-key.pem", format!("{}{key_pem}", pem("EC PARAMETERS", "", &[6, 1, 42]))),
                ("other-key.pem", pem("PRIVATE KEY", "", &other_key)),
                // The content would be fine, so only what is around it says that it is encrypted
                ("encrypted.pem", encrypted_key.clone()),
                ("encrypted-and-key.pem", format!("{encrypted_key}{key_pem}")),
                ("key-and-encrypted.pem", format!("{key_pem}{encrypted_key}")),
                ("two-keys.pem", format!("{key_pem}{key_pem}")),
                ("hidden-key.pem", format!("# {encrypted_key}{key_pem}")),
                ("trusted.pem", trusted.clone()),
                ("ca-and-trusted.pem", format!("{ca}{trusted}")),
                ("client-and-key.pem", format!("{client}{key_pem}")),
                ("legacy.pem", pem("PRIVATE KEY", encrypted, &key)),
                ("garbage.pem", pem("CERTIFICATE", "", &garbage)),
                ("garbage-key.pem", pem("PRIVATE KEY", "", &garbage)),
                ("key-as-certificate.pem", pem("CERTIFICATE", "", &key)),
                ("partly-garbage.pem", format!("{ca}{}", pem("CERTIFICATE", "", &garbage))),
                ("truncated.pem", format!("{ca}-----BEGIN CERTIFICATE-----\n")),
                ("text.pem", "marker".to_owned()),
            ] {
                fs::write(folder.join(name), content).unwrap();
            }
            Self(folder)
        }

        fn path(&self, name: &str) -> String {
            self.0.join(name).to_str().unwrap().to_owned()
        }

        /// Parses `url` with the path of this folder for `{}`.
        fn parse(&self, url: &str) -> Result<WriterUrl, String> {
            WriterUrl::parse(&url.replace("{}", self.0.to_str().unwrap())).map_err(|e| e.to_string())
        }

        fn error(&self, url: &str) -> Option<String> {
            self.parse(url).err()
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    const TLS: &str = "sslmode=verify-full&sslrootcert=system";
    const CLIENT: &str = "sslcert={}/client.pem&sslkey={}/key.pem";

    // The URLs have passwords, so a failed test only shows the name of its case

    #[test]
    fn accepted_urls() {
        let files = Files::new();
        for (name, url) in [
            ("host name", "postgresql://user:marker@db.example.com/vault?{tls}"),
            ("other scheme, and a port", "postgres://user:marker@db.example.com:6432/vault?{tls}"),
            ("host with an underscore", "postgresql://user:marker@db_1/vault?{tls}"),
            ("IPv4", "postgresql://user:marker@192.0.2.1/vault?{tls}"),
            ("IPv6", "postgresql://user:marker@[2001:db8::1]:5432/vault?{tls}"),
            ("TLS to localhost", "postgresql://user:marker@localhost/vault?{tls}"),
            ("special characters", "postgresql://us%40er:m#a:r%2F%3F%25ker@db/va%20ult?{tls}"),
            ("a CA", "postgresql://user:marker@db/vault?sslmode=verify-full&sslrootcert={}/ca.pem"),
            ("two CAs", "postgresql://user:marker@db/vault?sslmode=verify-full&sslrootcert={}/cas.pem"),
            ("client certificate and password", "postgresql://user:marker@db/vault?{tls}&{client}"),
            (
                "key after its parameters",
                "postgresql://user@db/vault?{tls}&sslcert={}/client.pem&sslkey={}/parameters-and-key.pem",
            ),
            ("client certificate", "postgresql://user@db/vault?{tls}&{client}"),
            ("client certificate and an empty password", "postgresql://user:@db/vault?{tls}&{client}"),
            ("localhost", "postgresql://user:marker@localhost/vault?sslmode=disable"),
            ("IPv4 loopback", "postgresql://user:marker@127.0.0.1:5432/vault?sslmode=disable"),
            ("IPv6 loopback", "postgresql://user:marker@[::1]/vault?sslmode=disable"),
            ("Unix socket", "postgresql://user:marker@%2Fvar%2Frun%2Fpostgresql/vault?sslmode=disable"),
            ("encoded parameter name", "postgresql://user:marker@localhost/vault?ssl%6Dode=disable"),
        ] {
            assert_eq!(files.error(&url.replace("{tls}", TLS).replace("{client}", CLIENT)), None, "{name}");
        }
    }

    /// The whole text is compared, here and in `refused_parameters`, so nothing of the URL can be in it.
    #[test]
    fn refused_urls() {
        const SCHEME: &str = "must be a postgresql:// or postgres:// URL";
        const USER: &str = "must have a user, and a password that is percent-encoded";
        const AT: &str = "has more than one @ before the database, those of a password have to be percent-encoded";
        const HOST: &str = "must have a host name, an IP address or the folder of a Unix socket";
        const HOSTS: &str = "must have exactly one host";
        const PORT: &str = "has an invalid port";
        const SPACE: &str = "has whitespace or control characters, which have to be percent-encoded";
        const ENCODING: &str = "has a password with an invalid percent-encoding";
        const PASSWORD: &str = "must have a password or a client certificate";
        const UNKNOWN: &str = "has an unknown parameter";
        const VALUE: &str = "has a parameter without a value";

        let files = Files::new();
        for (name, url, error) in [
            ("empty", "", SCHEME),
            ("no scheme", "marker", SCHEME),
            ("no slashes", "postgresql:marker", SCHEME),
            ("upper case", "PostgreSQL://user:marker@db/vault?{tls}", SCHEME),
            ("MySQL", "mysql://user:marker@db/vault", SCHEME),
            ("SQLite", "sqlite://marker.sqlite3", SCHEME),
            ("keywords of libpq", "host=db user=marker", SCHEME),
            ("line break at the end", "postgresql://user:marker@db/vault?{tls}\n", SPACE),
            ("space in the password", "postgresql://user:mar ker@db/vault?{tls}", SPACE),
            ("no user", "postgresql://db/vault?{tls}", USER),
            ("@ after the host only", "postgresql://db?application_name=user:marker@db", USER),
            ("/ in the password", "postgresql://user:mar/ker@db/vault?{tls}", USER),
            ("? in the password", "postgresql://user:mar?ker@db/vault?{tls}", USER),
            ("empty user", "postgresql://:marker@db/vault?{tls}", "must have a user"),
            ("user encoded wrongly", "postgresql://us%4zer:marker@db/vault?{tls}", "must have a user"),
            ("@ in the password", "postgresql://user:mar@ker@db/vault?{tls}", AT),
            ("password encoded wrongly", "postgresql://user:mar%zzker@db/vault?{tls}", ENCODING),
            ("zero in the password", "postgresql://user:marker%00@db/vault?{tls}", ENCODING),
            ("password that isn't UTF-8", "postgresql://user:marker%ff@db/vault?{tls}", ENCODING),
            ("no password", "postgresql://user@db/vault?{tls}", PASSWORD),
            ("empty password", "postgresql://user:@db/vault?{tls}", PASSWORD),
            ("no password for a socket", "postgresql://user@%2Fmarker/vault?sslmode=disable", PASSWORD),
            ("no database", "postgresql://user:marker@db?{tls}", "must have a database"),
            ("empty database", "postgresql://user:marker@db/?{tls}", "must have a database"),
            ("no host", "postgresql://user:marker@/vault?{tls}", HOST),
            ("port without a host", "postgresql://user:marker@:5432/vault?{tls}", HOST),
            ("invalid host name", "postgresql://user:marker@mar!ker/vault?{tls}", HOST),
            ("abstract socket", "postgresql://user:marker@%40marker/vault?sslmode=disable", HOST),
            ("name in brackets", "postgresql://user:marker@[marker]/vault?{tls}", HOST),
            ("open bracket", "postgresql://user:marker@[::1/vault?{tls}", HOST),
            ("text after the bracket", "postgresql://user:marker@[::1]5432/vault?{tls}", HOST),
            ("two hosts", "postgresql://user:marker@db1,db2/vault?{tls}", HOSTS),
            ("two hosts, encoded", "postgresql://user:marker@db1%2Cdb2/vault?{tls}", HOSTS),
            ("two hosts with ports", "postgresql://user:marker@db1:5432,db2:5432/vault?{tls}", HOSTS),
            ("localhost and another", "postgresql://user:marker@localhost,db2/vault?sslmode=disable", HOSTS),
            ("two sockets", "postgresql://user:marker@%2Frun,%2Ftmp/vault?sslmode=disable", HOSTS),
            ("empty port", "postgresql://user:marker@db:/vault?{tls}", PORT),
            ("port zero", "postgresql://user:marker@db:0/vault?{tls}", PORT),
            ("port with a sign", "postgresql://user:marker@db:+5432/vault?{tls}", PORT),
            ("port out of range", "postgresql://user:marker@db:65536/vault?{tls}", PORT),
            ("IPv6 without brackets", "postgresql://user:marker@::1/vault?{tls}", PORT),
            ("unknown parameter", "postgresql://user:marker@db/vault?{tls}&marker=1", UNKNOWN),
            ("parameter in upper case", "postgresql://user:marker@db/vault?{tls}&SSLMODE=disable", UNKNOWN),
            ("parameter encoded wrongly", "postgresql://user:marker@db/vault?{tls}&%zz=1", UNKNOWN),
            ("& at the end", "postgresql://user:marker@db/vault?{tls}&", VALUE),
            ("only a name", "postgresql://user:marker@db/vault?marker", VALUE),
        ] {
            assert_eq!(files.error(&url.replace("{tls}", TLS)), Some(format!("DATABASE_URL {error}")), "{name}");
        }
    }

    #[test]
    fn refused_parameters() {
        const FULL: &str = "must be verify-full";
        const ENCODED: &str = "is empty or not percent-encoded correctly";
        const ABSOLUTE: &str = "must be an absolute path";
        const CERTIFICATE: &str = "must be a readable PEM file with valid certificates only";
        const KEY: &str = "must be a readable PEM file with one valid unencrypted private key";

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
            ("db", "sslmode=verify-full&sslrootcert={}/truncated.pem", "sslrootcert", CERTIFICATE),
            ("db", "sslmode=verify-full&sslrootcert={}/garbage.pem", "sslrootcert", CERTIFICATE),
            ("db", "sslmode=verify-full&sslrootcert={}/partly-garbage.pem", "sslrootcert", CERTIFICATE),
            ("db", "sslmode=verify-full&sslrootcert={}/key-as-certificate.pem", "sslrootcert", CERTIFICATE),
            ("db", "sslmode=verify-full&sslrootcert={}/trusted.pem", "sslrootcert", CERTIFICATE),
            ("db", "sslmode=verify-full&sslrootcert={}/ca-and-trusted.pem", "sslrootcert", CERTIFICATE),
            ("db", "{tls}&sslcert={}/client-and-key.pem&sslkey={}/key.pem", "sslcert", CERTIFICATE),
            ("db", "{tls}&sslcert={}/client.pem&sslkey={}/encrypted-and-key.pem", "sslkey", KEY),
            ("db", "{tls}&sslcert={}/client.pem&sslkey={}/key-and-encrypted.pem", "sslkey", KEY),
            ("db", "{tls}&sslcert={}/client.pem&sslkey={}/two-keys.pem", "sslkey", KEY),
            ("db", "{tls}&sslcert={}/client.pem&sslkey={}/hidden-key.pem", "sslkey", KEY),
            ("db", "{tls}&sslcert={}/client.pem", "sslkey", "is required with sslcert"),
            ("db", "{tls}&sslkey={}/key.pem", "sslcert", "is required with sslkey"),
            ("db", "{tls}&sslcert=client.pem&sslkey={}/key.pem", "sslcert", ABSOLUTE),
            ("db", "{tls}&sslcert={}/text.pem&sslkey={}/key.pem", "sslcert", CERTIFICATE),
            ("db", "{tls}&sslcert={}/garbage.pem&sslkey={}/key.pem", "sslcert", CERTIFICATE),
            ("db", "{tls}&sslcert={}/key.pem&sslkey={}/key.pem", "sslcert", CERTIFICATE),
            ("db", "{tls}&sslcert={}/client.pem&sslkey=key.pem", "sslkey", ABSOLUTE),
            ("db", "{tls}&sslcert={}/client.pem&sslkey={}/client.pem", "sslkey", KEY),
            ("db", "{tls}&sslcert={}/client.pem&sslkey={}/garbage-key.pem", "sslkey", KEY),
            ("db", "{tls}&sslcert={}/client.pem&sslkey={}/encrypted.pem", "sslkey", KEY),
            ("db", "{tls}&sslcert={}/client.pem&sslkey={}/legacy.pem", "sslkey", KEY),
            (
                "db",
                "{tls}&sslcert={}/client.pem&sslkey={}/other-key.pem",
                "sslkey",
                "must be the key of the first certificate of sslcert",
            ),
            ("localhost", "sslmode=disable&sslrootcert=system", "sslrootcert", "needs sslmode=verify-full"),
            ("localhost", "sslmode=disable&{client}", "sslcert", "needs sslmode=verify-full"),
            ("db", "{tls}&target_session_attrs=any", "target_session_attrs", "must be read-write"),
            ("db", "{tls}&target_session_attrs=read-only", "target_session_attrs", "must be read-write"),
            ("db", "{tls}&channel_binding=marker", "channel_binding", "must be disable, prefer or require"),
            ("db", "{tls}&connect_timeout=0", "connect_timeout", "must not be zero"),
            ("db", "{tls}&connect_timeout=-1", "connect_timeout", "must be a number"),
            ("db", "{tls}&keepalives=marker", "keepalives", "must be a number"),
            ("db", "{tls}&tcp_user_timeout=2147483648", "tcp_user_timeout", "must be a number"),
        ] {
            let url = format!(
                "postgresql://user:marker@{host}/vault?{}",
                query.replace("{tls}", TLS).replace("{client}", CLIENT)
            );
            // Neither part has a password
            assert_eq!(files.error(&url), Some(format!("DATABASE_URL parameter {name} {error}")), "{host} {query}");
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
            ("keepalives_count", "3"),
            ("sslcert", "{}/client.pem"),
            ("sslkey", "{}/key.pem"),
            ("sslmode", "verify-full"),
            ("sslrootcert", "{}/ca.pem"),
            ("target_session_attrs", "read-write"),
            ("tcp_user_timeout", "30000"),
        ];
        assert_eq!(values.map(|(name, _)| name), PARAMETERS);
        let query = values.map(|(name, value)| format!("{name}={value}")).join("&");
        assert_eq!(files.error(&format!("postgresql://user:marker@db/vault?{query}")), None);

        for name in REFUSED_PARAMETERS {
            let error = files.error(&format!("postgresql://user:marker@db/vault?{TLS}&{name}=marker"));
            assert_eq!(error, Some(format!("DATABASE_URL parameter {name} is not supported")));
        }
    }

    /// The driver of the notification listener takes those that `Parts` leaves for it, and none of those about TLS.
    #[cfg(postgresql)]
    #[test]
    fn parameters_of_the_listener() {
        for name in PARAMETERS {
            let (value, is_known) = match name {
                "application_name" => ("vault%20warden", true),
                "channel_binding" => ("require", true),
                "target_session_attrs" => ("read-write", true),
                "connect_timeout" | "keepalives" | "keepalives_idle" | "keepalives_interval" | "tcp_user_timeout" => {
                    ("1", true)
                }
                "keepalives_count" => ("3", false),
                "sslmode" => ("verify-full", false),
                "sslcert" | "sslkey" | "sslrootcert" => ("%2Fsynthetic.pem", false),
                _ => panic!("{name}"),
            };
            let url = format!("postgresql://user:marker@db/vault?{name}={value}");
            assert_eq!(url.parse::<tokio_postgres::Config>().is_ok(), is_known, "{name}");
        }
    }

    /// What a driver other than libpq is configured from, so that it has nothing to parse.
    #[test]
    fn parts_of_a_url() {
        let files = Files::new();
        let url = "postgresql://us%40er:m#a:r%2F%3F%25ker@[2001:db8::1]:6432/va%20ult#1?ssl%6Dode=verify%2Dfull\
            &%73slrootcert={}/c%61.pem&sslcert={}/client.pem&sslkey={}/key%2Epem&application_name=a%26b#c\
            &target_session_attrs=read-write&connect_timeout=7";
        let url = files.parse(url).unwrap();
        let parts = url.parts();
        assert_eq!(parts.user, "us@er");
        assert!(matches!(parts.password.as_deref(), Some("m#a:r/?%ker")));
        assert!(matches!(&parts.host, Host::Name(name) if name == "2001:db8::1"));
        assert_eq!(parts.port, 6432);
        assert_eq!(parts.database, "va ult#1");
        let tls = parts.tls.as_ref().unwrap();
        assert_eq!(tls.roots, Roots::File(files.path("ca.pem")));
        let client = tls.client.as_ref().unwrap();
        assert_eq!((&client.certificate, &client.key), (&files.path("client.pem"), &files.path("key.pem")));
        let others: Vec<_> = parts.parameters.iter().map(|(name, value)| (*name, value.as_str())).collect();
        assert_eq!(
            others,
            [("application_name", "a&b#c"), ("connect_timeout", "7"), ("target_session_attrs", "read-write")]
        );

        let url = files.parse(&format!("postgresql://user@db/vault?{TLS}&{CLIENT}")).unwrap();
        assert!(url.parts().password.is_none());
        assert_eq!(url.parts().port, 5432);
        assert_eq!(url.parts().tls.as_ref().unwrap().roots, Roots::System);

        let url = files.parse("postgresql://user:marker@%2Frun%2Fdb/vault?sslmode=disable").unwrap();
        assert!(matches!(&url.parts().host, Host::Socket(folder) if folder == "/run/db"));
        assert!(url.parts().tls.is_none());
        assert!(url.parts().parameters.is_empty());
    }

    #[test]
    fn deployment_transport_overrides_are_preserved() {
        let url = "postgresql://user:marker@127.0.0.1/vault?sslmode=disable&tcp_user_timeout=9000&keepalives=0&keepalives_idle=9&keepalives_interval=4&keepalives_count=7";
        let writer = WriterUrl::parse(url).unwrap();
        assert_eq!(
            writer.for_libpq(Duration::from_secs(5)).text(),
            format!("{url}&gssencmode=disable&connect_timeout=5")
        );
        for value in ["-1", "2147483648", "abc"] {
            assert!(
                WriterUrl::parse(
                    &format!("{url}&application_name=x")
                        .replace("keepalives_count=7", &format!("keepalives_count={value}"))
                )
                .is_err()
            );
        }
        assert!(WriterUrl::parse(&url.replace("keepalives_count", "keepalives_retries")).is_err());
    }

    /// With the encryption of Kerberos, libpq checks no certificate.
    #[test]
    fn url_for_libpq() {
        let files = Files::new();
        let url = format!("postgresql://user:marker@db/vault?{TLS}");
        for (limit, seconds) in [
            (Duration::ZERO, 1),
            (Duration::from_millis(300), 1),
            (Duration::from_secs(30), 30),
            (Duration::from_millis(30001), 31),
            (Duration::MAX, i32::MAX),
        ] {
            let effective = files.parse(&url).unwrap().for_libpq(limit);
            let effective = effective.text();
            let added = effective.strip_prefix(&url).unwrap();
            assert_eq!(
                added,
                format!(
                    "&gssencmode=disable&connect_timeout={seconds}&tcp_user_timeout=5000&keepalives=1&keepalives_idle=2&keepalives_interval=1&keepalives_count=3"
                ),
                "{limit:?}"
            );
        }
        let url = format!("{url}&connect%5Ftimeout=7");
        let effective = files.parse(&url).unwrap().for_libpq(Duration::from_secs(30));
        let effective = effective.text();
        assert_eq!(
            effective.strip_prefix(&url).unwrap(),
            "&gssencmode=disable&tcp_user_timeout=5000&keepalives=1&keepalives_idle=2&keepalives_interval=1&keepalives_count=3"
        );

        for parameter in ["gssencmode=prefer", "gssencmode=disable", "gss%65ncmode=require"] {
            let error = files.error(&format!("postgresql://user:marker@db/vault?{parameter}&{TLS}"));
            assert_eq!(error.as_deref(), Some("DATABASE_URL parameter gssencmode is not supported"), "{parameter}");
        }
    }

    #[test]
    fn a_url_is_not_shown() {
        let url = WriterUrl::parse("postgresql://user:marker@localhost/vault?sslmode=disable").unwrap();
        assert_eq!(format!("{url:?}"), "WriterUrl(***)");
    }

    #[test]
    fn variables_of_libpq() {
        // What libpq 17, 18 and 19 read. This is a second list on purpose: one that is dropped from the first isn't refused.
        let variables = [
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
        assert_eq!(LIBPQ_VARIABLES[..], variables[..]);
        for name in variables {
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
        use std::{io::Read, net::TcpListener, time::Instant};

        use super::bootstrap::{ConnectError, connect_within};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("postgresql://user:marker@{}/vault?sslmode=disable", listener.local_addr().unwrap());
        let url = WriterUrl::parse(&url).unwrap();
        let started = Instant::now();
        assert_eq!(connect_within(&url, Duration::from_millis(300)).err(), Some(ConnectError::TimedOut));
        let elapsed = started.elapsed();
        assert!((Duration::from_millis(300)..Duration::from_secs(10)).contains(&elapsed), "{elapsed:?}");

        // The driver gives up soon after, which ends its thread and closes the connection
        let (mut connection, _) = listener.accept().unwrap();
        connection.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        connection.read_to_end(&mut Vec::new()).unwrap();

        drop(listener);
        assert_eq!(connect_within(&url, Duration::from_secs(30)).err(), Some(ConnectError::Failed));
    }
}

/// The pool of an independent bootstrap, as it is opened with the config of a server.
#[cfg(all(sqlite, postgresql))]
mod pool_of_a_deployment {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::Mutex,
        thread,
    };

    use diesel::{
        connection::{Instrumentation, InstrumentationEvent, set_default_instrumentation},
        dsl::sql,
        r2d2::ManageConnection,
        sql_types::Integer,
    };

    use super::{sqlite::isolated, *};

    const ID: &str = "synthetic-1";

    static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

    /// Keeps all that this process logs, with its level and target.
    struct Recorder;

    impl log::Log for Recorder {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            LOG.lock().unwrap().push(format!("{} {} {}", record.level(), record.target(), record.args()));
        }

        fn flush(&self) {}
    }

    /// Turns the query logger on, as a server does for its log level, and records everything from then on.
    fn record_log() {
        log::set_boxed_logger(Box::new(Recorder)).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
        set_default_instrumentation(query_logger::simple_logger).unwrap();
    }

    fn recorded() -> Vec<String> {
        std::mem::take(&mut *LOG.lock().unwrap())
    }

    /// A server that answers each login as PostgreSQL does if the password is wrong. Returns its URL.
    fn server_that_refuses_logins() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        thread::spawn(move || {
            for connection in listener.incoming() {
                let mut connection = connection.unwrap();
                // The length is the first part of what a client sends, and includes itself
                let mut length = [0; 4];
                connection.read_exact(&mut length).unwrap();
                connection.read_exact(&mut vec![0; u32::from_be_bytes(length) as usize - 4]).unwrap();
                let text = b"SFATAL\0VFATAL\0C28P01\0Mpassword authentication failed for user \"marker-user\", \
                    password marker-password, database marker-database\0\0";
                let length = u32::try_from(text.len() + 4).unwrap().to_be_bytes();
                connection.write_all(&[b"E", &length[..], text].concat()).unwrap();
            }
        });
        format!("postgresql://marker-user:marker-password@{address}/marker-database?sslmode=disable")
    }

    fn manager(writer: &WriterUrl) -> DbConnManager {
        DbConnManager {
            database: Database::Deployment(writer.for_libpq(Duration::from_secs(5))),
        }
    }

    #[test]
    fn errors_of_the_driver_stay_inside() {
        isolated(&[("DATABASE_TIMEOUT", "2")], async || {
            const MARKERS: [&str; 4] = ["marker-user", "marker-password", "marker-database", "127.0.0.1"];
            const LOGGER: &str = "vaultwarden::db::query_logger";

            let url = server_that_refuses_logins();
            let writer = WriterUrl::parse(&url).unwrap();
            record_log();

            let error = manager(&writer).connect().err().unwrap();
            let pool_error = DbPool::open_deployment(&writer, ID).err().unwrap();
            for text in [error.to_string(), format!("{error:?}"), format!("{pool_error:?}")] {
                assert!(text.contains("the database can't be reached or refused the connection"), "{text}");
                assert!(!MARKERS.iter().any(|marker| text.contains(marker)), "{text}");
            }
            let text = pool_error.to_string();
            assert!(!MARKERS.iter().any(|marker| text.contains(marker)), "{text}");
            let error = bootstrap::connect_within(&writer, Duration::from_secs(5)).err();
            assert_eq!(error, Some(bootstrap::ConnectError::Failed));

            let log = recorded();
            for line in [
                format!("DEBUG {LOGGER} Establishing connection"),
                format!("ERROR {LOGGER} Error during establishing a connection"),
                "ERROR r2d2 the database can't be reached or refused the connection".to_owned(),
            ] {
                assert!(log.contains(&line), "{line}: {log:#?}");
            }
            let hidden = ["marker", "127.0.0.1", "postgresql:", "sslmode", "gssencmode", "connect_timeout", "FATAL"];
            assert!(!log.iter().any(|line| hidden.iter().any(|text| line.contains(text))), "{log:#?}");

            // A standalone server still has all of it, also on a thread that connected for a deployment before
            let error = DbConnManager::new(&url).connect().err().unwrap();
            let log = recorded();
            let pool_error = DbPool::open(&url).err().unwrap();
            for text in [error.to_string(), format!("{error:?}"), format!("{pool_error:?}")] {
                assert!(MARKERS.iter().all(|marker| text.contains(marker)), "{text}");
            }
            let diesel::r2d2::Error::ConnectionError(error) = error else {
                panic!("{error:?}");
            };
            let lines = [
                format!("DEBUG {LOGGER} Establishing connection: {url}"),
                format!("ERROR {LOGGER} Error during establishing a connection with {url}: {error:?}"),
            ];
            assert_eq!(log, lines);
            let log = recorded();
            for line in lines.into_iter().chain([format!("ERROR r2d2 {error}")]) {
                assert!(log.contains(&line), "{line}: {log:#?}");
            }
        });
    }

    /// Diesel tells its instrumentation what it gives to libpq.
    #[test]
    fn the_pool_connects_with_the_url_for_libpq() {
        static URLS: Mutex<Vec<String>> = Mutex::new(Vec::new());

        fn record_urls() -> Option<Box<dyn Instrumentation>> {
            Some(Box::new(|event: InstrumentationEvent<'_>| {
                if let InstrumentationEvent::StartEstablishConnection {
                    url,
                    ..
                } = event
                {
                    URLS.lock().unwrap().push(url.to_owned());
                }
            }))
        }

        isolated(&[("DATABASE_TIMEOUT", "2")], async || {
            let url = server_that_refuses_logins();
            let writer = WriterUrl::parse(&url).unwrap();
            set_default_instrumentation(record_urls).unwrap();
            let recorded = |expected: &str| {
                let mut urls = std::mem::take(&mut *URLS.lock().unwrap());
                // The pool tries more than once
                urls.dedup();
                assert_eq!(urls, [format!("{url}{expected}")]);
            };

            DbPool::open_deployment(&writer, ID).err().unwrap();
            recorded(
                "&gssencmode=disable&connect_timeout=2&tcp_user_timeout=5000&keepalives=1&keepalives_idle=2&keepalives_interval=1&keepalives_count=3",
            );
            bootstrap::connect_within(&writer, Duration::from_secs(7)).err().unwrap();
            recorded(
                "&gssencmode=disable&connect_timeout=7&tcp_user_timeout=5000&keepalives=1&keepalives_idle=2&keepalives_interval=1&keepalives_count=3",
            );
            DbPool::open(&url).err().unwrap();
            recorded("");
        });
    }

    /// tools/standalone-baseline/bootstrap.test.mjs runs it, with an empty database.
    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn each_new_connection_is_checked() {
        let url = std::env::var("VW_BASELINE_DATABASE_URL").unwrap_or_default();
        let env = [
            ("VW_BASELINE_DATABASE_URL", url.as_str()),
            ("DATABASE_MIN_CONNS", "1"),
            ("DATABASE_MAX_CONNS", "1"),
            ("DATABASE_TIMEOUT", "3"),
        ];
        isolated(&env, async || {
            let mut admin = bootstrap::connect(&DbConnType::Postgresql, &url).unwrap();
            let mut comment = |id: Option<&str>| {
                let text = id.map_or_else(|| "NULL".to_owned(), |id| format!("''vaultwarden deployment {id}''"));
                let sql = format!("EXECUTE format('COMMENT ON DATABASE %I IS {text}', current_database())");
                admin.batch_execute(&format!("DO $$ BEGIN {sql}; END $$")).unwrap();
            };
            let writer = WriterUrl::parse(&format!("{url}?sslmode=disable")).unwrap();
            let open = || DbPool::open_deployment(&writer, ID);
            let get = |pool: &DbPool| pool.pool.as_ref().unwrap().get();
            let process = |conn: &mut DbConnInner| sql::<Integer>("SELECT pg_backend_pid()").get_result::<i32>(conn);

            comment(None);
            record_log();
            let error = format!("{:?}", open().err().unwrap());
            assert!(error.contains("the database has no deployment identity"), "{error}");
            comment(Some("synthetic-2"));
            let error = format!("{:?}", open().err().unwrap());
            assert!(error.contains("the database belongs to another deployment"), "{error}");

            comment(Some(ID));
            let pool = open().unwrap();
            let first = process(&mut get(&pool).unwrap()).unwrap();
            comment(Some("synthetic-2"));
            // That connection was checked when it was new
            assert_eq!(process(&mut get(&pool).unwrap()), Ok(first));

            // The one that replaces it is refused
            let terminate = format!("SELECT pg_terminate_backend({first})");
            bootstrap::connect(&DbConnType::Postgresql, &url).unwrap().batch_execute(&terminate).unwrap();
            let error = get(&pool).err().unwrap().to_string();
            assert!(error.contains("the database belongs to another deployment"), "{error}");
            assert_eq!(pool.pool.as_ref().unwrap().state().connections, 0);

            // The driver would say why it lost one
            let manager = manager(&writer);
            let mut lost = manager.connect().unwrap();
            lost.batch_execute("SELECT pg_terminate_backend(pg_backend_pid())").unwrap_err();
            assert_eq!(manager.is_valid(&mut lost).unwrap_err().to_string(), "the database writer is unavailable");

            // Until the database is the right one again
            comment(Some(ID));
            assert_ne!(process(&mut get(&pool).unwrap()), Ok(first));

            // The logger of these connections has the statements, but not how they were opened
            bootstrap::connect_within(&writer, Duration::from_secs(5)).unwrap();
            drop(pool);
            let log = recorded();
            assert!(log.iter().any(|line| line.ends_with(" Connection established")), "{log:#?}");
            assert!(!log.iter().any(|line| line.contains("gssencmode")), "{log:#?}");
            assert!(log.iter().any(|line| line.contains("QUERY") && line.contains("pg_backend_pid")), "{log:#?}");
            comment(None);
        });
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
    match catch_unwind(AssertUnwindSafe(|| {
        migrate(&mut conn, false, &mut Turns::new(Duration::ZERO, Incompatible::Refuse))
    })) {
        // With PostgreSQL it is up to the caller how the start ends
        Ok(result) => {
            assert!(conn_type.serializes_migrations());
            assert!(matches!(&result, Err(MigrationError::NotWriter)), "{result:?}");
        }
        Err(panic) => {
            assert!(!conn_type.serializes_migrations());
            let message = panic.downcast_ref::<String>().unwrap();
            assert!(message.starts_with("Error running migrations: "), "{message}");
        }
    }

    // The deployment is known before anything is migrated
    let mut conn = connect(&conn_type, url).unwrap();
    #[cfg(postgresql)]
    if conn_type == DbConnType::Postgresql {
        let writer = WriterUrl::parse(&format!("{url}?sslmode=disable")).unwrap();
        conn = bootstrap::connect_within(&writer, Duration::from_secs(30)).unwrap();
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
        // The errors of the driver are only for a standalone server
        let mut options = PoolConnOptions {
            deployment_id: Some("synthetic-1".to_owned()),
            options: DbConnOptions {
                init_stmts: "SET ROLE marker".to_owned(),
            },
        };
        assert_eq!(acquire(&conn_type, url, &options).1, Err("DATABASE_CONN_INIT failed".to_owned()));
        options.deployment_id = None;
        assert!(acquire(&conn_type, url, &options).1.unwrap_err().contains("marker"));
        comment(&mut conn, "NULL");

        conn.batch_execute("BEGIN").unwrap();
        conn.batch_execute("NONSENSE").unwrap_err();
        assert!(matches!(verify_deployment(&mut conn, "synthetic-1"), Err(DeploymentError::Unavailable)));
        conn.batch_execute("ROLLBACK").unwrap();
    }
    if !url.starts_with("postgres") {
        assert!(matches!(verify_deployment(&mut conn, "synthetic-1"), Err(DeploymentError::Unsupported)));
    }

    // A second time changes nothing
    let count = |conn: &mut DbConnInner| {
        diesel::select(sql::<BigInt>("(SELECT COUNT(*) FROM __diesel_schema_migrations)")).get_result::<i64>(conn)
    };
    migrate(&mut conn, false, &mut Turns::new(Duration::ZERO, Incompatible::Refuse)).unwrap();
    let applied = count(&mut conn).unwrap();
    assert!(applied > 50, "{applied}");
    migrate(&mut conn, false, &mut Turns::new(Duration::ZERO, Incompatible::Refuse)).unwrap();
    assert_eq!(count(&mut conn), Ok(applied));

    // Only the migrations of the others turn the foreign keys off, and there are no accounts here
    if conn_type.serializes_migrations() {
        conn.batch_execute("SET session_replication_role = replica").unwrap();
    }
    fixtures::assert_converts_once(&mut conn);
}

/// tools/standalone-baseline/bootstrap.test.mjs runs it, with a database and a config that can't be loaded.
#[test]
#[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
fn bootstrap_of_a_database_server_without_config() {
    assert_bootstraps_without_config(&std::env::var("VW_BASELINE_DATABASE_URL").unwrap());
}

/// No server gets there yet, so it takes this process for one. tools/standalone-baseline/migrations.test.mjs runs it, with a
/// `DATABASE_URL` whose database has an unknown migration or no advisory locks, and looks at the exit code.
#[test]
#[ignore = "needs a PostgreSQL database at DATABASE_URL, and ends the process"]
fn a_refused_schema_ends_the_process() {
    drop(DbPool::from_config(|_| unreachable!(), Incompatible::Refuse));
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

    /// SQLite doesn't convert the credentials before the jobs are scheduled.
    fn converts_later(_: &mut DbConnInner) {
        unreachable!();
    }

    const IN_CHILD: &str = "VAULTWARDEN_BOOTSTRAP_TEST";

    /// Runs `test` in a process of its own with this environment, as `CONFIG` is loaded once in each. It starts in an
    /// empty folder with an empty `data`.
    pub(super) fn isolated(env: &[(&str, &str)], test: impl AsyncFnOnce()) {
        if std::env::var_os(IN_CHILD).is_some() {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            return runtime.block_on(test());
        }
        let folder = std::env::temp_dir().join(format!("vaultwarden-db-{}", crate::util::get_uuid()));
        std::fs::create_dir_all(folder.join("data")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--nocapture", "--include-ignored"])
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
            bootstrap::migrate(&mut conn, true, &mut Turns::new(Duration::ZERO, Incompatible::Refuse)).unwrap();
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
            let pool = DbPool::from_config(converts_later, Incompatible::Warn).unwrap();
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

            let next = DbPool::from_config(converts_later, Incompatible::Warn).unwrap();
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

    #[test]
    fn defaults_of_the_pool() {
        isolated(&[], async || {
            let pool = DbPool::from_config(converts_later, Incompatible::Warn).unwrap();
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
            let pool = DbPool::from_config(converts_later, Incompatible::Warn).unwrap();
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

/// The PostgreSQL write deadline belongs to a transaction, never to its pooled session.
#[cfg(all(sqlite, postgresql))]
#[test]
#[ignore = "needs a PostgreSQL server at VW_BASELINE_DATABASE_URL"]
fn compound_lock_timeout_does_not_escape_the_transaction() {
    let url = std::env::var("VW_BASELINE_DATABASE_URL").or_else(|_| std::env::var("DATABASE_URL")).unwrap();
    sqlite::isolated(&[("DATABASE_URL", &url), ("DATABASE_MAX_CONNS", "1"), ("DATABASE_MIN_CONNS", "1")], async || {
        #[derive(diesel::QueryableByName)]
        struct Setting {
            #[diesel(sql_type = diesel::sql_types::Text)]
            value: String,
            #[diesel(sql_type = diesel::sql_types::Integer)]
            pid: i32,
        }
        async fn setting(conn: &DbConn) -> Setting {
            conn.run(|conn| {
                diesel::sql_query("SELECT current_setting('lock_timeout') AS value, pg_backend_pid() AS pid")
                    .get_result(conn)
            })
            .await
            .unwrap()
        }
        let pool = DbPool::open(&url).unwrap();
        let conn = pool.get().await.unwrap();
        let initial = setting(&conn).await;
        assert_eq!(initial.value, "0");
        for rollback in [false, true] {
            let result = conn
                .transaction(RevisionScope::Users(vec![]), async || {
                    assert_eq!(setting(&conn).await.value, "5s");
                    if rollback {
                        return Err(Error::new_msg("deliberate rollback"));
                    }
                    Ok(())
                })
                .await;
            assert_eq!(result.is_err(), rollback);
            let after = setting(&conn).await;
            assert_eq!((after.value.as_str(), after.pid), ("0", initial.pid));
        }
        drop(conn);
        let reused = setting(&pool.get().await.unwrap()).await;
        assert_eq!((reused.value.as_str(), reused.pid), ("0", initial.pid));
    });
}

/// What servers that share a PostgreSQL database rely on when they start, see docs/ha/DB-03-serialized-migrations.md.
/// tools/standalone-baseline/migrations.test.mjs runs these, and has the same with whole servers.
#[cfg(postgresql)]
mod postgresql {
    use std::{
        sync::Barrier,
        thread::{scope, sleep},
        time::Instant,
    };

    use diesel::{
        Connection,
        dsl::sql,
        migration::{Migration, MigrationSource},
        pg::{Pg, PgConnection},
        sql_types::{Bool, Integer, Text},
    };
    use diesel_migrations::MigrationHarness;

    use super::*;
    use crate::db::{
        bootstrap::{
            Incompatible::{Refuse, Warn},
            connect, exclusively, migrate, postgresql_lock,
        },
        models::{TwoFactor, TwoFactorType},
    };

    fn patient(incompatible: Incompatible) -> Turns {
        Turns::new(Duration::from_secs(60), incompatible)
    }

    /// An empty database of its own on the server of the test run.
    struct Database {
        url: String,
        name: String,
    }

    fn server() -> (String, String) {
        let url = std::env::var("VW_BASELINE_DATABASE_URL").unwrap();
        let (server, _) = url.rsplit_once('/').unwrap();
        (server.to_owned(), url)
    }

    impl Database {
        fn new() -> Self {
            let (server, admin) = server();
            let name = format!("migrations_{}", crate::util::get_uuid().replace('-', ""));
            PgConnection::establish(&admin).unwrap().batch_execute(&format!("CREATE DATABASE {name}")).unwrap();
            Self {
                url: format!("{server}/{name}"),
                name,
            }
        }

        /// With the first `count` migrations.
        fn at(count: usize) -> Self {
            let database = Self::new();
            let mut conn = database.raw();
            conn.applied_migrations().unwrap();
            for migration in &migrations()[..count] {
                conn.run_migration(migration).unwrap();
            }
            database
        }

        fn raw(&self) -> PgConnection {
            PgConnection::establish(&self.url).unwrap()
        }

        fn connect(&self) -> DbConnInner {
            connect(&DbConnType::Postgresql, &self.url).unwrap()
        }

        /// What a server does to this database when it starts.
        fn bootstrap(&self, incompatible: Incompatible) -> Result<(), MigrationError> {
            let mut conn = self.connect();
            let mut turns = patient(incompatible);
            migrate(&mut conn, false, &mut turns)?;
            exclusively(&mut conn, &mut turns, |conn| {
                TwoFactor::migrate_u2f_to_webauthn(conn).unwrap();
                TwoFactor::migrate_credential_to_passkey(conn).unwrap();
                Ok(())
            })
        }

        /// The versions in the order in which they were stored, each in a transaction of its own.
        fn applied(&self) -> Vec<String> {
            sql::<Text>("SELECT version FROM __diesel_schema_migrations ORDER BY xmin::text::bigint")
                .load(&mut self.raw())
                .unwrap()
        }

        fn is_locked(&self) -> bool {
            sql::<Bool>(
                "SELECT EXISTS (SELECT FROM pg_locks JOIN pg_database d ON d.oid = database \
                WHERE locktype = 'advisory' AND datname = current_database())",
            )
            .get_result(&mut self.raw())
            .unwrap()
        }
    }

    impl Drop for Database {
        fn drop(&mut self) {
            let drop = format!("DROP DATABASE {} WITH (FORCE)", self.name);
            PgConnection::establish(&server().1).unwrap().batch_execute(&drop).unwrap();
        }
    }

    fn migrations() -> Vec<Box<dyn Migration<Pg>>> {
        let mut migrations = MigrationSource::<Pg>::migrations(&postgresql_migrations::MIGRATIONS).unwrap();
        migrations.sort_by_key(|migration| migration.name().version().to_string());
        migrations
    }

    fn versions() -> Vec<String> {
        migrations().iter().map(|migration| migration.name().version().to_string()).collect()
    }

    /// Calls `start` in several threads at the same time.
    fn together<T: Send>(start: impl Fn() -> T + Sync) -> Vec<T> {
        const SERVERS: usize = 6;
        let barrier = Barrier::new(SERVERS);
        let started = || {
            barrier.wait();
            start()
        };
        scope(|scope| {
            // All have to be started before the first is joined
            #[expect(clippy::needless_collect)]
            let threads: Vec<_> = (0..SERVERS).map(|_| scope.spawn(started)).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        })
    }

    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn servers_that_start_together_migrate_once_and_in_order() {
        for count in [0, 1, 40, versions().len()] {
            let database = Database::at(count);
            for result in together(|| database.bootstrap(Refuse)) {
                result.unwrap();
            }
            assert_eq!(database.applied(), versions(), "from {count}");
            assert!(!database.is_locked());
        }
    }

    /// Each migration is in the transaction of its step, which it couldn't be if it asked for none.
    #[test]
    fn every_migration_runs_in_a_transaction() {
        for migration in migrations() {
            assert!(migration.metadata().run_in_transaction(), "{}", migration.name());
        }
    }

    /// The lock, and all else that the step needs, is there for the transaction of the step and ends with it, so that a
    /// connection pooler keeps nothing of it.
    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn a_step_is_a_transaction_with_the_lock() {
        let database = Database::new();
        // The strictest default that the database can have
        let isolation = "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET default_transaction_isolation = serializable', \
            current_database()); END $$";
        database.raw().batch_execute(isolation).unwrap();
        let refused = || exclusively(&mut database.connect(), &mut Turns::new(Duration::ZERO, Refuse), |_| Ok(()));
        let text = |conn: &mut DbConnInner, query: &str| sql::<Text>(query).get_result::<String>(conn).unwrap();
        let settings = |conn: &mut DbConnInner| {
            [
                "transaction_isolation",
                "idle_in_transaction_session_timeout",
                "tcp_keepalives_idle",
                "tcp_keepalives_interval",
                "tcp_keepalives_count",
            ]
            .map(|name| text(conn, &format!("SHOW {name}")))
        };

        let mut conn = database.connect();
        let before = settings(&mut conn);
        assert_eq!(before[0], "serializable");
        let created = exclusively(&mut conn, &mut patient(Refuse), |conn| {
            // It sees what others have stored, and PostgreSQL notices if it is gone
            assert_eq!(settings(conn), ["read committed", "30s", "30", "10", "3"]);
            let pid = sql::<Integer>("SELECT pg_backend_pid()").get_result::<i32>(conn).unwrap();
            assert!(matches!(refused(), Err(MigrationError::Held(Some(holder))) if holder == pid));
            conn.batch_execute("CREATE TABLE stored (id TEXT)").unwrap();
            Ok("the result")
        });
        assert_eq!(created.unwrap(), "the result");
        assert_eq!(settings(&mut conn), before);
        assert!(!database.is_locked());
        refused().unwrap();

        // If it fails, nothing of it stays
        let failed: Result<(), _> = exclusively(&mut conn, &mut patient(Refuse), |conn| {
            conn.batch_execute("DROP TABLE stored").unwrap();
            Err(MigrationError::Failed("synthetic".to_owned()))
        });
        assert!(matches!(failed, Err(MigrationError::Failed(e)) if e == "synthetic"));
        assert!(!database.is_locked());
        database.raw().batch_execute("SELECT FROM stored").unwrap();
    }

    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn a_server_that_waited_too_long_does_nothing() {
        let database = Database::new();
        exclusively(&mut database.connect(), &mut patient(Refuse), |_| {
            let started = Instant::now();
            let result = exclusively(
                &mut database.connect(),
                &mut Turns::new(Duration::from_secs(2), Refuse),
                |_| -> Result<(), _> { unreachable!("without the lock") },
            );
            assert!(matches!(result, Err(MigrationError::Held(Some(_)))));
            assert!((2..10).contains(&started.elapsed().as_secs()), "{:?}", started.elapsed());
            Ok(())
        })
        .unwrap();
    }

    /// Another server does the step that this one waits for.
    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn what_is_left_is_read_with_the_lock() {
        let database = Database::at(40);
        scope(|scope| {
            let waiting = exclusively(&mut database.connect(), &mut patient(Refuse), |conn| {
                let waiting = scope.spawn(|| database.bootstrap(Refuse));
                sleep(Duration::from_millis(1500));
                assert!(!waiting.is_finished());
                postgresql_lock::postgresql(conn).run_migration(&migrations()[40]).unwrap();
                Ok(waiting)
            });
            waiting.unwrap().join().unwrap().unwrap();
        });
        assert_eq!(database.applied(), versions());
    }

    /// The next server goes on with the migration that didn't get to its end.
    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn a_lost_connection_releases_the_lock() {
        let database = Database::at(40);
        scope(|scope| {
            let mut waiting = None;
            let lost = exclusively(&mut database.connect(), &mut patient(Refuse), |conn| {
                waiting = Some(scope.spawn(|| database.bootstrap(Refuse)));
                conn.batch_execute("CREATE TABLE half (id TEXT)").unwrap();
                postgresql_lock::postgresql(conn).run_migration(&migrations()[40]).unwrap();
                sleep(Duration::from_millis(1500));
                assert!(!waiting.as_ref().unwrap().is_finished());
                let terminate = "SELECT pg_terminate_backend(pid) FROM pg_locks WHERE locktype = 'advisory' AND granted \
                    AND database = (SELECT oid FROM pg_database WHERE datname = current_database())";
                assert!(sql::<Bool>(terminate).get_result::<bool>(&mut database.raw()).unwrap());
                Ok(())
            });
            // It doesn't take the step for stored
            assert!(matches!(lost, Err(MigrationError::Failed(_))), "{lost:?}");
            waiting.unwrap().join().unwrap().unwrap();
        });
        assert_eq!(database.applied(), versions());
        assert!(database.raw().batch_execute("SELECT FROM half").is_err());
    }

    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn a_failed_migration_fails_every_server() {
        let database = Database::at(40);
        // The name of a table that a later migration creates
        database.raw().batch_execute("CREATE TABLE sends_otp (conflict TEXT)").unwrap();
        for result in together(|| database.bootstrap(Refuse)) {
            assert!(matches!(&result, Err(MigrationError::Failed(e)) if e.contains("add_sends_emails")), "{result:?}");
        }
        // Those before it stay, and the next start goes on from there
        let applied = database.applied();
        assert!(applied.len() > 40 && versions().starts_with(&applied), "{applied:?}");
        assert!(!database.is_locked());
        assert!(database.raw().batch_execute("SELECT auth_type FROM sends").is_err());
        database.raw().batch_execute("DROP TABLE sends_otp").unwrap();
        database.bootstrap(Refuse).unwrap();
        assert_eq!(database.applied(), versions());
    }

    /// Versions that were renamed before a release are known.
    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn unknown_migrations_are_refused_only_if_asked_to() {
        let database = Database::at(40);
        let record = "INSERT INTO __diesel_schema_migrations (version) VALUES";
        database.raw().batch_execute(&format!("{record} ('20210210174254'), ('20220721200424')")).unwrap();
        let mut conn = database.connect();
        let run = migrate(&mut conn, false, &mut patient(Refuse));
        run.unwrap();

        // One of these is older than the last that this build has. One that it has is missing.
        let last = versions().pop().unwrap();
        database
            .raw()
            .batch_execute(&format!(
                "{record} ('29990101000000'), ('20190101000000'); \
                DELETE FROM __diesel_schema_migrations WHERE version = '{last}'; \
                ALTER TABLE organizations DROP COLUMN key_id"
            ))
            .unwrap();
        let before = database.applied();
        let result = database.bootstrap(Refuse);
        assert!(
            matches!(&result, Err(MigrationError::Unknown(unknown)) if *unknown == ["20190101000000", "29990101000000"]),
            "{result:?}"
        );
        assert_eq!(database.applied(), before);

        database.bootstrap(Warn).unwrap();
        assert_eq!(database.applied(), [before, vec![last]].concat());
    }

    /// As a database without advisory locks says it, either because it has no such function or because it has one that only
    /// fails. After other errors it may have locks, so nothing may run.
    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn only_a_database_without_locks_is_migrated_without_one() {
        let fails_with = |code: &str| {
            format!(
                "CREATE FUNCTION pg_catalog.pg_try_advisory_xact_lock(key bigint) RETURNS boolean LANGUAGE plpgsql AS \
                $$ BEGIN RAISE 'synthetic' USING ERRCODE = '{code}'; END $$"
            )
        };
        let ends = "CREATE FUNCTION pg_catalog.pg_try_advisory_xact_lock(key bigint) RETURNS boolean LANGUAGE sql AS \
            'SELECT pg_terminate_backend(pg_backend_pid())'";
        for (name, replacement, has_locks) in [
            ("no function", "SELECT".to_owned(), false),
            ("not supported", fails_with("0A000"), false),
            // The message of the first, with another code
            (
                "misleading",
                fails_with("XX000").replace("synthetic", "function pg_try_advisory_xact_lock(bigint) does not exist"),
                true,
            ),
            ("a connection that is lost", ends.to_owned(), true),
            ("a failed connection", fails_with("08006"), true),
            ("no privilege", fails_with("42501"), true),
            ("a timeout", fails_with("57014"), true),
        ] {
            let database = Database::at(40);
            let rename = "ALTER FUNCTION pg_catalog.pg_try_advisory_xact_lock(bigint) RENAME TO no_advisory_lock";
            database.raw().batch_execute(rename).unwrap();
            database.raw().batch_execute(&replacement).unwrap();
            let before = database.applied();

            let refused = database.bootstrap(Refuse);
            let result = database.bootstrap(Warn);
            if has_locks {
                assert!(matches!(refused, Err(MigrationError::Unavailable(_))), "{name}: {refused:?}");
                assert!(matches!(result, Err(MigrationError::Unavailable(_))), "{name}: {result:?}");
                assert_eq!(database.applied(), before, "{name}");
            } else {
                assert!(matches!(refused, Err(MigrationError::NoLocks(_))), "{name}: {refused:?}");
                result.unwrap();
                assert_eq!(database.applied(), versions(), "{name}");
            }
        }
    }

    /// Even without the lock the conversions don't get in each other's way, nor in that of a server that is running.
    #[test]
    #[ignore = "needs a database server at VW_BASELINE_DATABASE_URL"]
    fn conversions_that_run_together_convert_once() {
        let database = Database::at(versions().len());
        // The accounts aren't needed for this
        let mut conn = database.raw();
        conn.batch_execute("ALTER TABLE twofactor DROP CONSTRAINT twofactor_user_uuid_fkey").unwrap();
        for i in 0..40 {
            fixtures::insert(&mut database.connect(), &format!("u2f-{i}"), TwoFactorType::U2f, &fixtures::u2f());
            fixtures::insert(&mut database.connect(), &format!("v3-{i}"), TwoFactorType::Webauthn, &fixtures::v3());
        }
        let ids = |conn: &mut PgConnection| {
            sql::<Text>("SELECT uuid FROM twofactor WHERE user_uuid LIKE 'v3-%' ORDER BY uuid")
                .load::<String>(conn)
                .unwrap()
        };
        let before = ids(&mut conn);
        together(|| {
            let mut conn = database.connect();
            TwoFactor::migrate_u2f_to_webauthn(&mut conn).unwrap();
            TwoFactor::migrate_credential_to_passkey(&mut conn).unwrap();
        });
        let rows = |kind: i32, conn: &mut PgConnection| {
            let select = format!("SELECT user_uuid, data FROM twofactor WHERE atype = {kind} ORDER BY user_uuid");
            sql::<(Text, Text)>(&select).load::<(String, String)>(conn).unwrap()
        };
        let old = rows(4, &mut conn);
        let new = rows(7, &mut conn);
        assert_eq!((old.len(), new.len()), (40, 80));
        let parse = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert!(old.iter().all(|(_, text)| parse(text) == fixtures::migrated_u2f()));
        for (user, text) in new {
            let expected = if user.starts_with("u2f") {
                fixtures::from_u2f()
            } else {
                fixtures::from_v3()
            };
            assert_eq!(parse(&text), expected, "{user}");
        }
        assert_eq!(ids(&mut conn), before);
    }
}
