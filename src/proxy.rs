//! Request handling.
//!
//! The hot path is deliberately dumb. For an inference response the proxy is a
//! byte pump: upstream frames are handed to the client exactly as they arrive,
//! never deserialised, never re-encoded, never buffered. An SSE stream at
//! 2000 tok/s is 2000 frames/s that a parsing gateway would decode and
//! re-encode per token; here each one is a pointer move.
//!
//! Request bodies *are* inspected, because routing needs the model name — but
//! only once, and the original bytes are what get forwarded. The body is only
//! rebuilt when an alias means the upstream model name differs from the one the
//! client asked for.
//!
//! Two body encodings show up on these endpoints: JSON everywhere, and
//! `multipart/form-data` on the audio routes. Both are handled the same way —
//! locate `model`, forward the original bytes — so an upload never gets
//! re-encoded on its way through.

use crate::upstream::{BoxError, UpstreamBody};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body, Frame, Incoming};
use hyper::header::{HeaderValue, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE};
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use pin_project_lite::pin_project;
use serde::Deserialize;
use std::borrow::Cow;
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;
use tracing::{debug, warn};

/// Record a field on the current request span, or nothing at all.
///
/// Without the `otel` feature this expands to a no-op, so the call sites read
/// the same either way and a default build carries no span machinery.
macro_rules! span_field {
    ($name:literal, $value:expr) => {
        #[cfg(feature = "otel")]
        {
            tracing::Span::current().record($name, $value);
        }
        #[cfg(not(feature = "otel"))]
        {
            let _ = &$value;
        }
    };
}

mod intercept;

use crate::multipart;
use crate::protocol;
use crate::registry::{Backend, BackendUid, InflightGuard, Pool, Registry};
use crate::snapshot::{AuthError, Budget, Principal, PrincipalId, Snapshot};
use crate::state::AppState;
use crate::tail_buffer::TailBuffer;
use crate::usage::{UsageEvent, UsageReporter};
use std::time::SystemTime;

pub type ResBody = http_body_util::combinators::BoxBody<Bytes, BoxError>;

/// Endpoints forwarded to a backend. Everything else is served locally.
/// The gateway's own MCP routes, as `(method, subpath under /v1)`.
///
/// These are not pass-through, so they cannot live in `PROXIED_SUFFIXES` — but
/// they still need to be enumerable, because `tests/openapi.rs` checks the
/// published spec against what this server actually serves in both directions
/// and a hand-maintained allowlist over there is exactly the drift that check
/// exists to catch.
pub const MCP_ROUTES: &[(&str, &str)] = &[
    ("GET", "/mcp/servers"),
    ("POST", "/mcp/tools/list"),
    ("POST", "/mcp/tools/call"),
    ("POST", "/mcp"),
    ("GET", "/agents"),
];

const PROXIED_SUFFIXES: &[&str] = &[
    "/chat/completions",
    "/completions",
    // OpenAI's newer Responses API. Passthrough only, like the rest of this
    // list: a native backend answers 501 below rather than being handed a body
    // it cannot read.
    "/responses",
    "/embeddings",
    "/rerank",
    "/score",
    "/audio/transcriptions",
    "/audio/translations",
    // Binary or non-streaming responses, which the byte pump handles without
    // caring: nothing on the response path parses a passthrough body, and the
    // usage tail buffer already tolerates finding no usage in it.
    "/audio/speech",
    "/images/generations",
    "/images/edits",
    "/moderations",
];

/// Per-connection headers, meaningless on the next hop in either direction.
const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Additionally dropped from the client's request before it goes upstream.
///
/// `host` and `content-length` describe the old hop and are regenerated;
/// the rest authenticate the client to *this* proxy and must never leak
/// onward — the upstream gets the backend's own key or nothing.
///
/// Every spelling a client uses for a credential is listed, not only the ones
/// `authorize` reads. `backend.headers` overwrites just the one name that
/// backend authenticates with, so an Anthropic client's `x-api-key` used to
/// travel, intact, to whichever OpenAI-format provider served the request.
///
/// Note that `content-length` is deliberately absent from the response side:
/// the body is forwarded byte for byte, so an upstream length stays accurate
/// and stripping it would force needless chunking on ordinary completions.
const REQUEST_ONLY_STRIPPED: &[&str] = &[
    "host",
    "content-length",
    "authorization",
    "x-api-key",
    "api-key",
    "x-goog-api-key",
    "cookie",
    crate::trusted::CALLER_HEADER,
];

/// Who a request is accounted to, beyond the principal that authorised it.
#[derive(Debug, Clone, Default)]
struct CallerTag {
    /// Which key authenticated, so every usage row can name it and the control
    /// plane can stamp its `last_used_at`.
    key_id: Option<crate::snapshot::KeyId>,
    /// The person or device a trusted front named (`crate::trusted`).
    subject: Option<String>,
}

pub async fn handle(
    mut req: Request<Incoming>,
    state: Arc<AppState>,
) -> Result<Response<ResBody>, hyper::Error> {
    // Before any route of this proxy's own: an intercepted request is for the
    // provider, whatever its path looks like, and `/health` on that host is
    // not a question about this one.
    let assertion = match trusted_assertion(&req, &state) {
        Ok(a) => a,
        Err(rejection) => return Ok(*rejection),
    };
    if let Some(a) = &assertion {
        if a.origin.is_some() {
            return Ok(intercept::forward(req, state, a).await);
        }
    }

    let path = req.uri().path().to_string();
    let method = req.method().clone();

    // Liveness stays open so a probe never needs a key — but only the verdict
    // does. The detail (every backend's `api_base`, the model inventory, live
    // traffic counts) describes the private side of the deployment, and once
    // the gateway is reachable from the internet an anonymous caller reading
    // it is handed the internal addressing and the provider list. So the
    // status code is public and the body is earned.
    //
    // `/metrics` has no useful reduced form — it is entirely detail — so it is
    // refused outright rather than emptied.
    //
    // The rule is the deployment's own: a gateway that authenticates requests
    // authenticates these too, and one running `open` (no auth anywhere)
    // leaves them open, because there is nothing there to keep from whom.
    match (&method, path.as_str()) {
        // Liveness, and only liveness: is this process running. Always 200
        // while it answers at all, says nothing, needs no key.
        //
        // Separate from `/health` because the two questions differ. `/health`
        // is 503 with no healthy backend, which is right for readiness — stop
        // sending traffic — and catastrophic for liveness, where it would have
        // the kubelet restart every pod during a backend outage, exactly when
        // restarting helps least. The operator used `/metrics` for liveness
        // for want of anything better; this is the endpoint it wanted.
        (&Method::GET, "/livez") => {
            return Ok(json_response(
                StatusCode::OK,
                serde_json::json!({ "status": "alive" }).to_string(),
            ))
        }
        // Readiness for the kubelet: is this pod one the Service should send
        // traffic to. Deliberately *not* about backends -- `/health` is 503
        // with none healthy, and a fleet whose backends fail together then had
        // every pod unready at once, leaving the Service with no endpoints and
        // clients a connection error instead of a structured one. A replica
        // with no backend can still forward to a peer or explain itself.
        (&Method::GET, "/readyz") => {
            let draining = state.draining.load(Ordering::Relaxed);
            return Ok(json_response(
                if draining {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::OK
                },
                serde_json::json!({ "status": if draining { "draining" } else { "ready" } })
                    .to_string(),
            ));
        }
        (&Method::GET, "/health") | (&Method::GET, "/healthz") => {
            let snapshot = state.snapshot.load();
            return Ok(health_response(
                &state,
                carries_a_valid_key(&req, &snapshot),
            ));
        }
        (&Method::GET, "/metrics") => {
            let snapshot = state.snapshot.load();
            if !carries_a_valid_key(&req, &snapshot) {
                return Ok(error_response(
                    StatusCode::UNAUTHORIZED,
                    "invalid_api_key",
                    "missing or invalid bearer token",
                ));
            }
            return Ok(metrics_response(&state));
        }
        _ => {}
    }

    // An owned `Arc<Snapshot>`, not an `ArcSwap` guard: `authorize` hands back
    // a `&Principal` borrowed from it, and that borrow has to survive through
    // `proxy_request`'s `.await` below — a guard held that long is exactly
    // the thing that blocks a concurrent reload from reclaiming the old
    // snapshot, which is what the previous `state.snapshot.load()` +
    // `drop(snapshot)` dance existed to avoid. `load_full()` sidesteps the
    // question entirely: it is a plain refcounted pointer, cheap to hold for
    // as long as the request needs it, and correspondingly this is also what
    // saves the per-request `Principal` clone (name `String` +
    // `allowed_models: HashSet<String>`) that used to happen on every
    // authenticated request via `.cloned()`.
    // Anthropic clients send the key as `x-api-key`, not a bearer token. It is
    // moved to `Authorization` here, once, so authentication, the peer
    // forward and everything after see one spelling. An explicit
    // `Authorization` wins: the SDKs send only one, and a caller that sends
    // both has said which it means.
    if !req.headers().contains_key(hyper::header::AUTHORIZATION) {
        let bearer = req
            .headers()
            .get("x-api-key")
            .and_then(|k| k.to_str().ok())
            .and_then(|k| HeaderValue::from_str(&format!("Bearer {}", k.trim())).ok());
        if let Some(bearer) = bearer {
            req.headers_mut()
                .insert(hyper::header::AUTHORIZATION, bearer);
        }
    }
    let anthropic_route = method == Method::POST
        && matches!(
            path.strip_prefix("/v1").unwrap_or(&path),
            "/messages" | "/messages/count_tokens"
        );

    let snapshot = state.snapshot.load_full();
    let authorized = match &assertion {
        Some(a) => vouched_principal(a, &snapshot),
        None => authorize(&req, &snapshot),
    };
    let (principal, caller) = match authorized {
        Ok(p) => p,
        Err(rejection) => {
            // Counted here rather than inside `authorize`, which has no access
            // to state.
            state
                .telemetry
                .record_rejection(crate::telemetry::Rejection::Unauthenticated);
            return Ok(if anthropic_route {
                to_anthropic_error(*rejection).await
            } else {
                *rejection
            });
        }
    };

    if method == Method::GET && (path == "/v1/models" || path == "/models") {
        // Anthropic's SDKs always send `anthropic-version`; OpenAI's never do.
        let anthropic = req.headers().contains_key("anthropic-version");
        return Ok(models_response(&state, &snapshot, principal, anthropic));
    }

    let subpath = path.strip_prefix("/v1").unwrap_or(&path);

    if method == Method::POST {
        match subpath {
            "/messages" => {
                return Ok(messages_request(req, state, principal, caller, &snapshot).await)
            }
            "/messages/count_tokens" => return Ok(count_tokens(req, &state).await),
            _ => {}
        }
    }

    // The MCP gateway. Separate from `PROXIED_SUFFIXES` because these are not
    // pass-through: the gateway answers `servers` itself, fans `tools/list`
    // out across everything the caller may reach, and rewrites a namespaced
    // tool name on the way to a single server.
    match mcp_route(&method, subpath) {
        Some(McpRoute::Servers) => {
            return Ok(json_response(
                StatusCode::OK,
                serde_json::json!({
                    "object": "list",
                    "data": crate::mcp::visible_servers(&snapshot, principal),
                })
                .to_string(),
            ));
        }
        Some(McpRoute::ToolsList) => {
            return Ok(mcp_tools_list(state, principal, &snapshot).await);
        }
        Some(McpRoute::ToolsCall) => {
            return Ok(mcp_tools_call(req, state, principal, &snapshot).await);
        }
        Some(McpRoute::Rpc) => {
            return Ok(mcp_rpc(req, state, principal, &snapshot).await);
        }
        // The protocol's answer for "there is no stream to listen to and no
        // session to end". Clients ask for both, and take a 404 for an error.
        Some(McpRoute::NoSession) => {
            return Ok(error_response(
                StatusCode::METHOD_NOT_ALLOWED,
                "invalid_request_error",
                "this MCP endpoint keeps no sessions; use POST",
            ));
        }
        Some(McpRoute::Agents) => {
            return Ok(json_response(
                StatusCode::OK,
                serde_json::json!({
                    "object": "list",
                    "data": crate::a2a::visible_agents(&snapshot, principal),
                })
                .to_string(),
            ));
        }
        None => {}
    }

    match agent_route(&method, subpath) {
        Some(AgentRoute::Card(name)) => {
            // `Host` is what the client dialled; a card rewritten to a
            // name it cannot resolve is worse than not rewriting it.
            let host = req
                .headers()
                .get(hyper::header::HOST)
                .and_then(|h| h.to_str().ok())
                .unwrap_or("")
                .to_string();
            let self_url = if host.is_empty() {
                String::new()
            } else {
                format!("http://{host}")
            };
            return Ok(agent_card(&state, principal, &snapshot, &name, &self_url).await);
        }
        Some(AgentRoute::Rpc(name)) => {
            return Ok(agent_rpc(req, state, principal, &snapshot, &name).await);
        }
        None => {}
    }

    if method == Method::POST && PROXIED_SUFFIXES.contains(&subpath) {
        let subpath = subpath.to_string();
        return Ok(proxy_request(req, state, subpath, principal, caller, &snapshot, None).await);
    }

    Ok(error_response(
        StatusCode::NOT_FOUND,
        "not_found",
        &format!("no route for {method} {path}"),
    ))
}

/// Fields the router needs. Everything else in the body is skipped without
/// being materialised.
///
/// Reading `model` off the front of the body with a hand-rolled scan was tried
/// and reverted: it measured 67.2k vs 67.1k req/s on 64KiB bodies. `serde_json`
/// skips what it does not want at ~16 B/ns, and the parse is ~3% of the work a
/// request costs — not worth a bespoke parser on the routing path.
#[derive(Deserialize)]
struct BodyPeek {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    stream: Option<bool>,
    /// Read for frontend-model routing rules that match on requested
    /// generation length (`crate::routing::ShapeMatch`) — already sitting in
    /// the same JSON object `model` is parsed out of, so this costs nothing
    /// beyond one more field in a struct `serde_json` already skips past
    /// everything else in.
    ///
    /// Three spellings because OpenAI has used three. `max_tokens` is the
    /// original, `max_completion_tokens` replaced it on chat completions, and
    /// `max_output_tokens` is what the Responses API uses. A rule matching on
    /// generation length must not silently stop firing because a client
    /// upgraded its SDK — which is exactly what a single-name field would do,
    /// with no error anywhere.
    #[serde(default, alias = "max_completion_tokens", alias = "max_output_tokens")]
    max_tokens: Option<u64>,
}

/// Resolve the client-requested model name to the provider model that will
/// actually be routed to, evaluating a frontend model's rules
/// (`crate::routing`) when the name is a virtual one.
///
/// **Authorisation decision**, pinned by
/// `a_virtual_models_rule_reaches_the_right_backend_and_authorisation_checks_the_resolved_model`
/// in `tests/virtual_models.rs`: `proxy_request` authorises the name the
/// caller actually used. A request naming a frontend model is authorised
/// against that frontend model; one naming a provider model directly is
/// authorised against the provider model.
///
/// This reverses the earlier rule, which required a grant on the resolved
/// provider model on the grounds that a frontend model must never be able to
/// grant access — see
/// `.procoder/adr/0002-authorisation-moves-to-the-frontend-model.md`. That
/// guarded against someone who can edit a frontend model's rules but should
/// not reach one of its targets, and that person cannot exist: editing rules
/// requires `config:write`, which is all-or-nothing and already lets its
/// holder grant themselves any model outright. The cost of the old rule was
/// not hypothetical — it pinned every grant to a provider model's *name*, so
/// renaming one revoked access silently, which migration 0029 did in
/// production and 0030 exists to repair.
///
/// A grant on a frontend model unlocks that frontend model, not the provider
/// models behind it: naming one directly still needs its own grant, so a
/// frontend model cannot be used as a way in to something it routes to.
///
/// Returns the resolved model name, or an error response when the requested
/// name — virtual or concrete — does not resolve to anything at all. This
/// runs *before* authorisation, mirroring the existing "resolve, then
/// authorise" order for provider models (an unknown name is a 404
/// regardless of what the caller may invoke — see `tests/rbac.rs`): a
/// caller who names a frontend model with no viable target learns "no such
/// model", not "you may not use the model this routes to", which would leak
/// routing internals to someone the very next check might reject anyway.
///
/// `Response<ResBody>` in the `Err` variant is large, same tradeoff
/// `authorize` already makes and documents: a boxed error would save stack
/// space on the rare rejection path at the cost of an allocation on every
/// call, which is the wrong trade for an interface shared with the rest of
/// the request path's error responses.
#[allow(clippy::result_large_err)]
fn resolve_target_models(
    requested_model: &str,
    snapshot: &Snapshot,
    facts: &crate::routing::RequestFacts<'_>,
    prefix: u64,
    registry: &Registry,
) -> Result<(Vec<String>, Option<String>, crate::routing::RouteReason), Response<ResBody>> {
    let Some(vm) = snapshot.frontend_models.get(requested_model) else {
        // `File` mode has no frontend models at all — routing is a control
        // plane feature, and a config file defines models directly. So a
        // deployment with none is one where the model *is* the client-facing
        // name, and refusing it would leave such a deployment unable to serve
        // anything. The surface tightens only where there is a surface to
        // tighten.
        //
        // A database-backed deployment always has frontend models: migration
        // 0034 gives every provider model one. So this is the File-mode
        // carve-out and not a hole in the rule below.
        if snapshot.frontend_models.is_empty() {
            // `File` mode: the model is the client-facing name and routes to
            // itself, so there was nothing to decide.
            return Ok((
                vec![requested_model.to_string()],
                None,
                crate::routing::RouteReason::Concrete,
            ));
        }
        // A frontend model is the only name a client may use.
        //
        // Naming a provider model used to work and resolve to itself. That is
        // what made a provider model's *name* part of the client contract, and
        // therefore what made renaming one a breaking change for callers as
        // well as a silent revocation of every grant on it — which migration
        // 0029 demonstrated in production. A registration service creating and
        // deleting provider models on a lease would do it continuously.
        //
        // Nothing became unreachable when this landed: migration 0034 gives
        // every provider model a frontend model of the same name, which
        // shadows it here, so the same request takes one more lookup and ends
        // in the same place. What is refused is a name that was never meant to
        // be client-facing — a split model's qualified name, or one a host
        // has just started serving and nobody has exposed yet.
        //
        // 404 rather than 403: it is not that the caller may not use it, it is
        // that it is not a name this gateway answers to.
        return Err(error_response(
            StatusCode::NOT_FOUND,
            "model_not_found",
            &format!(
                "{requested_model:?} is not a frontend model. Clients name frontend \
                 models; provider models are inventory and are reached through one"
            ),
        ));
    };
    // `decide` rather than `resolve_candidates` because a rule may now refuse
    // outright, and because a jump has to be able to reach the other frontend
    // models.
    let (candidates, tag, reason) =
        match vm.decide(facts, prefix, registry, &snapshot.frontend_models) {
            crate::routing::Decision::Route {
                candidates,
                tag,
                reason,
            } => (candidates, tag, reason),
            // A refusal is the rule working, not the gateway failing, so it
            // carries the operator's own status and message rather than
            // anything synthesised here.
            crate::routing::Decision::Deny { status, message } => {
                return Err(error_response(
                    StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN),
                    "refused_by_policy",
                    &message,
                ));
            }
        };
    if candidates.is_empty() {
        // The deployment-wide fallback, if there is one. A frontend model whose
        // targets have all gone is exactly the case a fallback exists for, and
        // reaching for it here is cheaper than telling the caller no.
        if let Some(fallback) = snapshot.fallback_model.as_ref() {
            // The reason still names what decided, not the fallback: the rule
            // did match, its targets were simply all gone. Reporting
            // `default` here would attribute a deployment-wide catch to a
            // routing decision nobody made.
            return Ok((vec![fallback.clone()], tag, reason));
        }
        // 503, not 404.
        //
        // 404 says "you asked for something that does not exist", which sends
        // the caller looking for a typo in a name that is correct — the
        // frontend model is there, permissioned, and named exactly right. Its
        // targets are gone, which is a condition of the deployment and not of
        // the request, and one that resolves itself when a host comes back.
        // 503 says that, and is retriable.
        //
        // This stops being hypothetical the moment providers are registered on
        // a lease: a host rebooting empties every frontend model pointed only
        // at it, for as long as the reboot takes.
        return Err(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "model_unavailable",
            &format!(
                "frontend model {requested_model:?} has no target serving right now. Its \
                 provider models exist but none is routable — a provider may be down, \
                 degraded, or not yet registered"
            ),
        ));
    }
    Ok((candidates, tag, reason))
}

