use crate::operation::Command;
use std::{
    fmt::{Display, Write as _},
    io::{Read, Write},
    net::TcpStream,
    time::Duration,
};

const MAX_REQUEST: usize = 4096;

const COMMAND_COUNT: usize = 12;
const COMMAND_NAMES: [&str; COMMAND_COUNT] = [
    "get", "set", "del", "keys", "ping", "save", "zadd", "zrem", "zscore", "zquery", "pexpire",
    "pttl",
];

#[derive(Default)]
pub struct Metrics {
    connections_total: u64,
    commands_total: [u64; COMMAND_COUNT],
    command_errors_total: u64,
    expired_keys_total: u64,
    snapshot_saves_ok_total: u64,
    snapshot_saves_failed_total: u64,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_connection(&mut self) {
        self.connections_total += 1;
    }

    pub fn record_error(&mut self) {
        self.command_errors_total += 1;
    }

    pub fn record_expired_key(&mut self) {
        self.expired_keys_total += 1;
    }

    pub fn record_command(&mut self, cmd: &Command) {
        let slot = match cmd {
            Command::Get { .. } => 0,
            Command::Set { .. } => 1,
            Command::Del { .. } => 2,
            Command::Keys => 3,
            Command::Ping => 4,
            Command::Save => 5,
            Command::ZAdd { .. } => 6,
            Command::ZRem { .. } => 7,
            Command::ZScore { .. } => 8,
            Command::ZQuery { .. } => 9,
            Command::Pexpire { .. } => 10,
            Command::Pttl { .. } => 11,
        };
        self.commands_total[slot] += 1;
    }

    pub fn record_save(&mut self, ok: bool) {
        if ok {
            self.snapshot_saves_ok_total += 1;
        } else {
            self.snapshot_saves_failed_total += 1;
        }
    }

    pub fn text(&self, clients: usize, keys: usize) -> String {
        let mut out = String::new();

        write_metric(
            &mut out,
            "redis_rs_connected_clients",
            "gauge",
            "Number of connected clients.",
            clients,
        );
        write_metric(
            &mut out,
            "redis_rs_keys",
            "gauge",
            "Number of keys in the store.",
            keys,
        );
        write_metric(
            &mut out,
            "redis_rs_connections_total",
            "counter",
            "Total number of connections accepted.",
            self.connections_total,
        );
        write_metric(
            &mut out,
            "redis_rs_command_errors_total",
            "counter",
            "Total number of requests answered with an error.",
            self.command_errors_total,
        );
        write_metric(
            &mut out,
            "redis_rs_expired_keys_total",
            "counter",
            "Total number of keys removed because their TTL expired.",
            self.expired_keys_total,
        );

        write_header(
            &mut out,
            "redis_rs_snapshot_saves_total",
            "counter",
            "Snapshot saves, by result.",
        );
        writeln!(
            out,
            "redis_rs_snapshot_saves_total{{result=\"ok\"}} {}",
            self.snapshot_saves_ok_total
        )
        .unwrap();
        writeln!(
            out,
            "redis_rs_snapshot_saves_total{{result=\"error\"}} {}",
            self.snapshot_saves_failed_total
        )
        .unwrap();

        write_header(
            &mut out,
            "redis_rs_commands_total",
            "counter",
            "Commands processed, by command.",
        );
        for (name, count) in COMMAND_NAMES.iter().zip(self.commands_total.iter()) {
            writeln!(out, "redis_rs_commands_total{{cmd=\"{name}\"}} {count}").unwrap();
        }

        out
    }
}

fn write_header(out: &mut String, name: &str, kind: &str, help: &str) {
    writeln!(out, "# HELP {name} {help}").unwrap();
    writeln!(out, "# TYPE {name} {kind}").unwrap();
}

fn write_metric(out: &mut String, name: &str, kind: &str, help: &str, value: impl Display) {
    write_header(out, name, kind, help);
    writeln!(out, "{name} {value}").unwrap();
}

