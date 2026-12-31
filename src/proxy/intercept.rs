//! Requests a client meant for a provider, not for this gateway.
//!
//! A front that opens a connection to `api.anthropic.com` on a device's behalf
//! hands the request here with the origin named in its signed assertion
//! (`crate::trusted`). What this adds is a decision and a record: whether the
//! caller may use the model it names, whether an allowance is left, and what it
//! cost. Everything else is the client's business and passes through unread.
//!
//! **The client's own credential goes along, and only to the origin it was
//! presented to.** That is the opposite of the ordinary path, which strips
//! every client credential, and it is why this is a separate function and not
//! an option on that one: there is no routing, no failover and no second
//! provider in here for a credential to reach by mistake.
//!
//! The bytes are forwarded as they arrived, still compressed if they were.
//! Decompression happens on a copy, to read the model name.

use super::*;
use crate::trusted::{model_allowed, Assertion};
use hyper::header::{ACCEPT_ENCODING, HOST};
use hyper::Uri;

/// What a request says about the model it wants.
#[derive(Debug, PartialEq)]
enum Named {
    Model {
        name: String,
        streaming: bool,
        max_tokens: Option<u64>,
    },
    /// Nothing recognisable. Ordinary for a file upload or a token refresh,
    /// and not something to guess about when models are restricted.
    Nothing,
}

pub(super) async fn forward(
    req: Request<Incoming>,
    state: Arc<AppState>,
    assertion: &Assertion,
) -> Response<ResBody> {
    let anthropic = req.uri().path().starts_with("/v1/messages");
    let resp = match forward_inner(req, state, assertion, anthropic).await {
        Ok(resp) => return resp,
        Err(rejection) => *rejection,
    };
    // A refusal of ours has to be readable by the SDK that will receive it.
    // The provider's own errors already are, and returned above.
    if anthropic {
        to_anthropic_error(resp).await
    } else {
        resp
    }
}

