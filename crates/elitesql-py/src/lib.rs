//! Native CPython extension (`elitesql._native`) built with PyO3 (`abi3-py39`).
//!
//! Eliminates `ctypes` + double-JSON serialization for embedded Python calls,
//! releases the GIL around every Rust engine operation, and accepts contiguous
//! `float32` buffers (NumPy arrays, `array('f')`, `memoryview`) directly via
//! the CPython buffer protocol.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use elitesql_core::{
    Db, DbOptions, Durability, Error, HighlightOptions, HybridQuery, IndexingMode, QueryOutput,
    RangeFilter, Record, Snapshot, TextAnalyzer, TextIndexOptions, TextSearchOptions, Txn, Value,
    VectorIndexOptions, VectorMetric, VectorSearchOptions,
};
use pyo3::buffer::PyBuffer;
use pyo3::exceptions::{PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyBool, PyBytes, PyDict, PyFloat, PyInt, PyList, PyNone, PySequence, PyString, PyTuple,
};

// Cached Python `datetime` module classes so timestamp/date/time conversions
// avoid importing `datetime` on every row.
struct DatetimeTypes {
    date: Py<PyAny>,
    time: Py<PyAny>,
    datetime: Py<PyAny>,
    utc: Py<PyAny>,
    epoch_ordinal: i32,
}

static DATETIME_TYPES: PyOnceLock<DatetimeTypes> = PyOnceLock::new();

fn datetime_types(py: Python<'_>) -> PyResult<&'static DatetimeTypes> {
    DATETIME_TYPES.get_or_try_init(py, || {
        let dt = py.import("datetime")?;
        let date = dt.getattr("date")?;
        let time = dt.getattr("time")?;
        let datetime = dt.getattr("datetime")?;
        let timezone = dt.getattr("timezone")?;
        let utc = timezone.getattr("utc")?;
        let epoch_ordinal: i32 = date
            .call1((1970, 1, 1))?
            .call_method0("toordinal")?
            .extract()?;
        Ok(DatetimeTypes {
            date: date.unbind(),
            time: time.unbind(),
            datetime: datetime.unbind(),
            utc: utc.unbind(),
            epoch_ordinal,
        })
    })
}

fn map_err(err: Error) -> PyErr {
    // Encode stable engine error code in args `(code, message)` so the Python
    // wrapper can construct `EliteSQLError(code, message)` without string parsing.
    PyRuntimeError::new_err((err.code(), err.to_string()))
}

/// Extract a vector of `f32` either zero-copy from a CPython buffer (`float32`
/// NumPy ndarray, `array('f')`, `memoryview`) or from any Python sequence of floats.
fn py_to_f32_vec(obj: &Bound<'_, PyAny>) -> PyResult<Vec<f32>> {
    if let Ok(buf) = PyBuffer::<f32>::get(obj) {
        if buf.is_c_contiguous() {
            let py = obj.py();
            if let Some(slice) = buf.as_slice(py) {
                let mut out = Vec::with_capacity(slice.len());
                for cell in slice {
                    let v = cell.get();
                    if !v.is_finite() {
                        return Err(PyValueError::new_err("vector elements must be finite"));
                    }
                    out.push(v);
                }
                return Ok(out);
            }
        }
    }
    let seq = obj.cast::<PySequence>()?;
    let len = seq.len()?;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let v: f32 = seq.get_item(i)?.extract()?;
        if !v.is_finite() {
            return Err(PyValueError::new_err("vector elements must be finite"));
        }
        out.push(v);
    }
    Ok(out)
}

fn py_to_json_value(obj: &Bound<'_, PyAny>) -> PyResult<serde_json::Value> {
    if obj.is_none() {
        return Ok(serde_json::Value::Null);
    }
    if obj.is_instance_of::<PyBool>() {
        return Ok(serde_json::Value::Bool(obj.extract::<bool>()?));
    }
    if obj.is_instance_of::<PyInt>() {
        return Ok(serde_json::Value::Number(obj.extract::<i64>()?.into()));
    }
    if obj.is_instance_of::<PyFloat>() {
        let f: f64 = obj.extract()?;
        let n = serde_json::Number::from_f64(f)
            .ok_or_else(|| PyValueError::new_err("JSON float must be finite"))?;
        return Ok(serde_json::Value::Number(n));
    }
    if obj.is_instance_of::<PyString>() {
        return Ok(serde_json::Value::String(obj.extract::<String>()?));
    }
    if let Ok(list) = obj.cast::<PyList>() {
        let mut items = Vec::with_capacity(list.len());
        for item in list.iter() {
            items.push(py_to_json_value(&item)?);
        }
        return Ok(serde_json::Value::Array(items));
    }
    if let Ok(tuple) = obj.cast::<PyTuple>() {
        let mut items = Vec::with_capacity(tuple.len());
        for item in tuple.iter() {
            items.push(py_to_json_value(&item)?);
        }
        return Ok(serde_json::Value::Array(items));
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        let mut map = serde_json::Map::with_capacity(dict.len());
        for (k, v) in dict.iter() {
            let key: String = k.extract()?;
            map.insert(key, py_to_json_value(&v)?);
        }
        return Ok(serde_json::Value::Object(map));
    }
    Err(PyTypeError::new_err(format!(
        "unsupported JSON value type: {}",
        obj.get_type().name()?
    )))
}

