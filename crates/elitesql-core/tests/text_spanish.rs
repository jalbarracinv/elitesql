//! Spanish analyzer, query operators, range filters and highlighting for
//! full-text search.

use std::collections::BTreeSet;
use std::ops::Bound;

use elitesql_core::{
    Column, ColumnType, Db, DbOptions, HighlightOptions, HybridQuery, RangeFilter, Record,
    TableSchema, TextAnalyzer, TextIndexOptions, TextSearchOptions, Value,
};

const DOCS: &[(&str, &str, &str, i64)] = &[
    (
        "d1",
        "rpp",
        "Elecciones en el Perú: el jurado electoral publicó resultados",
        100,
    ),
    (
        "d2",
        "exitosa",
        "La elección del nuevo alcalde de Lima se define hoy",
        200,
    ),
    (
        "d3",
        "rpp",
        "Fútbol peruano: Universitario y Alianza empatan",
        300,
    ),
    (
        "d4",
        "pbo",
        "Encuesta: los peruanos opinan sobre las elecciones regionales",
        400,
    ),
    (
        "d5",
        "rpp",
        "El Perú y Bolivia firman acuerdo comercial; elecciones en Bolivia",
        500,
    ),
    (
        "d6",
        "exitosa",
        "Paro de transportistas en Lima por la extorsión",
        600,
    ),
];

fn schema() -> TableSchema {
    TableSchema::new(
        "segments",
        vec![
            Column::new("station", ColumnType::Text).not_null(),
            Column::new("text", ColumnType::Text).not_null(),
            Column::new("at", ColumnType::Int64).not_null(),
        ],
    )
}

fn insert_docs(db: &Db) {
    let mut txn = db.begin();
    for (id, station, text, at) in DOCS {
        let mut r = Record::new();
        r.insert("id", Value::Text((*id).into()));
        r.insert("station", Value::Text((*station).into()));
        r.insert("text", Value::Text((*text).into()));
        r.insert("at", Value::Int64(*at));
        txn.insert("segments", r).unwrap();
    }
    txn.commit().unwrap();
}

fn spanish(positions: bool) -> TextIndexOptions {
    TextIndexOptions {
        analyzer: TextAnalyzer::Spanish,
        positions,
    }
}

fn ids(db: &Db, query: &str, options: &TextSearchOptions) -> BTreeSet<String> {
    db.search_text_with("segments", "text", query, 100, options)
        .unwrap()
        .into_iter()
        .map(|hit| hit.id)
        .collect()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn open_with_docs(options: TextIndexOptions, index_first: bool) -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(dir.path().join("es.esql"), DbOptions::default()).unwrap();
    db.create_table(schema()).unwrap();
    if index_first {
        db.create_text_index_with("segments", "text", options)
            .unwrap();
        insert_docs(&db);
    } else {
        insert_docs(&db);
        db.create_text_index_with("segments", "text", options)
            .unwrap();
    }
    (dir, db)
}

#[test]
fn eleccion_peru_finds_elecciones_en_el_peru() {
    for positions in [false, true] {
        for index_first in [false, true] {
            let (_dir, db) = open_with_docs(spanish(positions), index_first);
            let hits = db
                .search_text("segments", "text", "eleccion peru", 10, None)
                .unwrap();
            assert_eq!(
                hits[0].id, "d1",
                "positions={positions} index_first={index_first}"
            );
            let all = ids(
                &db,
                "eleccion peru",
                &TextSearchOptions {
                    match_all: true,
                    ..Default::default()
                },
            );
            assert_eq!(all, set(&["d1", "d5"]));
        }
    }
}

#[test]
fn the_default_analyzer_is_unchanged() {
    let (_dir, db) = open_with_docs(TextIndexOptions::default(), false);
    // No folding and no stemming: "eleccion" is not "elección"/"elecciones".
    assert!(db
        .search_text("segments", "text", "eleccion", 10, None)
        .unwrap()
        .is_empty());
    let hits = db
        .search_text("segments", "text", "elecciones", 10, None)
        .unwrap();
    assert_eq!(
        hits.iter().map(|h| h.id.as_str()).collect::<BTreeSet<_>>(),
        ["d1", "d4", "d5"].into_iter().collect()
    );
}

