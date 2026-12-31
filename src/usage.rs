//! The data-plane side of the Snapshot protocol's reverse channel: batched,
//! fire-and-forget usage reporting to the control plane's `POST /usage`.
//!
//! [`UsageReporter::record`] is called from two places on the request path:
//! `proxy::UsageTracking::finish` and `protocol::body::UsageSink::record`,
//! once per response, plus `proxy::record_refusal` for requests the gateway
//! turned away before any backend saw them. Between them every attributable
//! request produces exactly one row.
//!
//! The batch shape, the queue and the drop-on-full policy were fixed before
//! any of those callers existed, so that wiring them up never had to reshape
//! the wire protocol — and it did not.
//!
//! Design constraint carried over from the request path itself: recording a
//! usage event must never be able to block, retry-storm, or grow memory
//! without bound, no matter how slow or unreachable the control plane is.
//! `record` is therefore a non-blocking `try_send` into a bounded channel; a
//! full queue means events are dropped, and the drop count is exposed on
//! `/metrics` so the loss is visible rather than silent — silently discarding
//! data used for billing would be worse than admitting it happened.

use crate::upstream::Upstream;
use bytes::Bytes;
use http_body_util::Full;
use hyper::Request;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// One request's token accounting. The wire shape `POST /usage` accepts, and
/// the shape this module hands a future caller — one type shared with the
/// control plane's decode side (`control::api::post_usage`), so the two ends
/// of the wire cannot drift apart the way two independent struct
/// definitions could.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageEvent {
    pub principal_id: crate::snapshot::PrincipalId,
    /// Which key authenticated the request, when one did.
    ///
    /// `None` for a `--master-key` or an open snapshot, neither of which has
    /// an `api_keys` row, and for an event from a proxy older than this field
    /// — hence `#[serde(default)]`. The control plane uses it to stamp
    /// `api_keys.last_used_at` at ingest, which is the only place that write
    /// can happen: the request path does no I/O.
    #[serde(default)]
    pub key_id: Option<crate::snapshot::KeyId>,
    /// The person or device a trusted front said was calling
    /// (`crate::trusted`). `None` for every caller with a key of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Model *name*, not an internal database id: the data plane only ever
    /// knows the model the way the snapshot named it
    /// (`snapshot::ModelDef::name`). The control plane resolves this to
    /// `models.id` at ingest time and drops the row if it does not resolve.
    pub model: String,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    /// Whether the counts above were actually read off the response, as
    /// opposed to being the zeroes that stand in when nothing was found.
    ///
    /// A row exists for every attributable request now, including the ones
    /// whose response carried no usage block at all — an upstream error, an
    /// endpoint that returns no token counts, a stream cut mid-flight. Those
    /// rows are what make request-rate and error-rate answerable from the
    /// database; this flag is what stops them being counted as traffic that
    /// consumed nothing, which would understate every total drawn from them.
    ///
    /// `#[serde(default = ...)]` is `true` so an event from an older proxy,
    /// which only ever reported when it had real counts, decodes with the
    /// meaning it was written with rather than being silently reclassified
    /// as unknown.
    #[serde(default = "default_true")]
    pub usage_reported: bool,
    /// Set when the gateway refused this request itself; `None` when the
    /// row describes a response that actually came back from a backend.
    ///
    /// This is what lets a chart separate *upstream errors* from *gateway
    /// refusals* rather than presenting one blended figure. `status` alone
    /// cannot: a 502 the proxy synthesised because nothing was reachable and
    /// a 502 an upstream genuinely returned are the same number with
    /// different meanings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<Refusal>,
    pub at: chrono::DateTime<chrono::Utc>,
    /// Whole-request wall time. `None` only when the event was produced
    /// somewhere that does not time (the reconciler, a test).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u32>,
    /// Time to first token, for a streamed response. `None` for a buffered
    /// one, where it would be a copy of `duration_ms` rather than a second
    /// measurement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u32>,
    /// The upstream's status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// What the client asked for, when it differs from `model` — a virtual
    /// model, or the head of a chain that failed over. `model` is always the
    /// one that actually answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    /// The `tag` of the routing rule that decided this request, when it had
    /// one — for attributing spend to the decision that caused it rather than
    /// only to the model that served it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Which `model_backends` row served this, echoed from
    /// `snapshot::BackendDef::backend_id`.
    ///
    /// The data plane never interprets it. The control plane needs it because
    /// prices live on the attachment: the same model at two providers costs
    /// two different amounts, and the model name alone cannot say which one
    /// was billed. `None` from a `File`-mode proxy or one older than this
    /// field, and the control plane then prices by name — exact whenever the
    /// model has a single attachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_id: Option<uuid::Uuid>,
    /// What the provider says it charged, in micro-units.
    ///
    /// Authoritative where present: it is the amount actually billed, it
    /// already accounts for cache discounts and for a routed alias serving a
    /// different model per request, and it does not go stale when a provider
    /// changes its prices. The control plane falls back to the configured
    /// price only when this is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_micros: Option<u64>,
}