pub fn serve_metrics_request(
    mut stream: TcpStream,
    clients: usize,
    keys: usize,
    metrics: &Metrics,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_millis(100)))?;
    stream.set_write_timeout(Some(Duration::from_millis(100)))?;
    let request = read_request(&mut stream)?;
    let request = String::from_utf8_lossy(&request);
    let (status, body) = route(&request, &metrics.text(clients, keys));
    let response = format!(
        "HTTP/1.1 {status}\r\n\
             Content-Type: text/plain; version=0.0.4; charset=utf-8\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\
             \r\n\
             {body}",
        body.len()
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()?;

    Ok(())
}
fn route(request: &str, metrics_text: &str) -> (&'static str, String) {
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
    if path != "/metrics" {
        return ("404 Not Found", "not found\n".to_string());
    }
    ("200 OK", metrics_text.to_string())
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut request = Vec::new();
    let mut chunk = [0u8; 1024];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") && request.len() < MAX_REQUEST {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..n]);
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::Value;
    use std::collections::HashSet;

    fn all_commands() -> Vec<Command> {
        vec![
            Command::Get { key: b"k".to_vec() },
            Command::Set {
                key: b"k".to_vec(),
                val: Value::Str(b"v".to_vec()),
            },
            Command::Del { key: b"k".to_vec() },
            Command::Keys,
            Command::Ping,
            Command::Save,
            Command::ZAdd {
                key: b"z".to_vec(),
                score: 1.0,
                name: "m".to_string(),
            },
            Command::ZRem {
                key: b"z".to_vec(),
                name: "m".to_string(),
            },
            Command::ZScore {
                key: b"z".to_vec(),
                name: "m".to_string(),
            },
            Command::ZQuery {
                key: b"z".to_vec(),
                score: 0.0,
                name: String::new(),
                offset: 0,
                limit: 10,
            },
            Command::Pexpire {
                key: b"k".to_vec(),
                dead_line: std::time::Instant::now(),
            },
            Command::Pttl { key: b"k".to_vec() },
        ]
    }

    fn line_value(text: &str, prefix: &str) -> Option<String> {
        text.lines()
            .find(|l| l.starts_with(prefix) && l[prefix.len()..].starts_with(' '))
            .map(|l| l[prefix.len() + 1..].to_string())
    }

    #[test]
    fn new_metrics_are_all_zero() {
        let text = Metrics::new().text(0, 0);
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            assert!(line.ends_with(" 0"), "expected zero: {line}");
        }
    }

    #[test]
    fn gauges_come_from_arguments() {
        let text = Metrics::new().text(7, 1234);
        assert_eq!(
            line_value(&text, "redis_rs_connected_clients").as_deref(),
            Some("7")
        );
        assert_eq!(line_value(&text, "redis_rs_keys").as_deref(), Some("1234"));
    }

    #[test]
    fn counters_are_recorded() {
        let mut m = Metrics::new();
        m.record_connection();
        m.record_connection();
        m.record_error();
        m.record_expired_key();
        m.record_expired_key();
        m.record_expired_key();
        m.record_save(true);
        m.record_save(true);
        m.record_save(false);
        let text = m.text(0, 0);
        assert_eq!(
            line_value(&text, "redis_rs_connections_total").as_deref(),
            Some("2")
        );
        assert_eq!(
            line_value(&text, "redis_rs_command_errors_total").as_deref(),
            Some("1")
        );
        assert_eq!(
            line_value(&text, "redis_rs_expired_keys_total").as_deref(),
            Some("3")
        );
        assert_eq!(
            line_value(&text, "redis_rs_snapshot_saves_total{result=\"ok\"}").as_deref(),
            Some("2")
        );
        assert_eq!(
            line_value(&text, "redis_rs_snapshot_saves_total{result=\"error\"}").as_deref(),
            Some("1")
        );
    }

    #[test]
    fn each_command_counts_in_its_own_slot() {
        let mut m = Metrics::new();
        for (i, cmd) in all_commands().iter().enumerate() {
            for _ in 0..=i {
                m.record_command(cmd);
            }
        }
        let text = m.text(0, 0);
        for (i, name) in COMMAND_NAMES.iter().enumerate() {
            let prefix = format!("redis_rs_commands_total{{cmd=\"{name}\"}}");
            assert_eq!(
                line_value(&text, &prefix),
                Some((i + 1).to_string()),
                "command {name}"
            );
        }
    }

    #[test]
    fn every_metric_has_exactly_one_help_and_type() {
        let text = Metrics::new().text(0, 0);
        let mut helps = HashSet::new();
        let mut types = HashSet::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("# HELP ") {
                let name = rest.split(' ').next().unwrap();
                assert!(helps.insert(name.to_string()), "duplicate HELP for {name}");
            } else if let Some(rest) = line.strip_prefix("# TYPE ") {
                let name = rest.split(' ').next().unwrap();
                assert!(types.insert(name.to_string()), "duplicate TYPE for {name}");
            }
        }
        assert_eq!(helps, types);
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let name = line.split(['{', ' ']).next().unwrap();
            assert!(helps.contains(name), "no HELP/TYPE for {name}");
        }
    }

    #[test]
    fn output_is_valid_exposition_format() {
        let text = Metrics::new().text(1, 2);
        assert!(text.ends_with('\n'));
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let (_, value) = line.rsplit_once(' ').expect("name and value");
            value.parse::<f64>().expect("numeric value");
        }
    }
}
