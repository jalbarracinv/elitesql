//! JSON marshaling used by the C ABI, the CLI, the sidecar protocol and
//! import/export. Scalar values map to native JSON; types JSON cannot carry
//! natively use a tagged object `{"$t": "...", ...}` that round-trips.

use serde_json::{json, Map, Value as J};

use crate::error::{Error, Result};
use crate::value::{parse_date_str, parse_time_str, parse_timestamp_str, ymd_from_days};
use crate::{ColumnType, QueryOutput, Record, Value};

const MICROS_PER_DAY: i64 = 86_400_000_000;

fn finite_f32(value: &J) -> Option<f32> {
    let value = value.as_f64()?;
    if !value.is_finite() || value < f32::MIN as f64 || value > f32::MAX as f64 {
        return None;
    }
    Some(value as f32)
}

pub fn format_date(days: i32) -> String {
    let (y, m, d) = ymd_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn format_time(micros: i64) -> String {
    let s = micros.div_euclid(1_000_000);
    let frac = micros.rem_euclid(1_000_000);
    let (h, m, sec) = (s / 3600, (s / 60) % 60, s % 60);
    if frac == 0 {
        format!("{h:02}:{m:02}:{sec:02}")
    } else {
        format!("{h:02}:{m:02}:{sec:02}.{frac:06}")
    }
}

pub fn format_timestamp(micros: i64) -> String {
    let days = micros.div_euclid(86_400_000_000);
    let tod = micros.rem_euclid(86_400_000_000);
    format!("{} {}Z", format_date(days as i32), format_time(tod))
}

/// Whether any integer in `j` lies outside JavaScript's exactly representable
/// range (|n| > 2^53 - 1).
fn json_has_unsafe_integer(j: &J) -> bool {
    const SAFE: i128 = 9_007_199_254_740_991;
    match j {
        J::Number(n) => {
            if let Some(i) = n.as_i64() {
                !(-SAFE..=SAFE).contains(&(i as i128))
            } else {
                n.as_u64().is_some_and(|u| u as i128 > SAFE)
            }
        }
        J::Array(items) => items.iter().any(json_has_unsafe_integer),
        J::Object(map) => map.values().any(json_has_unsafe_integer),
        _ => false,
    }
}

/// How vector cells travel in JSON output. `List` (the default) is a list of
/// numbers. The binary forms carry the little-endian components as base64 —
/// `{"$t":"vector","f32":"…"}` exact, `{"$t":"vector","f16":"…"}` half the
/// size — which is several times smaller and parses without a float per
/// component: what a client pulling thousands of embeddings wants. A vector
/// with a component beyond float16's range goes as `f32` even when `F16` is
/// asked, so nothing is ever rounded to infinity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VectorEncoding {
    #[default]
    List,
    F32,
    F16,
}

impl VectorEncoding {
    /// `"vector_encoding"` of a request: absent, `null` or `"list"`, `"f32"`, `"f16"`.
    pub fn from_request(request: &J) -> Result<Self> {
        match request.get("vector_encoding") {
            None | Some(J::Null) => Ok(Self::List),
            Some(J::String(s)) if s == "list" => Ok(Self::List),
            Some(J::String(s)) if s == "f32" => Ok(Self::F32),
            Some(J::String(s)) if s == "f16" => Ok(Self::F16),
            Some(_) => Err(Error::InvalidArgument(
                "vector_encoding must be \"list\", \"f32\" or \"f16\"".into(),
            )),
        }
    }
}

pub fn value_to_json(v: &Value) -> J {
    value_to_json_with(v, VectorEncoding::List)
}

/// `value_to_json`, with vector cells in the given encoding.
pub fn value_to_json_with(v: &Value, encoding: VectorEncoding) -> J {
    match v {
        Value::Vector(x)
            if encoding == VectorEncoding::F16 && x.iter().all(|c| c.abs() <= F16_MAX) =>
        {
            let mut bytes = Vec::with_capacity(x.len() * 2);
            for c in x {
                bytes.extend_from_slice(&f32_to_f16_bits(*c).to_le_bytes());
            }
            json!({"$t": "vector", "f16": base64_encode(&bytes)})
        }
        Value::Vector(x) if encoding != VectorEncoding::List => {
            let mut bytes = Vec::with_capacity(x.len() * 4);
            for c in x {
                bytes.extend_from_slice(&c.to_le_bytes());
            }
            json!({"$t": "vector", "f32": base64_encode(&bytes)})
        }
        _ => scalar_to_json(v),
    }
}

fn scalar_to_json(v: &Value) -> J {
    match v {
        Value::Null => J::Null,
        Value::Bool(b) => json!(b),
        Value::Int64(n) if !(-9_007_199_254_740_991..=9_007_199_254_740_991).contains(n) => {
            json!({"$t": "int64", "v": n.to_string()})
        }
        Value::Int64(n) => json!(n),
        Value::Float64(f) => match serde_json::Number::from_f64(*f) {
            Some(n) => J::Number(n),
            None => json!({"$t": "float64", "repr": f.to_string()}),
        },
        Value::Text(s) => json!(s),
        Value::Blob(b) => json!({"$t": "blob", "hex": hex_encode(b)}),
        Value::Timestamp(us) => json!({"$t": "timestamp", "us": us, "iso": format_timestamp(*us)}),
        // JavaScript's JSON.parse rounds integers beyond 2^53 before any
        // reviver runs, so such values travel as their exact JSON text and
        // are parsed by a precision-preserving parser in the client.
        Value::Json(j) if json_has_unsafe_integer(j) => {
            json!({"$t": "json", "text": j.to_string()})
        }
        Value::Json(j) => json!({"$t": "json", "v": j}),
        Value::Vector(v) => {
            json!({"$t": "vector", "v": v.iter().map(|x| *x as f64).collect::<Vec<_>>()})
        }
        Value::Date(days) => json!({"$t": "date", "days": days, "iso": format_date(*days)}),
        Value::Time(us) => json!({"$t": "time", "us": us, "iso": format_time(*us)}),
    }
}