async fn forward_inner(
    req: Request<Incoming>,
    state: Arc<AppState>,
    assertion: &Assertion,
    anthropic: bool,
) -> Result<Response<ResBody>, Box<Response<ResBody>>> {
    let received_at = Instant::now();
    let snapshot = state.snapshot.load_full();
    let (principal, caller) = vouched_principal(assertion, &snapshot)?;

    let origin = assertion.origin.as_deref().unwrap_or_default();
    let uri = target_uri(origin, req.uri()).ok_or_else(|| {
        refuse(
            StatusCode::BAD_REQUEST,
            "invalid_origin",
            "the origin in the caller assertion is not one this gateway will call",
        )
    })?;

    let (parts, body) = req.into_parts();
    let _body_budget = reserve_body(&state, &parts.headers).await?;
    let max = state.max_body_bytes;
    // A throwaway copy of the headers, because `read_body` would otherwise
    // hand back the decompressed body and the original is what goes out.
    let mut no_encoding = HeaderMap::new();
    let wire = read_body(&mut no_encoding, body, max)
        .await
        .map_err(|e| refuse(e.status, e.kind, &e.message))?;
    let plain = match decoded(&parts.headers, &wire, max).await {
        Ok(p) => p.unwrap_or_else(|| wire.clone()),
        // An encoding only the provider reads. With nothing to enforce that is
        // its business; with models restricted it would be a way around them.
        Err(e) if e.status == StatusCode::UNSUPPORTED_MEDIA_TYPE && assertion.models.is_none() => {
            Bytes::new()
        }
        Err(e) => return Err(refuse(e.status, e.kind, &e.message)),
    };

    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let named = named_model(uri.path(), content_type, &plain);
    // Held for the log and the usage row; the body copy is not needed again.
    let plain_len = plain.len();
    drop(plain);

    if let Some(patterns) = &assertion.models {
        let refused = match &named {
            Named::Model { name, .. } => (!model_allowed(patterns, name)).then(|| name.clone()),
            Named::Nothing => {
                (parts.method == Method::POST && !needs_no_model(uri.path())).then(String::new)
            }
        };
        if let Some(name) = refused {
            state
                .telemetry
                .record_rejection(crate::telemetry::Rejection::Unauthorised);
            record_refusal(
                &state,
                principal,
                &caller,
                &name,
                StatusCode::FORBIDDEN,
                crate::usage::Refusal::Authorisation,
            );
            let message = if name.is_empty() {
                "only some models are allowed here, and this request does not say which it uses"
                    .to_string()
            } else {
                format!("model {name:?} is not allowed here")
            };
            return Err(refuse(
                StatusCode::FORBIDDEN,
                "model_access_denied",
                &message,
            ));
        }
    }

    // Only what names a model spends anything. Charging a token refresh or a
    // telemetry post against a request limit would use it up without a single
    // question asked.
    let mut rate_limit_status = None;
    if let Named::Model {
        name, max_tokens, ..
    } = &named
    {
        rate_limit_status = admit(&state, principal, &caller, name, plain_len, *max_tokens)?;
    }

    let mut out = Request::builder().method(parts.method).uri(&uri);
    let headers = out.headers_mut().expect("builder has no error yet");
    for (name, value) in &parts.headers {
        if HOP_BY_HOP.contains(&name.as_str())
            || name == HOST
            || name == CONTENT_LENGTH
            // The usage counts are read off the response as it passes, so it
            // has to arrive uncompressed. Every client copes with that: it is
            // what a server that does not compress looks like.
            || name == ACCEPT_ENCODING
            || name.as_str() == crate::trusted::CALLER_HEADER
        {
            continue;
        }
        headers.append(name.clone(), value.clone());
    }
    let out = out
        .body(Full::new(wire))
        .map_err(|e| refuse(StatusCode::BAD_REQUEST, "invalid_request", &e.to_string()))?;

    let sent =
        tokio::time::timeout(state.upstream_headers_timeout, state.client.request(out)).await;
    let resp = match sent {
        Ok(Ok(resp)) => resp,
        failed => {
            state.requests_failed.fetch_add(1, Ordering::Relaxed);
            state
                .telemetry
                .record_outcome(crate::telemetry::Outcome::Unavailable);
            let why = match failed {
                Ok(Err(e)) => e.to_string(),
                _ => "no response in time".to_string(),
            };
            warn!(%origin, error = %why, "intercepted request failed");
            if let Named::Model { name, .. } = &named {
                record_refusal(
                    &state,
                    principal,
                    &caller,
                    name,
                    StatusCode::BAD_GATEWAY,
                    crate::usage::Refusal::NoBackend,
                );
            }
            return Err(refuse(
                StatusCode::BAD_GATEWAY,
                "upstream_unavailable",
                &format!("{origin} could not be reached"),
            ));
        }
    };

    let status = resp.status();
    state.telemetry.record_upstream_status(status.as_u16());
    if status.is_client_error() || status.is_server_error() {
        state.requests_failed.fetch_add(1, Ordering::Relaxed);
    } else {
        state.requests_ok.fetch_add(1, Ordering::Relaxed);
    }

    let (tracking, timing) = match (named, principal) {
        (
            Named::Model {
                name, streaming, ..
            },
            Some(p),
        ) => {
            let timing = crate::telemetry::RequestTiming::new(
                &state.telemetry,
                &name,
                streaming,
                received_at,
            );
            let tracking = UsageTracking {
                tail: TailBuffer::new(crate::tail_buffer::DEFAULT_CAPACITY),
                anthropic_stream: anthropic.then(protocol::anthropic::StreamUsage::default),
                metrics: state.telemetry.model(&name),
                principal_id: p.id,
                key_id: caller.key_id,
                subject: caller.subject,
                model: name,
                requested_model: None,
                backend_id: None,
                tag: Some(INTERCEPTED_TAG.to_string()),
                status: status.as_u16(),
                reporter: state.usage.clone(),
            };
            (Some(tracking), Some(timing))
        }
        _ => (None, None),
    };

    let (mut parts, body) = resp.into_parts();
    for name in HOP_BY_HOP {
        parts.headers.remove(*name);
    }
    let mut resp = Response::from_parts(
        parts,
        TrackedBody::new(body, None, tracking, timing).boxed(),
    );
    // The provider's own rate-limit headers describe its limit, and the client
    // paces itself by them. Ours are added only where it sent none.
    if let Some(status) = &rate_limit_status {
        if !resp
            .headers()
            .keys()
            .any(|k| k.as_str().contains("ratelimit"))
        {
            stamp_rate_limit_headers(&mut resp, status);
        }
    }
    Ok(resp)
}

/// The `tag` on usage rows written here, so a report can tell what went to a
/// provider on the caller's own account from what this deployment paid for.
const INTERCEPTED_TAG: &str = "intercepted";

fn refuse(status: StatusCode, kind: &str, message: &str) -> Box<Response<ResBody>> {
    Box::new(error_response(status, kind, message))
}

