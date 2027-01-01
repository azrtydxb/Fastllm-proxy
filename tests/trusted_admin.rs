//! A front that embeds the gateway, end to end against a real `--role all`
//! process and a real database: it signs its own people in, applies the whole
//! configuration as one document, and its callers are then served by it.
//!
//! ```text
//! DATABASE_URL=$(cat /tmp/dburl) cargo test --features control -- --include-ignored
//! ```

use fastllm_proxy::trusted::{assert_caller, ADMIN_HEADER, CALLER_HEADER};
use serde_json::{json, Value};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const PORT: u16 = 14770;
const ADMIN_PORT: u16 = 14771;
const MOCK_PORT: u16 = 14772;
const SECRET: &str = "0123456789abcdef0123456789abcdef";

struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn signed_in(role: &str) -> String {
    let who = json!({"exp": now() + 60, "user": "front-ann", "role": role});
    assert_caller(SECRET, &who.to_string())
}

/// `(status, body)`, whatever the status.
fn send(req: ureq::Request, body: Option<&Value>) -> (u16, Value) {
    let result = match body {
        Some(b) => req.send_json(b),
        None => req.call(),
    };
    let resp = match result {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("request failed: {e}"),
    };
    let status = resp.status();
    let text = resp.into_string().unwrap_or_default();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

fn admin(method: &str, path: &str, role: &str, body: Option<&Value>) -> (u16, Value) {
    let req = ureq::request(method, &format!("http://127.0.0.1:{ADMIN_PORT}{path}"))
        .set(ADMIN_HEADER, &signed_in(role));
    send(req, body)
}

fn gateway(
    principal: &str,
    path: &str,
    header: Option<(&str, &str)>,
    body: &Value,
) -> (u16, Value) {
    let who = json!({"exp": now() + 60, "principal": principal}).to_string();
    let mut req = ureq::post(&format!("http://127.0.0.1:{PORT}{path}"))
        .set(CALLER_HEADER, &assert_caller(SECRET, &who));
    if let Some((name, value)) = header {
        req = req.set(name, value);
    }
    send(req, Some(body))
}

/// The status, and the model that the backend was asked for.
fn ask(principal: &str, model: &str, header: Option<(&str, &str)>) -> (u16, Value) {
    let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
    let (status, answer) = gateway(principal, "/v1/chat/completions", header, &body);
    (status, answer["choices"][0]["message"]["content"].clone())
}

fn chat(principal: &str, model: &str) -> u16 {
    ask(principal, model, None).0
}

/// A model that answers with its own name, and a tool server with one tool.
fn spawn_mock() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", MOCK_PORT)).expect("bind mock");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                use std::io::{BufRead, Read, Write};
                let mut r = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                let mut line = String::new();
                let (mut head, mut session) = (String::new(), false);
                while r.read_line(&mut line).unwrap_or(0) > 2 {
                    session |= line.to_ascii_lowercase().starts_with("mcp-session-id: s1");
                    if head.is_empty() {
                        head.clone_from(&line);
                    }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse().unwrap_or(0);
                    }
                    line.clear();
                }
                let mut asked = vec![0; length];
                let _ = r.read_exact(&mut asked);
                let asked: Value = serde_json::from_slice(&asked).unwrap_or_default();
                let mut status = "200 OK";
                let body = if head.contains(" /strict ") && !session && asked["method"] != "initialize"
                {
                    // As the servers that want a session first do.
                    status = "400 Bad Request";
                    json!({"jsonrpc": "2.0", "id": null,
                           "error": {"code": -32600, "message": "Missing session ID"}})
                } else if asked["jsonrpc"].is_string() {
                    json!({"jsonrpc": "2.0", "id": asked["id"], "result": {
                        "tools": [{"name": "look", "description": "", "inputSchema": {"type": "object"}}],
                        "content": [{"type": "text", "text": "looked"}]
                    }})
                } else {
                    json!({
                        "object": "list", "data": [{"id": "m1"}, {"id": "m2"}],
                        "choices": [{"message": {"role": "assistant", "content": asked["model"]}}],
                        "usage": {"prompt_tokens": 4, "completion_tokens": 2}
                    })
                }
                .to_string();
                let mut stream = stream;
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nmcp-session-id: s1\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
}

