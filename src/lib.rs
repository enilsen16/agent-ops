pub mod audit;
pub mod convert;
pub mod dashboard;
pub mod delta;
pub mod eval;
pub mod launchd;
pub mod local;
pub mod model;
pub mod net;
mod opencode;
pub mod project;
pub mod query;
mod redact;
pub mod rollup;
pub mod server;
pub mod store;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