fn py_to_value(obj: &Bound<'_, PyAny>) -> PyResult<Value> {
    if obj.is_none() {
        return Ok(Value::Null);
    }
    if obj.is_instance_of::<PyBool>() {
        return Ok(Value::Bool(obj.extract::<bool>()?));
    }
    if obj.is_instance_of::<PyInt>() {
        return Ok(Value::Int64(obj.extract::<i64>()?));
    }
    if obj.is_instance_of::<PyFloat>() {
        return Ok(Value::Float64(obj.extract::<f64>()?));
    }
    if obj.is_instance_of::<PyString>() {
        return Ok(Value::Text(obj.extract::<String>()?));
    }
    if let Ok(bytes) = obj.cast::<PyBytes>() {
        return Ok(Value::Blob(bytes.as_bytes().to_vec()));
    }
    // Contiguous float32 buffers (numpy.ndarray(dtype=float32), array('f'), memoryview)
    // map directly to `Value::Vector` with zero JSON overhead!
    if let Ok(buf) = PyBuffer::<f32>::get(obj) {
        if buf.is_c_contiguous() {
            let py = obj.py();
            if let Some(slice) = buf.as_slice(py) {
                let mut vec = Vec::with_capacity(slice.len());
                for cell in slice {
                    let v = cell.get();
                    if !v.is_finite() {
                        return Err(PyValueError::new_err("vector elements must be finite"));
                    }
                    vec.push(v);
                }
                return Ok(Value::Vector(vec));
            }
        }
    }
    if let Ok(raw) = obj.extract::<Vec<u8>>() {
        // Handles `bytearray` and `memoryview` of bytes.
        if obj.hasattr("decode").unwrap_or(false) || obj.get_type().name()? == "memoryview" {
            return Ok(Value::Blob(raw));
        }
    }
    let py = obj.py();
    let dts = datetime_types(py)?;
    if obj.is_instance(dts.datetime.bind(py))? {
        let tz = obj.getattr("tzinfo")?;
        let utc_dt = if tz.is_none() {
            obj.call_method1("replace", (dts.utc.bind(py),))?
        } else {
            obj.call_method1("astimezone", (dts.utc.bind(py),))?
        };
        let ts: f64 = utc_dt.call_method0("timestamp")?.extract()?;
        let micros = (ts * 1_000_000.0).round() as i64;
        return Ok(Value::Timestamp(micros));
    }
    if obj.is_instance(dts.date.bind(py))? {
        let ord: i32 = obj.call_method0("toordinal")?.extract()?;
        return Ok(Value::Date(ord - dts.epoch_ordinal));
    }
    if obj.is_instance(dts.time.bind(py))? {
        let h: i64 = obj.getattr("hour")?.extract()?;
        let m: i64 = obj.getattr("minute")?.extract()?;
        let s: i64 = obj.getattr("second")?.extract()?;
        let us: i64 = obj.getattr("microsecond")?.extract()?;
        return Ok(Value::Time((((h * 60) + m) * 60 + s) * 1_000_000 + us));
    }
    if obj.is_instance_of::<PyDict>()
        || obj.is_instance_of::<PyList>()
        || obj.is_instance_of::<PyTuple>()
    {
        return Ok(Value::Json(py_to_json_value(obj)?));
    }
    Err(PyTypeError::new_err(format!(
        "unsupported EliteSQL parameter type: {}",
        obj.get_type().name()?
    )))
}

fn json_to_py<'py>(py: Python<'py>, value: &serde_json::Value) -> PyResult<Bound<'py, PyAny>> {
    match value {
        serde_json::Value::Null => Ok(PyNone::get(py).to_owned().into_any()),
        serde_json::Value::Bool(b) => Ok(PyBool::new(py, *b).to_owned().into_any()),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i.into_pyobject(py)?.into_any())
            } else if let Some(u) = n.as_u64() {
                Ok(u.into_pyobject(py)?.into_any())
            } else {
                Ok(n.as_f64().unwrap_or(0.0).into_pyobject(py)?.into_any())
            }
        }
        serde_json::Value::String(s) => Ok(PyString::new(py, s).into_any()),
        serde_json::Value::Array(arr) => {
            let list = PyList::empty(py);
            for item in arr {
                list.append(json_to_py(py, item)?)?;
            }
            Ok(list.into_any())
        }
        serde_json::Value::Object(map) => {
            let dict = PyDict::new(py);
            for (k, v) in map {
                dict.set_item(k, json_to_py(py, v)?)?;
            }
            Ok(dict.into_any())
        }
    }
}

