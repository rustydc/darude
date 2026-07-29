// Long-term statistics (WebSocket recorder/statistics_during_period).
//
// HA's recorder keeps downsampled aggregates (hourly and up) far past
// raw history's retention — the right source for month-scale
// questions. The command returns a map of statistic_id -> bucket
// list; this module is the fetch plus a pure parse (bucket times come
// as unix millis on current HA, ISO strings on older builds — both
// handled).

use std::rc::Rc;

use serde_json::{json, Value};

use crate::ha::{format_rfc3339_millis, parse_rfc3339_millis};
use crate::ws::WsClient;

pub struct StatSeries {
    pub statistic_id: String,
    pub points: Vec<StatPoint>,
}

pub struct StatPoint {
    pub start_millis: i64,
    pub end_millis: i64,
    /// The bucket's aggregates (mean/min/max/sum/state/change — which
    /// exist depends on the statistic's kind), raw JSON.
    pub stats_json: String,
}

const PERIODS: [&str; 5] = ["5minute", "hour", "day", "week", "month"];

fn time_millis(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => parse_rfc3339_millis(s),
        _ => 0,
    }
}

/// Pure core: the result map -> series in `requested` order (an id HA
/// returned nothing for becomes an empty series, so the caller can
/// tell "no data" from "forgot to ask").
pub fn parse_statistics(raw: &Value, requested: &[String]) -> Vec<StatSeries> {
    requested
        .iter()
        .map(|id| {
            let points = raw
                .get(id)
                .and_then(Value::as_array)
                .map(|buckets| {
                    buckets
                        .iter()
                        .filter_map(|b| {
                            let obj = b.as_object()?;
                            let mut stats = obj.clone();
                            stats.remove("start");
                            stats.remove("end");
                            Some(StatPoint {
                                start_millis: time_millis(obj.get("start")),
                                end_millis: time_millis(obj.get("end")),
                                stats_json: Value::Object(stats).to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            StatSeries { statistic_id: id.clone(), points }
        })
        .collect()
}

pub async fn fetch_statistics(
    ws: &Rc<WsClient>,
    statistic_ids: &[String],
    start_millis: i64,
    end_millis: i64,
    period: &str,
) -> Result<Vec<StatSeries>, capnp::Error> {
    if statistic_ids.is_empty() {
        return Err(capnp::Error::failed(
            "homeassistant.v1: statistics needs at least one statisticId".into(),
        ));
    }
    if start_millis <= 0 {
        return Err(capnp::Error::failed(
            "homeassistant.v1: statistics needs a startMillis window bound".into(),
        ));
    }
    let period = if period.is_empty() { "hour" } else { period };
    if !PERIODS.contains(&period) {
        return Err(capnp::Error::failed(format!(
            "homeassistant.v1: bad statistics period {period:?} (one of {PERIODS:?})"
        )));
    }
    let mut req = json!({
        "type": "recorder/statistics_during_period",
        "start_time": format_rfc3339_millis(start_millis),
        "statistic_ids": statistic_ids,
        "period": period,
    });
    if end_millis > 0 {
        req["end_time"] = json!(format_rfc3339_millis(end_millis));
    }
    let raw = ws.command("recorder/statistics_during_period", req).await?;
    Ok(parse_statistics(&raw, statistic_ids))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_millis_and_iso_bucket_times() {
        let raw = json!({
            "sensor.energy": [
                {"start": 1750000000000i64, "end": 1750003600000i64,
                 "sum": 1234.5, "state": 8000.1, "change": 2.5},
                {"start": "2026-07-14T10:00:00+00:00", "end": "2026-07-14T11:00:00+00:00",
                 "sum": 1237.0}
            ],
            "sensor.unrequested": [{"start": 1, "end": 2, "mean": 3.0}]
        });
        let requested = vec!["sensor.energy".to_string(), "sensor.temp".to_string()];
        let series = parse_statistics(&raw, &requested);
        // Request order, missing id present-but-empty, extras dropped.
        assert_eq!(series.len(), 2);
        assert_eq!(series[0].statistic_id, "sensor.energy");
        assert_eq!(series[0].points.len(), 2);
        assert_eq!(series[0].points[0].start_millis, 1750000000000);
        assert!(series[0].points[0].stats_json.contains("\"sum\":1234.5"));
        // start/end are lifted out, not duplicated in the JSON.
        assert!(!series[0].points[0].stats_json.contains("start"));
        assert_eq!(
            series[0].points[1].start_millis,
            parse_rfc3339_millis("2026-07-14T10:00:00+00:00")
        );
        assert_eq!(series[1].statistic_id, "sensor.temp");
        assert!(series[1].points.is_empty());
    }

    #[test]
    fn garbage_result_is_empty_series() {
        let requested = vec!["sensor.x".to_string()];
        assert!(parse_statistics(&json!(null), &requested)[0].points.is_empty());
        assert!(parse_statistics(&json!({"sensor.x": "nope"}), &requested)[0]
            .points
            .is_empty());
    }
}
