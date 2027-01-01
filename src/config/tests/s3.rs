#[cfg(not(s3))]
#[test]
fn config_file_reports_s3_as_unsupported_without_the_feature() {
    use std::fs;

    use super::{Config, ConfigFileStatus, assert_child_output, with_fixture};

    const UNSUPPORTED: &str = "S3 support is not enabled";
    const LOCAL_JSON: &str = r#"{"signups_allowed":true}"#;

    with_fixture(
        |root, command| {
            fs::write(root.join("data/config.json"), LOCAL_JSON).unwrap();
            command.env("CONFIG_FILE", "s3://fixture-bucket/nested/settings.json").env("SIGNUPS_ALLOWED", "false");
            assert_child_output(&command.output().unwrap(), 0, UNSUPPORTED);
        },
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Error));
            assert!(!config.signups_allowed());

            let update = serde_json::from_str(r#"{"signups_allowed":true}"#).unwrap();
            let error = config.update_config(update, true).await.unwrap_err();
            assert!(format!("{error:?}").contains(UNSUPPORTED), "{error:?}");
            assert!(config.signups_allowed());
            assert_eq!(config.get_overrides(), ["SIGNUPS_ALLOWED"]);
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));

            let error = config.delete_user_config().await.unwrap_err();
            assert!(format!("{error:?}").contains(UNSUPPORTED), "{error:?}");
            assert!(config.signups_allowed());
            assert_eq!(config.get_overrides(), ["SIGNUPS_ALLOWED"]);
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
            assert_eq!(fs::read_to_string("data/config.json").unwrap(), LOCAL_JSON);
        },
    );
}