/// `serde`'s `default` needs a function, and the default for
/// [`UsageEvent::usage_reported`] has to be `true` rather than `bool`'s own
/// `false` — see that field's comment for why decoding an older proxy's
/// event as "counts unknown" would be wrong.
fn default_true() -> bool {
    true
}

/// Why the gateway refused a request itself, rather than forwarding it and
/// reporting what an upstream said.
///
/// A refusal and an upstream error are different diagnoses and must not
/// average into one "error rate": one says a caller was stopped at the door
/// by a policy someone configured, the other says a backend misbehaved. The
/// remedies have nothing in common — raise a budget, versus go and look at a
/// GPU node — so a chart that blends them tells an operator to do neither.
///
/// [`Unauthenticated`] is deliberately not here. A request with no valid key
/// has no principal to attribute, and `usage_events` is keyed on one; more to
/// the point, it is the only refusal a stranger can trigger, so recording it
/// would let unauthenticated traffic drive unbounded database writes. That
/// count belongs in `/metrics`, where it is a counter rather than a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// 403: authenticated, but not granted `model:invoke` on any candidate
    /// left in the chain.
    Authorisation,
    /// 429: over a configured requests- or tokens-per-minute limit.
    RateLimit,
    /// 402: the principal's budget window is exhausted.
    Budget,
    /// 502: every backend in the chain was unreachable or refused the
    /// connection. The one refusal that is not a policy decision, and the
    /// reason this whole enum exists — without it a total backend outage
    /// writes no rows at all, and an error chart reads a flat zero at
    /// exactly the moment everything is broken.
    NoBackend,
}

#[derive(Serialize)]
struct UsageBatch<'a> {
    events: &'a [UsageEvent],
}

/// Settings for the background flush task. Kept modest: usage rows are small
/// and this reports every few seconds, not a firehose — P2's real caller can
/// revisit these once there is real traffic to tune against.
pub struct ReporterConfig {
    /// Full `POST /usage` URL, e.g. `https://control:4001/usage`.
    pub url: String,
    /// The proxy's own bootstrap token — the same one `HttpSource` presents
    /// to `GET /snapshot`.
    pub token: String,
    /// Bound on events awaiting their next flush. Beyond this, `record`
    /// drops rather than grows the queue further.
    pub queue_capacity: usize,
    /// Flush early once a batch reaches this size, rather than waiting for
    /// `flush_interval`.
    pub batch_max: usize,
    pub flush_interval: Duration,
}

/// Handed to whatever wires up token counting in P2. Cloning shares the same
/// queue and drop counter — every clone reports into the same flush task.
#[derive(Clone)]
pub struct UsageReporter {
    tx: mpsc::Sender<UsageEvent>,
    dropped: Arc<AtomicU64>,
    /// Asks the flush task to send what it holds now, and say when it has.
    flush_tx: mpsc::Sender<tokio::sync::oneshot::Sender<()>>,
}

impl UsageReporter {
    /// Send everything queued and held, then return -- or return after
    /// `wait` if the control plane is not answering.
    ///
    /// Called once on shutdown. Nothing else flushed then, so every rollout
    /// discarded up to a flush interval of usage per replica, and budgets
    /// under-counted by that much each time.
    pub async fn flush_now(&self, wait: Duration) {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        if self.flush_tx.send(done_tx).await.is_ok() {
            let _ = tokio::time::timeout(wait, done_rx).await;
        }
    }