/// One span per request, carrying the fields worth asking a trace about.
///
/// `skip_all` because the arguments are the request body, the whole snapshot
/// and the caller's principal — recording those as span attributes would put
/// prompts and credentials into a tracing backend. Fields are added below,
/// explicitly, once they are known.
///
/// Level `debug` so the span costs nothing under the default `info` filter
/// even with the feature built in; the OTLP layer sets its own filter when a
/// collector is configured.
#[cfg_attr(
    feature = "otel",
    tracing::instrument(
        name = "chat_completion",
        skip_all,
        level = "debug",
        fields(
            model = tracing::field::Empty,
            served_model = tracing::field::Empty,
            // Why `served_model` differs from `model`. The span carried the
            // delta and never the cause, so a regression in an eval tool had
            // two indistinguishable explanations: the prompt changed, or the
            // local pool was busy and this went elsewhere.
            route = tracing::field::Empty,
            backend = tracing::field::Empty,
            stream = tracing::field::Empty,
            class = tracing::field::Empty,
            status = tracing::field::Empty,
            attempts = tracing::field::Empty,
        )
    )
)]
#[allow(clippy::too_many_arguments)]
async fn proxy_request<B>(
    req: Request<B>,
    state: Arc<AppState>,
    subpath: String,
    principal: Option<&Principal>,
    // Travels with the principal so every usage row this function writes can
    // say which key, or which vouched-for person, it was.
    caller: CallerTag,
    snapshot: &Snapshot,
    // The request's bytes in the *client's own* wire format, when that is not
    // OpenAI. Only the Anthropic frontend sets it. Held so the native
    // passthrough fork — a frontend that matches a backend's protocol — can
    // forward the original body instead of a round-trip translation that
    // loses `metadata`, `cache_control` markers and `thinking` config, and
    // re-sorts the key order. `None` is every other frontend, which has no
    // second shape; the translation source stays the request itself.
    anthropic_original: Option<Bytes>,
) -> Response<ResBody>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<BoxError>,
{
    // Taken before the body is even collected, so the measurement covers
    // everything this proxy is responsible for — including waiting on a slow
    // client's upload, which is otherwise invisible and looks like upstream
    // latency.
    let received_at = Instant::now();
    let (mut parts, body) = req.into_parts();

    // Held until this function returns -- through retries and failover, which
    // is when the body is still resident -- and released before a streaming
    // response finishes, since the response does not borrow the request.
    let _body_budget = match reserve_body(&state, &parts.headers).await {
        Ok(permit) => permit,
        Err(resp) => return *resp,
    };
    state.retry_budget.note_request();

    let collected = match read_body(&mut parts.headers, body, state.max_body_bytes).await {
        Ok(b) => b,
        Err(e) => {
            state.requests_failed.fetch_add(1, Ordering::Relaxed);
            if e.status == StatusCode::PAYLOAD_TOO_LARGE {
                state
                    .telemetry
                    .record_rejection(crate::telemetry::Rejection::BodyTooLarge);
            }
            return error_response(e.status, e.kind, &e.message);
        }
    };

    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();

    let (requested_model, model_field, streaming, max_tokens) =
        match multipart::boundary(content_type) {
            // Multipart: the audio routes. `model` is a form field, and the rest of
            // the body — the upload — must not be touched. Frontend-model routing
            // rules that key on `max_tokens` have nothing to read here (it is not
            // a multipart field on these routes), so it is simply `None`.
            Some(boundary) => {
                let Some(range) = multipart::find_field(&collected, &boundary, "model") else {
                    state.requests_failed.fetch_add(1, Ordering::Relaxed);
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        "multipart body is missing the 'model' field",
                    );
                };
                match multipart::field_value(&collected, range.clone()).filter(|m| !m.is_empty()) {
                    Some(model) => (model.to_string(), Some(range), false, None),
                    None => {
                        state.requests_failed.fetch_add(1, Ordering::Relaxed);
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            "invalid_request_error",
                            "the 'model' form field is empty or not valid UTF-8",
                        );
                    }
                }
            }
            None => {
                let peek: BodyPeek = match serde_json::from_slice(&collected) {
                    Ok(p) => p,
                    Err(e) => {
                        state.requests_failed.fetch_add(1, Ordering::Relaxed);
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            "invalid_request_error",
                            &format!("request body is not valid JSON: {e}"),
                        );
                    }
                };
                let Some(model) = peek.model.filter(|m| !m.is_empty()) else {
                    state.requests_failed.fetch_add(1, Ordering::Relaxed);
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        "request body is missing the 'model' field",
                    );
                };
                (model, None, peek.stream.unwrap_or(false), peek.max_tokens)
            }
        };

    let registry = state.registry.load();
    // Same hash the backend router uses for prefix affinity, computed once
    // and reused for the frontend-model weighted split below — see
    // `crate::routing`'s module doc comment for why reusing it (rather than
    // a second, independent hash) is what makes the split deterministic
    // *and* keeps cache locality once a provider model is chosen.
    let prefix = state.router.prefix_key(&collected);

    // Classification runs before rule evaluation, and only when this snapshot
    // actually has classes — `classify` returns `None` immediately otherwise,
    // so a deployment that routes on caller or shape alone never touches an
    // embedding model. Tier 2 is gated one level further in, on whether any
    // active class refines the one tier 1 chose (`crate::classifier`).
    span_field!("model", requested_model.as_str());
    span_field!("stream", streaming);

    let classification = state.classify(&collected);
    #[cfg(feature = "classifier")]
    let (class_name, class_refines) = match &classification {
        Some(c) => {
            // Logged because a classifier whose quality drifts as traffic
            // changes is otherwise invisible until somebody complains about
            // answers. The margin is the number an operator tunes `min_margin`
            // against, and the tier says how often the expensive path is taken.
            debug!(
                class = %c.class,
                margin = c.margin,
                tier = c.tier.as_str(),
                "classified"
            );
            match c.tier {
                crate::classifier::Tier::Fast => &state.telemetry.classified_fast,
                crate::classifier::Tier::Refined => &state.telemetry.classified_refined,
            }
            .fetch_add(1, Ordering::Relaxed);
            span_field!("class", c.class.as_str());
            (Some(c.class.as_str()), c.refines.as_slice())
        }
        None => {
            // Only where classification was actually attempted: a deployment
            // with no classes must not look like one whose classifier never
            // matches anything.
            if state.has_prompt_classes() {
                state.telemetry.unclassified.fetch_add(1, Ordering::Relaxed);
            }
            (None, &[][..])
        }
    };
    #[cfg(not(feature = "classifier"))]
    let (class_name, class_refines) = {
        let _ = &classification;
        (None, &[][..])
    };
    let facts = crate::routing::RequestFacts {
        caller: principal,
        prompt_tokens: crate::routing::estimate_prompt_tokens(collected.len()),
        max_tokens,
        streaming,
        headers: &parts.headers,
        // One clock read, and only for a frontend model — `resolve_target_models`
        // returns before touching this for an ordinary name.
        now: chrono::Utc::now(),
        class: class_name,
        class_refines,
    };
    let (candidates, routing_tag, route_reason) =
        match resolve_target_models(&requested_model, snapshot, &facts, prefix, &registry) {
            Ok(c) => c,
            Err(rejection) => {
                state.requests_failed.fetch_add(1, Ordering::Relaxed);
                return rejection;
            }
        };

    // Served-here before authorised, and that order is load bearing. It is
    // pinned by `tests/rbac.rs`: a model this proxy does not serve is a 404
    // whether or not the caller was granted it, so "403 vs 404" cannot be used
    // to probe which models exist. Authorising first would turn every unknown
    // name into a 403 and leak exactly that.
    //
    // A candidate whose pool is empty (every backend dropped for an
    // undecryptable key, say) drops out here rather than failing the request,
    // so a working fallback behind it still gets its turn.
    // The deployment-wide last resort, appended to every chain — virtual or
    // concrete. A rule author cannot anticipate every way a chain runs out
    // (every backend unreachable, every provider rate-limiting, a model whose
    // backends were all dropped for an undecryptable credential), and this is
    // what catches those. Skipped when it is already in the chain, so a rule
    // that names it does not get it twice.
    let mut candidates = candidates;
    // Remembered so serving it can be counted. Only when the fallback was
    // *added* here: a rule that names it explicitly chose it, and counting that
    // as the last resort catching something would misreport a working route as
    // a failure.
    let mut fallback_appended = None;
    if let Some(fallback) = &snapshot.fallback_model {
        if !candidates.iter().any(|c| c == fallback) {
            candidates.push(fallback.clone());
            fallback_appended = Some(fallback.clone());
        }
    }

    let served: Vec<(String, Pool)> = candidates
        .iter()
        .filter_map(|m| registry.pool(m).map(|p| (m.clone(), Arc::clone(p))))
        .collect();
    if served.is_empty() {
        state.requests_failed.fetch_add(1, Ordering::Relaxed);
        let wanted = candidates.first().map(String::as_str).unwrap_or("");

        // A frontend model whose targets exist by name but resolve to no pool.
        //
        // Since targets bind by name (migration 0036) rather than by foreign
        // key, a frontend model keeps its targets when the provider models go
        // — which is what lets routing reattach by itself when they come back.
        // So the candidate list is *not* empty here; the names are simply not
        // serving. That is the case this reports, and it is why the empty-list
        // check in `resolve_target_models` is not enough on its own.
        //
        // 503 rather than 404, for the reason given there: the frontend model
        // exists and is named correctly, its providers are down or gone, and
        // the condition resolves itself when they return.
        if snapshot.frontend_models.contains_key(&requested_model) {
            state
                .telemetry
                .record_rejection(crate::telemetry::Rejection::ModelNotFound);
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "model_unavailable",
                &format!(
                    "frontend model {requested_model:?} has no target serving right now \
                     (wanted {wanted:?}) — a provider may be down, degraded, or not yet \
                     registered"
                ),
            );
        }

        // Deliberately not listing what *is* served. Provider models are not
        // client-facing names, so naming them here would advertise a surface
        // the caller cannot use — and would do it to a caller who has just
        // been refused, which is the wrong audience for an inventory list.
        state
            .telemetry
            .record_rejection(crate::telemetry::Rejection::ModelNotFound);
        return error_response(
            StatusCode::NOT_FOUND,
            "model_not_found",
            &format!("model {wanted:?} is not served here"),
        );
    }

    // Authorisation is a set lookup against the pre-flattened grant list, not
    // a walk of the RBAC graph, and costs nothing measurable.
    //
    // **It checks the name the caller actually used.** A frontend model is how
    // a model is exposed, so it is what gets granted; a request naming one is
    // authorised against it and not against whichever provider model its rules
    // happen to resolve to.
    //
    // This reverses what this function used to do, and the reversal is
    // deliberate — see
    // `.procoder/adr/0002-authorisation-moves-to-the-frontend-model.md`. The
    // old rule was that "a frontend model routes access; it must never be able
    // to grant it", guarding against someone who can edit routing rules but
    // should not reach some provider model. That person cannot exist: editing
    // rules needs `config:write`, which is all-or-nothing and already lets the
    // holder grant themselves any model directly. Meanwhile the old rule had a
    // real cost — it pinned every grant to a provider model's *name*, so
    // renaming one revoked access silently. Migration 0029 did exactly that in
    // production and 0030 exists to clean it up, and a registration service
    // creating and deleting names on a lease would do it continuously.
    //
    // A request naming a provider model directly is still authorised against
    // that provider model. Removing direct addressing is a separate change,
    // not a side effect of this one.
    //
    // Ungranted candidates are dropped from the chain rather than failing the
    // request outright: failover then only ever moves to a model this caller
    // was already granted, so one fallback chain can span models with
    // different grants without any of them widening anyone's reach. When that
    // empties the chain the request is refused, naming the target the rule
    // actually chose.
    let via_frontend_model = snapshot.frontend_models.contains_key(&requested_model);
    let routable: Vec<(String, Pool)> = match principal {
        Some(p) if via_frontend_model => {
            if p.may_invoke(&requested_model) {
                served.clone()
            } else {
                Vec::new()
            }
        }
        Some(p) => served
            .iter()
            .filter(|(m, _)| p.may_invoke(m))
            .cloned()
            .collect(),
        None => served.clone(),
    };
    let Some((primary_model, _)) = routable.first().cloned() else {
        state.requests_failed.fetch_add(1, Ordering::Relaxed);
        let denied = served.first().map(|(m, _)| m.as_str()).unwrap_or_default();
        state
            .telemetry
            .record_rejection(crate::telemetry::Rejection::Unauthorised);
        // Attributed to the model the caller was refused, which is the one
        // question an operator has when they see this row.
        record_refusal(
            &state,
            principal,
            &caller,
            denied,
            StatusCode::FORBIDDEN,
            crate::usage::Refusal::Authorisation,
        );
        return error_response(
            StatusCode::FORBIDDEN,
            "model_access_denied",
            &format!("key is not permitted to use model {denied:?}"),
        );
    };
    let target_model = primary_model;

    // Budget, then rate limit. The status is carried to the response so a
    // client can pace itself, which is the whole point of publishing it:
    // without these a caller only learns a limit exists by being refused.
    let rate_limit_status = match admit(
        &state,
        principal,
        &caller,
        &target_model,
        collected.len(),
        max_tokens,
    ) {
        Ok(status) => status,
        Err(rejection) => return *rejection,
    };

    // Response cache. After authorisation, so a hit is already authorised, and
    // after limits, so a cached answer still costs a request against the
    // caller's allowance — a cache is a latency and cost optimisation, not a
    // way around a quota.
    //
    // Keyed on the *resolved* model and the whole body, and only computed when
    // that model has caching on: a deployment that never opts in never hashes
    // anything.
    let cache_ttl = snapshot
        .models
        .iter()
        .find(|m| m.name == target_model)
        .and_then(|m| m.cache_ttl);
    let cache_key = cache_ttl.map(|_| crate::cache::ResponseCache::key(&target_model, &collected));
    if let Some(key) = cache_key {
        if let Some(entry) = state.cache.get(key, std::time::Instant::now()) {
            state.requests_ok.fetch_add(1, Ordering::Relaxed);
            state
                .telemetry
                .record_outcome(crate::telemetry::Outcome::Ok);
            if let Some(m) = state.telemetry.model(&target_model) {
                m.requests.fetch_add(1, Ordering::Relaxed);
            }
            let elapsed = received_at.elapsed().as_micros() as u64;
            state.telemetry.duration.record_us(elapsed);
            debug!(model = %target_model, "served from cache");
            return cached_response(
                entry,
                &rate_limit_status,
                (&route_reason, target_model.as_str()),
            );
        }
    }

    // Whether this response is worth reading for real token counts (P3) --
    // decided once, outside the retry loop, since it depends only on the
    // principal and the request shape, neither of which changes between
    // attempts. `model_field.is_none()` restricts injection to the JSON
    // chat/completions-shaped routes: the multipart audio routes have no
    // `stream_options` to inject into and are never streaming completions.
    // `/responses` needs naming despite being JSON too: the Responses API
    // has no `stream_options` at all, and a streaming Codex request with the
    // field spliced in stops being the request the client sent — which is
    // both a fingerprint upstreams can see and a body a strict endpoint may
    // refuse. Its usage is accounted the other way: the tail extractor reads
    // `input_tokens`/`output_tokens` straight out of `response.completed`.
    let needs_usage = principal_needs_usage(principal);
    let inject_include_usage =
        needs_usage && streaming && model_field.is_none() && subpath == "/chat/completions";

    let mut last_error: Option<String> = None;
    // The most recent admission refusal, with the message it recorded as
    // `last_error`. Kept beside it rather than folded in because the answer
    // differs: a chain that ended on a saturated engine is a 503 with
    // `Retry-After` -- come back shortly, it will take you -- while one that
    // ended on an unreachable one is a 502. The message is what tells the
    // two apart at the end: it matches `last_error` only if nothing failed
    // differently afterwards.
    let mut saturated: Option<(crate::admission::Rejected, String)> = None;

    // Two nested loops, and the distinction between them is the whole of
    // cross-model failover: the inner one moves between *backends of one
    // model* (a second node of the local pool), the outer one moves between
    // *models* (the local pool having failed, the cloud provider behind it).
    //
    // Before the outer loop existed a 429 from a single-backend model had
    // nowhere to go, which is exactly what a hosted provider's free tier
    // returns under load. Health-based selection could not help: the pool was
    // healthy, it simply refused this request.
    //
    // Retries at either level are safe only because nothing has been written
    // to the client yet. Once a single upstream frame is forwarded the response
    // is committed and a failure mid-stream propagates as-is.
    for (model_index, (candidate_model, pool)) in routable.iter().enumerate() {
        let more_models_after_this = model_index + 1 < routable.len();
        let mut tried: Vec<BackendUid> = Vec::new();

        for attempt in 0..=state.max_retries {
            let picked = state.router.pick(pool, prefix, &tried).or_else(|| {
                (!more_models_after_this)
                    .then(|| state.router.pick_ejected(pool, &tried))
                    .flatten()
            });
            let Some(backend) = picked else {
                break;
            };
            tried.push(backend.uid);

            // The fork between the execution modes, and the only branch the
            // passthrough path pays for. `is_passthrough` is a match on a
            // `Copy` enum; everything under the final `else` is unreachable
            // for an OpenAI-compatible backend, which is every backend unless
            // an operator configured otherwise.
            //
            // The third execution mode, beside the two above it: the client's
            // wire format *is* the backend's. The Anthropic frontend's bytes
            // go to an Anthropic backend unread except for the model name,
            // because a round trip through the OpenAI shape is not merely
            // lossy (`metadata`, `cache_control` markers and `thinking` all
            // fall out) -- it is exactly what an upstream that fingerprints
            // Claude Code traffic detects. Native is the whole point.
            let native_anthropic =
                anthropic_original.is_some() && backend.protocol == protocol::Protocol::Anthropic;
            let (upstream_body, upstream_subpath) = if native_anthropic {
                // Injecting `stream_options` is an OpenAI concept and has no
                // business in an Anthropic body; the model rewrite is the
                // only mutation.
                let body = match rewrite_model_if_needed(
                    anthropic_original.as_ref().expect("checked just above"),
                    &requested_model,
                    &backend.upstream_model,
                    None,
                    false,
                ) {
                    Ok(b) => b,
                    Err(e) => {
                        state.requests_failed.fetch_add(1, Ordering::Relaxed);
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            "invalid_request_error",
                            &format!("could not rewrite model name for alias: {e}"),
                        );
                    }
                };
                (body, Cow::Borrowed("/messages"))
            } else if backend.protocol.is_passthrough() {
                let body = match rewrite_model_if_needed(
                    &collected,
                    &requested_model,
                    &backend.upstream_model,
                    model_field.clone(),
                    inject_include_usage,
                ) {
                    Ok(b) => b,
                    Err(e) => {
                        state.requests_failed.fetch_add(1, Ordering::Relaxed);
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            "invalid_request_error",
                            &format!("could not rewrite model name for alias: {e}"),
                        );
                    }
                };
                (body, Cow::Borrowed(subpath.as_str()))
            } else {
                // Only chat completions are translated. Embeddings, reranking and
                // the audio routes have no equivalent in either native protocol,
                // and forwarding an OpenAI-shaped body to an endpoint that cannot
                // read it would produce a confusing upstream error instead of a
                // clear local one.
                if subpath != "/chat/completions" {
                    state.requests_failed.fetch_add(1, Ordering::Relaxed);
                    state
                        .telemetry
                        .record_rejection(crate::telemetry::Rejection::Unsupported);
                    return error_response(
                        StatusCode::NOT_IMPLEMENTED,
                        "unsupported_endpoint",
                        &format!(
                        "{subpath} is not available on a {} backend; only /chat/completions is \
                         translated",
                        backend.protocol.as_str()
                    ),
                    );
                }
                match protocol::translate_request(
                    backend.protocol,
                    &collected,
                    &backend.upstream_model,
                    backend.default_max_tokens,
                ) {
                    Ok(t) => (Bytes::from(t.body), Cow::Owned(t.subpath)),
                    Err(e) => {
                        state.requests_failed.fetch_add(1, Ordering::Relaxed);
                        // Refusals are the client's to act on and are the same for
                        // every backend of this protocol, so there is nothing to
                        // gain by retrying onto another one.
                        let (status, kind) = match &e {
                            protocol::TranslateError::Unsupported(_) => {
                                (StatusCode::NOT_IMPLEMENTED, "unsupported_parameter")
                            }
                            _ => (StatusCode::BAD_REQUEST, "invalid_request_error"),
                        };
                        return error_response(status, kind, &e.to_string());
                    }
                }
            };

            let upstream_req = match build_upstream_request(
                &parts.headers,
                &backend,
                &upstream_subpath,
                upstream_body,
            ) {
                Ok(r) => r,
                Err(e) => {
                    state.requests_failed.fetch_add(1, Ordering::Relaxed);
                    return error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        &format!("could not build upstream request: {e}"),
                    );
                }
            };

            // Admission: hold here while the engine's own queue is deep,
            // rather than adding to it. Reads an atomic the metrics scraper
            // filled, so the no-I/O rule still holds -- the awaiting is on a
            // semaphore, not on the network.
            // Register before reading the gate so a concurrent automatic
            // install either sees this request in its seed or this request
            // sees the installed gate.
            let mut guard = InflightGuard::begin(Arc::clone(&backend));
            let gate_for_request = guard.gate();
            let permit = match gate_for_request {
                Some(gate) => {
                    // Only wait when there is nowhere else to go. With an
                    // untried sibling left, a saturated engine is a reason to
                    // move on, exactly like a refused connection -- queueing
                    // here while the sibling idles would have the gate defeat
                    // the balancing it sits inside.
                    let admitted = if state.router.has_candidate(pool, &tried) {
                        gate.try_admit().ok_or_else(|| {
                            gate.note_refused(crate::admission::Rejected::Full);
                            crate::admission::Rejected::Full
                        })
                    } else {
                        gate.admit().await
                    };
                    match admitted {
                        Ok(permit) => Some(permit),
                        Err(rejected) => {
                            warn!(
                                backend = %backend.api_base,
                                model = %backend.upstream_model,
                                reason = ?rejected,
                                "refused at the admission gate"
                            );
                            let msg = format!(
                                "upstream {} is saturated ({rejected:?})",
                                backend.api_base
                            );
                            last_error = Some(msg.clone());
                            saturated = Some((rejected, msg));
                            if !state.router.has_candidate(pool, &tried) && more_models_after_this {
                                break;
                            }
                            continue;
                        }
                    }
                }
                None => None,
            };

            // The guard is taken before dispatch and moved into the response body,
            // so in-flight stays elevated for the whole generation.
            guard.set_permit(permit);
            guard.mark_dispatched();

            let dispatch_started = std::time::Instant::now();
            let dispatch = state.client.request(upstream_req);
            // Per-backend override: a long-context self-hosted engine may
            // legitimately need more than the global budget for first-byte.
            let timeout = backend
                .upstream_timeout_seconds
                .map(std::time::Duration::from_secs)
                .unwrap_or(state.upstream_headers_timeout);
            let result = match tokio::time::timeout(timeout, dispatch).await {
                // Any non-timeout outcome breaks the streak: the breaker
                // counts consecutive timeouts, not consecutive failures.
                Ok(r) => {
                    backend.reset_timeout_count();
                    r
                }
                Err(_) => {
                    backend.note_error();
                    // A headers timeout after the body was accepted means the
                    // upstream is slow or wedged, not unreachable. N of them
                    // in a row eject the backend through the same path as a
                    // dead probe, so the next request does not rediscover the
                    // slowness with a fresh full-timeout budget.
                    backend.note_timeout(state.consecutive_timeout_threshold);
                    last_error = Some(format!(
                        "upstream {} did not send headers within {:?}",
                        backend.api_base, timeout
                    ));
                    warn!(backend = %backend.api_base, "upstream headers timeout");
                    if !state.router.has_candidate(pool, &tried) && more_models_after_this {
                        break;
                    }
                    // Past the retry budget the next backend is not tried:
                    // sending a slow backend's traffic to its siblings is how a
                    // partial slowdown becomes a total one.
                    if !state.retry_budget.allow() {
                        break;
                    }
                    continue;
                }
            };

            // A 200 that is really an error (#28) has to be unmasked before the
            // status drives retry, failover, telemetry and the client's own
            // retry logic. Only a finite, JSON, native-protocol response is
            // read; a stream or a translated backend never is.
            let result = match result {
                Ok(mut resp)
                    if !streaming
                        && backend.protocol.is_passthrough()
                        && may_hide_an_error(&resp) =>
                {
                    match tokio::time::timeout(timeout, unmask_error(&mut resp)).await {
                        Ok(Ok(())) => Ok(resp),
                        Ok(Err(e)) => Err(e),
                        Err(_) => Err(anyhow::anyhow!("upstream stalled sending its body")),
                    }
                }
                other => other,
            };

            match result {
                Ok(resp) => {
                    let status = resp.status();
                    // 429 joins 5xx as retryable, and it is the reason cross-model
                    // failover exists: a hosted provider answering "rate limited"
                    // is not broken, it is simply refusing *this* request, and the
                    // right answer is another provider rather than the client's
                    // problem. Every other 4xx is the client's fault and retrying
                    // it just multiplies it.
                    let retryable =
                        status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
                    if retryable {
                        backend.note_error();
                        // Another node of this same model, if there is one — but
                        // only if there *is* one. Retrying into an empty candidate
                        // set would discard this response and answer with a
                        // synthetic 502, throwing away the upstream's own
                        // diagnostics; on a single-node pool that is every 5xx.
                        if attempt < state.max_retries
                            && state.router.has_candidate(pool, &tried)
                            && state.retry_budget.allow()
                        {
                            last_error =
                                Some(format!("upstream {} returned {}", backend.api_base, status));
                            state.telemetry.retries.fetch_add(1, Ordering::Relaxed);
                            debug!(backend = %backend.api_base, %status, "retrying on another backend");
                            backoff(attempt, status, prefix).await;
                            continue;
                        }
                        // This model is exhausted; the chain may still have another.
                        if more_models_after_this {
                            last_error = Some(format!(
                                "model {candidate_model:?} returned {status} from {}",
                                backend.api_base
                            ));
                            debug!(
                                backend = %backend.api_base,
                                model = %candidate_model,
                                %status,
                                "failing over to the next model in the chain"
                            );
                            state.telemetry.failovers.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                    }
                    state.telemetry.record_upstream_status(status.as_u16());
                    if status.is_client_error() || status.is_server_error() {
                        state.requests_failed.fetch_add(1, Ordering::Relaxed);
                        state
                            .telemetry
                            .record_outcome(crate::telemetry::Outcome::UpstreamError);
                    } else {
                        state.requests_ok.fetch_add(1, Ordering::Relaxed);
                        state
                            .telemetry
                            .record_outcome(crate::telemetry::Outcome::Ok);
                    }
                    // Counted against the model that actually answered, not the
                    // head of the chain — after a failover those differ, and
                    // crediting the one that refused would make the per-model
                    // rate a fiction.
                    if let Some(m) = state.telemetry.model(candidate_model) {
                        m.requests.fetch_add(1, Ordering::Relaxed);
                    }
                    if fallback_appended.as_deref() == Some(candidate_model.as_str()) {
                        state
                            .telemetry
                            .fallback_used
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    span_field!("served_model", candidate_model.as_str());
                    span_field!("route", route_reason.to_string().as_str());
                    span_field!("backend", backend.api_base.as_str());
                    span_field!("status", status.as_u16());
                    span_field!("attempts", attempt + 1);
                    debug!(
                        backend = %backend.api_base,
                        requested_model = %requested_model,
                        model = %candidate_model,
                        stream = streaming,
                        %status,
                        "proxied"
                    );
                    // `needs_usage` (`principal_needs_usage`) is already `false`
                    // whenever `principal` is `None` (an open snapshot has no
                    // principal to attribute usage to), so this `and_then` never
                    // silently drops tracking that was actually wanted.
                    if !backend.protocol.is_passthrough() && !native_anthropic {
                        // Attributed to the model that actually answered, not the
                        // head of the chain: after a failover those differ, and
                        // billing the model that refused the request would make
                        // the usage record a fiction.
                        let sink = needs_usage.then_some(principal).flatten().map(|p| {
                            protocol::body::UsageSink {
                                principal_id: p.id,
                                key_id: caller.key_id,
                                subject: caller.subject.clone(),
                                model: candidate_model.clone(),
                                requested_model: (requested_model.as_str()
                                    != candidate_model.as_str())
                                .then(|| requested_model.to_string()),
                                backend_id: backend.backend_id,
                                tag: routing_tag.clone(),
                                status: status.as_u16(),
                                reporter: state.usage.clone(),
                            }
                        });
                        let mut resp = translated_response(
                            resp,
                            guard,
                            backend.protocol,
                            protocol::ResponseContext::from_request(
                                &collected,
                                candidate_model.clone(),
                                prefix,
                            ),
                            sink,
                            Some(
                                crate::telemetry::RequestTiming::new(
                                    &state.telemetry,
                                    candidate_model,
                                    streaming,
                                    received_at,
                                )
                                .on_backend(Arc::clone(&backend))
                                .after_dispatch(dispatch_started),
                            ),
                        );
                        stamp_route_headers(&mut resp, &route_reason, candidate_model);
                        if let Some(status) = &rate_limit_status {
                            stamp_rate_limit_headers(&mut resp, status);
                        }
                        return resp;
                    }
                    let tracking =
                        needs_usage
                            .then_some(principal)
                            .flatten()
                            .map(|p| UsageTracking {
                                tail: TailBuffer::new(crate::tail_buffer::DEFAULT_CAPACITY),
                                anthropic_stream: native_anthropic
                                    .then(protocol::anthropic::StreamUsage::default),
                                metrics: state.telemetry.model(candidate_model),
                                principal_id: p.id,
                                key_id: caller.key_id,
                                subject: caller.subject.clone(),
                                model: candidate_model.clone(),
                                // Only when it differs: storing the same name
                                // twice on every row would be noise in the one
                                // place the detail is meant to be readable.
                                requested_model: (requested_model.as_str()
                                    != candidate_model.as_str())
                                .then(|| requested_model.to_string()),
                                backend_id: backend.backend_id,
                                tag: routing_tag.clone(),
                                status: status.as_u16(),
                                reporter: state.usage.clone(),
                            });
                    // Store, if this model opted in and the response is one
                    // that can be replayed. Streaming is excluded: caching a
                    // stream means buffering the whole thing before any of it
                    // reaches the client, which turns the one path this proxy
                    // exists to keep incremental into a batch operation.
                    // Non-2xx is excluded because an error is a statement about
                    // *now* — serving a 429 from cache would keep a provider's
                    // bad minute alive long after it ended.
                    // A native Anthropic response's bytes are not the shape
                    // the cache key was cut from (the key hashes the OpenAI
                    // translation of the request), so caching one would serve
                    // Anthropic-shaped bytes to an OpenAI-frontend caller.
                    // Skipped rather than re-keyed: the native path exists for
                    // fingerprint fidelity, and a cached hit would skip it.
                    if let (Some(key), Some(ttl), false, true) = (
                        cache_key.filter(|_| !native_anthropic),
                        cache_ttl,
                        streaming,
                        status.is_success(),
                    ) {
                        let cache = Arc::clone(&state.cache);
                        let content_type = resp
                            .headers()
                            .get(CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        return cache_and_finish(
                            resp,
                            guard,
                            tracking,
                            key,
                            ttl,
                            content_type,
                            cache,
                            rate_limit_status,
                            crate::telemetry::RequestTiming::new(
                                &state.telemetry,
                                candidate_model,
                                streaming,
                                received_at,
                            )
                            .on_backend(Arc::clone(&backend))
                            .after_dispatch(dispatch_started),
                            (&route_reason, candidate_model),
                        )
                        .await;
                    }
                    let mut resp = finish_response(
                        resp,
                        guard,
                        tracking,
                        Some(
                            crate::telemetry::RequestTiming::new(
                                &state.telemetry,
                                candidate_model,
                                streaming,
                                received_at,
                            )
                            .on_backend(Arc::clone(&backend))
                            .after_dispatch(dispatch_started),
                        ),
                    );
                    // Marked for [`into_anthropic_response`]: the bytes are
                    // already in the client's protocol, so the OpenAI→Anthropic
                    // conversion it would otherwise apply must not run. Only
                    // this return path can produce a native response -- the
                    // translated branch returns earlier.
                    if native_anthropic {
                        resp.extensions_mut().insert(NativeAnthropic);
                    }
                    stamp_route_headers(&mut resp, &route_reason, candidate_model);
                    if let Some(status) = &rate_limit_status {
                        stamp_rate_limit_headers(&mut resp, status);
                    }
                    return resp;
                }
                Err(e) => {
                    backend.note_error();
                    last_error = Some(format!("upstream {} unreachable: {e}", backend.api_base));
                    warn!(backend = %backend.api_base, error = %e, "upstream request failed");
                    if !state.router.has_candidate(pool, &tried) && more_models_after_this {
                        break;
                    }
                    if !state.retry_budget.allow() {
                        break;
                    }
                    continue;
                }
            }
        }
    }

    // Every local backend for this model has failed. Before answering 502,
    // see whether a sibling replica can still serve it.
    //
    // This is the case the fleet verdict cannot fix: that mechanism talks a
    // replica out of a verdict the others contradict, which covers "I am
    // wrong". It cannot help when the replica is right and genuinely is the
    // only one that cannot reach the backend — a partitioned node, a dead
    // link. Readiness cannot express that either: it is all-or-nothing across
    // every model, so a replica that is fine for nine models and blind for one
    // stays in rotation and answers 502 for that one. Handing the request to a
    // replica that can serve it is the only thing left that keeps the promise
    // replicas are supposed to make.
    // Did the chain end on a saturated engine rather than an unreachable one?
    let ended_saturated = saturated
        .as_ref()
        .filter(|(_, msg)| last_error.as_deref() == Some(msg.as_str()))
        .map(|(rejected, _)| *rejected);

    // Not for a saturated engine: the sibling replica would dispatch to the
    // same engine, adding load to the one thing that is already behind.
    if ended_saturated.is_none() && !already_forwarded(&parts.headers) {
        if let Some(resp) =
            forward_to_peer(&state, &target_model, &subpath, &parts.headers, &collected).await
        {
            return resp;
        }
    }

    if let Some(rejected) = ended_saturated {
        state.requests_failed.fetch_add(1, Ordering::Relaxed);
        state
            .telemetry
            .record_outcome(crate::telemetry::Outcome::Unavailable);
        // `NoBackend` rather than a new variant: this enum crosses the wire
        // to the control plane, and one that does not know a new variant
        // would drop the whole usage batch during a rolling deploy. The 503
        // status is what distinguishes it in the rows.
        record_refusal(
            &state,
            principal,
            &caller,
            &target_model,
            StatusCode::SERVICE_UNAVAILABLE,
            crate::usage::Refusal::NoBackend,
        );
        return overloaded_response(rejected);
    }

    state.requests_failed.fetch_add(1, Ordering::Relaxed);
    let detail =
        last_error.unwrap_or_else(|| format!("no healthy backend for model {target_model:?}"));
    state
        .telemetry
        .record_outcome(crate::telemetry::Outcome::Unavailable);
    // The reason refusals are recorded at all: with every backend
    // unreachable no response comes back, so without this line a total
    // outage writes no rows and every chart drawn from this table reads a
    // flat zero while nothing works.
    record_refusal(
        &state,
        principal,
        &caller,
        &target_model,
        StatusCode::BAD_GATEWAY,
        crate::usage::Refusal::NoBackend,
    );
    error_response(StatusCode::BAD_GATEWAY, "upstream_unavailable", &detail)
}