fn value_to_py<'py>(py: Python<'py>, value: &Value) -> PyResult<Bound<'py, PyAny>> {
    match value {
        Value::Null => Ok(PyNone::get(py).to_owned().into_any()),
        Value::Bool(b) => Ok(PyBool::new(py, *b).to_owned().into_any()),
        Value::Int64(i) => Ok(i.into_pyobject(py)?.into_any()),
        Value::Float64(f) => Ok(f.into_pyobject(py)?.into_any()),
        Value::Text(s) => Ok(PyString::new(py, s).into_any()),
        Value::Blob(b) => Ok(PyBytes::new(py, b).into_any()),
        Value::Timestamp(us) => {
            let dts = datetime_types(py)?;
            let secs = (*us as f64) / 1_000_000.0;
            dts.datetime
                .bind(py)
                .call_method1("fromtimestamp", (secs, dts.utc.bind(py)))
        }
        Value::Date(days) => {
            let dts = datetime_types(py)?;
            dts.date
                .bind(py)
                .call_method1("fromordinal", (dts.epoch_ordinal + *days,))
        }
        Value::Time(us) => {
            let dts = datetime_types(py)?;
            let total_s = *us / 1_000_000;
            let rem_us = (*us % 1_000_000) as u32;
            let h = (total_s / 3600) as u32;
            let m = ((total_s % 3600) / 60) as u32;
            let s = (total_s % 60) as u32;
            dts.time.bind(py).call1((h, m, s, rem_us))
        }
        Value::Json(j) => json_to_py(py, j),
        Value::Vector(v) => {
            let list = PyList::new(py, v.iter().map(|&f| f64::from(f)))?;
            Ok(list.into_any())
        }
    }
}

fn record_to_py<'py>(py: Python<'py>, record: &Record) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    for (k, v) in record.iter() {
        dict.set_item(k, value_to_py(py, v)?)?;
    }
    Ok(dict)
}

fn py_dict_to_record(dict: &Bound<'_, PyDict>) -> PyResult<Record> {
    let mut rec = Record::new();
    for (k, v) in dict.iter() {
        let key: String = k.extract()?;
        rec.insert(key, py_to_value(&v)?);
    }
    Ok(rec)
}

/// Operators a search filter value may use: `{"at": {">=": a, "<": b}}`,
/// `{"at": {"between": (a, b)}}`.
const RANGE_OPERATORS: [&str; 5] = [">=", ">", "<=", "<", "between"];

/// A search `filter` dict: plain values compare for equality, a dict whose
/// keys are all operators is a range.
fn py_filter(dict: Option<&Bound<'_, PyDict>>) -> PyResult<(Option<Record>, Vec<RangeFilter>)> {
    let Some(dict) = dict else {
        return Ok((None, Vec::new()));
    };
    let mut equal = Record::new();
    let mut ranges = Vec::new();
    for (k, v) in dict.iter() {
        let column: String = k.extract()?;
        let ops = v.cast::<PyDict>().ok().filter(|ops| {
            !ops.is_empty()
                && ops.iter().all(|(op, _)| {
                    op.extract::<String>()
                        .is_ok_and(|op| RANGE_OPERATORS.contains(&op.to_ascii_lowercase().as_str()))
                })
        });
        let Some(ops) = ops else {
            equal.insert(column, py_to_value(&v)?);
            continue;
        };
        let mut parsed = Vec::new();
        for (op, operand) in ops.iter() {
            let op: String = op.extract()?;
            if op.eq_ignore_ascii_case("between") {
                let pair: Vec<Bound<'_, PyAny>> = operand.extract().map_err(|_| {
                    PyValueError::new_err(format!(
                        "filter '{column}': between takes a (low, high) pair"
                    ))
                })?;
                if pair.len() != 2 {
                    return Err(PyValueError::new_err(format!(
                        "filter '{column}': between takes a (low, high) pair"
                    )));
                }
                parsed.push((op, py_to_value(&pair[0])?, Some(py_to_value(&pair[1])?)));
            } else {
                parsed.push((op, py_to_value(&operand)?, None));
            }
        }
        elitesql_core::jsonio::push_range_filters(&column, &parsed, &mut ranges)
            .map_err(map_err)?;
    }
    Ok(((!equal.is_empty()).then_some(equal), ranges))
}

/// `highlight=True` or a dict with any of start/stop/max_words/ellipsis.
fn py_highlight(obj: Option<&Bound<'_, PyAny>>) -> PyResult<Option<HighlightOptions>> {
    let Some(obj) = obj else {
        return Ok(None);
    };
    if obj.is_none() {
        return Ok(None);
    }
    if obj.is_instance_of::<PyBool>() {
        return Ok(obj.extract::<bool>()?.then(HighlightOptions::default));
    }
    let dict = obj
        .cast::<PyDict>()
        .map_err(|_| PyTypeError::new_err("highlight must be a bool or a dict"))?;
    let mut options = HighlightOptions::default();
    for (k, v) in dict.iter() {
        let key: String = k.extract()?;
        match key.as_str() {
            "start" => options.start = v.extract()?,
            "stop" => options.stop = v.extract()?,
            "ellipsis" => options.ellipsis = v.extract()?,
            "max_words" => {
                options.max_words = v.extract()?;
                if options.max_words == 0 {
                    return Err(PyValueError::new_err(
                        "highlight max_words must be positive",
                    ));
                }
            }
            other => {
                return Err(PyValueError::new_err(format!(
                    "unknown highlight option '{other}'"
                )))
            }
        }
    }
    Ok(Some(options))
}