    /// Enqueue one event for the next batch flush. Never blocks: a full
    /// queue means the control plane (or the network to it) is not keeping
    /// up, and the design's answer to that is to drop the event, not to
    /// apply backpressure to inference. See the module doc comment.
    pub fn record(&self, event: UsageEvent) {
        if self.tx.try_send(event).is_err() {
            // Both a full queue and a dead receiver (the flush task panicked,
            // or this is a `disabled()` reporter with no receiver at all)
            // land here; either way there is nothing to do but count it.
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Events enqueued and then discarded rather than delivered, because the
    /// queue was full when `record` was called. Exposed on `/metrics`
    /// (`fastllm_usage_reports_dropped_total`) so a control plane that
    /// cannot keep up is visible instead of silently losing billing data.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// A reporter with nowhere to send, for deployments with no control
    /// plane to report to (`File` mode) or where P2's wiring has not decided
    /// what `--role all` should do yet (it *could* write straight to
    /// Postgres rather than loop an HTTP request back to itself — a decision
    /// this module deliberately does not make). `record` still works, and
    /// still drops under backpressure exactly as the real thing does, since
    /// the channel has no consumer — so callers get one type and one
    /// non-blocking method regardless of mode, never an `Option` to branch
    /// on.
    pub fn disabled() -> Self {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        Self {
            tx,
            dropped: Arc::new(AtomicU64::new(0)),
            flush_tx: mpsc::channel(1).0,
        }
    }

    #[cfg(test)]
    fn with_capacity_for_test(cap: usize) -> (Self, mpsc::Receiver<UsageEvent>) {
        let (tx, rx) = mpsc::channel(cap);
        (
            Self {
                tx,
                dropped: Arc::new(AtomicU64::new(0)),
                flush_tx: mpsc::channel(1).0,
            },
            rx,
        )
    }
}

/// Spawn the background flush task and return the handle a future P2 caller
/// records through. The task owns the receiving half of the channel and does
/// all its I/O off to the side, on its own schedule — nothing on the request
/// path ever waits on it.
pub fn spawn(cfg: ReporterConfig, upstream: Arc<Upstream>) -> UsageReporter {
    let (tx, rx) = mpsc::channel(cfg.queue_capacity);
    let dropped = Arc::new(AtomicU64::new(0));
    let (flush_tx, flush_rx) = mpsc::channel(1);
    tokio::spawn(run(cfg, upstream, rx, flush_rx, Arc::clone(&dropped)));
    UsageReporter {
        tx,
        dropped,
        flush_tx,
    }
}

/// What a batch may grow to while the control plane is unreachable, as a
/// multiple of `batch_max`. Beyond it the oldest events go, and are counted.
const RETAIN_BATCHES: usize = 20;

async fn run(
    cfg: ReporterConfig,
    upstream: Arc<Upstream>,
    mut rx: mpsc::Receiver<UsageEvent>,
    mut flush_rx: mpsc::Receiver<tokio::sync::oneshot::Sender<()>>,
    dropped: Arc<AtomicU64>,
) {
    let mut batch = Vec::with_capacity(cfg.batch_max);
    let mut ticker = tokio::time::interval(cfg.flush_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // A failed delivery is retried, so the events stay in `batch`; this keeps
    // the retry from becoming an attempt per incoming event (each of which
    // waits out a 10s timeout while the queue behind it fills).
    let mut failures: u32 = 0;
    let mut not_before = tokio::time::Instant::now();
    loop {
        tokio::select! {
            Some(done) = flush_rx.recv() => {
                while let Ok(event) = rx.try_recv() {
                    batch.push(event);
                }
                flush(&cfg, &upstream, &mut batch).await;
                let _ = done.send(());
            }
            maybe = rx.recv() => {
                match maybe {
                    Some(event) => {
                        batch.push(event);
                        if batch.len() >= cfg.batch_max && tokio::time::Instant::now() >= not_before {
                            attempt(&cfg, &upstream, &mut batch, &mut failures, &mut not_before, &dropped).await;
                        }
                    }
                    // The sender (and every `UsageReporter` clone) is gone:
                    // the process is shutting down. Flush what is left, then
                    // exit rather than spin on a closed channel.
                    None => {
                        flush(&cfg, &upstream, &mut batch).await;
                        return;
                    }
                }
            }
            _ = ticker.tick() => {
                if tokio::time::Instant::now() >= not_before {
                    attempt(&cfg, &upstream, &mut batch, &mut failures, &mut not_before, &dropped).await;
                }
            }
        }
    }
}

/// One delivery attempt with backoff and a bound on what is kept.
async fn attempt(
    cfg: &ReporterConfig,
    upstream: &Upstream,
    batch: &mut Vec<UsageEvent>,
    failures: &mut u32,
    not_before: &mut tokio::time::Instant,
    dropped: &AtomicU64,
) {
    if flush(cfg, upstream, batch).await {
        *failures = 0;
        return;
    }
    *failures += 1;
    *not_before =
        tokio::time::Instant::now() + Duration::from_secs((2u64 << (*failures).min(5)).min(60));
    let cap = cfg.batch_max * RETAIN_BATCHES;
    if batch.len() > cap {
        let excess = batch.len() - cap;
        batch.drain(..excess);
        dropped.fetch_add(excess as u64, Ordering::Relaxed);
        tracing::warn!(
            excess,
            "usage backlog past its bound; oldest events dropped"
        );
    }
}

/// One delivery attempt. Returns whether `batch` was dealt with; on `false`
/// the events are still in it, to be tried again.
///
/// Retried when the failure says the control plane did not take them: it was
/// unreachable, timed out, or answered 5xx/429. Dropped when it answered and
/// refused (any other 4xx), since resending the same bytes cannot change the
/// answer. This used to drop every failure, on the reasoning that a retry
/// would couple inference to the control plane's health; the retry here is
/// bounded (see `RETAIN_BATCHES`) and off the request path, and the price of
/// the old choice was budgets that under-counted by whatever an outage or a
/// rollout swallowed. A timeout may mean the control plane did commit, so a
/// retry can double-count a batch -- deliberate, because spend counted twice
/// errs toward refusing and spend lost errs toward overspending.
async fn flush(cfg: &ReporterConfig, upstream: &Upstream, batch: &mut Vec<UsageEvent>) -> bool {
    if batch.is_empty() {
        return true;
    }
    let count = batch.len();
    let body = match serde_json::to_vec(&UsageBatch { events: batch }) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(error = %e, count, "could not encode usage batch; dropping it");
            batch.clear();
            return true;
        }
    };

    let req = match Request::builder()
        .method("POST")
        .uri(&cfg.url)
        .header(
            hyper::header::AUTHORIZATION,
            format!("Bearer {}", cfg.token),
        )
        .header(hyper::header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body)))
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "could not build usage report request; dropping batch");
            batch.clear();
            return true;
        }
    };

    // Headers and body under one deadline: the flush is a single loop, and a
    // response body that stalled would otherwise stop every later batch from
    // being sent, with nothing logged. See `Upstream::fetch`.
    match upstream.fetch(req, Duration::from_secs(10)).await {
        Ok(fetched) if fetched.status.is_success() => {
            batch.clear();
            true
        }
        Ok(fetched)
            if fetched.status.is_server_error()
                || fetched.status == hyper::StatusCode::TOO_MANY_REQUESTS =>
        {
            tracing::warn!(status = %fetched.status, count, "control plane could not take the usage batch; will retry");
            false
        }
        Ok(fetched) => {
            tracing::warn!(status = %fetched.status, count, "control plane rejected usage batch; dropped");
            batch.clear();
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, count, "sending usage batch failed; will retry");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(principal_id: crate::snapshot::PrincipalId) -> UsageEvent {
        UsageEvent {
            principal_id,
            key_id: None,
            subject: None,
            model: "m".into(),
            prompt_tokens: 1,
            completion_tokens: 1,
            usage_reported: true,
            refusal: None,
            at: chrono::Utc::now(),
            duration_ms: None,
            ttft_ms: None,
            status: None,
            requested_model: None,
            tag: None,
            backend_id: None,
            cost_micros: None,
        }
    }

    /// The property the request path depends on: `record` past capacity
    /// drops the event and counts it, rather than waiting for room —
    /// `try_send` never blocks by construction, so this is really a proof
    /// that `record` is built on `try_send` and not, say, `send().await`.
    #[test]
    fn recording_past_capacity_drops_and_counts_rather_than_blocking() {
        let (reporter, mut rx) = UsageReporter::with_capacity_for_test(2);
        reporter.record(event(crate::snapshot::tid(1)));
        reporter.record(event(crate::snapshot::tid(2)));
        reporter.record(event(crate::snapshot::tid(3)));

        assert_eq!(
            reporter.dropped(),
            1,
            "one of three sends must have found the queue full"
        );
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_ok());
        assert!(
            rx.try_recv().is_err(),
            "only the two that fit should have been enqueued"
        );
    }

    #[test]
    fn the_drop_count_is_observable_and_keeps_counting() {
        let (reporter, _rx) = UsageReporter::with_capacity_for_test(1);
        reporter.record(event(crate::snapshot::tid(1)));
        assert_eq!(reporter.dropped(), 0);
        reporter.record(event(crate::snapshot::tid(2)));
        reporter.record(event(crate::snapshot::tid(3)));
        assert_eq!(reporter.dropped(), 2);
    }

    /// `disabled()` exists for `File` mode and any other case with no
    /// control plane to report to. It must not panic or silently succeed —
    /// every `record` on it is visible as a drop, same as a real reporter
    /// whose queue is permanently full.
    #[test]
    fn a_disabled_reporter_drops_everything_and_counts_it() {
        let reporter = UsageReporter::disabled();
        reporter.record(event(crate::snapshot::tid(1)));
        reporter.record(event(crate::snapshot::tid(2)));
        assert_eq!(reporter.dropped(), 2);
    }
}