#[test]
fn the_analyzer_survives_checkpoints_reopen_and_updates() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("persist.esql");
    {
        let db = Db::create_with(&path, DbOptions::default()).unwrap();
        db.create_table(schema()).unwrap();
        db.create_text_index_with("segments", "text", spanish(true))
            .unwrap();
        insert_docs(&db);
        db.checkpoint().unwrap();
        // A delta on top of the persisted run.
        let mut txn = db.begin();
        let mut patch = Record::new();
        patch.insert("text", Value::Text("Nuevas ELECCIONES en el PERÚ".into()));
        txn.update("segments", "d3", patch).unwrap();
        txn.delete("segments", "d5").unwrap();
        txn.commit().unwrap();
    }
    let db = Db::open(&path).unwrap();
    let phrase = TextSearchOptions::default();
    assert_eq!(
        ids(&db, "\"elecciones en el peru\"", &phrase),
        set(&["d1", "d3"])
    );
    db.checkpoint().unwrap();
    db.wait_for_text_compaction().unwrap();
    drop(db);
    let db = Db::open(&path).unwrap();
    assert_eq!(
        ids(&db, "\"elecciones en el peru\"", &phrase),
        set(&["d1", "d3"])
    );
    assert_eq!(ids(&db, "futbol", &phrase), BTreeSet::new());
}

#[test]
fn phrases_with_and_without_positions_agree() {
    let queries = [
        "\"elecciones en el peru\"",
        "\"el peru\"",
        "\"elecciones regionales\"",
        "\"peru bolivia\"",
        "\"Perú y Bolivia\"",
        "\"lima elecciones\"",
        "elecciones -\"en bolivia\"",
        "\"paro de transportistas\" OR futbol",
    ];
    let (_a, with) = open_with_docs(spanish(true), false);
    let (_b, without) = open_with_docs(spanish(false), false);
    for all in [false, true] {
        let options = TextSearchOptions {
            match_all: all,
            ..Default::default()
        };
        for query in queries {
            let a = with
                .search_text_with("segments", "text", query, 100, &options)
                .unwrap();
            let b = without
                .search_text_with("segments", "text", query, 100, &options)
                .unwrap();
            let a: Vec<_> = a
                .iter()
                .map(|h| (h.id.clone(), h.score.to_bits()))
                .collect();
            let b: Vec<_> = b
                .iter()
                .map(|h| (h.id.clone(), h.score.to_bits()))
                .collect();
            assert_eq!(a, b, "query {query} match_all={all}");
        }
    }
    let options = TextSearchOptions::default();
    assert_eq!(
        ids(&with, "\"elecciones en el peru\"", &options),
        set(&["d1"])
    );
    assert_eq!(ids(&with, "\"Perú y Bolivia\"", &options), set(&["d5"]));
    assert!(ids(&with, "\"lima elecciones\"", &options).is_empty());
    assert_eq!(
        ids(&with, "elecciones -\"en bolivia\"", &options),
        set(&["d1", "d2", "d4"])
    );
}

#[test]
fn exclusion_or_and_match_all() {
    let (_dir, db) = open_with_docs(spanish(false), false);
    let any = TextSearchOptions::default();
    let all = TextSearchOptions {
        match_all: true,
        ..Default::default()
    };
    assert_eq!(
        ids(&db, "elecciones -bolivia", &any),
        set(&["d1", "d2", "d4"])
    );
    assert_eq!(ids(&db, "lima OR futbol", &all), set(&["d2", "d3", "d6"]));
    assert_eq!(ids(&db, "lima futbol", &all), BTreeSet::new());
    assert_eq!(ids(&db, "lima futbol", &any), set(&["d2", "d3", "d6"]));
    // No parentheses in the syntax: they are punctuation, and `OR` binds
    // its two neighbours. "peruano" does not stem to "peru".
    assert_eq!(
        ids(&db, "(elecciones OR futbol) peru", &all),
        set(&["d1", "d5"])
    );
    // Stop words alone match nothing; a lone exclusion ranks nothing.
    assert!(ids(&db, "el la de", &any).is_empty());
    assert!(ids(&db, "-lima", &all).is_empty());
}