fn output_to_py<'py>(py: Python<'py>, out: QueryOutput) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    match out {
        QueryOutput::Rows { columns, rows } => {
            let py_cols = PyList::new(py, &columns)?;
            let py_rows = PyList::empty(py);
            for row in &rows {
                let py_row = PyList::empty(py);
                for cell in row {
                    py_row.append(value_to_py(py, cell)?)?;
                }
                py_rows.append(py_row)?;
            }
            dict.set_item("columns", py_cols)?;
            dict.set_item("rows", py_rows)?;
        }
        QueryOutput::Inserted { ids } => {
            dict.set_item("inserted", PyList::new(py, &ids)?)?;
        }
        QueryOutput::InsertedIdentity {
            ids,
            column,
            values,
        } => {
            dict.set_item("inserted", PyList::new(py, &ids)?)?;
            let lastrowid = values.last().copied();
            dict.set_item("lastrowid", lastrowid)?;
            let ident = PyDict::new(py);
            ident.set_item("column", column)?;
            ident.set_item("values", PyList::new(py, &values)?)?;
            dict.set_item("identity", ident)?;
        }
        QueryOutput::Affected(n) => {
            dict.set_item("affected", n)?;
        }
        QueryOutput::None => {
            dict.set_item("ok", true)?;
        }
    }
    Ok(dict)
}

enum BoundParams {
    None,
    Positional(Vec<Value>),
    Named(Record),
}

fn extract_params(params: Option<&Bound<'_, PyAny>>) -> PyResult<BoundParams> {
    let Some(obj) = params else {
        return Ok(BoundParams::None);
    };
    if obj.is_none() {
        return Ok(BoundParams::None);
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        return Ok(BoundParams::Named(py_dict_to_record(dict)?));
    }
    if obj.is_instance_of::<PyString>() || obj.is_instance_of::<PyBytes>() {
        return Err(PyTypeError::new_err(
            "SQL params must be a sequence or mapping, not str/bytes",
        ));
    }
    if let Ok(seq) = obj.cast::<PySequence>() {
        let len = seq.len()?;
        let mut values = Vec::with_capacity(len);
        for i in 0..len {
            values.push(py_to_value(&seq.get_item(i)?)?);
        }
        return Ok(BoundParams::Positional(values));
    }
    Err(PyTypeError::new_err(
        "SQL params must be a sequence or mapping",
    ))
}

fn parse_durability(s: Option<&str>) -> PyResult<Durability> {
    match s {
        None | Some("balanced") => Ok(Durability::Balanced),
        Some("safe") => Ok(Durability::Safe),
        Some("fast") => Ok(Durability::Fast),
        Some(other) => Err(PyValueError::new_err(format!(
            "unknown durability '{other}'"
        ))),
    }
}

fn parse_metric(s: &str) -> PyResult<VectorMetric> {
    match s {
        "cosine" => Ok(VectorMetric::Cosine),
        "l2" => Ok(VectorMetric::L2),
        "dot" => Ok(VectorMetric::Dot),
        other => Err(PyValueError::new_err(format!("unknown metric '{other}'"))),
    }
}

fn parse_indexing_mode(s: &str) -> PyResult<IndexingMode> {
    match s {
        "sync" => Ok(IndexingMode::Sync),
        "async" => Ok(IndexingMode::Async),
        other => Err(PyValueError::new_err(format!(
            "unknown indexing mode '{other}'"
        ))),
    }
}

#[pyclass(name = "NativeDb")]
pub struct NativeDb {
    db: Mutex<Option<Arc<Db>>>,
    /// Deadline of each query and search; `None` lets them run to the end.
    statement_timeout: Option<Duration>,
    /// Open snapshots and transactions. Each pins engine state (a snapshot
    /// version, the process lock), so `close` ends them before closing.
    snapshots: Mutex<Vec<Weak<Mutex<Option<Snapshot>>>>>,
    txns: Mutex<Vec<Weak<Mutex<Option<Txn>>>>>,
    /// The process that opened the database; see `Drop`.
    owner_pid: u32,
}

impl Drop for NativeDb {
    fn drop(&mut self) {
        // A copy inherited across fork() must not be destroyed in the child:
        // closing joins engine threads that only exist in the parent (a hang
        // or an abort at the child's exit) and would sync the parent's WAL.
        if std::process::id() != self.owner_pid {
            let db = self.db.get_mut().unwrap_or_else(|p| p.into_inner()).take();
            std::mem::forget(db);
        }
    }
}

