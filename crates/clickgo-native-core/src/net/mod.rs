pub mod http;
pub mod tcp;
pub mod ws;

/// Return whether an HTTP `Host` header targets loopback (`127.0.0.1`, `localhost`, or `[::1]`).
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if let Some(rest) = trimmed.strip_prefix("[::1]") {
        return rest.is_empty() || rest.starts_with(':');
    }
    let name = trimmed.split(':').next().unwrap_or_default();
    matches!(name, "127.0.0.1" | "localhost")
}

/// Constant-time byte-slice equality for comparing bearer tokens and host bridge secrets.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
