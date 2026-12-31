//! Callers vouched for by a trusted front.
//!
//! A front that already knows who is calling — a firewall that identified the
//! device or the signed-in person — has no API key to present on their behalf,
//! and handing one to every device is the thing it exists to avoid. With
//! `--trusted-caller-secret` set, such a front adds one signed header per
//! request, [`CALLER_HEADER`], and this proxy takes the caller from it.
//!
//! The value is `v1.<hex JSON>.<hex HMAC-SHA256>`, the MAC computed with the
//! shared secret over `v1.<hex JSON>`. Signed rather than trusted by source
//! address, because an address says which machine sent a request and not
//! whether that machine meant to vouch for it. The front must remove the
//! header from anything a client sends; a forged one fails here regardless.
//!
//! Verification is a hash of a few hundred bytes and touches no I/O, so it is
//! allowed on the request path.

use crate::snapshot::constant_time_eq;
use serde::Deserialize;

/// The request header carrying an [`Assertion`]. Never forwarded to a
/// provider.
pub const CALLER_HEADER: &str = "x-fastllm-caller";

/// Longest lifetime an assertion may claim. A captured one can be replayed
/// until it expires, so a front that asks for a day is refused rather than
/// humoured.
pub const MAX_LIFETIME_SECONDS: i64 = 300;

/// What the front says about one request.
///
/// `deny_unknown_fields` is deliberate: a field may *restrict* the caller, and
/// a proxy too old to know it must refuse the request, not serve it without
/// the restriction.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assertion {
    /// Unix seconds after which this is worthless.
    pub exp: i64,
    /// Name of the principal whose grants, limits and budget apply. The front
    /// may map each person to one, or many people to a shared one.
    pub principal: String,
    /// Who it was, for the usage record: a person or a device. Free text to
    /// this proxy, which never decides anything by it.
    #[serde(default)]
    pub subject: Option<String>,
    /// Set for an intercepted request: the origin (`https://host[:port]`) the
    /// client was calling. The request then goes there and nowhere else, with
    /// the client's own credentials — see `proxy::intercept`.
    #[serde(default)]
    pub origin: Option<String>,
    /// With `origin`: the models the caller may name, exact or with a trailing
    /// `*`. Absent means any. Grants cannot answer this, because they name
    /// models this gateway serves and an intercepted request names one that
    /// somebody else does.
    #[serde(default)]
    pub models: Option<Vec<String>>,
}

/// The admin API's counterpart: a person the front signed in.
///
/// A header of its own rather than another field above. Neither payload parses
/// as the other, since each has a required field the other refuses, so an
/// assertion captured on the way to a model cannot be replayed to change the
/// configuration.
pub const ADMIN_HEADER: &str = "x-fastllm-admin";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminAssertion {
    pub exp: i64,
    /// Name shown in the UI and written to the audit log.
    pub user: String,
    pub role: AdminRole,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdminRole {
    /// Every read, no change.
    Viewer,
    /// Everything.
    Operator,
}

/// Check a caller header's value and return what it asserts.
///
/// The error says why for the log and the caller's 401; none of them helps
/// somebody without the secret.
pub fn verify(secret: &str, value: &str, now: i64) -> Result<Assertion, &'static str> {
    let a: Assertion = open(secret, value)?;
    check_lifetime(a.exp, now)?;
    Ok(a)
}

/// [`verify`] for [`ADMIN_HEADER`].
pub fn verify_admin(secret: &str, value: &str, now: i64) -> Result<AdminAssertion, &'static str> {
    let a: AdminAssertion = open(secret, value)?;
    check_lifetime(a.exp, now)?;
    Ok(a)
}

fn check_lifetime(exp: i64, now: i64) -> Result<(), &'static str> {
    if exp <= now {
        return Err("expired");
    }
    if exp > now + MAX_LIFETIME_SECONDS {
        return Err("lifetime too long");
    }
    Ok(())
}