/// Runs one query or search under the deadline chosen when opening.
fn with_deadline<T>(
    timeout: Option<Duration>,
    execute: impl FnOnce() -> Result<T, Error>,
) -> Result<T, Error> {
    match timeout {
        Some(timeout) => elitesql_core::QueryControl::with_timeout(timeout)?.run(execute),
        None => execute(),
    }
}

/// How long `close` waits for calls still running on other threads.
const CLOSE_WAIT: Duration = Duration::from_secs(30);

fn register<T>(registry: &Mutex<Vec<Weak<Mutex<Option<T>>>>>, child: &Arc<Mutex<Option<T>>>) {
    let mut registry = registry.lock().unwrap_or_else(|p| p.into_inner());
    registry.retain(|weak| weak.strong_count() > 0);
    registry.push(Arc::downgrade(child));
}

impl NativeDb {
    fn get_db(&self) -> PyResult<Arc<Db>> {
        self.db
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .cloned()
            .ok_or_else(|| PyRuntimeError::new_err((8u32, "database is closed".to_owned())))
    }
}

#[pymethods]
impl NativeDb {
    #[new]
    #[pyo3(signature = (path, durability=None, read_only=false, full_fsync=false, memory=None, statement_timeout_ms=None, min_free_bytes=None, max_spill_bytes=None))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        path: String,
        durability: Option<String>,
        read_only: bool,
        full_fsync: bool,
        memory: Option<&Bound<'_, PyDict>>,
        statement_timeout_ms: Option<u64>,
        min_free_bytes: Option<u64>,
        max_spill_bytes: Option<u64>,
    ) -> PyResult<Self> {
        let mut opts = DbOptions {
            durability: parse_durability(durability.as_deref())?,
            read_only,
            full_fsync,
            min_free_bytes,
            max_spill_bytes,
            ..DbOptions::default()
        };
        if let Some(mem) = memory {
            macro_rules! set_usize {
                ($field:ident) => {
                    if let Some(v) = mem.get_item(stringify!($field))? {
                        if !v.is_none() {
                            opts.memory.$field = v.extract::<usize>()?;
                        }
                    }
                };
            }
            set_usize!(total_memory_bytes);
            set_usize!(query_pool_bytes);
            set_usize!(query_working_bytes);
            if let Some(v) = mem.get_item("query_admission_timeout_ms")? {
                if !v.is_none() {
                    opts.memory.query_admission_timeout_ms = v.extract::<u64>()?;
                }
            }
            set_usize!(index_delta_pool_bytes);
            set_usize!(maintenance_pool_bytes);
            set_usize!(reserved_memory_bytes);
            set_usize!(scan_batch_rows);
            if let Some(v) = mem.get_item("spill_directory")? {
                opts.memory.spill_directory = if v.is_none() {
                    None
                } else {
                    Some(std::path::PathBuf::from(v.extract::<String>()?))
                };
            }
        }
        let db = py
            .detach(move || {
                if opts.read_only {
                    Db::open_with(&path, opts)
                } else {
                    Db::open_or_create_with(&path, opts)
                }
            })
            .map_err(map_err)?;
        Ok(Self {
            db: Mutex::new(Some(Arc::new(db))),
            statement_timeout: statement_timeout_ms.map(Duration::from_millis),
            snapshots: Mutex::new(Vec::new()),
            txns: Mutex::new(Vec::new()),
            owner_pid: std::process::id(),
        })
    }

    /// Closes the database for real: open snapshots are released and open
    /// transactions rolled back (both then report "closed"), calls running
    /// on other threads are waited for, and the process lock is released,
    /// so the database can be reopened right after `close` returns.
    fn close(&self, py: Python<'_>) {
        let owned = self.db.lock().unwrap_or_else(|p| p.into_inner()).take();
        let Some(db) = owned else {
            return;
        };
        let snapshots =
            std::mem::take(&mut *self.snapshots.lock().unwrap_or_else(|p| p.into_inner()));
        let txns = std::mem::take(&mut *self.txns.lock().unwrap_or_else(|p| p.into_inner()));
        py.detach(move || {
            for slot in snapshots.iter().filter_map(Weak::upgrade) {
                slot.lock().unwrap_or_else(|p| p.into_inner()).take();
            }
            for slot in txns.iter().filter_map(Weak::upgrade) {
                if let Some(txn) = slot.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    txn.rollback();
                }
            }
            // Calls in flight hold their own clone; the last one to finish
            // would otherwise close the database after `close` returned.
            let deadline = Instant::now() + CLOSE_WAIT;
            while Arc::strong_count(&db) > 1 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(db);
        });
    }

    #[pyo3(signature = (sql, params=None))]
    fn query<'py>(
        &self,
        py: Python<'py>,
        sql: &str,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let db = self.get_db()?;
        let bound = extract_params(params)?;
        let out = py
            .detach(|| {
                with_deadline(self.statement_timeout, || match &bound {
                    BoundParams::None => db.query(sql),
                    BoundParams::Positional(vals) => db.query_params(sql, vals),
                    BoundParams::Named(rec) => db.query_named_params(sql, rec),
                })
            })
            .map_err(map_err)?;
        output_to_py(py, out)
    }

    #[pyo3(signature = (table, column, metric="cosine", mode="sync", m=None, ef_construction=None, quantized=false))]
    #[allow(clippy::too_many_arguments)]
    fn create_vector_index(
        &self,
        py: Python<'_>,
        table: &str,
        column: &str,
        metric: &str,
        mode: &str,
        m: Option<usize>,
        ef_construction: Option<usize>,
        quantized: bool,
    ) -> PyResult<()> {
        let db = self.get_db()?;
        let mut opts = VectorIndexOptions {
            metric: parse_metric(metric)?,
            mode: parse_indexing_mode(mode)?,
            quantized,
            ..VectorIndexOptions::default()
        };
        if let Some(m_val) = m {
            opts.m = m_val;
        }
        if let Some(ef) = ef_construction {
            opts.ef_construction = ef;
        }
        py.detach(|| db.create_vector_index(table, column, opts))
            .map_err(map_err)
    }

    #[pyo3(signature = (table, column, language=None, positions=None))]
    fn create_text_index(
        &self,
        py: Python<'_>,
        table: &str,
        column: &str,
        language: Option<&str>,
        positions: Option<bool>,
    ) -> PyResult<()> {
        let db = self.get_db()?;
        let mut options =
            TextIndexOptions::for_analyzer(TextAnalyzer::from_language(language).map_err(map_err)?);
        if let Some(positions) = positions {
            options.positions = positions;
        }
        py.detach(|| db.create_text_index_with(table, column, options))
            .map_err(map_err)
    }

    // The arguments mirror the Python method's keyword arguments.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (table, column, vector, top_k=10, filter=None, ef_search=None))]
    fn search_vector<'py>(
        &self,
        py: Python<'py>,
        table: &str,
        column: &str,
        vector: &Bound<'py, PyAny>,
        top_k: usize,
        filter: Option<&Bound<'py, PyDict>>,
        ef_search: Option<usize>,
    ) -> PyResult<Bound<'py, PyList>> {
        let db = self.get_db()?;
        let qvec = py_to_f32_vec(vector)?;
        let (filter_rec, ranges) = py_filter(filter)?;
        let opts = VectorSearchOptions {
            ef_search,
            filter: filter_rec,
            ranges,
        };
        let hits = py
            .detach(|| {
                with_deadline(self.statement_timeout, || {
                    db.search_vector(table, column, &qvec, top_k, &opts)
                })
            })
            .map_err(map_err)?;
        let out = PyList::empty(py);
        for hit in &hits {
            let d = PyDict::new(py);
            d.set_item("id", &hit.id)?;
            d.set_item("distance", f64::from(hit.distance))?;
            d.set_item("record", record_to_py(py, &hit.record)?)?;
            out.append(d)?;
        }
        Ok(out)
    }

    // The arguments mirror the Python method's keyword arguments.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (table, column, query, top_k=10, filter=None, columns=None, match_all=false, highlight=None))]
    fn search_text<'py>(
        &self,
        py: Python<'py>,
        table: &str,
        column: &str,
        query: &str,
        top_k: usize,
        filter: Option<&Bound<'py, PyDict>>,
        columns: Option<Vec<String>>,
        match_all: bool,
        highlight: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyList>> {
        let db = self.get_db()?;
        let (filter_rec, ranges) = py_filter(filter)?;
        let options = TextSearchOptions {
            filter: filter_rec,
            ranges,
            columns,
            match_all,
            highlight: py_highlight(highlight)?,
        };
        let hits = py
            .detach(|| {
                with_deadline(self.statement_timeout, || {
                    db.search_text_with(table, column, query, top_k, &options)
                })
            })
            .map_err(map_err)?;
        let out = PyList::empty(py);
        for hit in &hits {
            let d = PyDict::new(py);
            d.set_item("id", &hit.id)?;
            d.set_item("score", f64::from(hit.score))?;
            d.set_item("record", record_to_py(py, &hit.record)?)?;
            if let Some(snippet) = &hit.snippet {
                d.set_item("snippet", snippet)?;
            }
            out.append(d)?;
        }
        Ok(out)
    }

    #[pyo3(signature = (table, text=None, vector=None, top_k=10, filter=None, ef_search=None, match_all=false))]
    #[allow(clippy::too_many_arguments)]
    fn search_hybrid<'py>(
        &self,
        py: Python<'py>,
        table: &str,
        text: Option<(String, String)>,
        vector: Option<(String, Bound<'py, PyAny>)>,
        top_k: usize,
        filter: Option<&Bound<'py, PyDict>>,
        ef_search: Option<usize>,
        match_all: bool,
    ) -> PyResult<Bound<'py, PyList>> {
        let db = self.get_db()?;
        let (filter_rec, ranges) = py_filter(filter)?;
        let vec_pair = match vector {
            Some((col, vobj)) => Some((col, py_to_f32_vec(&vobj)?)),
            None => None,
        };
        let hits = py
            .detach(|| {
                let query = HybridQuery {
                    text: text.as_ref().map(|(c, q)| (c.as_str(), q.as_str())),
                    vector: vec_pair.as_ref().map(|(c, v)| (c.as_str(), v.as_slice())),
                    top_k,
                    filter: filter_rec,
                    ef_search,
                    ranges,
                    match_all,
                };
                with_deadline(self.statement_timeout, || db.search_hybrid(table, &query))
            })
            .map_err(map_err)?;
        let out = PyList::empty(py);
        for hit in &hits {
            let d = PyDict::new(py);
            d.set_item("id", &hit.id)?;
            d.set_item("score", f64::from(hit.score))?;
            d.set_item("record", record_to_py(py, &hit.record)?)?;
            out.append(d)?;
        }
        Ok(out)
    }

    fn snapshot(&self, py: Python<'_>) -> PyResult<NativeSnapshot> {
        let db = self.get_db()?;
        let snap = Arc::new(Mutex::new(Some(py.detach(|| db.snapshot()))));
        register(&self.snapshots, &snap);
        Ok(NativeSnapshot {
            db: Arc::downgrade(&db),
            snap,
        })
    }

    fn transaction(&self, py: Python<'_>) -> PyResult<NativeTxn> {
        let db = self.get_db()?;
        let txn = Arc::new(Mutex::new(Some(py.detach(|| db.begin()))));
        register(&self.txns, &txn);
        Ok(NativeTxn {
            txn,
            statement_timeout: self.statement_timeout,
        })
    }

    fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
        let db = self.get_db()?;
        py.detach(|| db.checkpoint()).map_err(map_err)
    }

    fn compact(&self, py: Python<'_>) -> PyResult<()> {
        let db = self.get_db()?;
        py.detach(|| db.compact()).map_err(map_err)
    }

    /// Online backup into the new directory `dst`; see `EliteSQL.backup`.
    #[pyo3(signature = (dst, verify = true))]
    fn backup<'py>(
        &self,
        py: Python<'py>,
        dst: &str,
        verify: bool,
    ) -> PyResult<Bound<'py, PyDict>> {
        let db = self.get_db()?;
        let (report, warnings) = py
            .detach(|| -> Result<_, Error> {
                let report = db.backup(dst)?;
                let warnings = if verify {
                    let check = elitesql_core::check(dst)?;
                    if !check.is_ok() {
                        return Err(Error::Corrupt(format!(
                            "backup written to {dst} but failed verification: {}",
                            check.errors.join("; ")
                        )));
                    }
                    check.warnings
                } else {
                    Vec::new()
                };
                Ok((report, warnings))
            })
            .map_err(map_err)?;
        let d = PyDict::new(py);
        d.set_item("tables", report.tables)?;
        d.set_item("records", report.records)?;
        d.set_item("verified", verify)?;
        d.set_item("warnings", PyList::new(py, &warnings)?)?;
        Ok(d)
    }

    fn version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    /// `{"writable", "fenced", "last_maintenance_error", "version"}`, the
    /// shape of the sidecar's `health` op. A fenced database refuses writes
    /// until it is reopened; reads keep working.
    fn health<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let db = self.get_db()?;
        let (fence, maintenance_error) =
            py.detach(|| (db.write_fence(), db.last_maintenance_error()));
        let report = PyDict::new(py);
        report.set_item("writable", fence.is_none())?;
        report.set_item("fenced", fence)?;
        report.set_item("last_maintenance_error", maintenance_error)?;
        report.set_item("version", env!("CARGO_PKG_VERSION"))?;
        Ok(report)
    }
}

