use crate::metrics::{Metrics, get_metrics};

pub fn route(
    request: &str,
    metrics: &Metrics,
    clients: usize,
    keys: usize,
) -> (&'static str, String) {
    let first_line = request.split("\r\n").next().unwrap_or("");
    let mut parts = first_line.split(' ');
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");

    if method.is_empty() || path.is_empty() || !version.starts_with("HTTP/") {
        return ("400 Bad Request", "bad request\n".to_string());
    }
    if method != "GET" {
        return ("405 Method Not Allowed", "method not allowed\n".to_string());
    }
    let path = path.split('?').next().unwrap_or("");
    match path {
        "/metrics" => get_metrics(metrics, clients, keys),
        "/healthz" => ("200 OK", "ok\n".to_string()),
        _ => ("404 Not Found", "not found\n".to_string()),
    }
}
