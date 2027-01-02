//! Ctxra Rust engine — token FinOps, loop guard, and session handoff for coding agents.
//!
//! This crate is a 1:1 port of the TypeScript v0.1 core (`src/` in the repository root):
//! the same config precedence, hashing, budget verdicts, handoff packet schema, secret
//! guard patterns, proxy endpoints and HTTP headers.

pub mod claude_audit;
pub mod claude_connect;
pub mod claude_log;
pub mod claude_usage;
pub mod cli;
pub mod config;
pub mod finops;
pub mod handoff;
pub mod handoff_store;
pub mod idle_handoff;
pub mod image_tokens;
pub mod paint;
pub mod proxy;
pub mod request_guard;
pub mod secret_guard;
pub mod tokens;
pub mod util;

pub use config::{
    default_config, load_config, merge_config, resolve_price, CtxraConfig, CTXRA_VERSION,
};
pub use finops::{FinOpsEngine, FinOpsSnapshot};
pub use handoff::{create_handoff_packet, validate_handoff_packet, HandoffPacket};
pub use handoff_store::HandoffStore;
pub use proxy::{start_proxy_server, ProxyOptions, RunningProxy};
pub use secret_guard::{create_secret_guard, redact_deep, RegexSecretGuard};
