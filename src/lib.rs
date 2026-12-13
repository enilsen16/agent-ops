pub mod convert;
pub mod dashboard;
pub mod delta;
pub mod launchd;
pub mod model;
pub mod net;
pub mod query;
pub mod rollup;
pub mod server;
pub mod store;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