fn open<T: serde::de::DeserializeOwned>(secret: &str, value: &str) -> Result<T, &'static str> {
    let (signed, mac) = value.rsplit_once('.').ok_or("malformed")?;
    let payload = signed.strip_prefix("v1.").ok_or("unknown version")?;
    // The MAC before anything else: nothing unauthenticated is parsed.
    let expected = crate::webhook::sign(secret, signed.as_bytes());
    let expected = expected.strip_prefix("sha256=").unwrap_or(&expected);
    if !constant_time_eq(expected.as_bytes(), mac.as_bytes()) {
        return Err("bad signature");
    }
    let json = hex::decode(payload).map_err(|_| "malformed")?;
    serde_json::from_slice(&json).map_err(|_| "malformed or unknown field")
}

/// Build a header value. The proxy never does this itself; it is here so the
/// tests and a Rust front share one definition of the format.
pub fn assert_caller(secret: &str, json: &str) -> String {
    let signed = format!("v1.{}", hex::encode(json));
    let mac = crate::webhook::sign(secret, signed.as_bytes());
    format!("{signed}.{}", mac.strip_prefix("sha256=").unwrap_or(&mac))
}

/// Does `model` match one of the patterns?
pub fn model_allowed(patterns: &[String], model: &str) -> bool {
    patterns.iter().any(|p| match p.strip_suffix('*') {
        Some(stem) => model.starts_with(stem),
        None => p == model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "a-shared-secret-of-some-length";

    #[test]
    fn a_signed_assertion_is_read_back() {
        let v = assert_caller(
            SECRET,
            r#"{"exp":1100,"principal":"kids","subject":"tablet"}"#,
        );
        let a = verify(SECRET, &v, 1000).unwrap();
        assert_eq!(a.principal, "kids");
        assert_eq!(a.subject.as_deref(), Some("tablet"));
        assert_eq!(a.origin, None);
    }

    /// Pinned byte for byte, so a front written in another language can check
    /// itself against the same vector (docs/api/auth.md quotes it).
    #[test]
    fn the_format_matches_the_published_vector() {
        assert_eq!(
            assert_caller("secret", r#"{"exp":1100,"principal":"kids"}"#),
            "v1.7b22657870223a313130302c227072696e636970616c223a226b696473227d.\
             c018d8286addc70d3deccf591d6b01b522af3de644dadf2701ce9e675e8cfb83"
        );
    }

    #[test]
    fn everything_else_is_refused() {
        let good = assert_caller(SECRET, r#"{"exp":1100,"principal":"kids"}"#);
        assert_eq!(verify("other", &good, 1000), Err("bad signature"));
        assert_eq!(verify(SECRET, &good, 1100), Err("expired"));
        assert_eq!(verify(SECRET, &good, 100), Err("lifetime too long"));
        assert_eq!(verify(SECRET, "", 1000), Err("malformed"));
        assert_eq!(verify(SECRET, &good[1..], 1000), Err("unknown version"));

        // One changed payload digit, same MAC.
        let tampered = good.replacen("6b", "6c", 1);
        assert_ne!(tampered, good);
        assert_eq!(verify(SECRET, &tampered, 1000), Err("bad signature"));

        // A restriction this version does not know is not ignored.
        let newer = assert_caller(SECRET, r#"{"exp":1100,"principal":"k","mask":true}"#);
        assert!(verify(SECRET, &newer, 1000).is_err());
    }

    #[test]
    fn a_caller_and_a_person_cannot_stand_in_for_each_other() {
        let person = assert_caller(SECRET, r#"{"exp":1100,"user":"ann","role":"viewer"}"#);
        let a = verify_admin(SECRET, &person, 1000).unwrap();
        assert_eq!((a.user.as_str(), a.role), ("ann", AdminRole::Viewer));
        assert!(verify_admin(SECRET, &person, 1100).is_err());
        assert!(verify(SECRET, &person, 1000).is_err());

        let caller = assert_caller(SECRET, r#"{"exp":1100,"principal":"kids"}"#);
        assert!(verify_admin(SECRET, &caller, 1000).is_err());
        let root = assert_caller(SECRET, r#"{"exp":1100,"user":"ann","role":"root"}"#);
        assert!(verify_admin(SECRET, &root, 1000).is_err());
    }

    #[test]
    fn model_patterns() {
        let p = vec!["claude-haiku-*".to_string(), "gpt-x".to_string()];
        assert!(model_allowed(&p, "claude-haiku-5-5"));
        assert!(model_allowed(&p, "gpt-x"));
        assert!(!model_allowed(&p, "gpt-x2"));
        assert!(!model_allowed(&[], "gpt-x"));
    }
}
