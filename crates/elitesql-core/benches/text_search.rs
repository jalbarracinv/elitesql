//! BM25 full-text benchmark over a synthetic Spanish radio-transcript corpus.
//!
//! Measures index build (incremental while inserting, and `create_text_index`
//! over existing rows), on-disk index size and query latency (single term,
//! two terms, rare term, equality-filtered). Prints one CSV-ish line per
//! metric so runs before and after a change can be diffed.
//!
//!   cargo bench -p elitesql-core --bench text_search
//!   TEXT_BENCH_DOCS=200000 cargo bench -p elitesql-core --bench text_search
//!
//! `TEXT_BENCH_VARIANTS` selects index variants (comma separated):
//! `default` (the default analyzer), `es` (Spanish analyzer) and `es-pos`
//! (Spanish analyzer with positions, needed by phrase queries).

use std::path::Path;
use std::time::{Duration, Instant};

use elitesql_core::{
    Column, ColumnType, Db, DbOptions, HighlightOptions, RangeFilter, Record, TableSchema,
    TextAnalyzer, TextIndexOptions, TextSearchOptions, Value,
};

const STATIONS: [&str; 3] = ["rpp", "exitosa", "pbo"];

const COMMON: &[&str] = &[
    "de", "la", "que", "el", "en", "y", "a", "los", "se", "del", "las", "un", "por", "con", "no",
    "una", "su", "para", "es", "al", "lo", "como", "más", "pero", "sus", "le", "ya", "o", "este",
    "sí", "porque", "esta", "entre", "cuando", "muy", "sin", "sobre", "también", "me", "hasta",
];

const CONTENT: &[&str] = &[
    "elecciones",
    "elección",
    "Perú",
    "peruano",
    "peruanos",
    "congreso",
    "congresista",
    "presidente",
    "presidenta",
    "gobierno",
    "ministro",
    "ministra",
    "economía",
    "económico",
    "inflación",
    "precio",
    "precios",
    "combustible",
    "lluvias",
    "huaico",
    "carretera",
    "Lima",
    "Arequipa",
    "Cusco",
    "Trujillo",
    "Piura",
    "policía",
    "delincuencia",
    "extorsión",
    "seguridad",
    "fútbol",
    "selección",
    "partido",
    "goles",
    "universitario",
    "alianza",
    "cristal",
    "noticias",
    "entrevista",
    "oyentes",
    "programa",
    "mañana",
    "tarde",
    "noche",
    "tránsito",
    "accidente",
    "salud",
    "hospital",
    "vacunación",
    "educación",
    "colegio",
    "maestros",
    "huelga",
    "minería",
    "agricultura",
    "exportaciones",
    "dólar",
    "banco",
    "crédito",
    "empresa",
    "trabajadores",
    "candidato",
    "candidatos",
    "votación",
    "encuesta",
    "jurado",
    "nacional",
    "electoral",
    "municipalidad",
    "alcalde",
    "región",
    "regional",
    "comercial",
    "publicidad",
    "promoción",
    "descuento",
    "tienda",
    "llamar",
    "número",
    "teléfono",
    "información",
    "reportero",
    "enlace",
    "corresponsal",
    "ciudad",
    "distrito",
    "vecinos",
    "denuncia",
    "fiscalía",
    "investigación",
    "juicio",
    "sentencia",
    "tribunal",
    "constitucional",
    "reforma",
    "ley",
    "proyecto",
    "aprobó",
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// A Zipf-ish pick: low ranks are much more frequent.
fn zipf(rng: &mut Rng, n: usize) -> usize {
    let u = (rng.next() % 1_000_000) as f64 / 1_000_000.0;
    ((n as f64).powf(u) - 1.0) as usize % n
}

fn rare_word(rng: &mut Rng) -> String {
    const SYL: [&str; 16] = [
        "ca", "pa", "ri", "lo", "mu", "te", "sa", "no", "chi", "qui", "hua", "ran", "ces", "tor",
        "mi", "ña",
    ];
    let len = 2 + rng.below(3);
    (0..len).map(|_| SYL[rng.below(SYL.len())]).collect()
}

fn document(rng: &mut Rng) -> String {
    let words = 40 + rng.below(40);
    let mut out = String::with_capacity(words * 8);
    for i in 0..words {
        if i > 0 {
            out.push(' ');
        }
        match rng.below(10) {
            0..=4 => out.push_str(COMMON[zipf(rng, COMMON.len())]),
            5..=8 => out.push_str(CONTENT[zipf(rng, CONTENT.len())]),
            _ => out.push_str(&rare_word(rng)),
        }
    }
    out
}

fn dir_bytes(path: &Path, suffix: &str) -> u64 {
    let mut total = 0;
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += dir_bytes(&p, suffix);
        } else if p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.contains(suffix))
        {
            total += entry.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    total
}

fn p50(mut samples: Vec<Duration>) -> f64 {
    samples.sort();
    samples[samples.len() / 2].as_secs_f64() * 1e6
}

fn schema() -> TableSchema {
    TableSchema::new(
        "segments",
        vec![
            Column::new("station", ColumnType::Text).not_null(),
            Column::new("started_at", ColumnType::Int64).not_null(),
            Column::new("text", ColumnType::Text).not_null(),
        ],
    )
}

fn create_index(db: &Db, variant: &str) {
    let options = match variant {
        "default" => TextIndexOptions::default(),
        "es" => TextIndexOptions {
            analyzer: TextAnalyzer::Spanish,
            positions: false,
        },
        "es-pos" => TextIndexOptions {
            analyzer: TextAnalyzer::Spanish,
            positions: true,
        },
        other => panic!("unknown variant {other}"),
    };
    db.create_text_index_with("segments", "text", options)
        .unwrap();
}