/// Generic JSON -> Value: native scalars plus the tagged forms produced by
/// `value_to_json`. Untagged arrays/objects become `Value::Json`.
pub fn json_to_value(j: &J) -> Result<Value> {
    Ok(match j {
        J::Null => Value::Null,
        J::Bool(b) => Value::Bool(*b),
        J::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int64(i)
            } else {
                Value::Float64(n.as_f64().unwrap_or(f64::NAN))
            }
        }
        J::String(s) => Value::Text(s.clone()),
        J::Object(map) if map.contains_key("$t") => tagged_to_value(map)?,
        other => Value::Json(other.clone()),
    })
}

fn tagged_to_value(map: &Map<String, J>) -> Result<Value> {
    let tag = map.get("$t").and_then(|t| t.as_str()).unwrap_or_default();
    let bad = |msg: &str| Error::InvalidArgument(format!("invalid tagged value ({tag}): {msg}"));
    Ok(match tag {
        "int64" => {
            let repr = map
                .get("v")
                .and_then(|value| value.as_str())
                .ok_or_else(|| bad("missing string v"))?;
            Value::Int64(repr.parse().map_err(|_| bad("bad int64"))?)
        }
        "blob" => {
            let hex = map
                .get("hex")
                .and_then(|h| h.as_str())
                .ok_or_else(|| bad("missing hex"))?;
            Value::Blob(hex_decode(hex).ok_or_else(|| bad("bad hex"))?)
        }
        "timestamp" => match (
            map.get("us").and_then(|n| n.as_i64()),
            map.get("iso").and_then(|s| s.as_str()),
        ) {
            (Some(us), _) => Value::Timestamp(us),
            (None, Some(iso)) => Value::Timestamp(
                parse_timestamp_str(iso.trim_end_matches('Z').trim())
                    .ok_or_else(|| bad("bad iso"))?,
            ),
            _ => return Err(bad("missing us/iso")),
        },
        "date" => match (
            map.get("days").and_then(|n| n.as_i64()),
            map.get("iso").and_then(|s| s.as_str()),
        ) {
            (Some(days), _) => Value::Date(
                i32::try_from(days).map_err(|_| bad("days outside the int32 storage range"))?,
            ),
            (None, Some(iso)) => Value::Date(parse_date_str(iso).ok_or_else(|| bad("bad iso"))?),
            _ => return Err(bad("missing days/iso")),
        },
        "time" => match (
            map.get("us").and_then(|n| n.as_i64()),
            map.get("iso").and_then(|s| s.as_str()),
        ) {
            (Some(us), _) if (0..MICROS_PER_DAY).contains(&us) => Value::Time(us),
            (Some(_), _) => return Err(bad("us must be within one day")),
            (None, Some(iso)) => Value::Time(parse_time_str(iso).ok_or_else(|| bad("bad iso"))?),
            _ => return Err(bad("missing us/iso")),
        },
        "json" => match (map.get("v"), map.get("text").and_then(|text| text.as_str())) {
            (Some(v), _) => Value::Json(v.clone()),
            (None, Some(text)) => {
                Value::Json(serde_json::from_str(text).map_err(|_| bad("bad json text"))?)
            }
            _ => return Err(bad("missing v/text")),
        },
        "vector" if map.contains_key("f32") || map.contains_key("f16") => {
            let (text, width) = match (map.get("f32"), map.get("f16")) {
                (Some(J::String(t)), None) => (t, 4),
                (None, Some(J::String(t))) => (t, 2),
                _ => return Err(bad("vector needs one of f32/f16 as a base64 string")),
            };
            let bytes = base64_decode(text).ok_or_else(|| bad("bad base64 in vector"))?;
            if bytes.len() % width != 0 {
                return Err(bad("vector bytes are not a whole number of components"));
            }
            let out: Vec<f32> = bytes
                .chunks_exact(width)
                .map(|c| match width {
                    4 => f32::from_le_bytes([c[0], c[1], c[2], c[3]]),
                    _ => f16_bits_to_f32(u16::from_le_bytes([c[0], c[1]])),
                })
                .collect();
            if out.iter().any(|c| !c.is_finite()) {
                return Err(bad("component is outside finite float32"));
            }
            Value::Vector(out)
        }
        "vector" => {
            let arr = map
                .get("v")
                .and_then(|v| v.as_array())
                .ok_or_else(|| bad("missing v"))?;
            let mut out = Vec::with_capacity(arr.len());
            for x in arr {
                out.push(
                    finite_f32(x)
                        .ok_or_else(|| bad("component is non-numeric or outside finite float32"))?,
                );
            }
            Value::Vector(out)
        }
        "float64" => {
            let repr = map
                .get("repr")
                .and_then(|r| r.as_str())
                .ok_or_else(|| bad("missing repr"))?;
            Value::Float64(repr.parse().map_err(|_| bad("bad repr"))?)
        }
        other => {
            return Err(Error::InvalidArgument(format!(
                "unknown value tag '{other}'"
            )))
        }
    })
}