#[pyclass(name = "NativeSnapshot")]
pub struct NativeSnapshot {
    /// Weak: a forgotten snapshot must not keep the database open after
    /// `NativeDb.close`.
    db: Weak<Db>,
    snap: Arc<Mutex<Option<Snapshot>>>,
}

impl NativeSnapshot {
    fn db(&self) -> Result<Arc<Db>, Error> {
        self.db
            .upgrade()
            .ok_or_else(|| Error::InvalidArgument("database is closed".into()))
    }
}

#[pymethods]
impl NativeSnapshot {
    fn get<'py>(
        &self,
        py: Python<'py>,
        table: &str,
        id: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let rec = py
            .detach(|| {
                let db = self.db()?;
                let guard = self.snap.lock().unwrap_or_else(|p| p.into_inner());
                let snap = guard
                    .as_ref()
                    .ok_or_else(|| Error::InvalidArgument("snapshot is closed".into()))?;
                db.get_at(snap, table, id)
            })
            .map_err(map_err)?;
        rec.as_ref().map(|r| record_to_py(py, r)).transpose()
    }

    fn scan<'py>(&self, py: Python<'py>, table: &str) -> PyResult<Bound<'py, PyList>> {
        let rows = py
            .detach(|| {
                let db = self.db()?;
                let guard = self.snap.lock().unwrap_or_else(|p| p.into_inner());
                let snap = guard
                    .as_ref()
                    .ok_or_else(|| Error::InvalidArgument("snapshot is closed".into()))?;
                db.scan_at(snap, table)
            })
            .map_err(map_err)?;
        let out = PyList::empty(py);
        for (_id, row) in &rows {
            out.append(record_to_py(py, row)?)?;
        }
        Ok(out)
    }

    fn close(&self) {
        self.snap.lock().unwrap_or_else(|p| p.into_inner()).take();
    }
}