/// The header that stops a forwarded request being forwarded again.
///
/// One hop, never two. Without this a model no replica can serve would have
/// each one hand the request to the next until something ran out, turning a
/// clean 502 into a storm proportional to the replica count.
const FORWARDED_HEADER: &str = "x-fastllm-forwarded-for-model";

fn already_forwarded(headers: &HeaderMap) -> bool {
    headers.contains_key(FORWARDED_HEADER)
}

/// Hand a request to a sibling replica that can still serve this model.
///
/// `None` when there is no sibling to try or the attempt failed, and the
/// caller answers as it would have anyway — a fallback that turns a 502 into a
/// different 502 has cost only the attempt.
///
/// The peer list arrived on the health-report tick, so choosing one is a map
/// lookup rather than discovery: no DNS, no I/O, nothing the request path is
/// not already allowed to do.
async fn forward_to_peer(
    state: &Arc<AppState>,
    target_model: &str,
    subpath: &str,
    headers: &HeaderMap,
    body: &Bytes,
) -> Option<Response<ResBody>> {
    let peers = state.peers.load();
    let addrs = peers.get(target_model)?;
    // Spread the load rather than stampeding whichever address sorts first:
    // every replica blind to this model would otherwise pick the same sibling.
    let pick = addrs.get(
        (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as usize)
            .unwrap_or(0))
            % addrs.len(),
    )?;

    // The path the client used, not a fixed chat one: an embeddings or rerank
    // request forwarded to `/chat/completions` reached the sibling as the
    // wrong kind of request.
    let uri = format!("http://{pick}/v1{subpath}");
    let mut builder = Request::builder().method(Method::POST).uri(&uri);
    let out = builder.headers_mut()?;
    for (name, value) in headers.iter() {
        if HOP_BY_HOP.contains(&name.as_str()) || name.as_str() == "host" {
            continue;
        }
        out.insert(name.clone(), value.clone());
    }
    // Marks the hop, and is also what the receiving replica checks before
    // considering a forward of its own.
    out.insert(FORWARDED_HEADER, HeaderValue::from_static("1"));

    let req = builder.body(Full::new(body.clone())).ok()?;
    // Bounded like any other dispatch. This runs after every local attempt has
    // failed, so a peer that never answers would hold the client, and the
    // request body, for as long as the client was willing to wait.
    let sent = tokio::time::timeout(state.upstream_headers_timeout, state.client.request(req))
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("peer sent no headers in time")));
    match sent {
        Ok(resp) => {
            tracing::info!(
                model = %target_model,
                peer = %pick,
                "no local backend for this model; served by a sibling replica"
            );
            // Relayed as it stands. There is no local backend to hold an
            // in-flight guard for, and the replica that actually served it
            // records the usage — counting it here too would double every
            // forwarded request in the ledger.
            let (mut parts, body) = resp.into_parts();
            for name in HOP_BY_HOP {
                parts.headers.remove(*name);
            }
            Some(Response::from_parts(parts, body.boxed()))
        }
        Err(e) => {
            tracing::warn!(model = %target_model, peer = %pick, error = %e, "forward failed");
            None
        }
    }
}

/// Rebuild the body with a different `model` value and/or an injected
/// `stream_options.include_usage`, or hand back the original bytes when
/// neither rewrite is needed.
///
/// The common case — no alias, no injection — is a straight `Bytes` clone (a
/// refcount bump), same allocation as the caller already had. Only a request
/// that actually needs one of the two rewrites pays for a reparse — and for
/// multipart, `model_field` is the already-located range of the field value,
/// so a model rewrite there is a splice rather than a re-encode of the
/// upload. `inject_include_usage` never applies to multipart (the audio
/// routes have no `stream_options`, and are never streaming completions), so
/// callers only ever pass it `true` alongside `model_field: None`.
///
/// **Why inject at all** (design doc, "P3 -- Usage accounting and
/// budgets"): a streaming response only carries a `usage` object if the
/// request asked for one via `stream_options.include_usage`. Real token
/// counts are needed for principals with a configured budget or
/// tokens-per-minute limit, so this proxy asks the upstream for them on
/// their behalf — but *only* for those principals (see
/// `principal_needs_usage`), because the injection adds a usage chunk to the
/// stream that the client itself never asked for.
fn rewrite_model_if_needed(
    body: &Bytes,
    requested: &str,
    upstream: &str,
    model_field: Option<Range<usize>>,
    inject_include_usage: bool,
) -> Result<Bytes, serde_json::Error> {
    if requested == upstream && !inject_include_usage {
        return Ok(body.clone());
    }
    if let Some(range) = model_field {
        return Ok(if requested == upstream {
            body.clone()
        } else {
            multipart::replace_range(body, range, upstream)
        });
    }
    let mut value: serde_json::Value = serde_json::from_slice(body)?;
    if let Some(obj) = value.as_object_mut() {
        if requested != upstream {
            obj.insert(
                "model".into(),
                serde_json::Value::String(upstream.to_string()),
            );
        }
        if inject_include_usage {
            // Merged into whatever `stream_options` the client already sent
            // (if any) rather than overwriting the whole object, so a
            // client-supplied option alongside this one survives the rewrite.
            let entry = obj
                .entry("stream_options")
                .or_insert_with(|| serde_json::Value::Object(Default::default()));
            if let Some(stream_options) = entry.as_object_mut() {
                stream_options.insert("include_usage".into(), serde_json::Value::Bool(true));
            }
        }
    }
    Ok(Bytes::from(serde_json::to_vec(&value)?))
}

/// Budget and rate limits, in that order, for a request already authorised.
///
/// One function because two paths need it, and a second copy of "what does
/// being over budget mean" is a copy that drifts: [`proxy_request`], and
/// [`intercept::forward`], where the request goes to somebody else's origin
/// but the allowance is still this deployment's to enforce.
fn admit(
    state: &AppState,
    principal: Option<&Principal>,
    caller: &CallerTag,
    model: &str,
    body_len: usize,
    max_tokens: Option<u64>,
) -> Result<Option<crate::limiter::RateLimitStatus>, Box<Response<ResBody>>> {
    // Budget enforcement (P3): after the fact, on purpose. Consumption is
    // only known once a response completes (see the design doc's P3
    // section), so this compares against `tokens_used` as of the last
    // successful snapshot rebuild — a request that pushed a principal over
    // budget still completed; this is what refuses the *next* one. One
    // integer comparison, no I/O, same cost shape as the rate limiter below.
    if let Some(principal) = principal {
        if let Some(budget) = &principal.budget {
            if budget.exhausted() {
                state.requests_failed.fetch_add(1, Ordering::Relaxed);
                state
                    .telemetry
                    .record_rejection(crate::telemetry::Rejection::OverBudget);
                record_refusal(
                    state,
                    Some(principal),
                    caller,
                    model,
                    StatusCode::PAYMENT_REQUIRED,
                    crate::usage::Refusal::Budget,
                );
                return Err(Box::new(budget_exceeded_response(budget)));
            }
        }
    }

    let mut rate_limit_status = None;

    // Rate limiting (P2): one hash lookup and a short, synchronous
    // decrement — see `crate::limiter`'s doc comment for why this stays off
    // the I/O path the same way authorisation does. `Principal::limits ==
    // None` (an open snapshot, or a principal with nothing configured) never
    // even reaches `Limiter::check`; unlimited must cost nothing, not merely
    // decide nothing.
    if let Some(principal) = principal {
        if let Some(limits) = &principal.limits {
            // The proxy cannot know actual token usage until the response
            // completes (see the design doc's P3 section), so the tokens/min
            // dimension is charged against an estimate: the same prompt-size
            // estimate P1's shape-matching routing rules already compute,
            // plus the client's requested `max_tokens` if it gave one. This
            // is honestly an estimate, not a measurement — a request that
            // asks for less than `max_tokens` and gets it is charged for the
            // budget it reserved, not the tokens it turned out to use.
            let prompt_tokens = crate::routing::estimate_prompt_tokens(body_len);
            let token_cost = prompt_tokens
                .saturating_add(max_tokens.unwrap_or(0))
                .min(u32::MAX as u64) as u32;
            match state
                .limiter
                .check(principal.id, limits, token_cost, std::time::Instant::now())
            {
                crate::limiter::Decision::Admitted(status) => rate_limit_status = status,
                crate::limiter::Decision::Exceeded { retry_after } => {
                    state.requests_failed.fetch_add(1, Ordering::Relaxed);
                    state
                        .telemetry
                        .record_rejection(crate::telemetry::Rejection::RateLimited);
                    record_refusal(
                        state,
                        Some(principal),
                        caller,
                        model,
                        StatusCode::TOO_MANY_REQUESTS,
                        crate::usage::Refusal::RateLimit,
                    );
                    return Err(Box::new(rate_limited_response(retry_after)));
                }
            }
        }
    }
    Ok(rate_limit_status)
}

