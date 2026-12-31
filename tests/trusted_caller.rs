//! A trusted front vouching for its callers, end to end through the real
//! binary: who is let in, what the provider receives, and that a client's own
//! credential goes to the origin it was meant for and nowhere else.

use fastllm_proxy::trusted::{assert_caller, CALLER_HEADER};
use std::io::Write;
use std::process::{Child, Command};
use std::sync::Mutex;
use std::time::{Duration, Instant};

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const PROXY_PORT: u16 = 14760;
const MOCK_PORT: u16 = 14761;
const SECRET: &str = "0123456789abcdef0123456789abcdef";

/// One request as the mock provider received it.
#[derive(Clone, Debug, Default)]
struct Seen {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

static SEEN: Mutex<Vec<Seen>> = Mutex::new(Vec::new());

async fn spawn_mock() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", MOCK_PORT))
        .await
        .expect("bind mock provider");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(async move {
                let service = hyper::service::service_fn(
                    |req: hyper::Request<hyper::body::Incoming>| async move {
                        use http_body_util::BodyExt;
                        let (parts, body) = req.into_parts();
                        let body = body.collect().await.unwrap().to_bytes().to_vec();
                        let path = parts.uri.to_string();
                        // The prober's own traffic is not what is under test.
                        if path != "/v1/models" {
                            SEEN.lock().unwrap().push(Seen {
                                method: parts.method.to_string(),
                                path: path.clone(),
                                headers: parts
                                    .headers
                                    .iter()
                                    .map(|(k, v)| {
                                        (k.to_string(), v.to_str().unwrap_or("").to_string())
                                    })
                                    .collect(),
                                body,
                            });
                        }
                        let answer = r#"{"id":"x","type":"message","choices":[{"message":{"content":"Hello"}}],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#;
                        Ok::<_, std::convert::Infallible>(
                            hyper::Response::builder()
                                .header("content-type", "application/json")
                                .header("x-provider", "mock")
                                .body(http_body_util::Full::new(bytes::Bytes::from(answer)))
                                .unwrap(),
                        )
                    },
                );
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
}

fn start_proxy() -> Proc {
    let config = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{ api_base: http://127.0.0.1:{MOCK_PORT}/v1 }}\n  - model_name: other\n    litellm_params: {{ api_base: http://127.0.0.1:{MOCK_PORT}/v1 }}\nauth:\n  keys:\n    - key: sk-family\n      name: family\n      models: [chat]\n"
    );
    let path = std::env::temp_dir().join(format!("trusted-caller-{PROXY_PORT}.yaml"));
    std::fs::write(&path, config).unwrap();
    let proc = Proc(
        Command::new(env!("CARGO_BIN_EXE_fastllm-proxy"))
            .args(["--config", path.to_str().unwrap()])
            .args(["--port", &PROXY_PORT.to_string(), "--role", "proxy"])
            .args(["--max-body-mb", "1"])
            .env("FASTLLM_TRUSTED_CALLER_SECRET", SECRET)
            .spawn()
            .expect("failed to spawn fastllm-proxy"),
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while ureq::get(&format!("http://127.0.0.1:{PROXY_PORT}/livez"))
        .call()
        .is_err()
    {
        assert!(Instant::now() < deadline, "proxy did not come up in 20s");
        std::thread::sleep(Duration::from_millis(50));
    }
    proc
}

/// Send, and return the status, the body and what the provider saw.
fn send(
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String, Vec<Seen>) {
    SEEN.lock().unwrap().clear();
    let mut req = ureq::request(method, &format!("http://127.0.0.1:{PROXY_PORT}{path}"))
        .set("content-type", "application/json");
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let (status, text) = match req.send_bytes(body) {
        Ok(r) => (r.status(), r.into_string().unwrap()),
        Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap()),
        Err(e) => panic!("{method} {path} failed: {e}"),
    };
    let seen = SEEN.lock().unwrap().clone();
    (status, text, seen)
}

fn vouch(rest: &str) -> String {
    let exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 60;
    assert_caller(SECRET, &format!(r#"{{"exp":{exp},{rest}}}"#))
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_trusted_front_vouches_for_its_callers() {
    spawn_mock().await;
    let _proxy = start_proxy();
    tokio::task::spawn_blocking(|| {
        the_gateways_own_models();
        compressed_bodies();
        intercepted_requests();
    })
    .await
    .unwrap();
}

fn the_gateways_own_models() {
    let chat: &[u8] = br#"{"model":"chat","messages":[]}"#;
    let other: &[u8] = br#"{"model":"other","messages":[]}"#;
    let path = "/v1/chat/completions";
    let family = vouch(r#""principal":"family","subject":"tablet""#);

    // The grants are the named principal's, no key needed.
    let (status, body, seen) = send("POST", path, &[(CALLER_HEADER, &family)], chat);
    assert_eq!(status, 200, "{body}");
    assert_eq!(seen[0].header(CALLER_HEADER), None, "it leaked upstream");
    let (status, ..) = send("POST", path, &[(CALLER_HEADER, &family)], other);
    assert_eq!(status, 403);

    // Nothing beside a bad assertion rescues it, a valid key included.
    let key = ("authorization", "Bearer sk-family");
    let forged = assert_caller(
        "ffffffffffffffffffffffffffffffff",
        r#"{"exp":9999999999,"principal":"family"}"#,
    );
    let (status, ..) = send("POST", path, &[key, (CALLER_HEADER, &forged)], chat);
    assert_eq!(status, 401);
    let nobody = vouch(r#""principal":"nobody""#);
    let (status, ..) = send("POST", path, &[(CALLER_HEADER, &nobody)], chat);
    assert_eq!(status, 403);

    // Callers with a key are unaffected.
    let (status, ..) = send("POST", path, &[key], chat);
    assert_eq!(status, 200);
    let (status, ..) = send("POST", path, &[], chat);
    assert_eq!(status, 401);
}

fn compressed_bodies() {
    let key = ("authorization", "Bearer sk-family");
    let gz = ("content-encoding", "gzip");
    for (path, body) in [
        (
            "/v1/chat/completions",
            &br#"{"model":"chat","messages":[]}"#[..],
        ),
        (
            "/v1/messages",
            &br#"{"model":"chat","max_tokens":5,"messages":[{"role":"user","content":"hi"}]}"#[..],
        ),
    ] {
        let (status, text, seen) = send("POST", path, &[key, gz], &gzip(body));
        assert_eq!(status, 200, "{path}: {text}");
        // Plain on the way out, and labelled so.
        assert_eq!(seen[0].header("content-encoding"), None);
        assert!(serde_json::from_slice::<serde_json::Value>(&seen[0].body).is_ok());
    }
    // 4 MB of zeros in a few KB, against a 1 MB cap.
    let bomb = gzip(&vec![0u8; 4 * 1024 * 1024]);
    let (status, ..) = send("POST", "/v1/chat/completions", &[key, gz], &bomb);
    assert_eq!(status, 413);
    let (status, ..) = send(
        "POST",
        "/v1/chat/completions",
        &[key, ("content-encoding", "br")],
        b"x",
    );
    assert_eq!(status, 415);
}

fn intercepted_requests() {
    let origin = format!(r#""origin":"http://127.0.0.1:{MOCK_PORT}""#);
    let anyone = vouch(&format!(r#""principal":"family",{origin}"#));
    let haiku = vouch(&format!(
        r#""principal":"family",{origin},"models":["claude-haiku-*"]"#
    ));
    let body = gzip(br#"{"model":"claude-opus-9","max_tokens":5,"messages":[]}"#);
    let theirs = [
        ("x-api-key", "sk-ant-own"),
        ("authorization", "Bearer own-login"),
        ("anthropic-beta", "oauth-2025-04-20"),
        ("content-encoding", "gzip"),
        ("accept-encoding", "gzip, br"),
    ];
    let with = |caller| {
        let mut h = theirs.to_vec();
        h.push((CALLER_HEADER, caller));
        h
    };

    // Untouched: the caller's credentials, the query, the very bytes.
    let (status, text, seen) = send("POST", "/v1/messages?beta=true", &with(&anyone), &body);
    assert_eq!(status, 200, "{text}");
    assert!(text.contains("Hello"));
    let got = &seen[0];
    assert_eq!(
        (got.method.as_str(), got.path.as_str()),
        ("POST", "/v1/messages?beta=true")
    );
    assert_eq!(got.header("x-api-key"), Some("sk-ant-own"));
    assert_eq!(got.header("authorization"), Some("Bearer own-login"));
    assert_eq!(got.header("anthropic-beta"), Some("oauth-2025-04-20"));
    assert_eq!(got.header("content-encoding"), Some("gzip"));
    assert_eq!(got.body, body);
    assert_eq!(got.header(CALLER_HEADER), None);
    assert_eq!(got.header("accept-encoding"), None);

    // A path of this gateway's own is still the provider's.
    let (status, _, seen) = send("GET", "/health", &[(CALLER_HEADER, &anyone)], b"");
    assert_eq!((status, seen.len()), (200, 1));

    // Restricted models, refused in the client's own dialect, and a batch
    // that names its models one level down is not a way around them.
    let (status, text, seen) = send("POST", "/v1/messages", &with(&haiku), &body);
    assert_eq!((status, seen.len()), (403, 0), "{text}");
    let err: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(err["type"], "error", "{text}");
    let batch = gzip(br#"{"requests":[{"params":{"model":"claude-opus-9"}}]}"#);
    let (status, _, seen) = send("POST", "/v1/messages/batches", &with(&haiku), &batch);
    assert_eq!((status, seen.len()), (403, 0));
    let ok = gzip(br#"{"model":"claude-haiku-5-5","max_tokens":5,"messages":[]}"#);
    let (status, ..) = send("POST", "/v1/messages", &with(&haiku), &ok);
    assert_eq!(status, 200);

    // An origin that is neither https nor loopback would send a key in clear.
    let clear = vouch(r#""principal":"family","origin":"http://192.0.2.1""#);
    let (status, _, seen) = send("POST", "/v1/messages", &with(&clear), &body);
    assert_eq!((status, seen.len()), (400, 0));
}
