use super::*;
use bson::doc;

#[test]
fn resolves_ordered_nested_paths_in_the_input_shape() {
    let args = Args::parse(doc! {
        "query":{"text":"question"}, "path":["projected.body","title"], "numDocsToRerank":2
    })
    .unwrap();
    assert_eq!(
        args.text(&doc! {"title":"first","projected":{"body":"second"}})
            .unwrap(),
        "second\nfirst"
    );
    assert!(args
        .text(&doc! {"projected":{"body":null}})
        .unwrap_err()
        .contains("projected.body"));
}

#[test]
fn invalid_window_and_paths_are_rejected() {
    for n in [0, -1] {
        assert!(
            Args::parse(doc! {"path":"title","query":{"text":"q"},"numDocsToRerank":n}).is_err()
        );
    }
    assert!(Args::parse(doc! {"path":"a..b","query":{"text":"q"},"numDocsToRerank":2}).is_err());
}

#[test]
fn response_indices_restore_input_order_for_ties() {
    let scores = indexed_scores(
        3,
        vec![
            Score {
                index: 2,
                score: 0.2,
            },
            Score {
                index: 0,
                score: 0.2,
            },
            Score {
                index: 1,
                score: 0.8,
            },
        ],
    )
    .unwrap();
    assert_eq!(scores, vec![0.2, 0.8, 0.2]);
}

#[test]
fn invalid_service_indices_fail() {
    for indices in [vec![0], vec![0, 0], vec![0, 2]] {
        let results = indices
            .into_iter()
            .map(|index| Score { index, score: 0.5 })
            .collect();
        assert!(indexed_scores(2, results).is_err());
    }
}

fn serve_once(reply: &'static str, delay: Duration) -> (String, std::thread::JoinHandle<()>) {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/rerank", listener.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(&socket);
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line.to_lowercase());
        }
        assert!(headers.contains("authorization: bearer demo-token"));
        assert!(headers.starts_with("post /rerank http/1.1"));
        let len: usize = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .parse()
            .unwrap();
        let mut bytes = vec![0; len];
        reader.read_exact(&mut bytes).unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({"query":"q","documents":["x","y"]})
        );
        std::thread::sleep(delay);
        let _ = socket.write_all(reply.as_bytes());
    });
    (endpoint, worker)
}

#[test]
fn sends_one_batch_and_accepts_out_of_order_scores() {
    let (url, worker) = serve_once("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{\"results\":[{\"index\":1,\"score\":3},{\"index\":0,\"score\":2}]}", Duration::ZERO);
    assert_eq!(
        request_scores(
            &url,
            Duration::from_secs(2),
            "q",
            &["x".into(), "y".into()],
            None,
            Some("demo-token")
        )
        .unwrap(),
        vec![2., 3.]
    );
    worker.join().unwrap();
}

#[test]
fn surfaces_service_errors_and_timeouts() {
    for delay in [Duration::ZERO, Duration::from_millis(500)] {
        let (url, worker) = serve_once(
            "HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n",
            delay,
        );
        assert!(request_scores(
            &url,
            Duration::from_millis(200),
            "q",
            &["x".into(), "y".into()],
            None,
            Some("demo-token")
        )
        .is_err());
        worker.join().unwrap();
    }
}

fn example_env(key: &str) -> Option<String> {
    match key {
        "RERANK_ENDPOINT" => Some("http://fallback:8080/rerank".into()),
        "RERANK_MODEL" => Some("fallback-model".into()),
        "RERANK_TIMEOUT_MS" => Some("2345".into()),
        "RERANK_API_KEY" => Some("env-token".into()),
        _ => None,
    }
}

#[test]
fn file_options_override_individual_env_values() {
    let config = Config::load(
        b"endpoint: 'https://configured/rerank'\ntimeoutMs: 321",
        example_env,
    )
    .unwrap();
    assert_eq!(config.endpoint, "https://configured/rerank");
    assert_eq!(config.timeout, Duration::from_millis(321));
    assert_eq!(config.model.as_deref(), Some("fallback-model"));
    assert_eq!(config.token.as_deref(), Some("env-token"));
}

#[test]
fn env_only_and_default_timeout_work() {
    let env = Config::load(b"", example_env).unwrap();
    assert_eq!(env.endpoint, "http://fallback:8080/rerank");
    assert_eq!(env.timeout, Duration::from_millis(2345));
    let config = Config::load(b"endpoint: http://localhost:8080", |_| None).unwrap();
    assert_eq!(config.timeout, Duration::from_secs(10));
    assert!(config.model.is_none() && config.token.is_none());
    assert!(Config::load(b"{}", |_| None).is_err());
}

#[test]
fn invalid_explicit_values_fail_even_with_valid_env() {
    for yaml in [
        "endpoint: ''",
        "endpoint: file:///tmp/input",
        "timeoutMs: 0",
        "timeoutMs: null",
        "model: ' '",
        "apiKeyFile: /nonexistent/rerank-secret",
        "timeotMs: 12",
    ] {
        assert!(
            Config::load(yaml.as_bytes(), example_env).is_err(),
            "{yaml}"
        );
    }
}

#[test]
fn key_file_precedes_env_and_strips_line_ending() {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new().unwrap();
    writeln!(file, "file-token").unwrap();
    let yaml = format!("apiKeyFile: {}", file.path().display());
    let config = Config::load(yaml.as_bytes(), example_env).unwrap();
    assert_eq!(config.token.as_deref(), Some("file-token"));
}
