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

pub fn value_to_json(v: &Value) -> J {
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
    let mut map = Map::new();
    for (k, v) in record {
        map.insert(k.to_owned(), value_to_json(v));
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
    match out {
        QueryOutput::Rows { columns, rows } => {
            // These cells are already JSON values. Feeding a Vec<Vec<J>> to
            // json! serializes the entire tree into a second tree, allocating
            // every row and copying every string a second time.
            let columns = J::Array(columns.iter().cloned().map(J::String).collect());
            let rows = J::Array(
                rows.iter()
                    .map(|row| J::Array(row.iter().map(value_to_json).collect()))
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
    let hits = db.search_text_with(table, column, query, top_k, &options)?;
    let hits_json: Vec<J> = hits
        .iter()
        .map(|h| {
            let mut hit =
                json!({"id": h.id, "score": h.score, "record": record_to_json(&h.record)});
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
    let hits = db.search_hybrid(table, &query)?;
    let hits_json: Vec<J> = hits
        .iter()
        .map(|h| json!({"id": h.id, "score": h.score, "record": record_to_json(&h.record)}))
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
    let hits = db.search_vector(table, column, &vector, top_k, &opts)?;
    let hits_json: Vec<J> = hits
        .iter()
        .map(|h| {
            json!({
                "id": h.id,
                "distance": h.distance,
                "record": record_to_json(&h.record),
            })
        })
        .collect();
    Ok(json!({ "hits": hits_json }))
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