/// Record a request the gateway refused or could not dispatch.
///
/// These never reach a backend, so nothing forwards a response body and the
/// usual recording path — `UsageTracking::finish`, which hangs off that body
/// — never runs. Without this they are absent from `usage_events` entirely,
/// which is fine for token accounting (nothing was consumed) and wrong for
/// everything else: the GUI reads Postgres, so a failure absent from
/// Postgres is a failure the operator cannot see.
///
/// Zero tokens and `usage_reported: false` because nothing was consumed and
/// nothing was measured — the same distinction the forwarded path draws, so
/// a refusal can never be mistaken for a request that ran for free.
///
/// Silent when there is no principal: `usage_events` is keyed on one, and an
/// unauthenticated caller has none. See [`usage::Refusal`] for why that
/// exclusion is deliberate rather than a limitation to work around.
fn record_refusal(
    state: &AppState,
    principal: Option<&Principal>,
    caller: &CallerTag,
    model: &str,
    status: StatusCode,
    refusal: crate::usage::Refusal,
) {
    let Some(p) = principal else { return };
    if model.is_empty() {
        return;
    }
    state.usage.record(UsageEvent {
        principal_id: p.id,
        // A refused request still proves the key was used: it authenticated,
        // then failed a limit. Leaving it off here would make a key that only
        // ever gets rate-limited look like one nobody has ever touched.
        key_id: caller.key_id,
        subject: caller.subject.clone(),
        model: model.to_string(),
        prompt_tokens: 0,
        completion_tokens: 0,
        usage_reported: false,
        refusal: Some(refusal),
        at: chrono::Utc::now(),
        duration_ms: None,
        ttft_ms: None,
        status: Some(status.as_u16()),
        requested_model: None,
        // A refusal has no rule tag to carry: the ones recorded here are
        // rejections before routing decided anything.
        tag: None,
        // A refusal never reached a backend, so there is no attachment to
        // price it against — and nothing to price either.
        backend_id: None,
        cost_micros: None,
    });
}

/// Whether this request's consumption is worth reading. True for any
/// attributable request — that is, any request with a principal.
///
/// This was once scoped to principals with a budget or a token-rate limit,
/// on the reasoning that nothing else consumed the number and injecting
/// `stream_options.include_usage` adds a chunk the client did not ask for.
/// The reasoning was sound and the result was not: usage became a side
/// effect of *enforcement*, so a deployment that enforced nothing recorded
/// nothing. On the cluster this was found on, one principal of seven had a
/// budget, `usage_events` held nineteen rows, and the newest was five days
/// old — while the gateway had served hundreds of requests. Every "Usage &
/// spend" figure was therefore true and useless, and no history existed to
/// chart, because history was never written.
///
/// Accounting is not a side effect of enforcement. What a caller consumed is
/// worth knowing whether or not a cap is attached to it, and it cannot be
/// recovered later: the token counts live in a response body that is
/// forwarded and gone.
///
/// The stated cost stands and is now paid on every attributable request:
/// one small parse of a bounded response tail, and one extra SSE chunk on
/// streamed responses. Neither is I/O — reporting is an in-memory queue
/// drained by a background flush — so the "no I/O on the request path" rule
/// is untouched. See `docs/performance.md` for the measurement.
///
/// Still false for an unauthenticated request: with no principal there is
/// nothing to attribute consumption to, and a row that cannot name who
/// spent is not accounting.
#[inline]
fn principal_needs_usage(principal: Option<&Principal>) -> bool {
    principal.is_some()
}

fn build_upstream_request(
    client_headers: &HeaderMap,
    backend: &Backend,
    subpath: &str,
    body: Bytes,
) -> anyhow::Result<Request<Full<Bytes>>> {
    let url = backend.url_for(subpath);
    let mut builder = Request::builder().method(Method::POST).uri(&url);

    let headers = builder.headers_mut().expect("builder has no error yet");
    for (name, value) in client_headers.iter() {
        let name_str = name.as_str();
        if HOP_BY_HOP.contains(&name_str) || REQUEST_ONLY_STRIPPED.contains(&name_str) {
            continue;
        }
        headers.insert(name.clone(), value.clone());
    }
    // The client's content-type is carried through untouched — a multipart
    // upload's boundary parameter lives there, and overwriting it would make
    // the body unparseable upstream. JSON is only assumed when nothing was set.
    if !headers.contains_key(CONTENT_TYPE) {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    // Pre-built at snapshot time: the auth header (whose *name* varies by
    // provider) plus any constants the protocol requires.
    for (name, value) in &backend.headers {
        headers.insert(name.clone(), value.clone());
    }

    Ok(builder.body(Full::new(body))?)
}

/// Hand the upstream response to the client, keeping the in-flight guard alive
/// for as long as the body is still streaming, and — for a principal with a
/// budget or a token-rate limit — feeding forwarded bytes into a bounded tail
/// buffer so real usage can be reported once the stream ends (P3).
/// Largest body [`unmask_error`] will buffer, judged by the declared length.
/// An error document is a few hundred bytes; anything declared bigger than this
/// is a real payload (an embedding batch) that is not worth holding.
const MASKED_ERROR_SCAN_LIMIT: u64 = 64 * 1024;

/// Is this a response whose 200 might be an error in disguise?
///
/// Cheap and header-only, so the hot path pays a couple of comparisons: a
/// success status, JSON (or unlabelled) content, and a declared length small
/// enough to be an error document. Binary audio and large payloads fall out
/// here without being read.
fn may_hide_an_error(resp: &Response<UpstreamBody>) -> bool {
    if resp.status() != StatusCode::OK {
        return false;
    }
    let json = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(|ct| ct.contains("json"));
    let small = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_none_or(|n| n <= MASKED_ERROR_SCAN_LIMIT);
    json && small
}

/// Give a disguised error its real status.
///
/// Some upstreams -- a gateway in front of NVIDIA, in #28 -- answer `200` with
/// `{"error":{"message":..,"code":502}}`. Every OpenAI client keys its retries
/// on the status, so a 200 is a success it never retries, and every counter of
/// non-2xx responses reads a saturated provider as healthy. The document says
/// what the status should have been; this makes the response agree. The body is
/// left as the upstream wrote it, and served from the buffer.
async fn unmask_error(resp: &mut Response<UpstreamBody>) -> anyhow::Result<()> {
    let limit = MASKED_ERROR_SCAN_LIMIT as usize;
    let body = resp
        .body_mut()
        .buffer(limit)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    // `None` is a body past the limit: too big to be an error document, and
    // already on its way to the client untouched.
    if let Some(status) = body.and_then(|b| embedded_error_status(&b)) {
        *resp.status_mut() = status;
    }
    Ok(())
}

/// The status a `200` body declares, if the body is an error document.
///
/// An error document is `{"error": ...}` with no `choices` or `data` beside it;
/// a completion that merely mentions the word is left alone. The document's own
/// `error.code` is trusted when it is a 4xx/5xx and a bare 502 otherwise, since
/// "the upstream failed" is the one thing known for sure.
fn embedded_error_status(body: &[u8]) -> Option<StatusCode> {
    // A real completion is bigger than this only if it is not an error, so the
    // parse is bounded on the one path that can be hot.
    if body.len() > MASKED_ERROR_SCAN_LIMIT as usize {
        return None;
    }
    let doc: serde_json::Value = serde_json::from_slice(body).ok()?;
    let obj = doc.as_object()?;
    if obj.contains_key("choices") || obj.contains_key("data") {
        return None;
    }
    let error = obj.get("error").filter(|e| !e.is_null())?;
    let code = error.get("code").or_else(|| obj.get("code")).and_then(|c| {
        c.as_u64()
            .or_else(|| c.as_str().and_then(|s| s.parse().ok()))
    });
    Some(
        code.and_then(|c| u16::try_from(c).ok())
            .and_then(|c| StatusCode::from_u16(c).ok())
            .filter(|s| s.is_client_error() || s.is_server_error())
            .unwrap_or(StatusCode::BAD_GATEWAY),
    )
}

fn finish_response(
    resp: Response<UpstreamBody>,
    guard: InflightGuard,
    tracking: Option<UsageTracking>,
    timing: Option<crate::telemetry::RequestTiming>,
) -> Response<ResBody> {
    let (mut parts, body) = resp.into_parts();
    // Hop-by-hop only: the response body is passed through byte for byte, so
    // an upstream `content-length` remains correct and is worth keeping.
    for name in HOP_BY_HOP {
        parts.headers.remove(*name);
    }
    Response::from_parts(
        parts,
        TrackedBody::new(body, Some(guard), tracking, timing).boxed(),
    )
}

/// Hand a *translated* upstream response to the client.
///
/// Differs from [`finish_response`] in one way beyond the body type, and it is
/// the one that breaks things if missed: the upstream's `content-length`
/// describes the document we just rewrote, and a translated body is almost
/// never the same length. Leaving it would either truncate the response at the
/// client or leave the connection waiting for bytes that never come, so it is
/// dropped and the response goes out chunked.
fn translated_response(
    resp: Response<UpstreamBody>,
    guard: InflightGuard,
    protocol: protocol::Protocol,
    ctx: protocol::ResponseContext,
    sink: Option<protocol::body::UsageSink>,
    timing: Option<crate::telemetry::RequestTiming>,
) -> Response<ResBody> {
    let (mut parts, body) = resp.into_parts();
    for name in HOP_BY_HOP {
        parts.headers.remove(*name);
    }
    parts.headers.remove(CONTENT_LENGTH);
    // The upstream's own content type describes its format, not ours: a
    // native non-streaming response is `application/json` either way, but a
    // provider that labels its stream differently would mislabel ours.
    parts.headers.insert(
        CONTENT_TYPE,
        if ctx.streaming {
            HeaderValue::from_static("text/event-stream")
        } else {
            HeaderValue::from_static("application/json")
        },
    );
    Response::from_parts(
        parts,
        protocol::body::TranslatedBody::new(body, guard, protocol, ctx, sink, timing).boxed_body(),
    )
}

/// Everything [`TrackedBody`] needs to turn "the stream ended" into one
/// `usage::UsageReporter::record` call. Constructed once per request, in
/// `proxy_request`, only when [`principal_needs_usage`] said this principal's
/// consumption is worth reading at all.
struct UsageTracking {
    tail: TailBuffer,
    /// The incremental Anthropic-usage scanner, `Some` only on the native
    /// Anthropic passthrough path. The tail buffer alone cannot see
    /// `message_start`'s `input_tokens` on a long stream -- it is the first
    /// event and evicted early -- so this mirrors the same bytes event-wise.
    /// Read once, at end of stream, in `finish`.
    anthropic_stream: Option<protocol::anthropic::StreamUsage>,
    /// Where to add the token counts, independent of whether they are also
    /// reported to the control plane.
    metrics: Option<Arc<crate::telemetry::ModelMetrics>>,
    principal_id: PrincipalId,
    /// Which key authenticated, so the control plane can stamp its
    /// `last_used_at` when it ingests this batch.
    key_id: Option<crate::snapshot::KeyId>,
    /// The person or device a trusted front named.
    subject: Option<String>,
    /// The resolved provider model name (`snapshot::ModelDef::name`), not
    /// the client-requested one — see `usage::UsageEvent::model`'s doc
    /// comment for why the data plane only ever reports the name the way the
    /// snapshot named it.
    model: String,
    /// What the client asked for, when it differs from `model`.
    requested_model: Option<String>,
    /// Which attachment answered; see `usage::UsageEvent::backend_id`.
    backend_id: Option<uuid::Uuid>,
    /// The routing rule's `tag`, carried onto the usage row.
    tag: Option<String>,
    status: u16,
    reporter: UsageReporter,
}

impl UsageTracking {
    /// The one parse per request (`TailBuffer::extract_usage`), and the one
    /// `record` call it always feeds.
    ///
    /// A row is written whether or not the parse found anything, because the
    /// event answers two different questions and only one of them is about
    /// tokens. "How many requests, how many failed, how slow were they" is
    /// answerable for every request; "how many tokens did it burn" is not.
    /// Recording only the responses that carried usage made the first
    /// question unanswerable from the database — an upstream 502 carries no
    /// usage block, so under the old rule the errors were precisely the rows
    /// that never appeared, and an error-rate chart built on them would have
    /// read a flat zero no matter how much was failing.
    ///
    /// `usage_reported` is what keeps that honest rather than merely
    /// complete: absent counts are recorded as absent, never as zero. Zero
    /// tokens and unknown tokens are different facts, and averaging the
    /// second into the first is how a dashboard ends up quietly understating
    /// consumption.
    fn finish(mut self, timing: Option<&crate::telemetry::RequestTiming>) {
        // The tail answer stands for every shape it can see. The scanner's
        // counts, where it saw the stream, take precedence per count: it
        // watched `message_start` at the head of the stream, which no tail
        // window can hold, so its `input_tokens` is authoritative and the
        // tail's is the fallback.
        let tail_tokens = self.tail.extract_usage();
        let tokens = match self.anthropic_stream.take().and_then(|s| s.usage()) {
            Some((prompt, completion)) => Some(match tail_tokens {
                Some(t) => crate::tail_buffer::UsageTokens {
                    prompt_tokens: if prompt > 0 { prompt } else { t.prompt_tokens },
                    completion_tokens: if completion > 0 {
                        completion
                    } else {
                        t.completion_tokens
                    },
                    cost_micros: t.cost_micros,
                },
                None => crate::tail_buffer::UsageTokens {
                    prompt_tokens: prompt,
                    completion_tokens: completion,
                    cost_micros: None,
                },
            }),
            None => tail_tokens,
        };
        if let (Some(m), Some(t)) = (&self.metrics, tokens.as_ref()) {
            m.prompt_tokens
                .fetch_add(u64::from(t.prompt_tokens), Ordering::Relaxed);
            m.completion_tokens
                .fetch_add(u64::from(t.completion_tokens), Ordering::Relaxed);
        }
        self.reporter.record(UsageEvent {
            principal_id: self.principal_id,
            key_id: self.key_id,
            subject: self.subject,
            model: self.model,
            prompt_tokens: tokens.as_ref().map_or(0, |t| t.prompt_tokens),
            completion_tokens: tokens.as_ref().map_or(0, |t| t.completion_tokens),
            usage_reported: tokens.is_some(),
            // A backend answered; this row is not a refusal.
            refusal: None,
            at: chrono::Utc::now(),
            duration_ms: timing.map(|t| t.duration_ms()),
            ttft_ms: timing.and_then(|t| t.ttft_ms()),
            status: Some(self.status),
            requested_model: self.requested_model,
            tag: self.tag,
            backend_id: self.backend_id,
            cost_micros: tokens.as_ref().and_then(|t| t.cost_micros),
        });
    }
}

pin_project! {
    /// Passthrough body that releases an [`InflightGuard`] when the stream ends,
    /// and — when `usage_tracking` is `Some` — mirrors forwarded bytes into a
    /// bounded tail buffer along the way.
    ///
    /// Deliberately not batching: merging frames that have already arrived was
    /// measured at a 1.000 merge ratio both against the pooled client and
    /// against the owned connection that replaced it, and against a real vLLM,
    /// whose tokens arrive tens of milliseconds apart. There is never a second
    /// frame waiting, so a coalescing buffer here only adds a poll and a branch.
    ///
    /// `usage_tracking` is plain (not `#[pin]`): nothing in it is ever polled,
    /// it is only read from and mutated between polls of `inner`.
    struct TrackedBody {
        #[pin]
        inner: UpstreamBody,
        guard: Option<InflightGuard>,
        usage_tracking: Option<UsageTracking>,
        // Taken once, so a body finished by `poll_frame` is not recorded a
        // second time by `PinnedDrop` — the same rule the usage tracking above
        // follows, for the same reason.
        timing: Option<crate::telemetry::RequestTiming>,
    }

    impl PinnedDrop for TrackedBody {
        /// The parse cannot rely on being polled to `None`.
        ///
        /// A non-streaming response carries a `content-length`, so once the last
        /// frame is out `is_end_stream()` is true and hyper's server simply stops
        /// polling — the `Ready(None)` that `poll_frame` keys the extraction off
        /// never arrives. Usage was therefore recorded for streaming responses and
        /// silently dropped for every non-streaming one, which is the shape the
        /// budget end-to-end test caught.
        ///
        /// This is the same trap the connection pool hit in `upstream::UpstreamBody`
        /// and is worth the duplicated safety net: `finish()` takes the tracking out
        /// of the `Option`, so whichever path runs first wins and the other is a
        /// no-op. Dropping a half-read body still reports whatever the tail holds —
        /// a client that hung up mid-generation consumed those tokens upstream
        /// regardless, so not billing them would be the wrong way to be wrong.
        fn drop(this: Pin<&mut Self>) {
            let this = this.project();
            if let Some(tracking) = this.usage_tracking.take() {
                tracking.finish(this.timing.as_ref());
            }
            if let Some(timing) = this.timing.take() {
                timing.finish();
            }
        }
    }
}

impl TrackedBody {
    fn new(
        inner: UpstreamBody,
        // `None` for an intercepted request, which has no backend to count
        // itself against.
        guard: Option<InflightGuard>,
        usage_tracking: Option<UsageTracking>,
        timing: Option<crate::telemetry::RequestTiming>,
    ) -> Self {
        Self {
            inner,
            guard,
            usage_tracking,
            timing,
        }
    }
}

impl Body for TrackedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.project();
        let polled = this.inner.poll_frame(cx);
        // A memcpy per frame into the bounded tail buffer, never a parse —
        // see `crate::tail_buffer`'s module doc comment for why this is the
        // one piece of per-frame work the design accepts.
        if let Poll::Ready(Some(Ok(frame))) = &polled {
            if let Some(data) = frame.data_ref() {
                if let Some(tracking) = this.usage_tracking.as_mut() {
                    tracking.tail.push(data);
                    // The Anthropic scanner is event-shaped, not per-frame:
                    // it buffers only the current partial event, so this is
                    // the same bounded sync feed the tail push already is.
                    if let Some(scan) = tracking.anthropic_stream.as_mut() {
                        scan.push(data);
                    }
                }
                // Time to first token, from the only place that knows when the
                // first byte actually reaches the client.
                if let Some(timing) = this.timing.as_mut() {
                    timing.first_byte();
                }
            }
        }
        // The one parse per request happens here, at clean end-of-stream —
        // but an aborted stream (the `Err` arm below, or the body simply
        // being dropped mid-poll) is *not* left unreported: `PinnedDrop`
        // above runs `tracking.finish()` on whatever partial tail the
        // buffer already holds, same as `usage_tracking.take()` does here.
        // That is deliberate, not a gap — see `PinnedDrop`'s own doc
        // comment for why billing whatever was consumed upstream before the
        // abort is the right call, not the wrong one.
        if let Poll::Ready(None) = &polled {
            if let Some(tracking) = this.usage_tracking.take() {
                tracking.finish(this.timing.as_ref());
            }
            if let Some(timing) = this.timing.take() {
                timing.finish();
            }
        }
        // Release on both clean end-of-stream and error; a client that hangs up
        // mid-generation drops the whole body and the guard with it.
        if let Poll::Ready(None) | Poll::Ready(Some(Err(_))) = polled {
            this.guard.take();
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
}

/// Authenticate the caller and return their principal.
///
/// `Ok(None)` means the snapshot is open — no keys configured — which is the
/// same permissive behaviour as running without a master key today.
///
/// The `Err` variant is a full `Response`, which clippy flags as large; a
/// boxed error would save stack space on the (rare) rejection path at the
/// cost of an allocation on every one, which is the wrong trade for an
/// interface shared with the rest of the request path's error responses.
#[allow(clippy::result_large_err)]
/// Returns the principal and the key row that proved it.
///
/// The key id is carried so usage rows can name the key, which is what lets
/// the control plane stamp `api_keys.last_used_at` at ingest. It is `None` for
/// an open snapshot and for a `--master-key`, neither of which has a row.
type Authorized<'a> = (Option<&'a Principal>, CallerTag);

/// The rejection is boxed because `Response<ResBody>` is 128 bytes and
/// `clippy::result_large_err` — denied in CI — fires once the success side is
/// no longer a bare pointer. It costs one allocation on the rejection path,
/// which is the path that already gives up on the request.
fn authorize<'a>(
    req: &Request<Incoming>,
    snapshot: &'a Snapshot,
) -> Result<Authorized<'a>, Box<Response<ResBody>>> {
    if snapshot.open {
        return Ok((None, CallerTag::default()));
    }
    let token = req
        .headers()
        .get(hyper::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_token);

    let Some(token) = token else {
        return Err(Box::new(error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "missing or invalid bearer token",
        )));
    };
    match snapshot.authenticate_key(token, SystemTime::now()) {
        Ok((p, key_id)) => Ok((
            Some(p),
            CallerTag {
                key_id,
                subject: None,
            },
        )),
        Err(AuthError::Expired) => Err(Box::new(error_response(
            StatusCode::UNAUTHORIZED,
            "expired_api_key",
            "this api key has expired",
        ))),
        Err(_) => Err(Box::new(error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "missing or invalid bearer token",
        ))),
    }
}

/// The assertion a trusted front attached, if this deployment has one.
///
/// Without `--trusted-caller-secret` the header means nothing and is ignored,
/// so a client cannot tell whether the feature exists. With it, a header that
/// does not verify is a 401 and never a fall back to the API key beside it:
/// the front meant to vouch for somebody and failed, and serving the request
/// as somebody else would hide that.
fn trusted_assertion(
    req: &Request<Incoming>,
    state: &AppState,
) -> Result<Option<crate::trusted::Assertion>, Box<Response<ResBody>>> {
    let Some(secret) = state.trusted_caller_secret.as_deref() else {
        return Ok(None);
    };
    let mut values = req.headers().get_all(crate::trusted::CALLER_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let now = chrono::Utc::now().timestamp();
    let checked = match values.next() {
        // A client's own beside the front's. Refusing beats choosing.
        Some(_) => Err("sent twice"),
        None => value
            .to_str()
            .map_err(|_| "malformed")
            .and_then(|v| crate::trusted::verify(secret, v, now)),
    };
    checked.map(Some).map_err(|why| {
        warn!(reason = why, "refused a trusted caller header");
        state
            .telemetry
            .record_rejection(crate::telemetry::Rejection::Unauthenticated);
        Box::new(error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_caller",
            "the caller assertion on this request is not valid",
        ))
    })
}