/// Schema-aware JSON -> Value for imports: the column type disambiguates
/// natural encodings ("2026-08-07" for a date column, a number for a
/// timestamp, a bare array for a vector).
pub fn json_to_value_for_type(j: &J, ty: ColumnType) -> Result<Value> {
    let mismatch =
        |j: &J| Error::InvalidArgument(format!("value {j} is not valid for a {ty} column"));
    if j.is_null() {
        return Ok(Value::Null);
    }
    let v = match (ty, j) {
        (ColumnType::Bool, J::Bool(b)) => Value::Bool(*b),
        (ColumnType::Int64, J::Number(n)) => Value::Int64(n.as_i64().ok_or_else(|| mismatch(j))?),
        (ColumnType::Float64, J::Number(n)) => {
            Value::Float64(n.as_f64().ok_or_else(|| mismatch(j))?)
        }
        (ColumnType::Text, J::String(s)) => Value::Text(s.clone()),
        (ColumnType::Timestamp, J::Number(n)) => {
            Value::Timestamp(n.as_i64().ok_or_else(|| mismatch(j))?)
        }
        (ColumnType::Timestamp, J::String(s)) => {
            Value::parse_timestamp(s.trim_end_matches('Z')).ok_or_else(|| mismatch(j))?
        }
        (ColumnType::Date, J::Number(n)) => Value::Date(
            i32::try_from(n.as_i64().ok_or_else(|| mismatch(j))?).map_err(|_| mismatch(j))?,
        ),
        (ColumnType::Date, J::String(s)) => Value::parse_date(s).ok_or_else(|| mismatch(j))?,
        (ColumnType::Time, J::Number(n)) => {
            let micros = n.as_i64().ok_or_else(|| mismatch(j))?;
            if !(0..MICROS_PER_DAY).contains(&micros) {
                return Err(mismatch(j));
            }
            Value::Time(micros)
        }
        (ColumnType::Time, J::String(s)) => Value::parse_time(s).ok_or_else(|| mismatch(j))?,
        (ColumnType::Json, other) if !matches!(other, J::Object(m) if m.contains_key("$t")) => {
            Value::Json(other.clone())
        }
        (ColumnType::Vector, J::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for x in arr {
                out.push(finite_f32(x).ok_or_else(|| mismatch(j))?);
            }
            Value::Vector(out)
        }
        (ColumnType::Blob, J::String(s)) => Value::Blob(hex_decode(s).ok_or_else(|| mismatch(j))?),
        _ => {
            // Fall back to the tagged forms, then verify the type matches.
            let v = json_to_value(j)?;
            if !v.matches(ty) {
                return Err(mismatch(j));
            }
            v
        }
    };
    Ok(v)
}

/// A full record (including "id") as a plain JSON object.
pub fn record_to_json(record: &Record) -> J {
    record_to_json_with(record, VectorEncoding::List)
}

/// `record_to_json`, with vector cells in the given encoding.
pub fn record_to_json_with(record: &Record, encoding: VectorEncoding) -> J {
    let mut map = Map::new();
    for (k, v) in record {
        map.insert(k.to_owned(), value_to_json_with(v, encoding));
    }
    J::Object(map)
}

/// Decode a record-shaped JSON object using the same native/tagged value
/// representation as SQL parameters and the C/sidecar protocols.
pub fn json_to_record(value: &J) -> Result<Record> {
    let object = value
        .as_object()
        .ok_or_else(|| Error::InvalidArgument("record must be a JSON object".into()))?;
    object
        .iter()
        .map(|(name, value)| Ok((name.clone(), json_to_value(value)?)))
        .collect()
}

/// The result of `Db::query` as JSON — the shape used by the C ABI and the
/// sidecar protocol.
pub fn output_to_json(out: &QueryOutput) -> J {
    output_to_json_with(out, VectorEncoding::List)
}

/// `output_to_json`, with vector cells in the given encoding.
pub fn output_to_json_with(out: &QueryOutput, encoding: VectorEncoding) -> J {
    match out {
        QueryOutput::Rows { columns, rows } => {
            // These cells are already JSON values. Feeding a Vec<Vec<J>> to
            // json! serializes the entire tree into a second tree, allocating
            // every row and copying every string a second time.
            let columns = J::Array(columns.iter().cloned().map(J::String).collect());
            let rows = J::Array(
                rows.iter()
                    .map(|row| {
                        J::Array(
                            row.iter()
                                .map(|v| value_to_json_with(v, encoding))
                                .collect(),
                        )
                    })
                    .collect(),
            );
            J::Object(Map::from_iter([
                ("columns".into(), columns),
                ("rows".into(), rows),
            ]))
        }
        QueryOutput::Inserted { ids } => json!({"inserted": ids}),
        QueryOutput::InsertedIdentity {
            ids,
            column,
            values,
        } => json!({
            "inserted": ids,
            "identity": {"column": column, "values": values.iter().map(|value| value_to_json(&Value::Int64(*value))).collect::<Vec<_>>()},
            "lastrowid": values.first().map(|value| value_to_json(&Value::Int64(*value))),
        }),
        QueryOutput::Affected(n) => json!({"affected": n}),
        QueryOutput::None => json!({"ok": true}),
    }
}

