#[cfg(not(s3))]
#[test]
fn config_file_reports_s3_as_unsupported_without_the_feature() {
    use std::fs;

    use super::{Config, ConfigFileStatus, run_isolated};

    run_isolated(
        |root, command| {
            fs::write(root.join("data/config.json"), r#"{"signups_allowed":true}"#).unwrap();
            command.env("CONFIG_FILE", "s3://fixture-bucket/nested/settings.json").env("SIGNUPS_ALLOWED", "false");
        },
        async || {
            let config = Config::load().await.unwrap();
            assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Error));
            assert!(!config.signups_allowed());
        },
    );
}

#[cfg(s3)]
mod enabled {
    use std::{fs, path::Path, time::Duration};

    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        time::timeout,
    };

    use super::super::{Config, ConfigFileStatus, run_isolated};

    const BUCKET: &str = "fixture-bucket";
    const KEY: &str = "nested/legacy-settings.json";
    const DEADLINE: Duration = Duration::from_secs(15);
    const SEED: &[u8] = br#"{"signups_domains_whitelist":"  OrIgInAl.Example  ","unknown":42}"#;
    const SAVED: &[u8] = b"{\n  \"signups_domains_whitelist\": \"  SaVeD.Example  \"\n}";

    #[test]
    fn config_file_s3_load_save_reset_and_storage_errors() {
        run_isolated(
            |_, command| {
                command
                    .env("CONFIG_FILE_FILE", "config-path")
                    .env("SIGNUPS_DOMAINS_WHITELIST", "environment.example")
                    // Keep unexpected HTTP destinations on loopback if the URI endpoint is lost.
                    .env("HTTP_PROXY", "http://127.0.0.1:9")
                    .env("HTTPS_PROXY", "http://127.0.0.1:9")
                    .env("NO_PROXY", "127.0.0.1");
            },
            async || {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let endpoint = format!("http://{}", listener.local_addr().unwrap());
                let mut config_uri = url::Url::parse(&format!("s3://{BUCKET}/{KEY}")).unwrap();
                config_uri.query_pairs_mut().extend_pairs([
                    ("endpoint", endpoint.as_str()),
                    ("region", "us-west-2"),
                    ("enable_virtual_host_style", "false"),
                    ("access_key_id", "fixture-key"),
                    ("secret_access_key", "fixture-secret"),
                ]);
                fs::write("config-path", config_uri.as_str()).unwrap();

                timeout(DEADLINE, async { tokio::join!(exercise_config(), serve_requests(listener)) })
                    .await
                    .expect("S3 config operations timed out");
            },
        );
    }

    async fn exercise_config() {
        crate::crypto::install_rustls_crypto_provider();
        let config = Config::load().await.unwrap();
        assert!(matches!(config.get_config_file_status(), ConfigFileStatus::Loaded));
        assert_eq!(config.signups_domains_whitelist(), "original.example");
        assert_eq!(config.get_overrides(), ["SIGNUPS_DOMAINS_WHITELIST"]);

        let update =
            serde_json::from_str(r#"{"signups_domains_whitelist":"  SaVeD.Example  ","data_folder":"ignored"}"#)
                .unwrap();
        config.update_config(update, true).await.unwrap();
        assert_eq!(config.signups_domains_whitelist(), "saved.example");
        assert_eq!(config.data_folder(), "data");
        assert!(!Path::new("data/config.json").exists());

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

        let forbidden = Config::load().await.unwrap();
        assert!(matches!(forbidden.get_config_file_status(), ConfigFileStatus::Error));
        assert_eq!(forbidden.signups_domains_whitelist(), "environment.example");
    }

    async fn serve_requests(listener: TcpListener) {
        let requests = [
            ("GET", "200 OK", SEED),
            ("PUT", "200 OK", &[][..]),
            ("GET", "200 OK", SAVED),
            ("DELETE", "204 No Content", &[][..]),
            ("GET", "404 Not Found", b"<Error><Code>NoSuchKey</Code></Error>"),
            ("GET", "403 Forbidden", b"<Error><Code>AccessDenied</Code></Error>"),
        ];
        for (method, status, body) in requests {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim_end(), format!("{method} /{BUCKET}/{KEY} HTTP/1.1"));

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
            if method == "PUT" {
                assert_eq!(content_length, SAVED.len());
                let mut contents = vec![0; content_length];
                stream.read_exact(&mut contents).await.unwrap();
                assert_eq!(contents, SAVED);
            }

            let headers = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"fixture-etag\"\r\n\
                 Last-Modified: Mon, 01 Jan 2024 00:00:00 GMT\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let stream = stream.get_mut();
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(body).await.unwrap();
            stream.shutdown().await.unwrap();
        }
    }
}