/// Queries that only exist since the query syntax, range filters and
/// highlighting: phrase, match_all, exclusion, range and snippet.
fn bench_new_queries(db: &Db, label: &str) {
    let range = vec![RangeFilter::between(
        "started_at",
        Value::Int64(1_760_000_000),
        Value::Int64(1_760_000_000 + 20 * 10_000),
    )];
    let cases: Vec<(&str, &str, TextSearchOptions)> = vec![
        (
            "phrase",
            "\"elecciones congreso\"",
            TextSearchOptions::default(),
        ),
        (
            "match_all",
            "huaico carretera",
            TextSearchOptions {
                match_all: true,
                ..Default::default()
            },
        ),
        (
            "exclude",
            "elecciones -congreso",
            TextSearchOptions::default(),
        ),
        (
            "range",
            "elecciones",
            TextSearchOptions {
                ranges: range.clone(),
                ..Default::default()
            },
        ),
        (
            "highlight",
            "elecciones congreso",
            TextSearchOptions {
                highlight: Some(HighlightOptions::default()),
                columns: Some(vec![]),
                ..Default::default()
            },
        ),
    ];
    for (name, query, options) in cases {
        let options = TextSearchOptions {
            columns: options.columns.clone().or(Some(vec![])),
            ..options
        };
        for _ in 0..5 {
            db.search_text_with("segments", "text", query, 10, &options)
                .unwrap();
        }
        let mut samples = Vec::new();
        let mut hits = 0;
        for _ in 0..100 {
            let t = Instant::now();
            hits = db
                .search_text_with("segments", "text", query, 10, &options)
                .unwrap()
                .len();
            samples.push(t.elapsed());
        }
        println!(
            "{label},new_query_p50_us,\"{name}: {}\",{:.1},hits={hits}",
            query.replace('"', "'"),
            p50(samples)
        );
    }
}

fn load(db: &Db, docs: &[String]) {
    for (chunk_no, chunk) in docs.chunks(1_000).enumerate() {
        let mut txn = db.begin();
        for (i, body) in chunk.iter().enumerate() {
            let n = chunk_no * 1_000 + i;
            let mut record = Record::new();
            record.insert("station", Value::Text(STATIONS[n % 3].into()));
            record.insert("started_at", Value::Int64(1_760_000_000 + n as i64 * 20));
            record.insert("text", Value::Text(body.clone()));
            txn.insert("segments", record).unwrap();
        }
        txn.commit().unwrap();
    }
}

fn bench_queries(db: &Db, label: &str, queries: &[(&str, bool)]) {
    for (query, filtered) in queries {
        let mut filter = Record::new();
        filter.insert("station", Value::Text("rpp".into()));
        let filter = filtered.then_some(&filter);
        // Warm up.
        for _ in 0..5 {
            db.search_text_columns("segments", "text", query, 10, filter, Some(&[]))
                .unwrap();
        }
        let mut samples = Vec::new();
        let mut hits = 0;
        for _ in 0..100 {
            let t = Instant::now();
            hits = db
                .search_text_columns("segments", "text", query, 10, filter, Some(&[]))
                .unwrap()
                .len();
            samples.push(t.elapsed());
        }
        let tag = if *filtered { " [station=rpp]" } else { "" };
        println!(
            "{label},query_p50_us,\"{query}{tag}\",{:.1},hits={hits}",
            p50(samples)
        );
    }
}

fn main() {
    let n_docs: usize = std::env::var("TEXT_BENCH_DOCS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100_000);
    let variants = std::env::var("TEXT_BENCH_VARIANTS").unwrap_or_else(|_| "default".into());
    let mut rng = Rng(42);
    let docs: Vec<String> = (0..n_docs).map(|_| document(&mut rng)).collect();
    println!("# text_search: {n_docs} docs");
    for variant in variants.split(',').map(str::trim).filter(|v| !v.is_empty()) {
        // 1. Incremental: index first, then insert.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bench.esql");
        let db = Db::create_with(&path, DbOptions::default()).unwrap();
        db.create_table(schema()).unwrap();
        create_index(&db, variant);
        let t = Instant::now();
        load(&db, &docs);
        db.checkpoint().unwrap();
        db.wait_for_text_compaction().unwrap();
        let incremental = t.elapsed();
        println!(
            "{variant},insert_indexed_s,,{:.3}",
            incremental.as_secs_f64()
        );
        println!("{variant},index_bytes,,{}", dir_bytes(&path, ".tidx"));
        let queries: Vec<(&str, bool)> = vec![
            ("elecciones", false),
            ("elecciones congreso", false),
            ("presidente gobierno economía", false),
            ("huaico carretera", true),
            ("municipalidad", true),
        ];
        bench_queries(&db, variant, &queries);
        if std::env::var("TEXT_BENCH_NEW").is_ok_and(|v| v == "1") {
            bench_new_queries(&db, variant);
        }
        drop(db);

        // 2. Bulk: insert first, then create the index over existing rows.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bench.esql");
        let db = Db::create_with(&path, DbOptions::default()).unwrap();
        db.create_table(schema()).unwrap();
        load(&db, &docs);
        db.checkpoint().unwrap();
        let t = Instant::now();
        create_index(&db, variant);
        println!("{variant},create_index_s,,{:.3}", t.elapsed().as_secs_f64());
    }
}
