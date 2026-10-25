// homeassistant.v1 errorLog: HA's grouped system log (WS
// `system_log/list`) or the tail of the raw log file
// (/api/error_log), filtered by level and substring and bounded.

use serde_json::Value;

use crate::ws::WsClient;

pub const DEFAULT_LIMIT: usize = 50;
pub const MAX_LIMIT: usize = 500;

pub struct Query {
    pub min_level: u8,
    pub contains: String,
    pub limit: usize,
}

impl Query {
    pub fn new(min_level: &str, contains: &str, limit: u32) -> Result<Self, capnp::Error> {
        let min_level = if min_level.trim().is_empty() {
            rank("warning").unwrap()
        } else {
            rank(min_level).ok_or_else(|| {
                capnp::Error::failed(format!(
                    "homeassistant.v1: unknown minLevel {min_level:?} \
                     (debug|info|warning|error|critical)"
                ))
            })?
        };
        let limit = match limit as usize {
            0 => DEFAULT_LIMIT,
            n => n.min(MAX_LIMIT),
        };
        Ok(Query { min_level, contains: contains.trim().to_lowercase(), limit })
    }

    fn keeps(&self, level: &str, haystack: &str) -> bool {
        rank(level).unwrap_or(0) >= self.min_level
            && (self.contains.is_empty() || haystack.to_lowercase().contains(&self.contains))
    }
}

/// Python logging levels, ordered. WARN/FATAL are aliases.
fn rank(level: &str) -> Option<u8> {
    Some(match level.trim().to_ascii_lowercase().as_str() {
        "debug" => 1,
        "info" => 2,
        "warning" | "warn" => 3,
        "error" => 4,
        "critical" | "fatal" => 5,
        _ => return None,
    })
}

#[derive(Debug, PartialEq)]
pub struct Entry {
    pub level: String,
    pub logger: String,
    pub messages: Vec<String>,
    pub source: String,
    pub count: u32,
    pub first_millis: i64,
    pub last_millis: i64,
    pub exception: String,
}

/// (matched, the newest `limit` of them, oldest first).
pub async fn system_log(ws: &WsClient, q: &Query) -> Result<(usize, Vec<Entry>), capnp::Error> {
    let raw = ws.command("system log", serde_json::json!({"type": "system_log/list"})).await?;
    Ok(filter_entries(parse_entries(&raw), q))
}

fn parse_entries(raw: &Value) -> Vec<Entry> {
    let secs_to_millis = |v: &Value| v.as_f64().map(|s| (s * 1000.0) as i64).unwrap_or(0);
    let mut out: Vec<Entry> = raw
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|e| {
            let messages = match &e["message"] {
                Value::Array(a) => a.iter().filter_map(Value::as_str).map(String::from).collect(),
                Value::String(s) => vec![s.clone()],
                _ => Vec::new(),
            };
            let source = match &e["source"] {
                Value::Array(a) if a.len() == 2 => {
                    format!("{}:{}", a[0].as_str().unwrap_or(""), a[1])
                }
                Value::String(s) => s.clone(),
                _ => String::new(),
            };
            let last = secs_to_millis(&e["timestamp"]);
            let first = secs_to_millis(&e["first_occurred"]);
            Entry {
                level: e["level"].as_str().unwrap_or("").to_string(),
                logger: e["name"].as_str().unwrap_or("").to_string(),
                messages,
                source,
                count: e["count"].as_u64().unwrap_or(1) as u32,
                first_millis: if first > 0 { first } else { last },
                last_millis: last,
                exception: e["exception"].as_str().unwrap_or("").to_string(),
            }
        })
        .collect();
    out.sort_by_key(|e| e.last_millis);
    out
}

fn filter_entries(entries: Vec<Entry>, q: &Query) -> (usize, Vec<Entry>) {
    let kept: Vec<Entry> = entries
        .into_iter()
        .filter(|e| {
            let hay = format!("{} {} {}", e.logger, e.messages.join("\n"), e.exception);
            q.keeps(&e.level, &hay)
        })
        .collect();
    let matched = kept.len();
    let skip = matched.saturating_sub(q.limit);
    (matched, kept.into_iter().skip(skip).collect())
}

