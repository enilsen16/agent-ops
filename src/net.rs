use std::net::SocketAddr;

/// Telemetry and the SQL endpoint stay on this machine unless the caller opts out.
pub fn ensure_loopback(addr: SocketAddr, allow_remote: bool) -> Result<(), String> {
    if allow_remote || addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(format!("{addr} is not a loopback address; pass --allow-remote to bind it anyway"))
    }
}

/// Rejects requests whose Host is not this machine, so a web page cannot reach the API through DNS rebinding.
pub fn host_allowed(host: &str) -> bool {
    let h = host.trim();
    let name = if let Some(rest) = h.strip_prefix('[') {
        match rest.find(']') {
            Some(end) => &rest[..end],
            None => return false,
        }
    } else {
        match h.rsplit_once(':') {
            Some((n, port)) if port.chars().all(|c| c.is_ascii_digit()) => n,
            _ => h,
        }
    };
    matches!(name.to_ascii_lowercase().as_str(), "localhost" | "127.0.0.1" | "::1")
}