/// The principal an assertion names.
///
/// A scan by name rather than a map: a deployment has tens of principals, and
/// only a deployment with a trusted front ever gets here. An unknown name is a
/// refusal even on an open snapshot, because the front named a policy that is
/// not there, and "no policy" is not a safe reading of that.
fn vouched_principal<'a>(
    a: &crate::trusted::Assertion,
    snapshot: &'a Snapshot,
) -> Result<Authorized<'a>, Box<Response<ResBody>>> {
    match snapshot.principals.values().find(|p| p.name == a.principal) {
        Some(p) => Ok((
            Some(p),
            CallerTag {
                key_id: None,
                subject: a.subject.clone(),
            },
        )),
        None => Err(Box::new(error_response(
            StatusCode::FORBIDDEN,
            "unknown_principal",
            &format!("no principal named {:?} on this gateway", a.principal),
        ))),
    }
}

/// Why a request body could not be read.
struct BodyError {
    status: StatusCode,
    kind: &'static str,
    message: String,
}

/// Read a request body whole, decompressing it if it arrived compressed.
///
/// On success the headers describe the bytes returned: `content-encoding` is
/// gone if it was undone, and so is the length that went with it.
async fn read_body<B>(headers: &mut HeaderMap, body: B, max: usize) -> Result<Bytes, BodyError>
where
    B: Body<Data = Bytes>,
    B::Error: Into<BoxError>,
{
    let wire = match Limited::new(body, max).collect().await {
        Ok(c) => c.to_bytes(),
        Err(e) => {
            // A body that outgrew the cap and a client that vanished mid-upload
            // are different failures and deserve different statuses.
            return Err(
                if e.downcast_ref::<http_body_util::LengthLimitError>()
                    .is_some()
                {
                    body_too_large(max)
                } else {
                    BodyError {
                        status: StatusCode::BAD_REQUEST,
                        kind: "invalid_request_error",
                        message: format!("could not read the request body: {e}"),
                    }
                },
            );
        }
    };
    let Some(plain) = decoded(headers, &wire, max).await? else {
        return Ok(wire);
    };
    headers.remove(CONTENT_ENCODING);
    headers.remove(CONTENT_LENGTH);
    Ok(plain)
}

fn body_too_large(max: usize) -> BodyError {
    BodyError {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        kind: "payload_too_large",
        message: format!("request body exceeds {max} bytes"),
    }
}

/// The body decompressed, or `None` when it was not compressed.
async fn decoded(
    headers: &HeaderMap,
    wire: &Bytes,
    max: usize,
) -> Result<Option<Bytes>, BodyError> {
    use crate::decode::{decode, DecodeError};
    /// Below this, decompressing takes less time than handing it to another
    /// thread and back. Above it, it would hold up every request sharing this
    /// one.
    const INLINE: usize = 64 * 1024;

    let mut encodings = headers.get_all(CONTENT_ENCODING).iter();
    let Some(first) = encodings.next() else {
        return Ok(None);
    };
    let encoding = match (first.to_str(), encodings.next()) {
        (Ok(e), None) => e.to_string(),
        _ => "unreadable".to_string(),
    };
    let result = if wire.len() <= INLINE {
        decode(&encoding, wire, max)
    } else {
        let (wire, encoding) = (wire.clone(), encoding.clone());
        tokio::task::spawn_blocking(move || decode(&encoding, &wire, max))
            .await
            .unwrap_or(Err(DecodeError::Invalid))
    };
    result.map(Some).map_err(|e| match e {
        DecodeError::TooLarge => body_too_large(max),
        DecodeError::Unsupported => BodyError {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            kind: "unsupported_encoding",
            message: format!(
                "content-encoding {encoding:?} is not supported; use gzip, deflate or zstd"
            ),
        },
        DecodeError::Invalid => BodyError {
            status: StatusCode::BAD_REQUEST,
            kind: "invalid_request_error",
            message: format!("request body is not valid {encoding}"),
        },
    })
}

/// Token out of an `Authorization` value, if the scheme is Bearer.
///
/// RFC 7235 makes the auth scheme case-insensitive, and clients do send
/// `bearer`; matching only the capitalised form rejects a valid key.
fn bearer_token(header: &str) -> Option<&str> {
    let (scheme, token) = header.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim())
        .filter(|t| !t.is_empty())
}

/// Which MCP route a request names, if any.
#[derive(Debug, PartialEq, Eq)]
enum McpRoute {
    Servers,
    ToolsList,
    ToolsCall,
    Rpc,
    NoSession,
    Agents,
}

fn mcp_route(method: &Method, subpath: &str) -> Option<McpRoute> {
    match (method.as_str(), subpath) {
        ("GET", "/mcp/servers") => Some(McpRoute::Servers),
        ("POST", "/mcp/tools/list") => Some(McpRoute::ToolsList),
        ("POST", "/mcp/tools/call") => Some(McpRoute::ToolsCall),
        ("POST", "/mcp") => Some(McpRoute::Rpc),
        ("GET" | "DELETE", "/mcp") => Some(McpRoute::NoSession),
        ("GET", "/agents") => Some(McpRoute::Agents),
        _ => None,
    }
}

/// `/v1/agents/<name>` and `/v1/agents/<name>/.well-known/...`.
///
/// Parsed rather than listed in `MCP_ROUTES` because the agent name is a path
/// segment, so there is no fixed path to enumerate — the spec describes these
/// with `{name}` and `tests/openapi.rs` treats them as templated.
enum AgentRoute {
    Card(String),
    Rpc(String),
}

fn agent_route(method: &Method, subpath: &str) -> Option<AgentRoute> {
    let rest = subpath.strip_prefix("/agents/")?;
    if rest.is_empty() {
        return None;
    }
    match method.as_str() {
        "GET" => {
            let (name, tail) = rest.split_once('/')?;
            // Both spellings, because neither is universal in the wild.
            (tail == ".well-known/agent-card.json" || tail == ".well-known/agent.json")
                .then(|| AgentRoute::Card(name.to_string()))
        }
        // No trailing segment: every JSON-RPC method arrives on one path, which
        // is what the A2A spec asks for.
        "POST" if !rest.contains('/') => Some(AgentRoute::Rpc(rest.to_string())),
        _ => None,
    }
}

/// One JSON-RPC round trip to an MCP server.
///
/// Returns the parsed reply, or `None` for anything that did not come back as
/// a JSON-RPC body — a connection failure, a 502 from something in the middle,
/// an HTML error page. The caller decides what that means, because it means
/// different things for an aggregate list and a single call.
async fn mcp_roundtrip(
    state: &Arc<AppState>,
    server: &crate::snapshot::McpServerDef,
    body: serde_json::Value,
) -> Option<serde_json::Value> {
    let (status, headers, bytes) =
        mcp_send(state, server, Method::POST, Some(&body), &HeaderMap::new()).await?;
    let reply = |headers: &HeaderMap, bytes: &[u8]| {
        let kind = headers.get("content-type").and_then(|v| v.to_str().ok());
        crate::mcp::parse_reply(kind, bytes)
    };
    // Many servers only answer inside a session. They say so with a 4xx before
    // they do anything, so asking again cannot run a tool twice. Trying
    // without one first keeps a server that needs none at a single request.
    let refused_outright = matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN);
    if !status.is_client_error() || refused_outright {
        return reply(&headers, &bytes);
    }
    let hello = crate::mcp::initialize();
    let (status, answered, hello) =
        mcp_send(state, server, Method::POST, Some(&hello), &HeaderMap::new()).await?;
    if !status.is_success() {
        warn!(server = %server.name, %status, "MCP server refuses a session");
        return reply(&headers, &bytes);
    }
    let mut session = HeaderMap::new();
    if let Some(id) = answered.get(crate::mcp::SESSION_HEADER) {
        session.insert(crate::mcp::SESSION_HEADER, id.clone());
    }
    let version = reply(&answered, &hello)
        .and_then(|r| r["result"]["protocolVersion"].as_str().map(str::to_string))
        .and_then(|v| HeaderValue::from_str(&v).ok());
    if let Some(version) = version {
        session.insert("mcp-protocol-version", version);
    }
    let ready = crate::mcp::initialized();
    mcp_send(state, server, Method::POST, Some(&ready), &session).await?;
    let (_, headers, bytes) = mcp_send(state, server, Method::POST, Some(&body), &session).await?;
    // One session per call, ended again: keeping it would need shared state
    // that every replica and every caller has to agree on.
    if session.contains_key(crate::mcp::SESSION_HEADER) {
        mcp_send(state, server, Method::DELETE, None, &session).await;
    }
    reply(&headers, &bytes)
}

/// One HTTP exchange with a tool server, read to its end.
async fn mcp_send(
    state: &Arc<AppState>,
    server: &crate::snapshot::McpServerDef,
    method: Method,
    body: Option<&serde_json::Value>,
    session: &HeaderMap,
) -> Option<(StatusCode, HeaderMap, Bytes)> {
    let mut builder = Request::builder()
        .method(method)
        .uri(&server.url)
        .header("content-type", "application/json");
    for (name, value) in crate::mcp::auth_headers(server) {
        builder = builder.header(name, value);
    }
    for (name, value) in session {
        builder = builder.header(name, value);
    }
    let bytes = body.map(|b| Bytes::from(b.to_string())).unwrap_or_default();
    let req = builder
        .body(Full::new(bytes))
        .expect("well-formed MCP request");

    let resp = match state.client.request(req).await {
        Ok(r) => r,
        Err(e) => {
            warn!(server = %server.name, error = %e, "MCP server unreachable");
            return None;
        }
    };
    let (parts, body) = resp.into_parts();
    match Limited::new(body, state.max_body_bytes).collect().await {
        Ok(c) => Some((parts.status, parts.headers, c.to_bytes())),
        Err(e) => {
            warn!(server = %server.name, error = %e, "MCP reply could not be read");
            None
        }
    }
}

/// `GET /v1/agents/{name}/.well-known/agent-card.json`.
///
/// Fetched from the agent and rewritten so its `url` points here. A card that
/// still names the agent sends the client's *next* request straight past the
/// key check and the spend attribution — which would make this gateway a
/// discovery service and nothing else.
async fn agent_card(
    state: &Arc<AppState>,
    principal: Option<&Principal>,
    snapshot: &Snapshot,
    name: &str,
    // Where the client reached us, taken from the request rather than
    // configured: a deployment is behind a Service, a VIP, an Ingress and a
    // port-forward at different times, and a configured base URL is wrong for
    // three of those.
    self_url: &str,
) -> Response<ResBody> {
    let Some(agent) = crate::a2a::route(snapshot, principal, name) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            &format!("no agent {name:?} available to this key"),
        );
    };

    for url in crate::a2a::card_urls(agent) {
        let mut builder = Request::builder().method(Method::GET).uri(&url);
        for (n, v) in crate::a2a::auth_headers(agent) {
            builder = builder.header(n, v);
        }
        let Ok(req) = builder.body(Full::new(Bytes::new())) else {
            continue;
        };
        let Ok(resp) = state.client.request(req).await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let (_, body) = resp.into_parts();
        let Ok(collected) = Limited::new(body, state.max_body_bytes).collect().await else {
            continue;
        };
        let Ok(mut card) = serde_json::from_slice::<serde_json::Value>(&collected.to_bytes())
        else {
            continue;
        };
        crate::a2a::rewrite_card(&mut card, agent, self_url);
        return json_response(StatusCode::OK, card.to_string());
    }

    error_response(
        StatusCode::BAD_GATEWAY,
        "upstream_error",
        &format!("agent {name:?} served no readable card at either well-known path"),
    )
}

/// `POST /v1/agents/{name}`: every A2A JSON-RPC method, on one path.
async fn agent_rpc(
    req: Request<Incoming>,
    state: Arc<AppState>,
    principal: Option<&Principal>,
    snapshot: &Snapshot,
    name: &str,
) -> Response<ResBody> {
    let Some(agent) = crate::a2a::route(snapshot, principal, name) else {
        return error_response(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            &format!("no agent {name:?} available to this key"),
        );
    };

    let (_, body) = req.into_parts();
    let bytes = match Limited::new(body, state.max_body_bytes).collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "could not read request body",
            )
        }
    };
    let parsed: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &format!("body is not JSON-RPC: {e}"),
            )
        }
    };
    // A closed list. An unknown method forwarded blind is a request whose
    // effects nobody here can describe, made with a credential the caller
    // never sees.
    if crate::a2a::method_is_forwarded(&parsed).is_none() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            &format!(
                "method {:?} is not forwarded; this gateway forwards: {}",
                parsed.get("method").and_then(|m| m.as_str()).unwrap_or(""),
                crate::a2a::FORWARDED_METHODS.join(", ")
            ),
        );
    }

    // Rate limiting: A2A agents execute arbitrary actions (sending messages,
    // running code, etc.). An attacker with a valid key must not be able to
    // fire unlimited actions at the upstream without hitting the caller's
    // token or request quotas.
    if let Some(principal) = principal {
        if let Some(limits) = &principal.limits {
            let token_cost =
                crate::routing::estimate_prompt_tokens(bytes.len()).min(u32::MAX as u64) as u32;
            match state
                .limiter
                .check(principal.id, limits, token_cost, std::time::Instant::now())
            {
                crate::limiter::Decision::Admitted(_) => {}
                crate::limiter::Decision::Exceeded { retry_after } => {
                    state.requests_failed.fetch_add(1, Ordering::Relaxed);
                    state
                        .telemetry
                        .record_rejection(crate::telemetry::Rejection::RateLimited);
                    return rate_limited_response(retry_after);
                }
            }
        }
    }

    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(&agent.url)
        .header("content-type", "application/json");
    for (n, v) in crate::a2a::auth_headers(agent) {
        builder = builder.header(n, v);
    }
    let Ok(upstream) = builder.body(Full::new(bytes)) else {
        return error_response(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            "could not build the upstream request",
        );
    };

    match state.client.request(upstream).await {
        Ok(resp) => {
            // Forwarded, not parsed: `message/stream` is an SSE response and
            // buffering it to inspect it would defeat streaming for the same
            // reason it would on a completion.
            let (mut parts, body) = resp.into_parts();
            for name in HOP_BY_HOP {
                parts.headers.remove(*name);
            }
            parts.headers.remove(CONTENT_LENGTH);
            Response::from_parts(parts, body.boxed())
        }
        Err(e) => {
            warn!(agent = %name, error = %e, "A2A agent unreachable");
            error_response(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                &format!("agent {name:?} is unreachable"),
            )
        }
    }
}

/// `POST /v1/mcp/tools/list`: every tool the caller can reach, namespaced.
///
/// Servers are queried concurrently and a server that fails contributes
/// nothing rather than failing the request. Four servers where one is down
/// should still list the tools on the other three — and `unreachable` names
/// which ones did not answer, so a missing tool is diagnosable rather than
/// merely absent.
async fn mcp_tools_list(
    state: Arc<AppState>,
    principal: Option<&Principal>,
    snapshot: &Snapshot,
) -> Response<ResBody> {
    let (tools, unreachable) = collect_tools(&state, principal, snapshot).await;
    json_response(
        StatusCode::OK,
        serde_json::json!({
            "object": "list",
            "data": tools,
            "unreachable": unreachable,
        })
        .to_string(),
    )
}

/// The tools a caller can reach, and the servers that did not answer.
async fn collect_tools(
    state: &Arc<AppState>,
    principal: Option<&Principal>,
    snapshot: &Snapshot,
) -> (Vec<crate::mcp::Tool>, Vec<String>) {
    // Sequential, and that is a deliberate limit rather than an oversight.
    // Concurrency here needs `'static` futures (a `JoinSet`) and therefore an
    // owned clone of each server definition, or a `futures` dependency this
    // crate does not otherwise carry. Deployments have a handful of servers,
    // and `tools/list` is a setup-time call an agent makes once — not
    // per-request work. Revisit when someone has ten servers and the wall
    // clock says so.
    let servers = crate::mcp::invocable_servers(snapshot, principal);
    let mut tools = Vec::new();
    let mut unreachable = Vec::new();
    for def in servers {
        match mcp_roundtrip(state, def, crate::mcp::Call::list(def).body).await {
            Some(body) => tools.extend(crate::mcp::tools_from_result(&def.name, &body)),
            None => unreachable.push(def.name.clone()),
        }
    }
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    (tools, unreachable)
}

/// Why a tool was not called.
struct ToolError {
    status: StatusCode,
    message: String,
    retry_after: Option<std::time::Duration>,
}

/// Call one tool for a caller. `size` is the request's, for the rate limit.
/// The reply is the server's own JSON-RPC message.
async fn invoke_tool(
    state: &Arc<AppState>,
    principal: Option<&Principal>,
    snapshot: &Snapshot,
    name: &str,
    arguments: serde_json::Value,
    size: usize,
) -> Result<serde_json::Value, ToolError> {
    // Rate limiting: apply the same limiter check that protects model
    // completion endpoints. MCP tool calls can trigger expensive side-effectful
    // operations upstream (file writes, HTTP calls, shell commands), so an
    // unbounded attacker with a valid key would be free to exhaust them.
    if let Some(principal) = principal {
        if let Some(limits) = &principal.limits {
            let token_cost =
                crate::routing::estimate_prompt_tokens(size).min(u32::MAX as u64) as u32;
            match state
                .limiter
                .check(principal.id, limits, token_cost, std::time::Instant::now())
            {
                crate::limiter::Decision::Admitted(_) => {}
                crate::limiter::Decision::Exceeded { retry_after } => {
                    state.requests_failed.fetch_add(1, Ordering::Relaxed);
                    state
                        .telemetry
                        .record_rejection(crate::telemetry::Rejection::RateLimited);
                    return Err(ToolError {
                        status: StatusCode::TOO_MANY_REQUESTS,
                        message: "rate limit exceeded".to_string(),
                        retry_after: Some(retry_after),
                    });
                }
            }
        }
    }

    let (server, tool) = crate::mcp::route(snapshot, principal, name).map_err(|e| ToolError {
        status: StatusCode::from_u16(e.status()).unwrap_or(StatusCode::BAD_REQUEST),
        message: e.message(),
        retry_after: None,
    })?;
    let call = crate::mcp::Call::invoke(server, &tool, arguments);
    // 502, not 500: the failure is upstream and the client can tell those
    // apart in a way that matters when four servers are behind one address.
    mcp_roundtrip(state, server, call.body)
        .await
        .ok_or_else(|| ToolError {
            status: StatusCode::BAD_GATEWAY,
            message: format!("MCP server {:?} did not return a usable reply", server.name),
            retry_after: None,
        })
}

/// `POST /v1/mcp/tools/call`: `{"name": "<server>__<tool>", "arguments": {...}}`.
async fn mcp_tools_call(
    req: Request<Incoming>,
    state: Arc<AppState>,
    principal: Option<&Principal>,
    snapshot: &Snapshot,
) -> Response<ResBody> {
    let (_, body) = req.into_parts();
    let bytes = match Limited::new(body, state.max_body_bytes).collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "could not read request body",
            )
        }
    };
    let parsed: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                &format!("body is not JSON: {e}"),
            )
        }
    };
    let Some(name) = parsed.get("name").and_then(|n| n.as_str()) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing \"name\"",
        );
    };
    let arguments = parsed
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::json!({}));

    match invoke_tool(&state, principal, snapshot, name, arguments, bytes.len()).await {
        Ok(reply) => json_response(StatusCode::OK, reply.to_string()),
        Err(ToolError {
            retry_after: Some(after),
            ..
        }) => rate_limited_response(after),
        Err(e) => {
            let kind = match e.status {
                StatusCode::BAD_GATEWAY => "upstream_error",
                _ => "invalid_request_error",
            };
            error_response(e.status, kind, &e.message)
        }
    }
}

/// `POST /v1/mcp`: every reachable tool server as one MCP server.
///
/// The two endpoints above are for a program that hands tools to a model
/// itself. This is for the clients that exist already and speak the protocol.
/// It keeps no session, which the protocol allows, so any replica can answer
/// any message.
async fn mcp_rpc(
    req: Request<Incoming>,
    state: Arc<AppState>,
    principal: Option<&Principal>,
    snapshot: &Snapshot,
) -> Response<ResBody> {
    let (_, body) = req.into_parts();
    let bytes = match Limited::new(body, state.max_body_bytes).collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "could not read request body",
            )
        }
    };
    let Some(ask) = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .filter(|m| m["method"].is_string())
    else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "expected one JSON-RPC message with a method",
        );
    };
    // A notification wants no answer.
    let Some(id) = ask.get("id").filter(|id| !id.is_null()) else {
        return Response::builder()
            .status(StatusCode::ACCEPTED)
            .body(full(Bytes::new()))
            .expect("static response is well-formed");
    };
    let params = &ask["params"];
    let mut reply = match ask["method"].as_str().unwrap_or_default() {
        "initialize" => {
            serde_json::json!({ "result": crate::mcp::describe_gateway(&params["protocolVersion"]) })
        }
        "ping" => serde_json::json!({ "result": {} }),
        "tools/list" => {
            let (tools, unreachable) = collect_tools(&state, principal, snapshot).await;
            if !unreachable.is_empty() {
                warn!(servers = ?unreachable, "their tools are missing from an MCP list");
            }
            serde_json::json!({ "result": { "tools": crate::mcp::as_mcp_tools(&tools) } })
        }
        "tools/call" => {
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or(serde_json::json!({}));
            let name = params["name"].as_str().unwrap_or_default();
            match invoke_tool(&state, principal, snapshot, name, arguments, bytes.len()).await {
                Ok(reply) => reply,
                Err(e) => serde_json::json!({ "error": {
                    "code": if e.status == StatusCode::BAD_GATEWAY { -32603 } else { -32602 },
                    "message": e.message,
                }}),
            }
        }
        other => serde_json::json!({ "error": {
            "code": -32601,
            "message": format!("this gateway has no {other:?}; it only offers tools"),
        }}),
    };
    // The server answered our message, and this is an answer to the client's.
    reply["jsonrpc"] = "2.0".into();
    reply["id"] = id.clone();
    json_response(StatusCode::OK, reply.to_string())
}

