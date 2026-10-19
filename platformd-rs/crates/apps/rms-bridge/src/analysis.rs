//! trackAnalysis / analysisProgress: RMS's `/api/v1/tracks/{id}/analysis` and
//! `/api/v1/library/analysis` JSON into the capnp structs. Read leniently: a field the
//! server leaves out (absent when unknown) becomes the schema's "unknown" value.

use crate::rms_v1_capnp::rms_v1;
use serde_json::Value;

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn f(v: &Value, k: &str, unknown: f64) -> f64 {
    v.get(k).and_then(Value::as_f64).unwrap_or(unknown)
}

fn i(v: &Value, k: &str) -> i64 {
    v.get(k).and_then(Value::as_i64).unwrap_or(0)
}

fn u32_of(v: &Value, k: &str) -> u32 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0).min(u32::MAX as u64) as u32
}

fn arr<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

fn set_stage(mut b: rms_v1::stage::Builder<'_>, v: &Value) {
    use rms_v1::AnalysisStatus as S;
    b.set_status(match v.get("status").and_then(Value::as_str) {
        Some("done") => S::Done,
        Some("failed") => S::Failed,
        Some("stale") => S::Stale,
        Some("skipped") => S::Skipped,
        Some("off") => S::Off,
        _ => S::Pending,
    });
    b.set_version(v.get("version").and_then(Value::as_i64).unwrap_or(-1));
    b.set_current_version(i(v, "current_version"));
    b.set_analyzed_at(i(v, "analyzed_at"));
}

fn set_neighbours(
    mut b: capnp::struct_list::Builder<'_, rms_v1::neighbour::Owned>,
    list: &[Value],
) {
    for (n, v) in list.iter().enumerate() {
        let mut e = b.reborrow().get(n as u32);
        e.set_track_id(i(v, "id"));
        e.set_title(s(v, "title"));
        e.set_artist(s(v, "artist"));
        e.set_score(f(v, "score", 0.0) as f32);
    }
}

/// `[{name, value}]` features, or `[{name, score}]` labels.
fn set_features(mut b: capnp::struct_list::Builder<'_, rms_v1::feature::Owned>, list: &[Value]) {
    for (n, v) in list.iter().enumerate() {
        let mut e = b.reborrow().get(n as u32);
        e.set_name(s(v, "name"));
        let x = v.get("value").or_else(|| v.get("score"));
        e.set_value(x.and_then(Value::as_f64).unwrap_or(0.0) as f32);
    }
}