/// `output_to_json(out).to_string()`, written straight into the text.
///
/// Building the `serde_json::Value` tree first allocated every row and copied
/// every string once more only to print it; for a point read that was a
/// sizeable part of the whole call. Plain cells are printed here and tagged
/// ones go through `value_to_json`, so the text is byte for byte the same.
pub fn output_to_json_string(out: &QueryOutput) -> String {
    use std::io::Write as _;
    let QueryOutput::Rows { columns, rows } = out else {
        return output_to_json(out).to_string();
    };
    let mut text: Vec<u8> = Vec::with_capacity(32 + 16 * columns.len() + 48 * rows.len());
    text.extend_from_slice(b"{\"columns\":[");
    for (position, column) in columns.iter().enumerate() {
        if position > 0 {
            text.push(b',');
        }
        push_json_str(&mut text, column);
    }
    text.extend_from_slice(b"],\"rows\":[");
    for (row_position, row) in rows.iter().enumerate() {
        if row_position > 0 {
            text.push(b',');
        }
        text.push(b'[');
        for (position, cell) in row.iter().enumerate() {
            if position > 0 {
                text.push(b',');
            }
            match cell {
                Value::Null => text.extend_from_slice(b"null"),
                Value::Bool(true) => text.extend_from_slice(b"true"),
                Value::Bool(false) => text.extend_from_slice(b"false"),
                Value::Int64(n) if (-9_007_199_254_740_991..=9_007_199_254_740_991).contains(n) => {
                    let _ = write!(text, "{n}");
                }
                Value::Text(s) => push_json_str(&mut text, s),
                other => {
                    let _ = write!(text, "{}", value_to_json(other));
                }
            }
        }
        text.push(b']');
    }
    text.extend_from_slice(b"]}");
    String::from_utf8(text).expect("JSON text is UTF-8")
}

/// serde_json's own escaping, so strings print exactly as the tree did.
fn push_json_str(text: &mut Vec<u8>, value: &str) {
    serde_json::to_writer(text, value).expect("writing to a Vec cannot fail");
}

/// Execute SQL with separately encoded positional (JSON array) or named
/// (JSON object) parameters. Values use the same native/tagged representation
/// as query results, so no SQL text interpolation is involved.
pub fn query_with_params_json(db: &crate::Db, sql: &str, params: &J) -> Result<QueryOutput> {
    match params {
        J::Null => db.query(sql),
        J::Array(values) => {
            let values = values
                .iter()
                .map(json_to_value)
                .collect::<Result<Vec<_>>>()?;
            db.query_params(sql, &values)
        }
        J::Object(values) => {
            let values = values
                .iter()
                .map(|(name, value)| Ok((name.clone(), json_to_value(value)?)))
                .collect::<Result<Record>>()?;
            db.query_named_params(sql, &values)
        }
        _ => Err(Error::InvalidArgument(
            "SQL parameters must be a JSON array, object, or null".into(),
        )),
    }
}

/// Sidecar-oriented query execution with a hard cap on returned SELECT rows.
/// The executor applies the cap before building the caller-owned result, so a
/// complex SELECT cannot allocate an unbounded response and only then be
/// rejected by the transport.
pub fn query_with_params_json_bounded(
    db: &crate::Db,
    sql: &str,
    params: Option<&J>,
    max_rows: usize,
) -> Result<QueryOutput> {
    match params {
        None | Some(J::Null) => db.query_params_bounded(sql, &[], max_rows),
        Some(J::Array(values)) => {
            let values = values
                .iter()
                .map(json_to_value)
                .collect::<Result<Vec<_>>>()?;
            db.query_params_bounded(sql, &values, max_rows)
        }
        Some(J::Object(values)) => {
            let values = values
                .iter()
                .map(|(name, value)| Ok((name.clone(), json_to_value(value)?)))
                .collect::<Result<Record>>()?;
            db.query_named_params_bounded(sql, &values, max_rows)
        }
        Some(_) => Err(Error::InvalidArgument(
            "SQL parameters must be a JSON array, object, or null".into(),
        )),
    }
}

/// Transactional counterpart of [`query_with_params_json`].
pub fn query_txn_with_params_json(
    txn: &mut crate::Txn,
    sql: &str,
    params: &J,
) -> Result<QueryOutput> {
    match params {
        J::Null => txn.query(sql),
        J::Array(values) => {
            let values = values
                .iter()
                .map(json_to_value)
                .collect::<Result<Vec<_>>>()?;
            txn.query_params(sql, &values)
        }
        J::Object(values) => {
            let values = values
                .iter()
                .map(|(name, value)| Ok((name.clone(), json_to_value(value)?)))
                .collect::<Result<Record>>()?;
            txn.query_named(sql, &values)
        }
        _ => Err(Error::InvalidArgument(
            "SQL parameters must be a JSON array, object, or null".into(),
        )),
    }
}

pub fn query_txn_with_params_json_bounded(
    txn: &mut crate::Txn,
    sql: &str,
    params: Option<&J>,
    max_rows: usize,
) -> Result<QueryOutput> {
    match params {
        None | Some(J::Null) => txn.query_params_bounded(sql, &[], max_rows),
        Some(J::Array(values)) => {
            let values = values
                .iter()
                .map(json_to_value)
                .collect::<Result<Vec<_>>>()?;
            txn.query_params_bounded(sql, &values, max_rows)
        }
        Some(J::Object(values)) => {
            let values = values
                .iter()
                .map(|(name, value)| Ok((name.clone(), json_to_value(value)?)))
                .collect::<Result<Record>>()?;
            txn.query_named_bounded(sql, &values, max_rows)
        }
        Some(_) => Err(Error::InvalidArgument(
            "SQL parameters must be a JSON array, object, or null".into(),
        )),
    }
}