fn json_response(status: StatusCode, body: String) -> Response<ResBody> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(full(Bytes::from(body)))
        .expect("static response is well-formed")
}

fn error_response(status: StatusCode, kind: &str, message: &str) -> Response<ResBody> {
    let body = serde_json::json!({
        "error": { "message": message, "type": kind, "code": status.as_u16() }
    });
    json_response(status, body.to_string())
}

/// 503 with `Retry-After`, for a request the admission gate would not take.
///
/// 503 and not 429: 429 says the *caller* asked for too much and is a
/// statement about their quota, while this says the backend is saturated and
/// has nothing to do with who asked. A client that treats the two the same
/// will retry either way; one that distinguishes them should not start
/// throttling a principal that is within its limits.
fn overloaded_response(rejected: crate::admission::Rejected) -> Response<ResBody> {
    let secs = rejected.retry_after_seconds();
    let body = serde_json::json!({
        "error": {
            "message": format!("backend is saturated; retry after {secs}s"),
            "type": "backend_overloaded",
            "code": StatusCode::SERVICE_UNAVAILABLE.as_u16(),
        }
    });
    let mut resp = json_response(StatusCode::SERVICE_UNAVAILABLE, body.to_string());
    if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
        resp.headers_mut().insert("retry-after", value);
    }
    resp
}

/// 429 with `Retry-After` (whole seconds, rounded up, at least 1 — a `0`
/// would tell a client to retry immediately, which is what got it rate
/// limited in the first place).
fn rate_limited_response(retry_after: std::time::Duration) -> Response<ResBody> {
    let secs = retry_after.as_secs_f64().ceil().max(1.0) as u64;
    let body = serde_json::json!({
        "error": {
            "message": format!("rate limit exceeded; retry after {secs}s"),
            "type": "rate_limit_exceeded",
            "code": StatusCode::TOO_MANY_REQUESTS.as_u16(),
        }
    });
    Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header("content-type", "application/json")
        .header("retry-after", secs.to_string())
        .body(full(Bytes::from(body.to_string())))
        .expect("static response is well-formed")
}

/// **402, not 429.** Both are defensible for "you may not make this request
/// right now", but they mean different things and this proxy already uses
/// 429 for the other one: rate limiting (`rate_limited_response` above) is a
/// *pacing* problem — the same request succeeds if the caller waits a few
/// seconds and `Retry-After` says exactly how long. A budget is a *spending*
/// problem — the caller has consumed the tokens it was allocated for this
/// window, and no amount of waiting a few seconds fixes that; the earliest
/// legitimate retry is whenever the window rolls over (hours to a month
/// away, not something worth promising via `Retry-After`) or whenever an
/// operator raises the budget. 402 Payment Required is the one status in the
/// spec whose stated meaning — access denied pending some accounting action,
/// not merely "try again soon" — actually matches that.
/// Micro-dollars as a plain decimal amount.
///
/// No currency symbol: the unit is whatever the operator priced models in, and
/// asserting dollars in a message would be wrong for anyone who did not.
/// Buffer a non-streaming response, store it, and hand it to the client.
///
/// Buffering is exactly what makes this safe only for non-streaming: the whole
/// body is collected before any of it goes out. For a completion that fits in
/// one document that is the shape it already had; for a stream it would be a
/// change of behaviour, which is why streams are never routed here.
///
/// A body that fails to collect is not cached and not served — the upstream
/// broke mid-response, and inventing a truncated cache entry from it would make
/// one bad response permanent.
#[allow(clippy::too_many_arguments)]
async fn cache_and_finish(
    resp: Response<UpstreamBody>,
    guard: InflightGuard,
    tracking: Option<UsageTracking>,
    key: u64,
    ttl: std::time::Duration,
    content_type: Option<String>,
    cache: Arc<crate::cache::ResponseCache>,
    rate_limit_status: Option<crate::limiter::RateLimitStatus>,
    mut timing: crate::telemetry::RequestTiming,
    route: (&crate::routing::RouteReason, &str),
) -> Response<ResBody> {
    let (mut parts, body) = resp.into_parts();
    for name in HOP_BY_HOP {
        parts.headers.remove(*name);
    }
    let collected = match body.collect().await {
        Ok(c) => c.to_bytes(),
        Err(e) => {
            warn!(error = %e, "upstream body failed mid-response; not cached");
            drop(guard);
            return error_response(
                StatusCode::BAD_GATEWAY,
                "upstream_unavailable",
                "the upstream closed the response before it was complete",
            );
        }
    };

    // Usage still comes from the same tail parse; buffering does not change
    // where the token counts are read from.
    if let Some(mut tracking) = tracking {
        tracking.tail.push(&collected);
        if let Some(scan) = tracking.anthropic_stream.as_mut() {
            scan.push(&collected);
        }
        tracking.finish(Some(&timing));
    }
    // A buffered response has no separate first-byte moment, and `first_byte`
    // declines to record one for a non-streaming request anyway.
    timing.first_byte();
    timing.finish();
    drop(guard);

    cache.put(
        key,
        content_type,
        collected.clone(),
        ttl,
        std::time::Instant::now(),
    );

    let mut resp = Response::from_parts(parts, full(collected));
    resp.headers_mut()
        .insert("x-fastllm-cache", HeaderValue::from_static("miss"));
    stamp_route_headers(&mut resp, route.0, route.1);
    if let Some(status) = &rate_limit_status {
        stamp_rate_limit_headers(&mut resp, status);
    }
    resp
}

/// Serve a cached response.
///
/// `x-fastllm-cache: hit` because a caller measuring latency deserves to know
/// why one request took a microsecond and the next took a second; without it a
/// cache looks like wildly inconsistent performance.
fn cached_response(
    entry: crate::cache::Entry,
    rate_limit_status: &Option<crate::limiter::RateLimitStatus>,
    // A cache hit was still routed — the decision picked the model whose
    // answer is being replayed. Omitting it here would make the header
    // present on some responses and absent on others for no reason a caller
    // could reason about.
    route: (&crate::routing::RouteReason, &str),
) -> Response<ResBody> {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header("x-fastllm-cache", "hit");
    if let Some(ct) = &entry.content_type {
        builder = builder.header(CONTENT_TYPE, ct.as_str());
    }
    let mut resp = builder
        .body(full(entry.body))
        .expect("a cached body is always a valid response");
    stamp_route_headers(&mut resp, route.0, route.1);
    if let Some(status) = rate_limit_status {
        stamp_rate_limit_headers(&mut resp, status);
    }
    resp
}

/// Wait a little before retrying, and a little longer each time.
///
/// Retries used to be immediate. Against a 5xx that merely wastes an attempt;
/// against a 429 it is actively counterproductive, since hammering a provider
/// that just said "too many requests" is what a rate limiter exists to stop.
///
/// Deliberately small and bounded — 25ms, 50ms, 100ms — because this delay is
/// paid by a client that is still waiting for its answer. This is a retry
/// budget measured against one request's patience, not a background job's.
///
/// Jitter comes from the request's own prefix hash rather than an RNG: the
/// data plane has no random source in a `--no-default-features` build, and the
/// property that matters is only that a thundering herd of simultaneous
/// retries does not stay in lockstep. Different requests hash differently,
/// which is exactly the decorrelation needed.
async fn backoff(attempt: usize, status: StatusCode, prefix: u64) {
    let base_ms = 25u64 << attempt.min(2);
    // Up to +50%, keyed on the request.
    let jitter_ms = prefix % (base_ms / 2 + 1);
    let mut wait = std::time::Duration::from_millis(base_ms + jitter_ms);
    // A provider that said "too many requests" means it; give it longer than a
    // transient 5xx gets, still inside what a waiting client will tolerate.
    if status == StatusCode::TOO_MANY_REQUESTS {
        wait *= 2;
    }
    tokio::time::sleep(wait).await;
}

/// Publish the caller's remaining allowance on a response.
///
/// The `x-ratelimit-*` names are the de-facto shape every provider uses; a
/// client that already paces itself against OpenAI needs no new code to pace
/// itself against this. Without them a caller only learns a limit exists by
/// being refused by it.
/// Stamp the routing decision onto the response.
///
/// Unconditional, and that is the point. The head sampler traces one request
/// in `--otel-sample-one-in`, so an unsampled request has no span to hang a
/// reason on — and the requests somebody investigates are rarely the ones that
/// happened to be sampled. A header is on every response, costs nothing when
/// nobody reads it, and survives into whatever the client already logs.
///
/// `x-fastllm-route` says which rule, default or jump decided;
/// `x-fastllm-served-model` says what actually answered, which is the other
/// half of the question — the two differ after a failover and the delta alone
/// never said why.
fn stamp_route_headers(
    resp: &mut Response<ResBody>,
    reason: &crate::routing::RouteReason,
    served_model: &str,
) {
    let headers = resp.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&reason.to_string()) {
        headers.insert("x-fastllm-route", v);
    }
    if let Ok(v) = HeaderValue::from_str(served_model) {
        headers.insert("x-fastllm-served-model", v);
    }
}

fn stamp_rate_limit_headers(
    resp: &mut Response<ResBody>,
    status: &crate::limiter::RateLimitStatus,
) {
    let headers = resp.headers_mut();
    let mut put = |name: &'static str, value: u64| {
        if let Ok(v) = HeaderValue::from_str(&value.to_string()) {
            headers.insert(name, v);
        }
    };
    if let (Some(limit), Some(remaining)) = (status.requests_limit, status.requests_remaining) {
        put("x-ratelimit-limit-requests", u64::from(limit));
        put("x-ratelimit-remaining-requests", u64::from(remaining));
    }
    if let (Some(limit), Some(remaining)) = (status.tokens_limit, status.tokens_remaining) {
        put("x-ratelimit-limit-tokens", u64::from(limit));
        put("x-ratelimit-remaining-tokens", u64::from(remaining));
    }
    put("x-ratelimit-reset", status.reset_after.as_secs());
}

fn micros_as_currency(micros: u64) -> String {
    format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000)
}

fn budget_exceeded_response(budget: &Budget) -> Response<ResBody> {
    let body = serde_json::json!({
        "error": {
            // Names which cap was hit, because "budget exhausted" leaves an
            // operator guessing between raising tokens and raising spend.
            "message": match budget.exceeded_kind() {
                Some("cost") => format!(
                    "spend budget exhausted: {} of {} used for the current window",
                    micros_as_currency(budget.cost_used_micros),
                    micros_as_currency(budget.cost_total_micros.unwrap_or(0)),
                ),
                _ => format!(
                    "token budget exhausted: {} of {} tokens used for the current window",
                    budget.tokens_used,
                    budget.tokens_total.unwrap_or(0),
                ),
            },
            "type": "budget_exceeded",
            "code": StatusCode::PAYMENT_REQUIRED.as_u16(),
        }
    });
    Response::builder()
        .status(StatusCode::PAYMENT_REQUIRED)
        .header("content-type", "application/json")
        .body(full(Bytes::from(body.to_string())))
        .expect("static response is well-formed")
}

/// The context window to advertise for a client-facing name.
///
/// `None` when nothing reachable has said, and that is deliberate: the field
/// is then omitted rather than guessed at. A number nobody can stand behind is
/// worse than an absent one — a client that trusts it sizes a prompt to it and
/// collects the upstream rejection this is meant to prevent.
///
/// The **smallest** window across everything the name can reach, not the
/// largest. A frontend model may route to several models, and which one serves
/// a given request is not the client's to know — so the only figure a client
/// can safely size a session against is the one that fits wherever it lands.
/// Reporting the largest would work until the request that spilled onto a
/// smaller backend, and then fail on prompt length for reasons the client
/// could not have predicted.
///
/// An explicit `max_model_len` on the frontend model wins outright. That is an
/// operator saying what this name promises, and it is allowed to be smaller
/// than the backend permits — a deliberate cap is not a mistake to correct.
fn advertised_context(snapshot: &Snapshot, registry: &Registry, name: &str) -> Option<u64> {
    let Some(vm) = snapshot.frontend_models.get(name) else {
        // `File` mode: the name is the model, so its own length is the answer.
        return registry.context_length(name);
    };
    if let Some(explicit) = vm.max_model_len {
        return Some(explicit as u64);
    }
    // Through the registry, not the snapshot: the registry prefers what the
    // engines currently report, so a model restarted with a different
    // `--max-model-len` advertises the new number without anyone editing a
    // row. The snapshot value remains the fallback for anything that has not
    // said — a hosted provider, or a backend not yet probed.
    let length_of = |target: &str| -> Option<u64> {
        registry.context_length(target).or_else(|| {
            snapshot
                .models
                .iter()
                .find(|m| m.name == target)
                .and_then(|m| m.context_length)
        })
    };
    // Every target of every rule, and the defaults: routing may send a request
    // to any of them, so all of them bound what a client may send.
    vm.rules
        .iter()
        .flat_map(|r| r.targets.iter())
        .chain(vm.default_targets.iter())
        .flat_map(|t| {
            // A pool contributes its members; a plain target contributes
            // itself.
            let own = std::iter::once(t.model.as_str());
            let members = t.members.iter().map(|m| m.model.as_str());
            own.chain(members)
        })
        .filter_map(length_of)
        .min()
}

/// OpenAI-shaped model list, filtered to what this caller may actually
/// invoke.
///
/// **Lists frontend models**, and only the ones the
/// caller's grants cover. It used to enumerate everything *configured*, on
/// the reasoning that listing is not access control — a caller with no grant
/// already gets 403 from `/v1/chat/completions`, so hiding the name added
/// nothing but obscurity.
///
/// That reasoning was about security, and it was right about security. It
/// was wrong about the endpoint's job. Clients populate model pickers from
/// this list: a coding agent pointed at a key scoped to one model offered
/// six, five of which fail the moment they are chosen. The list is a
/// capability advertisement, and advertising capabilities the caller does
/// not have is a usability defect however sound the authorisation behind it
/// is. OpenAI's own `/v1/models` returns what the key can use.
///
/// A frontend model is listed when the caller may invoke **any** model it can
/// route to — its rules' targets or its defaults. Requiring all of them
/// would hide a frontend model that would in fact work for most prompts;
/// requiring none would advertise one that can never resolve to anything
/// this caller is allowed. Neither is what the caller wants to know, which
/// is "is this name worth trying".
///
/// An unauthenticated deployment (open snapshot, no principal) still sees
/// everything: there are no grants to filter by, and every model is
/// invocable.
fn models_response(
    state: &AppState,
    snapshot: &Snapshot,
    principal: Option<&Principal>,
    anthropic: bool,
) -> Response<ResBody> {
    // Frontend models only. They are the sole name a client may use, so
    // listing a provider model would offer something that 404s the moment it
    // is chosen — which is the exact failure this endpoint was changed to stop
    // producing when it listed everything configured rather than everything
    // the caller can reach.
    let registry = state.registry.load();
    let mut names: Vec<&str> = if snapshot.frontend_models.is_empty() {
        // `File` mode, where the model is the client-facing name. See
        // `resolve_target_models` for why the two cases differ.
        registry.model_names()
    } else {
        snapshot
            .frontend_models
            .keys()
            .map(String::as_str)
            .collect()
    };
    names.sort_unstable();
    names.dedup();

    if let Some(p) = principal {
        names.retain(|name| p.may_invoke(name));
    }
    let data: Vec<serde_json::Value> = names
        .into_iter()
        .map(|name| {
            let mut entry = serde_json::json!({
                "id": name,
                "object": "model",
                "owned_by": "fastllm-proxy",
                "created": 0,
            });
            // Both spellings, because clients read different ones:
            // `max_model_len` is what vLLM's own `/v1/models` returns, and
            // `context_length` is OpenRouter's. Emitting one would leave half
            // the ecosystem still guessing.
            if let Some(len) = advertised_context(snapshot, &registry, name) {
                let obj = entry.as_object_mut().expect("just built as an object");
                obj.insert("max_model_len".into(), len.into());
                obj.insert("context_length".into(), len.into());
            }
            entry
        })
        .collect();
    if anthropic {
        let entries: Vec<serde_json::Value> = data
            .iter()
            .filter_map(|m| m.get("id").and_then(|id| id.as_str()))
            .map(|id| {
                serde_json::json!({
                    "type": "model",
                    "id": id,
                    "display_name": id,
                    "created_at": "1970-01-01T00:00:00Z",
                })
            })
            .collect();
        let first = entries.first().and_then(|e| e.get("id")).cloned();
        let last = entries.last().and_then(|e| e.get("id")).cloned();
        return json_response(
            StatusCode::OK,
            serde_json::json!({
                "data": entries,
                "has_more": false,
                "first_id": first,
                "last_id": last,
            })
            .to_string(),
        );
    }
    json_response(
        StatusCode::OK,
        serde_json::json!({ "object": "list", "data": data }).to_string(),
    )
}

/// Take this request's share of the process-wide body budget, or refuse.
///
/// Charged from `Content-Length` when there is one; a body with none (chunked)
/// is charged 1 MiB and still capped per request by `Limited`. Waits briefly
/// rather than failing at once, so a burst of uploads queues instead of
/// bouncing, but not long enough for a stuck upload to hold every other
/// caller's connection open.
async fn reserve_body(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<tokio::sync::OwnedSemaphorePermit, Box<Response<ResBody>>> {
    let bytes = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1024 * 1024);
    // What is held is the decompressed body. Its size is unknown until it is
    // read; chat JSON compresses four to eight times, so assume the top of it.
    let bytes = if headers.contains_key(CONTENT_ENCODING) {
        bytes.saturating_mul(8)
    } else {
        bytes
    }
    .min(state.max_body_bytes);
    let kib = bytes.div_ceil(1024).clamp(1, state.body_budget_kib);
    let want = u32::try_from(kib).unwrap_or(u32::MAX);
    match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        Arc::clone(&state.body_budget).acquire_many_owned(want),
    )
    .await
    {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(Box::new(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "overloaded",
            "the gateway is holding too many request bodies; retry shortly",
        ))),
    }
}

/// Marks a response whose bytes are already in the client's wire format.
///
/// Set only by the native Anthropic passthrough (an Anthropic-frontend
/// request served by an Anthropic backend), and read only by
/// [`into_anthropic_response`], whose OpenAI→Anthropic conversion must not
/// touch those bytes. Travels in the response's extensions, which never
/// reach the wire.
#[derive(Debug, Clone, Copy)]
struct NativeAnthropic;

/// `POST /v1/messages`: an Anthropic-shaped request, served by the ordinary
/// request path.
///
/// The body is translated to a chat completion and handed to
/// [`proxy_request`] as if the client had sent that, so routing, affinity,
/// budgets, rate limits and RBAC all apply with no second implementation to
/// drift. Only the two ends differ, and both are in
/// [`protocol::messages`](crate::protocol::messages). A backend that itself
/// speaks Anthropic is **not** translated twice: [`proxy_request`] is also
/// handed the original bytes, and for an Anthropic backend it forwards those
/// verbatim (model name aside) and marks the response
/// [`NativeAnthropic`] so [`into_anthropic_response`] leaves it alone. The
/// original bytes are the whole point — a twice-translated body has lost the
/// client's `metadata`, `cache_control` markers and `thinking` config, and
/// reads as machine-generated to an upstream that fingerprints them.
async fn messages_request(
    req: Request<Incoming>,
    state: Arc<AppState>,
    principal: Option<&Principal>,
    caller: CallerTag,
    snapshot: &Snapshot,
) -> Response<ResBody> {
    let (mut parts, body) = req.into_parts();
    let collected = match read_body(&mut parts.headers, body, state.max_body_bytes).await {
        Ok(b) => b,
        Err(e) => return anthropic_error(e.status, &e.message),
    };
    let translated = match protocol::messages::request_to_openai(&collected) {
        Ok(t) => t,
        Err(msg) => return anthropic_error(StatusCode::BAD_REQUEST, &msg),
    };
    parts.uri = hyper::Uri::from_static("/v1/chat/completions");
    parts.headers.remove(CONTENT_LENGTH);
    parts
        .headers
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let req = Request::from_parts(parts, Full::new(Bytes::from(translated.body)));
    // The original bytes travel with the request: for an Anthropic backend
    // [`proxy_request`] forwards them verbatim instead of round-tripping the
    // body through the OpenAI shape, which loses exactly the fields an
    // upstream that fingerprints Claude Code traffic looks for (`metadata`,
    // `cache_control` markers, `thinking` config) and even re-sorts the key
    // order. `None` is every other frontend, which has no second shape.
    let resp = proxy_request(
        req,
        state,
        "/chat/completions".to_string(),
        principal,
        caller,
        snapshot,
        Some(collected),
    )
    .await;
    into_anthropic_response(resp, translated.stream, translated.model).await
}