#[cfg(s3)]
mod enabled {
    use std::{cell::Cell, fs, path::Path, process::Command, time::Duration};

    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        time::timeout,
    };

    use super::super::{Config, ConfigFileStatus, run_isolated};

    const BUCKET: &str = "fixture-bucket";
    const DEADLINE: Duration = Duration::from_secs(15);
    const SEED: &[u8] = br#"{"signups_domains_whitelist":"  OrIgInAl.Example  ","unknown":42}"#;
    const SAVED: &[u8] = b"{\n  \"signups_domains_whitelist\": \"  SaVeD.Example  \"\n}";
    const DENIED: &[u8] = b"<Error><Code>AccessDenied</Code><Message>Fixture access denied</Message></Error>";

    #[test]
    fn config_file_s3_load_save_reset_and_storage_errors() {
        let key = "nested/legacy-settings.json";
        run_s3_fixture(
            key,
            |_, command| {
                command.env("CONFIG_FILE_FILE", "config-path").env("SIGNUPS_DOMAINS_WHITELIST", "environment.example");
            },
            async |mut uri, denied_method| {
                uri.set_path(key);
                fs::write("config-path", uri.as_str()).unwrap();

                let config = Config::load().await.unwrap();
                assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
                assert_eq!(config.signups_domains_whitelist(), "original.example");
                assert_eq!(config.get_overrides(), ["SIGNUPS_DOMAINS_WHITELIST"]);

                let update = serde_json::from_str(
                    r#"{"signups_domains_whitelist":"  SaVeD.Example  ","data_folder":"ignored"}"#,
                )
                .unwrap();
                config.update_config(update, true).await.unwrap();
                assert_eq!(config.signups_domains_whitelist(), "saved.example");
                assert_eq!(config.data_folder(), "data");
                assert!(!Path::new("data/config.json").exists());

                let reloaded = Config::load().await.unwrap();
                assert!(matches!(reloaded.get_config_file_status(), ConfigFileStatus::Loaded));
                assert_eq!(reloaded.signups_domains_whitelist(), "saved.example");

                denied_method.set(Some("GET"));
                let forbidden = Config::load().await.unwrap();
                assert!(matches!(forbidden.get_config_file_status(), ConfigFileStatus::Error));
                assert_eq!(forbidden.signups_domains_whitelist(), "environment.example");

                let update = serde_json::from_str(r#"{"signups_domains_whitelist":"  ReJeCtEd.Example  "}"#).unwrap();
                denied_method.set(Some("PUT"));
                let write_error = forbidden.update_config(update, true).await.unwrap_err();
                assert!(format!("{write_error:?}").contains("Fixture access denied"), "{write_error:?}");
                assert_eq!(forbidden.signups_domains_whitelist(), "rejected.example");
                assert_eq!(forbidden.get_overrides(), ["SIGNUPS_DOMAINS_WHITELIST"]);
                assert!(matches!(forbidden.get_config_file_status(), ConfigFileStatus::Loaded));

                denied_method.set(Some("DELETE"));
                let delete_error = forbidden.delete_user_config().await.unwrap_err();
                assert!(format!("{delete_error:?}").contains("Fixture access denied"), "{delete_error:?}");
                assert_eq!(forbidden.signups_domains_whitelist(), "rejected.example");
                assert_eq!(forbidden.get_overrides(), ["SIGNUPS_DOMAINS_WHITELIST"]);
                assert!(matches!(forbidden.get_config_file_status(), ConfigFileStatus::Loaded));

                denied_method.set(None);
                let reloaded = Config::load().await.unwrap();
                assert!(matches!(reloaded.get_config_file_status(), ConfigFileStatus::Loaded));
                assert_eq!(reloaded.signups_domains_whitelist(), "saved.example");

                config.delete_user_config().await.unwrap();
                assert!(matches!(config.get_config_file_status(), ConfigFileStatus::NotFound));
                assert_eq!(config.signups_domains_whitelist(), "environment.example");
                assert_eq!(config.get_overrides(), Vec::<&str>::new());

                let missing = Config::load().await.unwrap();
                assert!(matches!(missing.get_config_file_status(), ConfigFileStatus::NotFound));
                assert_eq!(missing.signups_domains_whitelist(), "environment.example");
            },
        );
    }

    #[test]
    fn s3_data_folder_selects_prefixed_config_and_preserves_query_options() {
        run_s3_fixture(
            "site/fixture/config.json",
            |_, command| {
                if cfg!(sqlite) {
                    command.env("DATABASE_URL", "sqlite://data/local.sqlite3");
                }
                command.env("TEMPLATES_FOLDER", "data/templates").env("TMP_FOLDER", "data/tmp");
            },
            async |mut uri, _| {
                uri.set_path("/site/fixture/");
                fs::write(".env", format!("DATA_FOLDER=\"{uri}\"\n")).unwrap();

                let config = Config::load().await.unwrap();
                assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
                assert_eq!(config.data_folder(), uri.as_str());
                if cfg!(sqlite) {
                    assert_eq!(config.database_url(), "sqlite://data/local.sqlite3");
                }
                assert_eq!(config.signups_domains_whitelist(), "original.example");
            },
        );
    }

    fn run_s3_fixture(
        key: &str,
        configure: impl FnOnce(&Path, &mut Command),
        exercise: impl AsyncFnOnce(url::Url, &Cell<Option<&'static str>>),
    ) {
        run_isolated(
            |root, command| {
                // Keep unexpected HTTP destinations on loopback if the URI endpoint is lost.
                command
                    .env("HTTP_PROXY", "http://127.0.0.1:9")
                    .env("HTTPS_PROXY", "http://127.0.0.1:9")
                    .env("NO_PROXY", "127.0.0.1");
                configure(root, command);
            },
            async || {
                crate::crypto::install_rustls_crypto_provider();
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let endpoint = format!("http://{}", listener.local_addr().unwrap());
                let mut uri = url::Url::parse(&format!("s3://{BUCKET}")).unwrap();
                uri.query_pairs_mut().extend_pairs([
                    ("endpoint", endpoint.as_str()),
                    ("region", "us-west-2"),
                    ("enable_virtual_host_style", "false"),
                    ("access_key_id", "fixture-key"),
                    ("secret_access_key", "fixture-secret"),
                ]);

                let denied_method = Cell::new(None);
                timeout(DEADLINE, async {
                    tokio::select! {
                        () = exercise(uri, &denied_method) => (),
                        () = serve_requests(listener, key, &denied_method) => panic!("S3 fixture stopped early"),
                    }
                })
                .await
                .expect("S3 config operations timed out");
            },
        );
    }

    async fn serve_requests(listener: TcpListener, key: &str, denied_method: &Cell<Option<&str>>) {
        let expected_path = format!("/{BUCKET}/{key}");
        let mut object = Some(SEED.to_vec());
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            let mut request_parts = request.split_ascii_whitespace();
            let method = request_parts.next().unwrap();
            assert_eq!(request_parts.next(), Some(expected_path.as_str()), "{request}");

            let mut line = String::new();
            let mut content_length = 0;
            let mut expected_auth = false;
            loop {
                line.clear();
                assert_ne!(stream.read_line(&mut line).await.unwrap(), 0, "incomplete HTTP request");
                if line == "\r\n" {
                    break;
                }
                let (header, value) = line.trim_end().split_once(':').unwrap();
                let value = value.trim_start();
                if header.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap();
                }
                if header.eq_ignore_ascii_case("authorization") {
                    expected_auth = value.starts_with("AWS4-HMAC-SHA256 Credential=fixture-key/")
                        && value.contains("/us-west-2/s3/aws4_request");
                }
            }
            assert!(expected_auth, "request lacked the test credentials or region");
            let mut contents = vec![0; content_length];
            stream.read_exact(&mut contents).await.unwrap();

            let (status, body): (_, &[u8]) = if denied_method.get() == Some(method) {
                ("403 Forbidden", DENIED)
            } else {
                match method {
                    "GET" | "HEAD" => match object.as_deref() {
                        Some(contents) => ("200 OK", contents),
                        None => ("404 Not Found", b"<Error><Code>NoSuchKey</Code></Error>"),
                    },
                    "PUT" => {
                        assert_eq!(contents, SAVED);
                        object = Some(contents);
                        ("200 OK", &[])
                    }
                    "DELETE" => {
                        object = None;
                        ("204 No Content", &[])
                    }
                    _ => panic!("unexpected S3 request: {request}"),
                }
            };

            let headers = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"fixture-etag\"\r\n\
                 Last-Modified: Mon, 01 Jan 2024 00:00:00 GMT\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let stream = stream.get_mut();
            stream.write_all(headers.as_bytes()).await.unwrap();
            if method != "HEAD" {
                stream.write_all(body).await.unwrap();
            }
            stream.shutdown().await.unwrap();
        }
    }
}