/// Create a vector index from a JSON params object (shared by the C ABI and
/// the sidecar): {"table","column","metric"?: "cosine"|"dot"|"l2",
/// "mode"?: "sync"|"async", "m"?, "ef_construction"?}.
pub fn create_vector_index_json(db: &crate::Db, params: &J) -> Result<J> {
    let table = params
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::InvalidArgument("missing 'table'".into()))?;
    let column = params
        .get("column")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::InvalidArgument("missing 'column'".into()))?;
    let mut opts = crate::VectorIndexOptions::default();
    match params.get("metric").and_then(|m| m.as_str()) {
        None => {}
        Some("cosine") => opts.metric = crate::VectorMetric::Cosine,
        Some("dot") => opts.metric = crate::VectorMetric::Dot,
        Some("l2") => opts.metric = crate::VectorMetric::L2,
        Some(other) => return Err(Error::InvalidArgument(format!("unknown metric '{other}'"))),
    }
    match params.get("mode").and_then(|m| m.as_str()) {
        None => {}
        Some("sync") => opts.mode = crate::IndexingMode::Sync,
        Some("async") => opts.mode = crate::IndexingMode::Async,
        Some(other) => return Err(Error::InvalidArgument(format!("unknown mode '{other}'"))),
    }
    if let Some(m) = params.get("m").and_then(|v| v.as_u64()) {
        opts.m = m as usize;
    }
    if let Some(efc) = params.get("ef_construction").and_then(|v| v.as_u64()) {
        opts.ef_construction = efc as usize;
    }
    if let Some(q) = params.get("quantized").and_then(|v| v.as_bool()) {
        opts.quantized = q;
    }
    db.create_vector_index(table, column, opts)?;
    Ok(json!(true))
}

/// Create a full-text index from a JSON params object: {"table","column",
/// "language"?: "es", "positions"?: bool}. Positions default to on for a
/// language analyzer and off for the default one.
pub fn create_text_index_json(db: &crate::Db, params: &J) -> Result<J> {
    let table = params
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::InvalidArgument("missing 'table'".into()))?;
    let column = params
        .get("column")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::InvalidArgument("missing 'column'".into()))?;
    let language = match params.get("language") {
        None | Some(J::Null) => None,
        Some(J::String(language)) => Some(language.as_str()),
        Some(_) => return Err(Error::InvalidArgument("'language' must be a string".into())),
    };
    let mut options =
        crate::TextIndexOptions::for_analyzer(crate::TextAnalyzer::from_language(language)?);
    match params.get("positions") {
        None | Some(J::Null) => {}
        Some(J::Bool(b)) => options.positions = *b,
        Some(_) => {
            return Err(Error::InvalidArgument(
                "'positions' must be a boolean".into(),
            ))
        }
    }
    db.create_text_index_with(table, column, options)?;
    Ok(json!(true))
}

/// Comparison operators a filter value may use instead of a plain value.
const RANGE_OPERATORS: [&str; 5] = [">=", ">", "<=", "<", "between"];

/// Whether a filter value is a range (`{">=": a, "<": b}`,
/// `{"between": [a, b]}`) rather than a value to compare for equality.
pub fn is_range_object(map: &Map<String, J>) -> bool {
    !map.is_empty()
        && !map.contains_key("$t")
        && map
            .keys()
            .all(|k| RANGE_OPERATORS.contains(&k.to_ascii_lowercase().as_str()))
}

/// Adds the conditions of one range object to `out` (one `RangeFilter` per
/// operator; together they are a conjunction).
pub fn push_range_filters(
    column: &str,
    ops: &[(String, Value, Option<Value>)],
    out: &mut Vec<crate::RangeFilter>,
) -> Result<()> {
    use std::ops::Bound::{Excluded, Included, Unbounded};
    for (op, value, high) in ops {
        let filter = match op.to_ascii_lowercase().as_str() {
            ">=" => crate::RangeFilter::new(column, Included(value.clone()), Unbounded),
            ">" => crate::RangeFilter::new(column, Excluded(value.clone()), Unbounded),
            "<=" => crate::RangeFilter::new(column, Unbounded, Included(value.clone())),
            "<" => crate::RangeFilter::new(column, Unbounded, Excluded(value.clone())),
            "between" => {
                let high = high.clone().ok_or_else(|| {
                    Error::InvalidArgument(format!("filter '{column}': between needs two values"))
                })?;
                crate::RangeFilter::between(column, value.clone(), high)
            }
            other => {
                return Err(Error::InvalidArgument(format!(
                    "filter '{column}': unknown operator '{other}' (use >=, >, <=, < or between)"
                )))
            }
        };
        out.push(filter);
    }
    Ok(())
}

/// A search `"filter"`: `{col: value}` for equality, `{col: {">=": a,
/// "<": b}}` or `{col: {"between": [a, b]}}` for ranges.
fn filters_from_json(params: &J) -> Result<(Option<Record>, Vec<crate::RangeFilter>)> {
    let Some(filter) = params.get("filter").and_then(|f| f.as_object()) else {
        return Ok((None, Vec::new()));
    };
    let mut equal = Record::new();
    let mut ranges = Vec::new();
    for (column, value) in filter {
        match value {
            J::Object(map) if is_range_object(map) => {
                let mut ops = Vec::new();
                for (op, operand) in map {
                    if op.eq_ignore_ascii_case("between") {
                        let pair =
                            operand.as_array().filter(|a| a.len() == 2).ok_or_else(|| {
                                Error::InvalidArgument(format!(
                                    "filter '{column}': between takes [low, high]"
                                ))
                            })?;
                        ops.push((
                            op.clone(),
                            json_to_value(&pair[0])?,
                            Some(json_to_value(&pair[1])?),
                        ));
                    } else {
                        ops.push((op.clone(), json_to_value(operand)?, None));
                    }
                }
                push_range_filters(column, &ops, &mut ranges)?;
            }
            other => {
                equal.insert(column.clone(), json_to_value(other)?);
            }
        }
    }
    let equal = (!equal.is_empty()).then_some(equal);
    Ok((equal, ranges))
}