pub fn set_analysis(mut b: rms_v1::track_analysis::Builder<'_>, a: &Value) {
    static NULL: Value = Value::Null;
    let null = &NULL;
    fn result(stage: &Value) -> &Value {
        stage.get("result").unwrap_or(&NULL)
    }
    b.set_track_id(i(a, "track_id"));
    b.set_title(s(a, "title"));
    b.set_artist(s(a, "artist"));

    let file = a.get("file").unwrap_or(null);
    {
        let mut fb = b.reborrow().init_file();
        let path = s(file, "path");
        fb.set_path(if path.is_empty() { s(file, "url") } else { path });
        fb.set_format(s(file, "format"));
        fb.set_bitrate(u32_of(file, "bitrate"));
        fb.set_sample_rate(u32_of(file, "sample_rate"));
        fb.set_sample_size(u32_of(file, "sample_size"));
        fb.set_channels(u32_of(file, "channels"));
        fb.set_lossless(file.get("lossless").and_then(Value::as_bool).unwrap_or(false));
        fb.set_size_bytes(file.get("size").and_then(Value::as_u64).unwrap_or(0));
        fb.set_duration_secs(f(file, "duration", 0.0));
        fb.set_replay_gain(f(file, "replay_gain", f64::NAN));
        fb.set_bpm_tag(u32_of(file, "bpm_tag"));
        fb.set_fingerprint(s(file, "fingerprint"));
    }

    let st = a.get("bliss").unwrap_or(null);
    {
        let r = result(st);
        let mut bb = b.reborrow().init_bliss();
        set_stage(bb.reborrow().init_stage(), st);
        bb.set_loudness_lufs(f(r, "loudness", f64::NAN));
        bb.set_true_peak(f(r, "peak", f64::NAN));
        let feats = arr(r, "features");
        set_features(bb.reborrow().init_features(feats.len() as u32), feats);
        let near = arr(r, "nearest");
        set_neighbours(bb.reborrow().init_nearest(near.len() as u32), near);
        bb.set_duplicate_distance(f(r, "duplicate_distance", 0.0) as f32);
    }

    let st = a.get("rhythm").unwrap_or(null);
    {
        let r = result(st);
        let mut rb = b.reborrow().init_rhythm();
        set_stage(rb.reborrow().init_stage(), st);
        rb.set_bpm(f(r, "bpm", 0.0) as f32);
        rb.set_beat_confidence(f(r, "beat_confidence", 0.0) as f32);
        rb.set_beats(u32_of(r, "beats"));
        rb.set_bars(u32_of(r, "bars"));
        rb.set_first_downbeat_secs(f(r, "first_downbeat", -1.0) as f32);
        rb.set_key(s(r, "key"));
        rb.set_key_name(s(r, "key_name"));
        rb.set_key_confidence(f(r, "key_confidence", 0.0) as f32);
        let energy = arr(r, "energy");
        let mut eb = rb.reborrow().init_energy(energy.len() as u32);
        for (n, e) in energy.iter().enumerate() {
            eb.set(n as u32, e.as_f64().unwrap_or(0.0) as f32);
        }
        rb.set_energy_step_secs(f(r, "energy_step", 0.0) as f32);
    }

    let st = a.get("chromaprint").unwrap_or(null);
    {
        let r = result(st);
        let mut cb = b.reborrow().init_chromaprint();
        set_stage(cb.reborrow().init_stage(), st);
        cb.set_items(u32_of(r, "items"));
        cb.set_duration_secs(f(r, "duration", 0.0));
        let dups = arr(r, "duplicates");
        let mut db = cb.init_duplicates(dups.len() as u32);
        for (n, d) in dups.iter().enumerate() {
            let mut e = db.reborrow().get(n as u32);
            e.set_track_id(i(d, "id"));
            e.set_title(s(d, "title"));
            e.set_artist(s(d, "artist"));
            e.set_same_recording(d.get("same_recording").and_then(Value::as_bool).unwrap_or(false));
        }
    }

    let st = a.get("effnet").unwrap_or(null);
    {
        let r = result(st);
        let labels = r.get("labels").unwrap_or(null);
        let mut eb = b.reborrow().init_effnet();
        set_stage(eb.reborrow().init_stage(), st);
        let l = arr(labels, "styles");
        set_features(eb.reborrow().init_styles(l.len() as u32), l);
        let l = arr(labels, "moods");
        set_features(eb.reborrow().init_moods(l.len() as u32), l);
        let l = arr(labels, "themes");
        set_features(eb.reborrow().init_themes(l.len() as u32), l);
        let l = arr(labels, "instruments");
        set_features(eb.reborrow().init_instruments(l.len() as u32), l);
        let near = arr(r, "nearest");
        set_neighbours(eb.init_nearest(near.len() as u32), near);
    }

    let st = a.get("musicbrainz").unwrap_or(null);
    {
        let r = result(st);
        let mut mb = b.init_musicbrainz();
        set_stage(mb.reborrow().init_stage(), st);
        mb.set_mbid(s(r, "mbid"));
        mb.set_isrc(s(r, "isrc"));
        mb.set_artist_mbid(s(r, "artist_mbid"));
        mb.set_how(s(r, "how"));
        let genres = arr(r, "genres");
        let mut gb = mb.init_genres(genres.len() as u32);
        for (n, g) in genres.iter().enumerate() {
            gb.set(n as u32, g.as_str().unwrap_or_default());
        }
    }
}

pub fn set_progress(mut b: rms_v1::analysis_progress::Builder<'_>, p: &Value) {
    b.set_running(p.get("running").and_then(Value::as_bool).unwrap_or(false));
    let null = Value::Null;
    let count = |mut c: rms_v1::analysis_count::Builder<'_>, k: &str| {
        let v = p.get(k).unwrap_or(&null);
        c.set_enabled(v.get("enabled").and_then(Value::as_bool).unwrap_or(false));
        c.set_total(u32_of(v, "total"));
        c.set_done(u32_of(v, "done"));
        c.set_failed(u32_of(v, "failed"));
        c.set_pending(u32_of(v, "pending"));
    };
    count(b.reborrow().init_bliss(), "bliss");
    count(b.reborrow().init_rhythm(), "rhythm");
    count(b.reborrow().init_chromaprint(), "chromaprint");
    count(b.reborrow().init_effnet(), "effnet");
    count(b.init_musicbrainz(), "musicbrainz");
}