#[test]
fn ranking_of_plain_queries_is_unchanged_by_the_new_path() {
    // A plain query and the same words as an explicit OR rank alike.
    let (_dir, db) = open_with_docs(spanish(false), false);
    let plain = db
        .search_text("segments", "text", "elecciones lima", 10, None)
        .unwrap();
    let or = db
        .search_text_with(
            "segments",
            "text",
            "elecciones OR lima",
            10,
            &TextSearchOptions::default(),
        )
        .unwrap();
    let a: Vec<_> = plain.iter().map(|h| (h.id.clone(), h.score)).collect();
    let b: Vec<_> = or.iter().map(|h| (h.id.clone(), h.score)).collect();
    assert_eq!(a, b);
}

#[test]
fn range_filters_in_text_and_hybrid_search() {
    let (_dir, db) = open_with_docs(spanish(false), false);
    let between = TextSearchOptions {
        ranges: vec![RangeFilter::between(
            "at",
            Value::Int64(200),
            Value::Int64(400),
        )],
        ..Default::default()
    };
    assert_eq!(ids(&db, "elecciones", &between), set(&["d2", "d4"]));
    let half_open = TextSearchOptions {
        ranges: vec![RangeFilter::new(
            "at",
            Bound::Excluded(Value::Int64(100)),
            Bound::Excluded(Value::Int64(500)),
        )],
        ..Default::default()
    };
    assert_eq!(ids(&db, "elecciones", &half_open), set(&["d2", "d4"]));
    let with_equality = TextSearchOptions {
        filter: Some({
            let mut r = Record::new();
            r.insert("station", Value::Text("rpp".into()));
            r
        }),
        ranges: vec![RangeFilter::at_least("at", Value::Float64(150.0))],
        ..Default::default()
    };
    assert_eq!(ids(&db, "elecciones", &with_equality), set(&["d5"]));
    let unknown = TextSearchOptions {
        ranges: vec![RangeFilter::at_most("nope", Value::Int64(1))],
        ..Default::default()
    };
    assert!(db
        .search_text_with("segments", "text", "elecciones", 10, &unknown)
        .is_err());

    let hybrid = db
        .search_hybrid(
            "segments",
            &HybridQuery {
                text: Some(("text", "elecciones")),
                top_k: 10,
                ranges: vec![RangeFilter::less_than("at", Value::Int64(300))],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(
        hybrid
            .iter()
            .map(|h| h.id.as_str())
            .collect::<BTreeSet<_>>(),
        ["d1", "d2"].into_iter().collect()
    );
}

#[test]
fn snippets_only_when_asked() {
    let (_dir, db) = open_with_docs(spanish(false), false);
    let plain = db
        .search_text("segments", "text", "eleccion peru", 10, None)
        .unwrap();
    assert!(plain.iter().all(|h| h.snippet.is_none()));
    let options = TextSearchOptions {
        columns: Some(vec!["station".into()]),
        highlight: Some(HighlightOptions {
            start: "[".into(),
            stop: "]".into(),
            max_words: 6,
            ellipsis: "...".into(),
        }),
        ..Default::default()
    };
    let hits = db
        .search_text_with("segments", "text", "eleccion peru", 10, &options)
        .unwrap();
    assert_eq!(hits[0].id, "d1");
    assert_eq!(
        hits[0].snippet.as_deref(),
        Some("[Elecciones] en el [Perú]: el jurado...")
    );
    // The text column was read for the fragment but not returned.
    assert!(hits[0].record.get("text").is_none());
    assert_eq!(
        hits[0].record.get("station"),
        Some(&Value::Text("rpp".into()))
    );
}

#[test]
fn unsupported_language_is_rejected() {
    assert!(TextAnalyzer::from_language(Some("klingon")).is_err());
}

/// Random documents and phrase queries: the index (with and without
/// positions) agrees with a brute-force check over the analyzed text.
#[test]
fn phrase_matching_matches_brute_force() {
    const WORDS: &[&str] = &[
        "el",
        "la",
        "de",
        "perú",
        "elecciones",
        "congreso",
        "lima",
        "en",
        "y",
        "presidente",
        "votos",
        "región",
    ];
    let mut seed = 7u64;
    let mut next = |n: usize| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((seed >> 33) % n as u64) as usize
    };
    let docs: Vec<String> = (0..300)
        .map(|_| {
            (0..(3 + next(12)))
                .map(|_| WORDS[next(WORDS.len())])
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    let mut dbs = Vec::new();
    for positions in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::create_with(dir.path().join("p.esql"), DbOptions::default()).unwrap();
        db.create_table(TableSchema::new(
            "segments",
            vec![Column::new("text", ColumnType::Text).not_null()],
        ))
        .unwrap();
        db.create_text_index_with("segments", "text", spanish(positions))
            .unwrap();
        for (chunk_no, chunk) in docs.chunks(100).enumerate() {
            let mut txn = db.begin();
            for (i, text) in chunk.iter().enumerate() {
                let mut r = Record::new();
                r.insert("id", Value::Text(format!("{:04}", chunk_no * 100 + i)));
                r.insert("text", Value::Text(text.clone()));
                txn.insert("segments", r).unwrap();
            }
            txn.commit().unwrap();
            if chunk_no == 1 {
                db.checkpoint().unwrap();
            }
        }
        dbs.push((dir, db));
    }
    let analyzed: Vec<Vec<(String, u32)>> = docs
        .iter()
        .map(|d| {
            // Reproduce the analyzer through a single-document index-free path:
            // stems of the vocabulary are known, positions are word indexes.
            d.split(' ')
                .enumerate()
                .filter_map(|(i, w)| stem_of(w).map(|s| (s.to_owned(), i as u32)))
                .collect()
        })
        .collect();
    for _ in 0..60 {
        let len = 2 + next(2);
        let start = next(WORDS.len());
        let phrase: Vec<&str> = (0..len)
            .map(|k| WORDS[(start + k * 5) % WORDS.len()])
            .collect();
        let query = format!("\"{}\"", phrase.join(" "));
        let wanted: Vec<(u32, String)> = phrase
            .iter()
            .enumerate()
            .filter_map(|(i, w)| stem_of(w).map(|s| (i as u32, s.to_owned())))
            .collect();
        if wanted.is_empty() {
            continue;
        }
        let first = wanted[0].0;
        let expected: BTreeSet<String> = analyzed
            .iter()
            .enumerate()
            .filter(|(_, terms)| {
                terms.iter().any(|(t, p)| {
                    t == &wanted[0].1
                        && wanted.iter().all(|(off, w)| {
                            terms
                                .iter()
                                .any(|(t2, p2)| t2 == w && *p2 == p + (off - first))
                        })
                })
            })
            .map(|(i, _)| format!("{i:04}"))
            .collect();
        for (_, db) in &dbs {
            let got: BTreeSet<String> = db
                .search_text_with(
                    "segments",
                    "text",
                    &query,
                    1000,
                    &TextSearchOptions::default(),
                )
                .unwrap()
                .into_iter()
                .map(|h| h.id)
                .collect();
            assert_eq!(got, expected, "query {query}");
        }
    }
}

fn stem_of(word: &str) -> Option<&'static str> {
    Some(match word {
        "el" | "la" | "de" | "en" | "y" => return None,
        "perú" => "peru",
        "elecciones" => "eleccion",
        "congreso" => "congres",
        "lima" => "lim",
        "presidente" => "president",
        "votos" => "vot",
        "región" => "region",
        other => panic!("unexpected word {other}"),
    })
}

#[test]
fn json_protocol_defaults_positions_by_analyzer() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::create_with(dir.path().join("json.esql"), DbOptions::default()).unwrap();
    db.create_table(schema()).unwrap();
    let mut other = schema();
    other.name = "plain".into();
    db.create_table(other).unwrap();
    let create = |table: &str, params: serde_json::Value| {
        let mut params = params;
        params["table"] = table.into();
        params["column"] = "text".into();
        elitesql_core::jsonio::create_text_index_json(&db, &params).unwrap();
    };
    create("segments", serde_json::json!({"language": "es"}));
    create("plain", serde_json::json!({}));
    let def = |table: &str| db.table_schema(table).unwrap().text_indexes[0].clone();
    assert_eq!(def("segments").analyzer, TextAnalyzer::Spanish);
    assert!(
        def("segments").positions,
        "a language analyzer stores positions by default"
    );
    assert_eq!(def("plain").analyzer, TextAnalyzer::Simple);
    assert!(!def("plain").positions);
    let error = elitesql_core::jsonio::create_text_index_json(
        &db,
        &serde_json::json!({"table": "plain", "column": "station", "language": "fr"}),
    )
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("unsupported text index language"));
}