/// `"highlight"` of a text search: `true` for the defaults, or
/// `{"start","stop","max_words","ellipsis"}` with any subset.
fn highlight_from_json(params: &J) -> Result<Option<crate::HighlightOptions>> {
    match params.get("highlight") {
        None | Some(J::Null) | Some(J::Bool(false)) => Ok(None),
        Some(J::Bool(true)) => Ok(Some(crate::HighlightOptions::default())),
        Some(J::Object(map)) => {
            let mut options = crate::HighlightOptions::default();
            for (key, value) in map {
                let bad = || Error::InvalidArgument(format!("highlight: bad '{key}'"));
                match key.as_str() {
                    "start" => options.start = value.as_str().ok_or_else(bad)?.to_owned(),
                    "stop" => options.stop = value.as_str().ok_or_else(bad)?.to_owned(),
                    "ellipsis" => options.ellipsis = value.as_str().ok_or_else(bad)?.to_owned(),
                    "max_words" => {
                        options.max_words =
                            value.as_u64().filter(|n| *n > 0).ok_or_else(bad)? as usize
                    }
                    _ => return Err(bad()),
                }
            }
            Ok(Some(options))
        }
        Some(_) => Err(Error::InvalidArgument(
            "'highlight' must be a boolean or an object".into(),
        )),
    }
}

fn match_all_from_json(params: &J) -> Result<bool> {
    match params.get("match_all") {
        None | Some(J::Null) => Ok(false),
        Some(J::Bool(b)) => Ok(*b),
        Some(_) => Err(Error::InvalidArgument(
            "'match_all' must be a boolean".into(),
        )),
    }
}

/// BM25 full-text search: {"table","column","query","top_k"?,
/// "filter"?: {col: value | {op: value}}, "columns"?, "match_all"?,
/// "highlight"?} -> {"hits":[{"id","score","record","snippet"?}]}.
/// Optional `"columns"` of a search request: which columns each hit carries.
/// Absent means every column, as before.
fn columns_from_json(params: &J) -> Result<Option<Vec<String>>> {
    let Some(value) = params.get("columns") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let list = value
        .as_array()
        .ok_or_else(|| Error::InvalidArgument("'columns' must be an array of names".into()))?;
    list.iter()
        .map(|name| {
            name.as_str()
                .map(str::to_owned)
                .ok_or_else(|| Error::InvalidArgument("'columns' must hold strings".into()))
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

pub fn search_text_json(db: &crate::Db, params: &J) -> Result<J> {
    let table = params
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::InvalidArgument("missing 'table'".into()))?;
    let column = params
        .get("column")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::InvalidArgument("missing 'column'".into()))?;
    let query = params
        .get("query")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::InvalidArgument("missing 'query'".into()))?;
    let top_k = params.get("top_k").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
    let (filter, ranges) = filters_from_json(params)?;
    // `"columns"` narrows what each hit carries; an empty list asks for ids
    // and scores alone, which is what a caller that only ranks needs.
    let columns = columns_from_json(params)?;
    let options = crate::TextSearchOptions {
        filter,
        ranges,
        columns,
        match_all: match_all_from_json(params)?,
        highlight: highlight_from_json(params)?,
    };
    let encoding = VectorEncoding::from_request(params)?;
    let hits = db.search_text_with(table, column, query, top_k, &options)?;
    let hits_json: Vec<J> = hits
        .iter()
        .map(|h| {
            let mut hit = json!({"id": h.id, "score": h.score, "record": record_to_json_with(&h.record, encoding)});
            if let Some(snippet) = &h.snippet {
                hit["snippet"] = J::String(snippet.clone());
            }
            hit
        })
        .collect();
    Ok(json!({ "hits": hits_json }))
}