#[pyclass(name = "NativeTxn")]
pub struct NativeTxn {
    statement_timeout: Option<Duration>,
    txn: Arc<Mutex<Option<Txn>>>,
}

#[pymethods]
impl NativeTxn {
    #[pyo3(signature = (sql, params=None))]
    fn query<'py>(
        &self,
        py: Python<'py>,
        sql: &str,
        params: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let bound = extract_params(params)?;
        let out = py
            .detach(|| {
                let mut guard = self.txn.lock().unwrap_or_else(|p| p.into_inner());
                let txn = guard
                    .as_mut()
                    .ok_or_else(|| Error::InvalidArgument("transaction is closed".into()))?;
                with_deadline(self.statement_timeout, || match &bound {
                    BoundParams::None => txn.query(sql),
                    BoundParams::Positional(vals) => txn.query_params(sql, vals),
                    BoundParams::Named(rec) => txn.query_named(sql, rec),
                })
            })
            .map_err(map_err)?;
        output_to_py(py, out)
    }

    fn insert<'py>(
        &self,
        py: Python<'py>,
        table: &str,
        record: &Bound<'py, PyDict>,
    ) -> PyResult<Bound<'py, PyDict>> {
        let rec = py_dict_to_record(record)?;
        let (id, stored) = py
            .detach(|| {
                let mut guard = self.txn.lock().unwrap_or_else(|p| p.into_inner());
                let txn = guard
                    .as_mut()
                    .ok_or_else(|| Error::InvalidArgument("transaction is closed".into()))?;
                let id = txn.insert(table, rec)?;
                let stored = txn.get(table, &id)?;
                Ok::<_, Error>((id, stored))
            })
            .map_err(map_err)?;
        let d = PyDict::new(py);
        d.set_item("id", id)?;
        if let Some(r) = stored {
            d.set_item("record", record_to_py(py, &r)?)?;
        }
        Ok(d)
    }

    fn get<'py>(
        &self,
        py: Python<'py>,
        table: &str,
        id: &str,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let rec = py
            .detach(|| {
                let guard = self.txn.lock().unwrap_or_else(|p| p.into_inner());
                let txn = guard
                    .as_ref()
                    .ok_or_else(|| Error::InvalidArgument("transaction is closed".into()))?;
                txn.get(table, id)
            })
            .map_err(map_err)?;
        rec.as_ref().map(|r| record_to_py(py, r)).transpose()
    }

    fn update(
        &self,
        py: Python<'_>,
        table: &str,
        id: &str,
        patch: &Bound<'_, PyDict>,
    ) -> PyResult<()> {
        let rec = py_dict_to_record(patch)?;
        py.detach(|| {
            let mut guard = self.txn.lock().unwrap_or_else(|p| p.into_inner());
            let txn = guard
                .as_mut()
                .ok_or_else(|| Error::InvalidArgument("transaction is closed".into()))?;
            txn.update(table, id, rec)
        })
        .map_err(map_err)
    }

    fn delete(&self, py: Python<'_>, table: &str, id: &str) -> PyResult<bool> {
        py.detach(|| {
            let mut guard = self.txn.lock().unwrap_or_else(|p| p.into_inner());
            let txn = guard
                .as_mut()
                .ok_or_else(|| Error::InvalidArgument("transaction is closed".into()))?;
            txn.delete(table, id)
        })
        .map_err(map_err)
    }

    fn commit(&self, py: Python<'_>) -> PyResult<u64> {
        let txn = self
            .txn
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .ok_or_else(|| PyRuntimeError::new_err((8u32, "transaction is closed".to_owned())))?;
        py.detach(move || txn.commit()).map_err(map_err)
    }

    fn rollback(&self, py: Python<'_>) {
        if let Some(txn) = self.txn.lock().unwrap_or_else(|p| p.into_inner()).take() {
            py.detach(move || txn.rollback());
        }
    }

    fn close(&self, py: Python<'_>) {
        self.rollback(py);
    }
}

#[pyfunction]
fn check<'py>(py: Python<'py>, path: &str) -> PyResult<Bound<'py, PyDict>> {
    let report = py.detach(|| elitesql_core::check(path)).map_err(map_err)?;
    let d = PyDict::new(py);
    d.set_item("ok", report.errors.is_empty())?;
    d.set_item("errors", PyList::new(py, &report.errors)?)?;
    d.set_item("warnings", PyList::new(py, &report.warnings)?)?;
    Ok(d)
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<NativeDb>()?;
    m.add_class::<NativeSnapshot>()?;
    m.add_class::<NativeTxn>()?;
    m.add_function(wrap_pyfunction!(check, m)?)?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