/// `origin` plus the request's own path and query.
///
/// The origin is signed, so this is not a defence against the client. It is
/// one against a front with a mistake in it: a client's key must not go out in
/// the clear, and a path in the origin would be silently misplaced. Plain http
/// is for loopback, where the tests are.
fn target_uri(origin: &str, uri: &Uri) -> Option<Uri> {
    let parsed: Uri = origin.parse().ok()?;
    let authority = parsed.authority()?;
    let loopback = parsed
        .host()?
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    match parsed.scheme_str()? {
        "https" => {}
        "http" if loopback => {}
        _ => return None,
    }
    if authority.as_str().contains('@') || parsed.query().is_some() || parsed.path() != "/" {
        return None;
    }
    let path = uri.path_and_query().map_or("/", |p| p.as_str());
    Uri::builder()
        .scheme(parsed.scheme_str()?)
        .authority(authority.as_str())
        .path_and_query(path)
        .build()
        .ok()
}

fn named_model(path: &str, content_type: &str, body: &Bytes) -> Named {
    let model = |name: String, streaming, max_tokens| Named::Model {
        name,
        streaming,
        max_tokens,
    };
    // Gemini names it in the path: `/v1beta/models/gemini-x:generateContent`.
    // First, because for such a path a `model` in the body means nothing.
    if let Some((_, rest)) = path.rsplit_once("/models/") {
        if let Some((name, verb)) = rest.split_once(':') {
            return model(name.to_string(), verb.starts_with("stream"), None);
        }
    }
    if let Some(boundary) = multipart::boundary(content_type) {
        return multipart::find_field(body, &boundary, "model")
            .and_then(|range| multipart::field_value(body, range).map(str::to_string))
            .filter(|m| !m.is_empty())
            .map_or(Named::Nothing, |m| model(m, false, None));
    }
    // Whatever the content type claims: the provider may not check it either.
    // A body naming two models is a parse error in `BodyPeek`, so it is
    // `Nothing`, and the provider's choice between them is never relied on.
    match serde_json::from_slice::<BodyPeek>(body) {
        Ok(BodyPeek {
            model: Some(name),
            stream,
            max_tokens,
        }) if !name.is_empty() => model(name, stream.unwrap_or(false), max_tokens),
        _ => Named::Nothing,
    }
}

/// Paths a client posts to that involve no model: uploads, telemetry, sign-in.
///
/// Everything else without a recognisable model is refused when models are
/// restricted. A batch is the case in point: its requests each name one, and a
/// list that read only the top level would wave them all through.
fn needs_no_model(path: &str) -> bool {
    if path.contains("..") || path.contains("//") || path.contains('%') {
        return false;
    }
    ["/v1/files", "/v1/uploads", "/api/", "/v1/oauth/"]
        .iter()
        .any(|p| path.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name_of(path: &str, body: &'static str) -> Option<String> {
        match named_model(
            path,
            "application/json",
            &Bytes::from_static(body.as_bytes()),
        ) {
            Named::Model { name, .. } => Some(name),
            Named::Nothing => None,
        }
    }

    #[test]
    fn the_model_is_found_where_each_provider_puts_it() {
        assert_eq!(
            name_of("/v1/messages", r#"{"model":"claude-x","stream":true}"#).as_deref(),
            Some("claude-x")
        );
        assert_eq!(
            name_of(
                "/v1beta/models/gemini-x:streamGenerateContent",
                r#"{"model":"decoy"}"#
            )
            .as_deref(),
            Some("gemini-x")
        );
        assert_eq!(name_of("/v1/models/claude-x", ""), None);
        // Two answers is no answer.
        assert_eq!(
            name_of("/v1/messages", r#"{"model":"a","model":"b"}"#),
            None
        );
        assert_eq!(name_of("/v1/messages/batches", r#"{"requests":[]}"#), None);
    }

    #[test]
    fn only_a_plain_https_origin_is_called() {
        let uri: Uri = "/v1/messages?beta=true".parse().unwrap();
        assert_eq!(
            target_uri("https://api.anthropic.com", &uri)
                .unwrap()
                .to_string(),
            "https://api.anthropic.com/v1/messages?beta=true"
        );
        for bad in [
            "http://api.anthropic.com",
            "https://user@api.anthropic.com",
            "https://api.anthropic.com/v2",
            "https://api.anthropic.com?x=1",
            "file:///etc/passwd",
            "",
        ] {
            assert!(target_uri(bad, &uri).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_batch_is_not_a_way_around_a_model_list() {
        assert!(!needs_no_model("/v1/messages/batches"));
        assert!(!needs_no_model("/api/../v1/messages/batches"));
        assert!(!needs_no_model("/v1/files%2f..%2fbatches"));
        assert!(needs_no_model("/v1/files"));
        assert!(needs_no_model("/api/event_logging/batch"));
    }
}