/// Hybrid (RRF) search: {"table","top_k"?,"ef_search"?,"filter"?,
/// "text"?: {"column","query"}, "vector"?: {"column","vector":[..]}}.
pub fn search_hybrid_json(db: &crate::Db, params: &J) -> Result<J> {
    let table = params
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::InvalidArgument("missing 'table'".into()))?;
    let text = match params.get("text").and_then(|t| t.as_object()) {
        None => None,
        Some(t) => Some((
            t.get("column")
                .and_then(|v| v.as_str())
                .ok_or_else(|| Error::InvalidArgument("text: missing 'column'".into()))?,
            t.get("query")
                .and_then(|v| v.as_str())
                .ok_or_else(|| Error::InvalidArgument("text: missing 'query'".into()))?,
        )),
    };
    let vector_data: Option<(&str, Vec<f32>)> = match params
        .get("vector")
        .and_then(|v| v.as_object())
    {
        None => None,
        Some(v) => {
            let column = v
                .get("column")
                .and_then(|c| c.as_str())
                .ok_or_else(|| Error::InvalidArgument("vector: missing 'column'".into()))?;
            let vec: Vec<f32> = v
                .get("vector")
                .and_then(|a| a.as_array())
                .ok_or_else(|| Error::InvalidArgument("vector: missing 'vector'".into()))?
                .iter()
                .map(finite_f32)
                .collect::<Option<_>>()
                .ok_or_else(|| Error::InvalidArgument("vector: non-numeric component".into()))?;
            Some((column, vec))
        }
    };
    let (filter, ranges) = filters_from_json(params)?;
    let query = crate::HybridQuery {
        text,
        vector: vector_data.as_ref().map(|(c, v)| (*c, v.as_slice())),
        top_k: params.get("top_k").and_then(|v| v.as_u64()).unwrap_or(10) as usize,
        ef_search: params
            .get("ef_search")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
        filter,
        ranges,
        match_all: match_all_from_json(params)?,
    };
    let encoding = VectorEncoding::from_request(params)?;
    let hits = db.search_hybrid(table, &query)?;
    let hits_json: Vec<J> = hits
        .iter()
        .map(|h| json!({"id": h.id, "score": h.score, "record": record_to_json_with(&h.record, encoding)}))
        .collect();
    Ok(json!({ "hits": hits_json }))
}

/// Run an ANN search described by a JSON params object — the shared shape
/// of the C ABI and the sidecar protocol: {"table","column","vector":[...],
/// "top_k"?, "ef_search"?, "filter"?: {col: value}}.
pub fn search_vector_json(db: &crate::Db, params: &J) -> Result<J> {
    let table = params
        .get("table")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::InvalidArgument("missing 'table'".into()))?;
    let column = params
        .get("column")
        .and_then(|v| v.as_str())
        .ok_or_else(|| Error::InvalidArgument("missing 'column'".into()))?;
    let vector: Vec<f32> = params
        .get("vector")
        .and_then(|v| v.as_array())
        .ok_or_else(|| Error::InvalidArgument("missing 'vector'".into()))?
        .iter()
        .map(finite_f32)
        .collect::<Option<_>>()
        .ok_or_else(|| Error::InvalidArgument("non-numeric vector component".into()))?;
    let top_k = params.get("top_k").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
    let (filter, ranges) = filters_from_json(params)?;
    let opts = crate::VectorSearchOptions {
        ef_search: params
            .get("ef_search")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize),
        filter,
        ranges,
    };
    let encoding = VectorEncoding::from_request(params)?;
    let hits = db.search_vector(table, column, &vector, top_k, &opts)?;
    let hits_json: Vec<J> = hits
        .iter()
        .map(|h| {
            json!({
                "id": h.id,
                "distance": h.distance,
                "record": record_to_json_with(&h.record, encoding),
            })
        })
        .collect();
    Ok(json!({ "hits": hits_json }))
}

/// Largest finite float16 (65504).
const F16_MAX: f32 = 65504.0;

/// IEEE 754 binary16 bits of `x`, rounded to nearest even. Finite inputs only
/// reach it within ±F16_MAX; subnormals and signed zero are kept.
fn f32_to_f16_bits(x: f32) -> u16 {
    let bits = x.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let mant = bits & 0x007f_ffff;
    if exp == 0xff {
        return sign | 0x7c00 | if mant != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        // Subnormal: shift the mantissa (with its implicit 1) into place.
        let m = mant | 0x0080_0000;
        let shift = (14 - e) as u32;
        let half = 1u32 << (shift - 1);
        let rest = m & ((1u32 << shift) - 1);
        let mut out = (m >> shift) as u16;
        if rest > half || (rest == half && out & 1 == 1) {
            out += 1;
        }
        return sign | out;
    }
    let mut out = ((e as u32) << 10 | (mant >> 13)) as u16;
    let rest = mant & 0x1fff;
    if rest > 0x1000 || (rest == 0x1000 && out & 1 == 1) {
        out += 1; // may carry into the exponent, which is the correct rounding
    }
    sign | out
}