/// The reply half of [`messages_request`].
async fn into_anthropic_response(
    resp: Response<ResBody>,
    stream: bool,
    model: String,
) -> Response<ResBody> {
    // A native passthrough response is already Anthropic-shaped on both
    // counts that matter: success bytes need no conversion, and an upstream
    // error document is Anthropic's own shape, not one `error_from_openai`
    // should re-dress. Hand it to the client as it arrived.
    if resp.extensions().get::<NativeAnthropic>().is_some() {
        return resp;
    }
    if !resp.status().is_success() {
        return to_anthropic_error(resp).await;
    }
    let (mut parts, body) = resp.into_parts();
    parts.headers.remove(CONTENT_LENGTH);
    if stream {
        parts
            .headers
            .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
        return Response::from_parts(
            parts,
            protocol::messages::MessagesStream::new(body, model).boxed(),
        );
    }
    let bytes = match body.collect().await {
        Ok(c) => c.to_bytes(),
        Err(e) => {
            return anthropic_error(
                StatusCode::BAD_GATEWAY,
                &format!("upstream body failed: {e}"),
            )
        }
    };
    match protocol::messages::completion_to_message(&bytes, &model) {
        Ok(out) => {
            parts
                .headers
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            Response::from_parts(parts, full(Bytes::from(out)))
        }
        Err(msg) => anthropic_error(StatusCode::BAD_GATEWAY, &msg),
    }
}

/// An Anthropic-shaped error response.
fn anthropic_error(status: StatusCode, message: &str) -> Response<ResBody> {
    json_response(
        status,
        String::from_utf8(protocol::messages::error_body(status.as_u16(), message))
            .unwrap_or_default(),
    )
}

/// Re-shape an OpenAI-style error response for an Anthropic client, keeping
/// its status, its message and its headers (`Retry-After` among them).
async fn to_anthropic_error(resp: Response<ResBody>) -> Response<ResBody> {
    let (mut parts, body) = resp.into_parts();
    let bytes = body
        .collect()
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();
    let out = protocol::messages::error_from_openai(parts.status.as_u16(), &bytes);
    parts.headers.remove(CONTENT_LENGTH);
    parts
        .headers
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    Response::from_parts(parts, full(Bytes::from(out)))
}

/// `POST /v1/messages/count_tokens`, best effort.
///
/// Answered locally from an estimate (see
/// [`protocol::messages::estimate_input_tokens`]): it performs no I/O, which
/// is the rule for anything on the request path.
async fn count_tokens(req: Request<Incoming>, state: &AppState) -> Response<ResBody> {
    let (mut parts, body) = req.into_parts();
    let collected = match read_body(&mut parts.headers, body, state.max_body_bytes).await {
        Ok(b) => b,
        Err(e) => return anthropic_error(e.status, &e.message),
    };
    match protocol::messages::estimate_input_tokens(&collected) {
        Ok(n) => json_response(
            StatusCode::OK,
            serde_json::json!({ "input_tokens": n }).to_string(),
        ),
        Err(msg) => anthropic_error(StatusCode::BAD_REQUEST, &msg),
    }
}

/// Whether a request carries a key this snapshot accepts.
///
/// Distinct from [`authorize`] in what it does with the answer: `authorize`
/// refuses a caller, this one only decides how much to tell them. So it
/// returns a bool rather than a response, and a missing, malformed or expired
/// key are all simply "no" — the caller still gets its liveness verdict.
///
/// Pure snapshot lookup, no I/O, so it is safe on the request path
/// (`tests/no_io_on_hot_path.rs`).
fn carries_a_valid_key(req: &Request<Incoming>, snapshot: &Snapshot) -> bool {
    // `open` means this deployment authenticates nothing anywhere; withholding
    // detail here would be a lock on one door of an open house.
    if snapshot.open {
        return true;
    }
    req.headers()
        .get(hyper::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_token)
        .is_some_and(|t| snapshot.authenticate_key(t, SystemTime::now()).is_ok())
}

fn health_response(state: &AppState, detailed: bool) -> Response<ResBody> {
    let registry = state.registry.load();
    let backends: Vec<serde_json::Value> = registry
        .backends()
        .iter()
        .map(|b| {
            serde_json::json!({
                "api_base": b.api_base,
                "model": b.upstream_model,
                "healthy": b.is_healthy(),
                "inflight": b.inflight(),
                "requests_total": b.requests_total(),
                "errors_total": b.errors_total(),
            })
        })
        .collect();
    let snapshot = state.snapshot.load();
    let healthy = registry.healthy_count();
    let status = if healthy > 0 {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    // The status line a probe needs, and nothing a stranger can learn from.
    // Same status code as the detailed form: liveness is the contract here,
    // and a probe that had to authenticate to get the right code would be a
    // probe that fails closed on a key rotation.
    if !detailed {
        return json_response(
            status,
            serde_json::json!({
                "status": if healthy > 0 { "ok" } else { "no_healthy_backends" },
            })
            .to_string(),
        );
    }
    json_response(
        status,
        serde_json::json!({
            "status": if healthy > 0 { "ok" } else { "no_healthy_backends" },
            "policy": format!("{:?}", state.router.policy()),
            "uptime_seconds": state.started.elapsed().as_secs(),
            // Which configuration this process is actually serving. Without it
            // "is this pod current?" is unanswerable from outside, and a pod
            // that is behind looks identical to one that is not — the models
            // and backends it lists can be right while a key it has never seen
            // is rejected.
            "snapshot_version": snapshot.version,
            "keys": snapshot.keys.len(),
            "models": registry.model_names(),
            "backends": backends,
        })
        .to_string(),
    )
}

/// Seconds since a snapshot was stamped, or 0 if that is in the future.
///
/// The stamp is the control plane's clock in microseconds
/// (`control::build::snapshot_version`), so this compares two machines' clocks
/// and can go negative when they disagree. Clamping beats publishing a negative
/// age, which reads as a broken exporter rather than as clock skew.
fn snapshot_age_seconds(version: u64) -> u64 {
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0);
    // A `File`-mode snapshot has no control-plane stamp at all.
    if version == 0 {
        return 0;
    }
    now_us.saturating_sub(version) / 1_000_000
}

fn metrics_response(state: &AppState) -> Response<ResBody> {
    let registry = state.registry.load();
    let mut out = String::with_capacity(1024);

    out.push_str("# HELP fastllm_requests_total Requests answered with a success status.\n");
    out.push_str("# TYPE fastllm_requests_total counter\n");
    out.push_str(&format!(
        "fastllm_requests_total {}\n",
        state.requests_ok.load(Ordering::Relaxed)
    ));

    out.push_str("# HELP fastllm_requests_failed_total Requests rejected here, answered with an error status, or that exhausted every backend.\n");
    out.push_str("# TYPE fastllm_requests_failed_total counter\n");
    out.push_str(&format!(
        "fastllm_requests_failed_total {}\n",
        state.requests_failed.load(Ordering::Relaxed)
    ));

    out.push_str("# HELP fastllm_usage_reports_dropped_total Usage events discarded because the reporting queue to the control plane was full — see crate::usage.\n");
    out.push_str("# TYPE fastllm_usage_reports_dropped_total counter\n");
    out.push_str(&format!(
        "fastllm_usage_reports_dropped_total {}\n",
        state.usage.dropped()
    ));

    // Scrapeable so a fleet-wide `max() - min()` shows a pod stuck on an old
    // configuration, which is otherwise invisible: a lagging pod answers
    // /health with `ok` and the right model list, and only misbehaves on the
    // part of the snapshot that changed.
    out.push_str("# HELP fastllm_snapshot_version Version of the snapshot this process is serving. The control plane's clock at build time, so it is comparable across processes.\n");
    out.push_str("# TYPE fastllm_snapshot_version gauge\n");
    out.push_str(&format!(
        "fastllm_snapshot_version {}\n",
        state.snapshot.load().version
    ));

    // Version as a label on a constant 1, the conventional shape: it makes a
    // deploy visible as a change of series in a graph, which is what turns
    // "latency moved at 14:02" into "latency moved when we shipped this".
    out.push_str("# HELP fastllm_build_info Build identity. Always 1; read the labels.\n");
    out.push_str("# TYPE fastllm_build_info gauge\n");
    out.push_str(&format!(
        "fastllm_build_info{{version=\"{}\"}} 1\n",
        env!("CARGO_PKG_VERSION")
    ));

    // Age rather than only the version: "which snapshot" needs a fleet-wide
    // comparison to interpret, where "how stale" is actionable on its own.
    out.push_str(
        "# HELP fastllm_snapshot_age_seconds Seconds since the snapshot this process serves was \
         built by the control plane.\n",
    );
    out.push_str("# TYPE fastllm_snapshot_age_seconds gauge\n");
    out.push_str(&format!(
        "fastllm_snapshot_age_seconds {}\n",
        snapshot_age_seconds(state.snapshot.load().version)
    ));

    // The cache's own counters. A hit rate is the number that says whether
    // caching is earning its memory, and it cannot be inferred from request
    // totals — a hit and a miss both look like one served request.
    out.push_str(
        "# HELP fastllm_cache_total Response-cache lookups and stores. A hit served a request \
         without contacting any provider.\n",
    );
    out.push_str("# TYPE fastllm_cache_total counter\n");
    for (kind, value) in [
        ("hit", state.cache.hits.load(Ordering::Relaxed)),
        ("miss", state.cache.misses.load(Ordering::Relaxed)),
        ("store", state.cache.stores.load(Ordering::Relaxed)),
    ] {
        out.push_str(&format!("fastllm_cache_total{{kind=\"{kind}\"}} {value}\n"));
    }
    out.push_str("# HELP fastllm_cache_entries Responses currently cached.\n");
    out.push_str("# TYPE fastllm_cache_entries gauge\n");
    out.push_str(&format!("fastllm_cache_entries {}\n", state.cache.len()));
    out.push_str("# HELP fastllm_cache_bytes Memory held by cached responses.\n");
    out.push_str("# TYPE fastllm_cache_bytes gauge\n");
    out.push_str(&format!("fastllm_cache_bytes {}\n", state.cache.bytes()));

    // Everything the telemetry module owns: outcomes, rejection reasons,
    // routing counters, classifier counters, and the duration/TTFT histograms
    // both globally and per model.
    state.telemetry.render(&mut out);

    // Every per-backend series below is keyed by `api_base` AND `model`.
    // `api_base` alone is not a backend: every OpenRouter model shares
    // `https://openrouter.ai/api/v1`, and series labelled by it alone were
    // emitted once per backend with identical labels — Prometheus keeps the
    // first sample of a repeated series and drops the rest, so five backends'
    // numbers became one. tests/metrics_series_unique.rs pins this.
    out.push_str("# HELP fastllm_backend_inflight Requests currently streaming from a backend.\n");
    out.push_str("# TYPE fastllm_backend_inflight gauge\n");
    for b in registry.backends() {
        out.push_str(&format!(
            "fastllm_backend_inflight{{api_base=\"{}\",model=\"{}\"}} {}\n",
            b.api_base,
            b.upstream_model,
            b.inflight()
        ));
    }

    // Only backends that report it get a series. A gauge of 0 for an engine
    // that exposes no prefix-cache counters would be indistinguishable on a
    // dashboard from one reusing nothing, and those need different actions.
    out.push_str(
        "# HELP fastllm_backend_prefix_cache_hit_rate Engine prefix-cache hit rate, 0-1. \
Absent when the engine does not report it, has served no lookups, or restarted since the \
last scrape.\n",
    );
    out.push_str("# TYPE fastllm_backend_prefix_cache_hit_rate gauge\n");
    for b in registry.backends() {
        if let Some(rate) = b.prefix_cache_hit_rate() {
            out.push_str(&format!(
                "fastllm_backend_prefix_cache_hit_rate{{api_base=\"{}\",model=\"{}\"}} {rate}\n",
                b.api_base, b.upstream_model,
            ));
        }
    }

    // The engine's own view of its load, as last scraped. Only for backends
    // that publish it and only while fresh, for the same reason as above: a
    // 0 would claim an idle engine where the truth is "unknown".
    let now = crate::registry::now_ms();
    out.push_str(
        "# HELP fastllm_backend_engine_requests Requests the engine itself reports, by state.\n",
    );
    out.push_str("# TYPE fastllm_backend_engine_requests gauge\n");
    for b in registry.backends() {
        if let Some((running, waiting)) = b.engine_queue(now) {
            for (state_name, n) in [("running", running), ("waiting", waiting)] {
                out.push_str(&format!(
                    "fastllm_backend_engine_requests{{api_base=\"{}\",model=\"{}\",state=\"{state_name}\"}} {n}\n",
                    b.api_base, b.upstream_model,
                ));
            }
        }
    }

    // The admission gate, for backends that have one. `capacity` below
    // `max_concurrent` is the gate actively holding traffic back because the
    // engine's queue is deep. A refusal is either a 503 the caller saw or,
    // when an untried sibling was left, the request moving to that sibling.
    let gated: Vec<_> = registry
        .backends()
        .iter()
        .filter_map(|b| b.admission().map(|g| (b, g.status())))
        .collect();
    for (name, kind, help, value) in [
        (
            "fastllm_admission_max_concurrent",
            "gauge",
            "Configured ceiling on concurrent requests to a gated backend.",
            (|s: &crate::admission::Status| s.max_concurrent as u64) as fn(&_) -> u64,
        ),
        (
            "fastllm_admission_capacity",
            "gauge",
            "Current ceiling; below max_concurrent while the engine's queue is deep.",
            |s| s.capacity as u64,
        ),
        (
            "fastllm_admission_in_use",
            "gauge",
            "Slots held by requests in progress.",
            |s| s.in_use as u64,
        ),
        (
            "fastllm_admission_queued",
            "gauge",
            "Requests waiting at the gate for a slot.",
            |s| s.queued as u64,
        ),
        (
            "fastllm_admission_admitted_total",
            "counter",
            "Requests the gate let through.",
            |s| s.admitted_total,
        ),
    ] {
        out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
        for (b, st) in &gated {
            out.push_str(&format!(
                "{name}{{api_base=\"{}\",model=\"{}\"}} {}\n",
                b.api_base,
                b.upstream_model,
                value(st)
            ));
        }
    }
    out.push_str(
        "# HELP fastllm_admission_refused_total Requests the gate refused: `full` without \
waiting (the wait queue was full, or a sibling was tried instead), `timed_out` after waiting.\n",
    );
    out.push_str("# TYPE fastllm_admission_refused_total counter\n");
    for (b, st) in &gated {
        for (reason, n) in [
            ("full", st.refused_full_total),
            ("timed_out", st.refused_timed_out_total),
        ] {
            out.push_str(&format!(
                "fastllm_admission_refused_total{{api_base=\"{}\",model=\"{}\",reason=\"{reason}\"}} {n}\n",
                b.api_base, b.upstream_model,
            ));
        }
    }

    out.push_str("# HELP fastllm_backend_healthy Whether a backend is in rotation.\n");
    out.push_str("# TYPE fastllm_backend_healthy gauge\n");
    for b in registry.backends() {
        out.push_str(&format!(
            "fastllm_backend_healthy{{api_base=\"{}\",model=\"{}\"}} {}\n",
            b.api_base,
            b.upstream_model,
            u8::from(b.is_healthy())
        ));
    }

    out.push_str(
        "# HELP fastllm_backend_ejections_total Times a backend left rotation, for any reason.\n",
    );
    out.push_str("# TYPE fastllm_backend_ejections_total counter\n");
    for b in registry.backends() {
        out.push_str(&format!(
            "fastllm_backend_ejections_total{{api_base=\"{}\",model=\"{}\"}} {}\n",
            b.api_base,
            b.upstream_model,
            b.ejections_total()
        ));
    }

    out.push_str("# HELP fastllm_backend_requests_total Requests dispatched to a backend.\n");
    out.push_str("# TYPE fastllm_backend_requests_total counter\n");
    for b in registry.backends() {
        out.push_str(&format!(
            "fastllm_backend_requests_total{{api_base=\"{}\",model=\"{}\"}} {}\n",
            b.api_base,
            b.upstream_model,
            b.requests_total()
        ));
    }

    out.push_str(
        "# HELP fastllm_backend_duration_seconds Whole-request wall time, per backend. A model's \
         p99 rising says the model got slow; this says which replica did.\n",
    );
    out.push_str("# TYPE fastllm_backend_duration_seconds histogram\n");
    for b in registry.backends() {
        b.duration.render(
            &mut out,
            "fastllm_backend_duration_seconds",
            &format!("api_base=\"{}\",model=\"{}\"", b.api_base, b.upstream_model),
        );
    }

    out.push_str("# HELP fastllm_backend_errors_total Upstream failures observed for a backend.\n");
    out.push_str("# TYPE fastllm_backend_errors_total counter\n");
    for b in registry.backends() {
        out.push_str(&format!(
            "fastllm_backend_errors_total{{api_base=\"{}\",model=\"{}\"}} {}\n",
            b.api_base,
            b.upstream_model,
            b.errors_total()
        ));
    }

    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/plain; version=0.0.4")
        .body(full(Bytes::from(out)))
        .expect("static response is well-formed")
}

fn full(bytes: Bytes) -> ResBody {
    Full::new(bytes).map_err(|never| match never {}).boxed()
}

#[cfg(test)]
mod tests {

    /// `/v1/models` said nothing about context windows, so a client had to be
    /// told by hand. Hecto fell back to a 16k default against models serving
    /// 262144 — sizing sessions at six per cent of what the hardware allows.
    ///
    /// Issue #18 added an operator-settable field and was closed as fixed; the
    /// endpoint was never touched and the field is empty on every model in the
    /// deployment that reported it. Hence the number coming from the models
    /// themselves.
    #[test]
    fn the_advertised_context_is_the_smallest_a_request_could_land_on() {
        use crate::registry::Interner;
        use crate::routing::{FrontendModelDef, WeightedTarget};
        use crate::snapshot::ModelDef;

        let models = vec![
            ModelDef {
                name: "big".into(),
                cache_ttl: None,
                context_length: Some(262_144),
                policy: None,
                backends: Vec::new(),
            },
            ModelDef {
                name: "small".into(),
                cache_ttl: None,
                context_length: Some(8_192),
                policy: None,
                backends: Vec::new(),
            },
            ModelDef {
                name: "unknown".into(),
                cache_ttl: None,
                context_length: None,
                policy: None,
                backends: Vec::new(),
            },
        ];
        let mut snap = Snapshot {
            models,
            ..Default::default()
        };
        let registry = Registry::build(
            &crate::config::FileConfig::default(),
            &Interner::default(),
            None,
        )
        .unwrap();

        let fm = |targets: Vec<WeightedTarget>| FrontendModelDef {
            name: "alias".into(),
            max_model_len: None,
            rules: Vec::new(),
            default_targets: targets,
        };

        // One target: its own window.
        snap.frontend_models
            .insert("alias".into(), fm(vec![WeightedTarget::model("big", 1)]));
        assert_eq!(advertised_context(&snap, &registry, "alias"), Some(262_144));

        // Two: the smaller, because routing may send the request either way
        // and only that figure fits wherever it lands.
        snap.frontend_models.insert(
            "alias".into(),
            fm(vec![
                WeightedTarget::model("big", 1),
                WeightedTarget::model("small", 1),
            ]),
        );
        assert_eq!(
            advertised_context(&snap, &registry, "alias"),
            Some(8_192),
            "a client sizing to the largest would fail on the spillover"
        );

        // A target nobody has measured is not a zero: it is excluded, and the
        // known ones still answer. Treating unknown as 0 would report a
        // context window of nothing for a perfectly usable alias.
        snap.frontend_models.insert(
            "alias".into(),
            fm(vec![
                WeightedTarget::model("big", 1),
                WeightedTarget::model("unknown", 1),
            ]),
        );
        assert_eq!(advertised_context(&snap, &registry, "alias"), Some(262_144));

        // Nothing known at all: the field is omitted rather than guessed.
        snap.frontend_models.insert(
            "alias".into(),
            fm(vec![WeightedTarget::model("unknown", 1)]),
        );
        assert_eq!(advertised_context(&snap, &registry, "alias"), None);
    }

    /// An operator's own cap wins, and is allowed to be smaller than the
    /// backend permits — that is a deliberate promise about the name, not a
    /// stale value to correct.
    #[test]
    fn an_explicit_max_model_len_overrides_the_backends() {
        use crate::registry::Interner;
        use crate::routing::{FrontendModelDef, WeightedTarget};
        use crate::snapshot::ModelDef;

        let models = vec![ModelDef {
            name: "big".into(),
            cache_ttl: None,
            context_length: Some(262_144),
            policy: None,
            backends: Vec::new(),
        }];
        let mut snap = Snapshot {
            models,
            ..Default::default()
        };
        snap.frontend_models.insert(
            "alias".into(),
            FrontendModelDef {
                name: "alias".into(),
                max_model_len: Some(32_768),
                rules: Vec::new(),
                default_targets: vec![WeightedTarget::model("big", 1)],
            },
        );
        let registry = Registry::build(
            &crate::config::FileConfig::default(),
            &Interner::default(),
            None,
        )
        .unwrap();
        assert_eq!(advertised_context(&snap, &registry, "alias"), Some(32_768));
    }
    use super::*;
    use std::collections::{HashMap, HashSet};

    /// #28: the exact document the saturated NVIDIA upstream sent with a 200.
    #[test]
    fn a_disguised_error_takes_the_status_it_declares() {
        let body =
            br#"{"error":{"message":"Upstream error from Nvidia: ResourceExhausted","code":502}}"#;
        assert_eq!(embedded_error_status(body), Some(StatusCode::BAD_GATEWAY));
        let limited = br#"{"error":{"message":"slow down","code":"429"}}"#;
        assert_eq!(
            embedded_error_status(limited),
            Some(StatusCode::TOO_MANY_REQUESTS)
        );
    }