/// Split the log file into records: a record starts at a line that opens
/// with a date ("2026-10-25 04:08:58.123 ERROR (MainThread) [logger] …"),
/// and the lines up to the next one (tracebacks) belong to it.
/// (matched, the newest `limit`, oldest first).
pub fn raw_records(text: &str, q: &Query) -> (usize, Vec<String>) {
    fn starts_record(l: &str) -> bool {
        let b = l.as_bytes();
        b.len() > 10
            && b[..4].iter().all(u8::is_ascii_digit)
            && b[4] == b'-'
            && b[7] == b'-'
            && b[10] == b' '
    }
    let mut records: Vec<String> = Vec::new();
    for line in text.lines() {
        match records.last_mut() {
            Some(r) if !starts_record(line) => {
                r.push('\n');
                r.push_str(line);
            }
            _ => records.push(line.to_string()),
        }
    }
    let kept: Vec<String> = records
        .into_iter()
        .filter(|r| {
            let level = r.split_whitespace().nth(2).unwrap_or("");
            q.keeps(level, r)
        })
        .collect();
    let matched = kept.len();
    let skip = matched.saturating_sub(q.limit);
    (matched, kept.into_iter().skip(skip).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn system_log_entries_parse_filter_and_keep_the_newest() {
        let raw = json!([
            {"name": "homeassistant.components.zha", "message": ["radio lost", "radio lost again"],
             "level": "ERROR", "source": ["components/zha/core.py", 120],
             "timestamp": 1761365338.5, "first_occurred": 1761300000.0, "count": 4,
             "exception": "Traceback (most recent call last): …"},
            {"name": "homeassistant.loader", "message": ["custom integration not tested"],
             "level": "WARNING", "source": ["loader.py", 9], "timestamp": 1761365000.0,
             "count": 1, "exception": ""},
            {"name": "homeassistant.core", "message": ["started"], "level": "INFO",
             "source": ["core.py", 1], "timestamp": 1761365400.0, "count": 1, "exception": ""}
        ]);
        let entries = parse_entries(&raw);
        // Sorted oldest first.
        assert_eq!(entries[0].logger, "homeassistant.loader");
        let zha = &entries[1];
        assert_eq!(zha.messages, ["radio lost", "radio lost again"]);
        assert_eq!(zha.source, "components/zha/core.py:120");
        assert_eq!(
            (zha.count, zha.first_millis, zha.last_millis),
            (4, 1761300000000, 1761365338500)
        );

        // Default: warning and up; INFO drops out.
        let (n, kept) = filter_entries(parse_entries(&raw), &Query::new("", "", 0).unwrap());
        assert_eq!(n, 2);
        assert!(kept.iter().all(|e| e.level != "INFO"));
        // Level + substring (matches the traceback too) + limit.
        let (n, kept) =
            filter_entries(parse_entries(&raw), &Query::new("error", "TRACEBACK", 1).unwrap());
        assert_eq!(
            (n, kept.len(), kept[0].logger.as_str()),
            (1, 1, "homeassistant.components.zha")
        );
        let (n, kept) = filter_entries(parse_entries(&raw), &Query::new("debug", "", 1).unwrap());
        assert_eq!((n, kept[0].logger.as_str()), (3, "homeassistant.core"), "newest kept");
        assert!(Query::new("loud", "", 0).is_err());
    }

    #[test]
    fn raw_records_attach_tracebacks_and_filter_by_level() {
        let text = "\
2026-10-25 04:00:00.001 INFO (MainThread) [homeassistant.core] Starting
2026-10-25 04:00:01.002 ERROR (MainThread) [homeassistant.components.mqtt] Connection refused
Traceback (most recent call last):
  File \"x.py\", line 1, in <module>
ConnectionRefusedError: [Errno 111]
2026-10-25 04:00:02.003 WARNING (MainThread) [homeassistant.loader] Not tested
";
        let (n, recs) = raw_records(text, &Query::new("", "", 0).unwrap());
        assert_eq!(n, 2);
        assert!(recs[0].starts_with("2026-10-25 04:00:01.002 ERROR"));
        assert!(recs[0].ends_with("ConnectionRefusedError: [Errno 111]"), "{}", recs[0]);
        let (n, recs) = raw_records(text, &Query::new("error", "errno 111", 0).unwrap());
        assert_eq!((n, recs.len()), (1, 1));
        let (_, recs) = raw_records(text, &Query::new("info", "", 1).unwrap());
        assert!(recs[0].contains("Not tested"), "newest kept");
    }
}