fn f16_bits_to_f32(h: u16) -> f32 {
    let sign = ((h & 0x8000) as u32) << 16;
    let exp = ((h >> 10) & 0x1f) as u32;
    let mant = (h & 0x03ff) as u32;
    let bits = match (exp, mant) {
        (0, 0) => sign,
        (0, m) => {
            // Subnormal: normalize.
            let mut e = 127 - 15 + 1;
            let mut m = m;
            while m & 0x0400 == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((m & 0x03ff) << 13)
        }
        (0x1f, 0) => sign | 0x7f80_0000,
        (0x1f, m) => sign | 0x7f80_0000 | (m << 13),
        (e, m) => sign | ((e + 127 - 15) << 23) | (m << 13),
    };
    f32::from_bits(bits)
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding (RFC 4648), which every client decodes natively.
fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    for (i, quad) in text.chunks(4).enumerate() {
        let last = i == text.len() / 4 - 1;
        let pad = quad.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for &c in &quad[..4 - pad] {
            n = n << 6 | value(c)?;
        }
        n <<= 6 * pad as u32;
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

#[cfg(test)]
mod vector_encoding_tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (raw, enc) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(raw.as_bytes()), enc);
            assert_eq!(base64_decode(enc).unwrap(), raw.as_bytes());
        }
        assert_eq!(base64_decode("Zg="), None);
        assert_eq!(base64_decode("Zg==Zg=="), None);
        assert_eq!(base64_decode("Z!=="), None);
    }

    #[test]
    fn f16_conversion_is_exact_where_representable_and_rounds_to_even() {
        for (x, bits) in [
            (0.0f32, 0x0000u16),
            (-0.0, 0x8000),
            (1.0, 0x3c00),
            (-2.0, 0xc000),
            (0.5, 0x3800),
            (65504.0, 0x7bff),
            (6.1035156e-5, 0x0400),
            (5.9604645e-8, 0x0001),
            (0.33325195, 0x3555),
        ] {
            assert_eq!(f32_to_f16_bits(x), bits, "{x}");
            assert_eq!(f16_bits_to_f32(bits).to_bits(), x.to_bits(), "{bits:#x}");
        }
        // 1 + 2^-11 is exactly between 1 and the next float16: ties go to even (1.0).
        assert_eq!(f32_to_f16_bits(1.0 + 1.0 / 2048.0), 0x3c00);
        assert_eq!(f32_to_f16_bits(1.0 + 3.0 / 2048.0), 0x3c02);
        assert_eq!(f32_to_f16_bits(1e-9), 0x0000);
        // Every float16 survives the round trip through f32.
        for h in 0u16..=0xffff {
            let x = f16_bits_to_f32(h);
            if x.is_finite() {
                assert_eq!(f32_to_f16_bits(x), h, "{h:#x}");
            }
        }
    }

    #[test]
    fn vectors_round_trip_in_every_encoding() {
        let v = Value::Vector(vec![0.25, -1.5, 2.718_281_7, 1e-3, 0.0]);
        for enc in [
            VectorEncoding::List,
            VectorEncoding::F32,
            VectorEncoding::F16,
        ] {
            let j = value_to_json_with(&v, enc);
            let back = json_to_value(&j).unwrap();
            let (Value::Vector(a), Value::Vector(b)) = (&v, &back) else {
                panic!()
            };
            let tol = if enc == VectorEncoding::F16 {
                1e-3
            } else {
                0.0
            };
            assert!(
                a.iter()
                    .zip(b)
                    .all(|(x, y)| (x - y).abs() <= tol * x.abs().max(1.0)),
                "{enc:?}: {b:?}"
            );
        }
        assert!(value_to_json_with(&v, VectorEncoding::F16)
            .get("f16")
            .is_some());
        // Beyond float16's range the vector goes as exact f32 instead of turning into infinity.
        let big = Value::Vector(vec![1e6, 1.0]);
        let j = value_to_json_with(&big, VectorEncoding::F16);
        assert!(j.get("f32").is_some());
        assert_eq!(json_to_value(&j).unwrap(), big);
        // Non-vector values are unaffected.
        assert_eq!(
            value_to_json_with(&Value::Int64(7), VectorEncoding::F16),
            json!(7)
        );
    }

    #[test]
    fn encoding_is_read_from_the_request_and_bad_input_is_refused() {
        assert_eq!(
            VectorEncoding::from_request(&json!({})).unwrap(),
            VectorEncoding::List
        );
        assert_eq!(
            VectorEncoding::from_request(&json!({"vector_encoding": "f16"})).unwrap(),
            VectorEncoding::F16
        );
        assert!(VectorEncoding::from_request(&json!({"vector_encoding": "bf16"})).is_err());
        assert!(json_to_value(&json!({"$t": "vector", "f32": "AAA"})).is_err());
        assert!(json_to_value(&json!({"$t": "vector", "f32": "AACAfw=="})).is_err()); // +inf
        assert!(json_to_value(&json!({"$t": "vector", "f16": "AAA=", "f32": "AAAAAA=="})).is_err());
    }
}

#[cfg(test)]
mod output_text_tests {
    use super::*;

    /// The direct writer prints exactly what the `Value` tree printed, for
    /// every kind of cell, including escapes and the tagged forms.
    #[test]
    fn direct_rows_text_matches_the_json_tree() {
        let cells = vec![
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Int64(0),
            Value::Int64(-42),
            Value::Int64(9_007_199_254_740_991),
            Value::Int64(9_007_199_254_740_992),
            Value::Int64(i64::MIN),
            Value::Float64(1.0),
            Value::Float64(-0.25),
            Value::Float64(1e300),
            Value::Float64(f64::NAN),
            Value::Float64(f64::INFINITY),
            Value::Text(String::new()),
            Value::Text("plain".into()),
            Value::Text(
                "quote \" slash \\ newline \n tab \t nul \u{0} bell \u{7} é 漢 🎉 $t".into(),
            ),
            Value::Blob(vec![0, 1, 254, 255]),
            Value::Timestamp(1_700_000_000_123_456),
            Value::Date(19_000),
            Value::Time(3_600_000_001),
            Value::Vector(vec![0.5, -1.25]),
            Value::Json(
                serde_json::json!({"a": [1, 2, {"b": null}], "big": 18446744073709551615u64}),
            ),
        ];
        let columns = vec!["id".to_string(), "we\"ird\\col".to_string()];
        for rows in [
            vec![],
            vec![cells.clone()],
            cells.chunks(3).map(<[Value]>::to_vec).collect::<Vec<_>>(),
        ] {
            let out = QueryOutput::Rows {
                columns: columns.clone(),
                rows,
            };
            assert_eq!(
                output_to_json_string(&out),
                output_to_json(&out).to_string()
            );
        }
        for out in [
            QueryOutput::Affected(3),
            QueryOutput::None,
            QueryOutput::Inserted {
                ids: vec!["x".into()],
            },
        ] {
            assert_eq!(
                output_to_json_string(&out),
                output_to_json(&out).to_string()
            );
        }
    }
}