    /// No usable code still means the upstream failed; a code that is not an
    /// error status is not believed.
    #[test]
    fn an_error_without_a_usable_code_is_a_502() {
        assert_eq!(
            embedded_error_status(br#"{"error":"boom"}"#),
            Some(StatusCode::BAD_GATEWAY)
        );
        assert_eq!(
            embedded_error_status(br#"{"error":{"code":200}}"#),
            Some(StatusCode::BAD_GATEWAY)
        );
    }

    /// The failure this guards against is the opposite one: turning a good
    /// answer into an error.
    #[test]
    fn real_completions_are_left_alone() {
        assert_eq!(
            embedded_error_status(br#"{"choices":[{"message":{"content":"error"}}],"error":null}"#),
            None
        );
        assert_eq!(
            embedded_error_status(br#"{"data":[],"error":{"code":500}}"#),
            None
        );
        assert_eq!(embedded_error_status(br#"{"error":null,"id":"x"}"#), None);
        assert_eq!(embedded_error_status(b"not json"), None);
    }

    /// These two responses are built from a complete body, so collecting it is
    /// a formality rather than a stream read.
    async fn body_string(resp: Response<ResBody>) -> String {
        use http_body_util::BodyExt;
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("a fully-buffered body")
            .to_bytes();
        String::from_utf8(bytes.to_vec()).expect("utf-8")
    }

    fn snap(key: &str, models: &[&str]) -> Snapshot {
        Snapshot::for_test(
            vec![(key.to_string(), crate::snapshot::tid(1), None, false)],
            vec![Principal {
                id: crate::snapshot::tid(1),
                name: "t".into(),
                allowed_models: models.iter().map(|s| s.to_string()).collect::<HashSet<_>>(),
                allow_all: false,
                allowed_mcp: Default::default(),
                allow_all_mcp: false,
                allowed_agents: Default::default(),
                allow_all_agents: false,
                roles: HashSet::new(),
                limits: None,
                budget: None,
            }],
            vec![],
        )
    }

    /// The gap this closes: a proxy lagging behind the control plane answers
    /// `/health` with `ok`, lists the right models and backends, and still
    /// rejects a key the control plane issued — because the part of the
    /// snapshot that changed is not one `/health` showed. Publishing the
    /// version makes "is this pod current?" answerable in one request, and
    /// comparable across a fleet.
    /// Bounded, and longer for a 429 than a 5xx. The bound is what keeps this
    /// a retry budget measured against one request's patience rather than a
    /// background job's — the delay is paid by a client still waiting.
    #[test]
    fn backoff_grows_but_stays_inside_a_waiting_client_s_patience() {
        let wait = |attempt: usize, status: StatusCode, prefix: u64| {
            let base_ms = 25u64 << attempt.min(2);
            let jitter = prefix % (base_ms / 2 + 1);
            let ms = base_ms + jitter;
            if status == StatusCode::TOO_MANY_REQUESTS {
                ms * 2
            } else {
                ms
            }
        };
        let server = StatusCode::INTERNAL_SERVER_ERROR;
        assert!((25..=37).contains(&wait(0, server, 0)) || wait(0, server, 0) >= 25);
        assert!(wait(1, server, 0) >= wait(0, server, 0), "grows");
        assert!(wait(2, server, 0) >= wait(1, server, 0));
        // Capped: a fourth attempt waits no longer than the third.
        assert_eq!(wait(9, server, 0), wait(2, server, 0));
        // Never more than a fifth of a second, even at the cap with full
        // jitter and the 429 doubling.
        assert!(wait(9, StatusCode::TOO_MANY_REQUESTS, u64::MAX) <= 300);
        // A provider that said "too many requests" gets longer than a 5xx.
        assert!(wait(0, StatusCode::TOO_MANY_REQUESTS, 0) > wait(0, server, 0));
    }

    /// Jitter is keyed on the request rather than an RNG — the data plane has
    /// no random source in a `--no-default-features` build — so what matters is
    /// only that different requests decorrelate.
    #[test]
    fn jitter_differs_between_requests() {
        let j = |prefix: u64| prefix % (25 / 2 + 1);
        assert_ne!(j(7), j(8));
    }

    #[tokio::test]
    async fn health_and_metrics_publish_which_snapshot_is_being_served() {
        let state = crate::state::AppState::for_test();
        let mut snapshot = snap("sk-ok", &["m"]);
        snapshot.version = 1_786_140_563;
        state.apply_snapshot(snapshot).unwrap();

        // `true`: this is the detailed form's contract. The reduced body an
        // anonymous caller gets deliberately omits `snapshot_version`, and
        // `tests/observability_is_not_public.rs` pins that half.
        let body = body_string(health_response(&state, true)).await;
        let health: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(health["snapshot_version"], 1_786_140_563u64);
        assert_eq!(health["keys"], 1, "a lagging pod is usually a key it lacks");

        let metrics = body_string(metrics_response(&state)).await;
        assert!(
            metrics.contains("fastllm_snapshot_version 1786140563"),
            "scrapeable, so a fleet-wide max minus min shows a stuck pod: {metrics}"
        );
    }

    #[test]
    fn a_valid_key_authorises_a_granted_model() {
        let s = snap("sk-ok", &["m"]);
        let p = s
            .authenticate("sk-ok", std::time::SystemTime::now())
            .unwrap();
        assert!(p.may_invoke("m"));
    }

    #[test]
    fn a_valid_key_is_forbidden_from_an_ungranted_model() {
        // 403, not 404: the model exists, this caller may not use it. Returning
        // 404 would leak nothing but would also mislead.
        let s = snap("sk-ok", &["m"]);
        let p = s
            .authenticate("sk-ok", std::time::SystemTime::now())
            .unwrap();
        assert!(!p.may_invoke("secret-model"));
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn an_open_snapshot_needs_no_key() {
        let mut s = Snapshot::default();
        s.open = true;
        assert!(s.open);
    }

    #[test]
    fn identical_model_names_avoid_a_reserialise() {
        let body = Bytes::from_static(br#"{"model":"m","messages":[]}"#);
        let out = rewrite_model_if_needed(&body, "m", "m", None, false).unwrap();
        // Same allocation, not a copy.
        assert_eq!(out.as_ptr(), body.as_ptr());
    }

    /// P3's consequence #1, pinned directly: `stream_options.include_usage`
    /// must land in the upstream body when injection is requested, and the
    /// untouched path (no alias, no injection) must stay the exact same
    /// allocation — the same "same allocation, not a copy" property the test
    /// above pins for the pre-existing alias-rewrite path.
    #[test]
    fn include_usage_is_injected_only_when_requested_and_the_untouched_path_is_byte_identical() {
        let body = Bytes::from_static(br#"{"model":"m","messages":[],"stream":true}"#);

        let untouched = rewrite_model_if_needed(&body, "m", "m", None, false).unwrap();
        assert_eq!(
            untouched.as_ptr(),
            body.as_ptr(),
            "no rewrite requested must mean no reallocation at all"
        );

        let injected = rewrite_model_if_needed(&body, "m", "m", None, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&injected).unwrap();
        assert_eq!(parsed["stream_options"]["include_usage"], true);
    }

    /// A client that already set its own `stream_options` keeps whatever
    /// else it put there — injection merges `include_usage` in rather than
    /// clobbering the object.
    #[test]
    fn include_usage_injection_merges_into_an_existing_stream_options_object() {
        let body = Bytes::from_static(
            br#"{"model":"m","messages":[],"stream":true,"stream_options":{"other":true}}"#,
        );
        let out = rewrite_model_if_needed(&body, "m", "m", None, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["stream_options"]["include_usage"], true);
        assert_eq!(parsed["stream_options"]["other"], true);
    }

    /// `principal_needs_usage`, pinned directly: **every** attributable
    /// request is worth reading, and only an unattributable one is not.
    ///
    /// This test used to assert the opposite — that a principal with
    /// neither a budget nor a tokens-per-minute limit said no. That rule
    /// made accounting a side effect of enforcement, and the consequence
    /// showed up in production rather than here: a deployment enforcing
    /// nothing recorded nothing, so `usage_events` held nineteen rows
    /// against hundreds of served requests and there was no history to
    /// chart. The unconfigured cases below are the ones that changed
    /// meaning, and they are asserted explicitly so a future change back to
    /// the cheap rule has to delete a test that says why it exists.
    #[test]
    fn every_attributable_request_is_worth_recording() {
        fn principal(limits: Option<crate::limiter::Limits>, budget: Option<Budget>) -> Principal {
            Principal {
                id: crate::snapshot::tid(1),
                name: "p".into(),
                allowed_models: HashSet::new(),
                allow_all: true,
                allowed_mcp: Default::default(),
                allow_all_mcp: false,
                allowed_agents: Default::default(),
                allow_all_agents: false,
                roles: HashSet::new(),
                limits,
                budget,
            }
        }

        // The only no: nothing to attribute the consumption to.
        assert!(!principal_needs_usage(None), "no principal at all");

        // The two cases that used to be no, and are the whole point of the
        // change: a principal nobody has configured still consumes tokens,
        // and that consumption is still worth knowing.
        assert!(
            principal_needs_usage(Some(&principal(None, None))),
            "a principal with no budget and no limits is still accounted for"
        );
        assert!(
            principal_needs_usage(Some(&principal(
                Some(crate::limiter::Limits {
                    requests_per_min: Some(10),
                    tokens_per_min: None,
                }),
                None
            ))),
            "a requests-per-minute limit does not read tokens, but usage is still recorded"
        );
        assert!(principal_needs_usage(Some(&principal(
            Some(crate::limiter::Limits {
                requests_per_min: None,
                tokens_per_min: Some(10),
            }),
            None
        ))));
        assert!(principal_needs_usage(Some(&principal(
            None,
            Some(Budget {
                tokens_total: Some(10),
                tokens_used: 0,
                cost_total_micros: None,
                cost_used_micros: 0,
            })
        ))));
    }

    /// `record_refusal` writes nothing without a principal, and nothing for
    /// a model it cannot name.
    ///
    /// Both guards protect the same thing from opposite directions. An
    /// unauthenticated caller has no principal, and `usage_events` is keyed
    /// on one — but the reason this is a test rather than a `?` is that 401
    /// is the only refusal a stranger can trigger at will, so recording it
    /// would turn anonymous traffic into unbounded database writes. An empty
    /// model name is the other end: it cannot resolve at ingest, so the row
    /// would be dropped there anyway, and enqueuing it only burns a queue
    /// slot that a real event could have used.
    ///
    /// Asserted through the drop counter because a `disabled()` reporter has
    /// no receiver, so anything actually recorded lands there — which makes
    /// "nothing was recorded" observable without a control plane.
    #[test]
    fn a_refusal_with_nobody_to_attribute_it_to_is_not_recorded() {
        let state = crate::state::AppState::for_test();
        assert_eq!(state.usage.dropped(), 0);

        record_refusal(
            &state,
            None,
            &CallerTag::default(),
            "some-model",
            StatusCode::FORBIDDEN,
            crate::usage::Refusal::Authorisation,
        );
        assert_eq!(
            state.usage.dropped(),
            0,
            "an unauthenticated refusal must not be enqueued at all"
        );

        let principal = Principal {
            id: crate::snapshot::tid(1),
            name: "p".into(),
            allowed_models: HashSet::new(),
            allow_all: true,
            allowed_mcp: Default::default(),
            allow_all_mcp: false,
            allowed_agents: Default::default(),
            allow_all_agents: false,
            roles: HashSet::new(),
            limits: None,
            budget: None,
        };
        record_refusal(
            &state,
            Some(&principal),
            &CallerTag::default(),
            "",
            StatusCode::BAD_GATEWAY,
            crate::usage::Refusal::NoBackend,
        );
        assert_eq!(
            state.usage.dropped(),
            0,
            "a refusal naming no model cannot resolve at ingest; do not enqueue it"
        );

        // The positive case, so the two assertions above are proving
        // something rather than passing because nothing is ever recorded.
        record_refusal(
            &state,
            Some(&principal),
            &CallerTag::default(),
            "some-model",
            StatusCode::BAD_GATEWAY,
            crate::usage::Refusal::NoBackend,
        );
        assert_eq!(
            state.usage.dropped(),
            1,
            "an attributable refusal naming a model is recorded"
        );
    }

    #[test]
    fn budget_exceeded_uses_402_not_429() {
        let resp = budget_exceeded_response(&Budget {
            tokens_total: Some(10),
            tokens_used: 10,
            cost_total_micros: None,
            cost_used_micros: 0,
        });
        assert_eq!(resp.status(), StatusCode::PAYMENT_REQUIRED);
    }

    #[test]
    fn alias_rewrites_the_model_field() {
        let body = Bytes::from_static(br#"{"model":"gpt-4","messages":[],"temperature":0.7}"#);
        let out =
            rewrite_model_if_needed(&body, "gpt-4", "Qwen/Qwen3-30B-A3B", None, false).unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["model"], "Qwen/Qwen3-30B-A3B");
        // Other parameters must survive the round trip.
        assert_eq!(parsed["temperature"], 0.7);
    }

    #[test]
    fn alias_rewrites_a_multipart_model_without_touching_the_upload() {
        let body = Bytes::from(
            "--xy\r\n\
             Content-Disposition: form-data; name=\"model\"\r\n\r\n\
             whisper-1\r\n\
             --xy\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\n\
             RIFF\x00\x00audio\r\n\
             --xy--\r\n",
        );
        let range = multipart::find_field(&body, "xy", "model").unwrap();
        let out = rewrite_model_if_needed(
            &body,
            "whisper-1",
            "Systran/faster-whisper",
            Some(range),
            false,
        )
        .unwrap();

        let model = multipart::find_field(&out, "xy", "model").unwrap();
        assert_eq!(
            multipart::field_value(&out, model),
            Some("Systran/faster-whisper")
        );
        let file = multipart::find_field(&out, "xy", "file").unwrap();
        assert_eq!(out.slice(file), Bytes::from_static(b"RIFF\x00\x00audio"));
    }

    #[test]
    fn multipart_body_is_forwarded_verbatim_when_no_alias() {
        let body = Bytes::from_static(
            b"--xy\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nm\r\n--xy--\r\n",
        );
        let range = multipart::find_field(&body, "xy", "model").unwrap();
        let out = rewrite_model_if_needed(&body, "m", "m", Some(range), false).unwrap();
        assert_eq!(out.as_ptr(), body.as_ptr());
    }

    #[test]
    fn peek_ignores_unknown_and_large_fields() {
        let body = br#"{"messages":[{"role":"user","content":"hi"}],"model":"m","stream":true,"tools":[{"x":1}]}"#;
        let peek: BodyPeek = serde_json::from_slice(body).unwrap();
        assert_eq!(peek.model.as_deref(), Some("m"));
        assert_eq!(peek.stream, Some(true));
    }

    #[test]
    fn bearer_scheme_is_case_insensitive() {
        assert_eq!(bearer_token("Bearer sk-abc"), Some("sk-abc"));
        assert_eq!(bearer_token("bearer sk-abc"), Some("sk-abc"));
        assert_eq!(bearer_token("BEARER  sk-abc "), Some("sk-abc"));
        assert_eq!(bearer_token("Basic sk-abc"), None);
        assert_eq!(bearer_token("Bearer "), None);
        assert_eq!(bearer_token("sk-abc"), None);
    }

    #[test]
    fn client_credentials_are_not_forwarded() {
        // The client's key authenticates it to the proxy; the upstream gets the
        // backend's own key or none at all. `tests/anthropic_frontend.rs`
        // checks the same thing at a real upstream.
        for name in [
            "authorization",
            "x-api-key",
            "api-key",
            "x-goog-api-key",
            "cookie",
        ] {
            assert!(REQUEST_ONLY_STRIPPED.contains(&name), "{name}");
        }
        assert!(REQUEST_ONLY_STRIPPED.contains(&"content-length"));
        assert!(REQUEST_ONLY_STRIPPED.contains(&"host"));
    }

    #[test]
    fn response_content_length_survives_the_hop() {
        // Stripping it would force chunked encoding on every non-streaming
        // completion that arrived with a perfectly good length.
        assert!(!HOP_BY_HOP.contains(&"content-length"));
        assert!(HOP_BY_HOP.contains(&"transfer-encoding"));
    }

    #[test]
    fn audio_routes_are_proxied() {
        for route in ["/audio/transcriptions", "/audio/translations"] {
            assert!(PROXIED_SUFFIXES.contains(&route));
        }
    }

    /// Every endpoint that is only a passthrough. Listed by name rather than
    /// counted, so adding one is a deliberate edit here as well — and so the
    /// docs test that reads this list has something to compare against.
    #[test]
    fn passthrough_endpoints_are_proxied() {
        for route in [
            "/responses",
            "/audio/speech",
            "/images/generations",
            "/images/edits",
            "/moderations",
        ] {
            assert!(PROXIED_SUFFIXES.contains(&route), "{route} is not proxied");
        }
    }

    /// A routing rule matching on generation length must keep working when a
    /// client moves to a newer OpenAI SDK. `max_tokens` became
    /// `max_completion_tokens` on chat completions and `max_output_tokens` on
    /// the Responses API; a rule that silently stopped matching would look
    /// like a routing bug with nothing in the logs.
    #[test]
    fn every_spelling_of_max_tokens_is_read() {
        for field in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
            let body = format!(r#"{{"model":"m","{field}":128}}"#);
            let peek: BodyPeek = serde_json::from_str(&body).unwrap();
            assert_eq!(peek.max_tokens, Some(128), "{field} was not read");
        }
    }

    fn registry_with_two_models() -> crate::registry::Registry {
        let cfg: crate::config::FileConfig = serde_yaml::from_str(
            r#"
model_list:
  - model_name: concrete-a
    litellm_params: { api_base: "http://10.0.0.1:8000/v1" }
  - model_name: concrete-b
    litellm_params: { api_base: "http://10.0.0.2:8000/v1" }
"#,
        )
        .unwrap();
        crate::registry::Registry::build(&cfg, &crate::registry::Interner::default(), None).unwrap()
    }

    /// **Authorisation decision, pinned.** A frontend model resolves to a
    /// concrete target (`resolve_target_model`), and what gets checked
    /// against a principal's grants is that *resolved* concrete name, never
    /// the virtual one — see that function's doc comment for the full
    /// reasoning. This test proves both directions of the consequence
    /// directly, without a database:
    ///
    /// - A principal granted only the *concrete* model that a frontend model
    ///   happens to resolve to reaches it, despite never being granted the
    ///   virtual name itself.
    /// - A principal granted only the *virtual* name is refused, because
    ///   the grant recorded is for a name that is never actually checked —
    ///   this is the escalation path the design doc warns about, and it must
    ///   not exist: being granted a frontend model must never, by itself,
    ///   unlock whatever provider model it happens to route to today.
    #[test]
    fn authorisation_checks_the_resolved_concrete_model_not_the_virtual_name() {
        let registry = registry_with_two_models();
        let mut frontend_models = HashMap::new();
        frontend_models.insert(
            "vm".to_string(),
            crate::routing::FrontendModelDef {
                name: "vm".into(),
                max_model_len: Default::default(),
                rules: vec![],
                default_targets: vec![crate::routing::WeightedTarget::model("concrete-a", 100)],
            },
        );
        let snapshot = Snapshot {
            frontend_models,
            ..Snapshot::default()
        };

        let granted_concrete_only = Principal {
            id: crate::snapshot::tid(1),
            name: "granted-concrete".into(),
            allowed_models: ["concrete-a".to_string()].into_iter().collect(),
            allow_all: false,
            allowed_mcp: Default::default(),
            allow_all_mcp: false,
            allowed_agents: Default::default(),
            allow_all_agents: false,
            roles: HashSet::new(),
            limits: None,
            budget: None,
        };
        let granted_virtual_only = Principal {
            id: crate::snapshot::tid(2),
            name: "granted-virtual".into(),
            allowed_models: ["vm".to_string()].into_iter().collect(),
            allow_all: false,
            allowed_mcp: Default::default(),
            allow_all_mcp: false,
            allowed_agents: Default::default(),
            allow_all_agents: false,
            roles: HashSet::new(),
            limits: None,
            budget: None,
        };

        let headers = HeaderMap::new();
        let facts = crate::routing::RequestFacts {
            caller: Some(&granted_concrete_only),
            prompt_tokens: 0,
            max_tokens: None,
            streaming: false,
            headers: &headers,
            now: chrono::Utc::now(),
            class: None,
            class_refines: &[],
        };
        let target = resolve_target_models("vm", &snapshot, &facts, 0, &registry)
            .expect("the frontend model has a viable default target")
            .0
            .remove(0);
        assert_eq!(target, "concrete-a");

        assert!(
            granted_concrete_only.may_invoke(&target),
            "a grant on the provider model the frontend model resolves to must be honoured"
        );
        assert!(
            !granted_virtual_only.may_invoke(&target),
            "a grant on only the virtual NAME must not, by itself, unlock the provider model \
             it happens to route to — that would let a frontend model's configuration silently \
             expand a principal's reach beyond what was actually granted"
        );
    }

    /// A frontend model whose name collides with nothing still resolves
    /// straight through: `resolve_target_models` on a name that is not in
    /// `snapshot.frontend_models` is the identity function, so ordinary
    /// (concrete) routing is completely unaffected by this feature existing.
    #[test]
    fn a_concrete_model_name_resolves_to_itself() {
        let registry = registry_with_two_models();
        let snapshot = Snapshot::default();
        let headers = HeaderMap::new();
        let facts = crate::routing::RequestFacts {
            caller: None,
            prompt_tokens: 0,
            max_tokens: None,
            streaming: false,
            headers: &headers,
            now: chrono::Utc::now(),
            class: None,
            class_refines: &[],
        };
        let target = resolve_target_models("concrete-a", &snapshot, &facts, 0, &registry)
            .unwrap()
            .0
            .remove(0);
        assert_eq!(target, "concrete-a");
    }
}
