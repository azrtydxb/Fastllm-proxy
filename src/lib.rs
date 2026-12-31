//! fastllm-proxy — a low-latency OpenAI-compatible gateway for multi-node LLM serving.

// Prompt classification for routing rules. Feature-gated because it embeds a
// model: a build that routes on caller, shape or headers alone should not carry
// one. See `src/classifier/mod.rs` for why it is two tiers.
#[cfg(feature = "classifier")]
pub mod classifier;

/// Exact-match response caching. Unconditional: it carries no model and costs
/// nothing until a model turns it on.
pub mod a2a;
/// Bounded queueing in front of an engine, so its own unbounded queue never
/// becomes the thing that makes every request slow.
pub mod admission;
pub mod cache;
pub mod config;
#[cfg(feature = "control")]
pub mod control;
pub mod decode;
pub mod engine_metrics;
pub mod engine_scrape;
pub mod health;

/// Proxies reporting backend health to the control plane, over the same
/// reverse channel usage already uses.
pub mod health_report;
pub mod limiter;
pub mod mcp;
pub mod multipart;
pub mod protocol;
pub mod proxy;
pub mod reconcile;
pub mod registry;
pub mod retry_budget;
pub mod router;
pub mod routing;
pub mod security;
pub mod snapshot;
pub mod source;
pub mod state;
pub mod tail_buffer;
pub mod telemetry;
pub mod trusted;
pub mod upstream;
pub mod usage;
pub mod vector;
pub mod webhook;