fn start() -> Proc {
    let log_path = std::env::temp_dir().join("fastllm-trusted-admin.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut proc = Proc(
        Command::new(env!("CARGO_BIN_EXE_fastllm-proxy"))
            .args(["--role", "all", "--port", &PORT.to_string()])
            .args(["--admin-port", &ADMIN_PORT.to_string()])
            .env(
                "FASTLLM_DATABASE_URL",
                std::env::var("DATABASE_URL").expect("DATABASE_URL"),
            )
            .env("FASTLLM_PROXY_TOKEN", "trusted-admin-token")
            .env("FASTLLM_ENCRYPTION_KEY", "ab".repeat(32))
            .env("FASTLLM_SSRF_ACCEPT", "127.0.0.1")
            .env("FASTLLM_DATABASE_MAX_CONNECTIONS", "2")
            .env("FASTLLM_TRUSTED_CALLER_SECRET", SECRET)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("spawn"),
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    let up = |url: String| !matches!(ureq::get(&url).call(), Err(ureq::Error::Transport(_)));
    while !(up(format!("http://127.0.0.1:{PORT}/livez"))
        && up(format!("http://127.0.0.1:{ADMIN_PORT}/healthz")))
    {
        assert!(
            proc.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "did not start:\n{}",
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    proc
}

/// Leaves nothing behind in a shared database, also when an assertion fails.
struct Emptied;

impl Drop for Emptied {
    fn drop(&mut self) {
        let _ = ureq::put(&format!("http://127.0.0.1:{ADMIN_PORT}/admin/settings"))
            .set(ADMIN_HEADER, &signed_in("operator"))
            .send_string("{}");
    }
}

/// One test, because the document is one per database: two running side by side
/// would delete each other's rows.
#[test]
#[ignore = "requires postgres"]
fn a_front_signs_people_in_and_owns_the_configuration() {
    spawn_mock();
    let _proc = start();
    let _emptied = Emptied;

    // Signing in.
    let url = format!("http://127.0.0.1:{ADMIN_PORT}/admin/config");
    assert_eq!(send(ureq::get(&url), None).0, 401);
    let (status, config) = admin("GET", "/admin/config", "viewer", None);
    assert_eq!((status, &config["you"]), (200, &json!("front-ann")));
    assert!(
        !config.to_string().contains(SECRET),
        "the secret must not be readable"
    );
    let caller = json!({"exp": now() + 60, "principal": "front-ann"}).to_string();
    let forged = [
        assert_caller("ffffffffffffffffffffffffffffffff", &caller),
        // Good for a model, not for this.
        assert_caller(SECRET, &caller),
    ];
    for value in forged {
        assert_eq!(send(ureq::get(&url).set(ADMIN_HEADER, &value), None).0, 401);
    }

    // The document.
    let tag = format!("ta{}", now());
    let (provider, model, kids, adults) = (
        format!("{tag}-provider"),
        format!("{tag}-small"),
        format!("{tag}-kids"),
        format!("{tag}-adults"),
    );
    let big = format!("{tag}-big");
    let doc = json!({
        "providers": [{
            "name": provider,
            "api_base": format!("http://127.0.0.1:{MOCK_PORT}/v1"),
            "upstream_api_key": "sk-not-shown-again"
        }],
        "models": [
            {"name": model, "targets": [{"provider": provider, "model": "m1",
                                         "input_price_per_mtok": 1_000_000}]},
            {"name": big, "targets": [{"provider": provider, "model": "m2"},
                                      {"provider": provider, "model": "m1",
                                       "input_price_per_mtok": 1_000_000}]}
        ],
        "callers": [
            {"name": kids, "models": [model], "requests_per_min": 100,
             "budget": {"window": "daily", "tokens_total": 100000}},
            {"name": adults, "models": ["*"]}
        ]
    });
    assert_eq!(
        admin("PUT", "/admin/settings", "viewer", Some(&doc)).0,
        403,
        "a viewer changes nothing"
    );
    let (status, applied) = admin("PUT", "/admin/settings", "operator", Some(&doc));
    assert_eq!(status, 200, "{applied}");
    let (_, stored) = admin("GET", "/admin/settings", "viewer", None);
    assert_eq!(stored["digest"], applied["digest"]);
    assert!(stored["digest"].as_str().is_some_and(|d| d.len() == 64));

    // Served by it, each within its own grants.
    let deadline = Instant::now() + Duration::from_secs(20);
    while chat(&kids, &model) != 200 {
        assert!(Instant::now() < deadline, "the model never came up");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(chat(&kids, &big), 403);
    assert_eq!(chat(&adults, &big), 200);

    let id_of = |name: &str| {
        let (_, all) = admin("GET", "/admin/principals", "viewer", None);
        all.as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == name)
            .map(|p| p["id"].clone())
    };
    let kids_id = id_of(&kids).expect("kids exists");

    // A document that cannot be applied changes nothing.
    let mut wrong = doc.clone();
    wrong["callers"][0]["models"] = json!(["no-such-model"]);
    wrong["callers"].as_array_mut().unwrap().truncate(1);
    assert_eq!(
        admin("PUT", "/admin/settings", "operator", Some(&wrong)).0,
        400
    );
    assert!(id_of(&adults).is_some());

    // Something made by hand is neither taken over nor deleted.
    let hand = format!("{tag}-hand");
    let (status, made) = admin(
        "POST",
        "/admin/principals",
        "operator",
        Some(&json!({"name": hand, "kind": "service_account"})),
    );
    assert_eq!(status, 201, "{made}");
    let mut clash = doc.clone();
    clash["callers"][1]["name"] = json!(hand);
    assert_eq!(
        admin("PUT", "/admin/settings", "operator", Some(&clash)).0,
        409
    );

    // A smaller one: what is left keeps its id, and so its usage and budget.
    let mut smaller = doc.clone();
    smaller["callers"].as_array_mut().unwrap().truncate(1);
    smaller["models"].as_array_mut().unwrap().truncate(1);
    // Without a price, the stored one stays: it may be from the price sync.
    smaller["models"][0]["targets"][0]
        .as_object_mut()
        .unwrap()
        .remove("input_price_per_mtok");
    let (status, _) = admin("PUT", "/admin/settings", "operator", Some(&smaller));
    assert_eq!(status, 200);
    let (_, backing) = admin("GET", "/admin/provider-models", "viewer", None);
    let backing = backing.to_string();
    assert!(
        backing.contains("\"input_price_per_mtok\":1000000"),
        "{backing}"
    );
    assert_eq!(id_of(&kids), Some(kids_id));
    assert_eq!(id_of(&adults), None);
    let hand_id = id_of(&hand).expect("made by hand, so still there");
    let (_, models) = admin("GET", "/admin/frontend-models", "viewer", None);
    assert!(models.to_string().contains(&model) && !models.to_string().contains(&big));

    // Rules, shared out requests, tool servers and classes.
    let (tools, class) = (format!("{tag}-tools"), format!("{tag}-letters"));
    let mut full = doc.clone();
    full["tool_servers"] = json!([{
        "name": tools, "url": format!("http://127.0.0.1:{MOCK_PORT}/mcp"),
        "upstream_api_key": "tool-secret"
    }]);
    let strict = format!("{tag}-strict");
    full["tool_servers"].as_array_mut().unwrap().push(json!({
        "name": strict, "url": format!("http://127.0.0.1:{MOCK_PORT}/strict")
    }));
    full["classes"] = json!([{"name": class, "examples": ["write a letter"]}]);
    full["callers"][1]["tool_servers"] = json!([tools, strict]);
    let target = |m: &str| json!({"provider": provider, "model": m});
    full["models"][0]["targets"][0] = target("m1");
    full["models"][1]["targets"] = json!([target("m2"), target("m1")]);
    full["models"][1]["balance"] = json!("weighted");
    full["models"][0]["rules"] = json!([
        {"callers": [kids], "when": {"headers": {"x-test": "no"}},
         "deny": {"status": 451, "message": "Not for kids"}},
        {"when": {"headers": {"x-test": "no"}}, "targets": [target("m2")], "tag": "other"},
        {"when": {"class": class}, "targets": [target("m2")]}
    ]);
    let (status, applied) = admin("PUT", "/admin/settings", "operator", Some(&full));
    assert_eq!(status, 200, "{applied}");
    // This gateway was started without a model for it.
    assert_eq!(applied["warnings"].as_array().map(Vec::len), Some(1));

    let no = Some(("x-test", "no"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while ask(&kids, &model, no).0 != 451 {
        assert!(Instant::now() < deadline, "the rule never came into force");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(ask(&kids, &model, None), (200, json!("m1")));
    assert_eq!(ask(&adults, &model, no), (200, json!("m2")));
    // Different conversations, because each one stays with its target.
    let answered: std::collections::BTreeSet<String> = (0..60)
        .map(|n| {
            let hi = json!([{"role": "user", "content": format!("conversation {n}")}]);
            let body = json!({"model": big, "messages": hi});
            let (_, answer) = gateway(&adults, "/v1/chat/completions", None, &body);
            answer["choices"][0]["message"]["content"].to_string()
        })
        .collect();
    assert_eq!(answered.len(), 2, "both share the requests: {answered:?}");

    let call = json!({"name": format!("{tools}__look"), "arguments": {}});
    let (status, said) = gateway(&adults, "/v1/mcp/tools/call", None, &call);
    assert_eq!(status, 200, "{said}");
    assert!(said.to_string().contains("looked"), "{said}");
    assert_eq!(gateway(&kids, "/v1/mcp/tools/call", None, &call).0, 404);

    // One that wants a session first, and a client that speaks the protocol.
    let rpc = |who: &str, method: &str, params: Value| {
        let ask = json!({"jsonrpc": "2.0", "id": "a", "method": method, "params": params});
        let (status, said) = gateway(who, "/v1/mcp", None, &ask);
        assert_eq!((status, &said["id"]), (200, &json!("a")), "{said}");
        said
    };
    let hello = rpc(
        &adults,
        "initialize",
        json!({"protocolVersion": "2025-03-26"}),
    );
    assert_eq!(hello["result"]["protocolVersion"], "2025-03-26");
    let ready = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    assert_eq!(gateway(&adults, "/v1/mcp", None, &ready).0, 202);
    let listed = rpc(&adults, "tools/list", json!({}));
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(names, [format!("{strict}__look"), format!("{tools}__look")]);
    let said = rpc(
        &adults,
        "tools/call",
        json!({"name": format!("{strict}__look")}),
    );
    assert_eq!(said["result"]["content"][0]["text"], "looked", "{said}");
    assert_eq!(
        rpc(&kids, "tools/list", json!({}))["result"]["tools"],
        json!([])
    );
    let said = rpc(
        &kids,
        "tools/call",
        json!({"name": format!("{tools}__look")}),
    );
    assert_eq!(said["error"]["code"], -32602);
    assert_eq!(
        rpc(&kids, "prompts/list", json!({}))["error"]["code"],
        -32601
    );

    // Again, because these are made anew each time.
    let (status, again) = admin("PUT", "/admin/settings", "operator", Some(&full));
    assert_eq!((status, &again["digest"]), (200, &applied["digest"]));

    // Each of these would be stored and then not do what it says.
    let refused = [
        ("/models/0/rules/0/when", json!({"min_promt_tokens": 5})),
        ("/models/0/rules/0/when", json!({"roles": ["admin"]})),
        ("/models/0/rules/0/callers", json!(["nobody"])),
        ("/models/0/rules/2/when", json!({"class": "nothing"})),
        ("/models/0/rules/1/targets", json!([])),
        ("/models/0/rules/0/deny", json!({"status": 200})),
        ("/models/1/balance", json!("no-such-policy")),
        ("/callers/1/tool_servers", json!(["nothing"])),
        ("/classes/0/examples", json!([])),
        ("/tool_servers/0/url", json!("file:///etc/passwd")),
    ];
    for (at, value) in refused {
        let mut wrong = full.clone();
        *wrong.pointer_mut(at).expect(at) = value;
        let (status, why) = admin("PUT", "/admin/settings", "operator", Some(&wrong));
        assert_eq!(status, 400, "{at}: {why}");
    }

    // Without them, they are gone.
    let (status, _) = admin("PUT", "/admin/settings", "operator", Some(&smaller));
    assert_eq!(status, 200);
    for path in ["mcp-servers", "prompt-classes", "model-pools"] {
        let (status, left) = admin("GET", &format!("/admin/{path}"), "viewer", None);
        assert_eq!(status, 200, "{path}");
        assert!(!left.to_string().contains(&tag), "{path}: {left}");
    }

    // Under the person's name, marked as somebody else's word for it.
    let (_, audit) = admin("GET", "/admin/audit", "viewer", None);
    assert!(audit.to_string().contains("front-ann (via trusted front)"));

    let path = format!("/admin/principals/{}", hand_id.as_str().unwrap());
    assert_eq!(admin("DELETE", &path, "operator", None).0, 204);
}
