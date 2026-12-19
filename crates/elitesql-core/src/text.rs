//! BM25 full-text indexing with an immutable mmap-backed base plus a small
//! mutable delta. Data pages are shared with the other derived indexes.

use std::cmp::Ordering;
use std::cmp::Reverse;
use std::collections::{btree_map, BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::analysis::TextAnalyzer;
use crate::db::{push_id, IdSpan};
use crate::error::{Error, Result};
use crate::paged::{ExternalPagedWriter, PagedIndex, PagedPrefixCursor};
use crate::run_manifest::DerivedRunMeta;

/// Postings merged between two checks of the statement deadline.
const DEADLINE_CHECK_POSTINGS: usize = 4_096;

/// Persisted definition of a full-text index (stored in the catalog).
///
/// `analyzer` and `positions` are omitted from the catalog when they hold
/// their defaults, so a catalog with only default indexes is byte for byte
/// what earlier releases wrote and read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextIndexDef {
    pub column: String,
    /// How text becomes terms (see [`TextAnalyzer`]).
    #[serde(default, skip_serializing_if = "TextAnalyzer::is_simple")]
    pub analyzer: TextAnalyzer,
    /// Whether postings also store term positions, so phrase queries are
    /// answered from the index instead of by re-reading candidate rows.
    #[serde(default, skip_serializing_if = "is_false")]
    pub positions: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl TextIndexDef {
    /// A default index (default analyzer, no positions) on `column`.
    pub fn new(column: impl Into<String>) -> TextIndexDef {
        TextIndexDef {
            column: column.into(),
            analyzer: TextAnalyzer::Simple,
            positions: false,
        }
    }

    pub(crate) fn spec(&self) -> TextSpec {
        TextSpec {
            analyzer: self.analyzer,
            positions: self.positions,
        }
    }
}

/// Options of [`crate::Db::create_text_index_with`].
///
/// `Default` is the historical index: default analyzer, no positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TextIndexOptions {
    pub analyzer: TextAnalyzer,
    pub positions: bool,
}

impl TextIndexOptions {
    /// `analyzer` with the positions default the bindings use: on for a
    /// language analyzer (they cost about 2% of index size and make phrase
    /// queries cheaper), off for the default analyzer, whose files stay in
    /// the historical format.
    pub fn for_analyzer(analyzer: TextAnalyzer) -> TextIndexOptions {
        TextIndexOptions {
            analyzer,
            positions: !analyzer.is_simple(),
        }
    }
}

/// What an index stores per posting, fixed when the index is created and
/// recorded in the format entry of every run file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct TextSpec {
    pub(crate) analyzer: TextAnalyzer,
    pub(crate) positions: bool,
}

impl TextSpec {
    /// The run format entry. A default index keeps the historical
    /// `ESQLTID2` value, so its files are unchanged; anything else is
    /// `ESQLTID3` followed by a readable description of the analyzer.
    fn format_value(&self) -> Vec<u8> {
        if self.analyzer.is_simple() && !self.positions {
            return FORMAT_VALUE.to_vec();
        }
        let mut value = FORMAT_VALUE_V3.to_vec();
        value.extend_from_slice(
            format!(
                " analyzer={} positions={}",
                self.analyzer.language().unwrap_or("simple"),
                u8::from(self.positions)
            )
            .as_bytes(),
        );
        value
    }
}

/// One full-text hit; higher `score` is better (BM25).
#[derive(Debug, Clone)]
pub struct TextHit {
    pub id: String,
    pub score: f32,
    pub record: crate::Record,
    /// Highlighted fragment of the indexed column, only when the search
    /// asked for one (see [`crate::HighlightOptions`]).
    pub snippet: Option<String>,
}

const BM25_K1: f32 = 1.2;
const BM25_B: f32 = 0.75;
const FORMAT_KEY: &[u8] = &[0];
const FORMAT_VALUE: &[u8] = b"ESQLTID2";
const FORMAT_VALUE_V3: &[u8] = b"ESQLTID3";
const DOC_TAG: u8 = 1;
const POSTING_TAG: u8 = 2;
const DELETE: u8 = 0;
const ADD: u8 = 1;

/// Postings of one term in a mutable overlay: document id to positions.
type DeltaPositions = HashMap<String, HashMap<String, Box<[u32]>>>;

/// Inverted index over one (table, column).
pub(crate) struct TextIdx {
    pub(crate) spec: TextSpec,
    pub(crate) generation: u64,
    pub(crate) runs: Vec<TextRun>,
    /// Mutable postings since the immutable base was published.
    postings: HashMap<String, BTreeMap<String, u32>>,
    doc_len: HashMap<String, u32>,
    delta_total_len: u64,
    /// Base documents hidden by updates/deletes.
    removed: HashSet<String>,
    removed_postings: HashMap<String, BTreeSet<String>>,
    removed_total_len: u64,
    persisted_doc_count: u64,
    persisted_total_len: u64,
    frozen: Option<Arc<FrozenTextDelta>>,
    /// Positions of the mutable postings, for an index that stores them.
    positions: DeltaPositions,
}

pub(crate) struct FrozenTextDelta {
    pub(crate) spec: TextSpec,
    pub(crate) generation: u64,
    doc_count: u64,
    total_len: u64,
    postings: HashMap<String, BTreeMap<String, u32>>,
    doc_len: HashMap<String, u32>,
    removed: HashSet<String>,
    removed_postings: HashMap<String, BTreeSet<String>>,
    positions: DeltaPositions,
}

pub(crate) struct TextRun {
    pub(crate) meta: DerivedRunMeta,
    pub(crate) index: Arc<PagedIndex>,
}

impl TextIdx {
    pub fn new(spec: TextSpec) -> TextIdx {
        TextIdx {
            spec,
            generation: 0,
            runs: Vec::new(),
            postings: HashMap::new(),
            doc_len: HashMap::new(),
            delta_total_len: 0,
            removed: HashSet::new(),
            removed_postings: HashMap::new(),
            removed_total_len: 0,
            persisted_doc_count: 0,
            persisted_total_len: 0,
            frozen: None,
            positions: HashMap::new(),
        }
    }

    pub(crate) fn paged_runs(
        spec: TextSpec,
        generation: u64,
        runs: Vec<TextRun>,
        persisted_doc_count: u64,
        persisted_total_len: u64,
    ) -> Result<Self> {
        for run in &runs {
            validate_run(&run.index, spec)?;
        }
        Ok(Self {
            spec,
            generation,
            runs,
            postings: HashMap::new(),
            doc_len: HashMap::new(),
            delta_total_len: 0,
            removed: HashSet::new(),
            removed_postings: HashMap::new(),
            removed_total_len: 0,
            persisted_doc_count,
            persisted_total_len,
            frozen: None,
            positions: HashMap::new(),
        })
    }

    pub(crate) fn run_metas(&self) -> Vec<DerivedRunMeta> {
        self.runs.iter().map(|run| run.meta.clone()).collect()
    }

    pub(crate) fn delta_memory_bytes(&self) -> usize {
        let postings = self
            .postings
            .iter()
            .map(|(term, ids)| term.len() + 96 + ids.keys().map(|id| id.len() + 56).sum::<usize>())
            .sum::<usize>();
        let lengths = self.doc_len.keys().map(|id| id.len() + 48).sum::<usize>();
        let removed = self.removed.iter().map(|id| id.len() + 48).sum::<usize>();
        let removed_postings = self
            .removed_postings
            .iter()
            .map(|(term, ids)| term.len() + 96 + ids.iter().map(|id| id.len() + 48).sum::<usize>())
            .sum::<usize>();
        postings
            .saturating_add(lengths)
            .saturating_add(removed)
            .saturating_add(removed_postings)
            .saturating_add(positions_memory_bytes(&self.positions))
    }

    pub(crate) fn frozen_delta_memory_bytes(&self) -> usize {
        self.frozen.as_ref().map_or(0, |frozen| {
            let postings = frozen
                .postings
                .iter()
                .map(|(term, ids)| {
                    term.len() + 96 + ids.keys().map(|id| id.len() + 56).sum::<usize>()
                })
                .sum::<usize>();
            let lengths = frozen.doc_len.keys().map(|id| id.len() + 48).sum::<usize>();
            let removed = frozen.removed.iter().map(|id| id.len() + 48).sum::<usize>();
            let removed_postings = frozen
                .removed_postings
                .iter()
                .map(|(term, ids)| {
                    term.len() + 96 + ids.iter().map(|id| id.len() + 48).sum::<usize>()
                })
                .sum::<usize>();
            postings
                .saturating_add(lengths)
                .saturating_add(removed)
                .saturating_add(removed_postings)
                .saturating_add(positions_memory_bytes(&frozen.positions))
        })
    }

    /// Index (or re-index) a document. `remove` must be called first when
    /// replacing existing content.
    pub fn add(&mut self, id: &str, text: &str) {
        if self.spec.positions {
            self.add_positioned(id, text);
            return;
        }
        let tokens = self.spec.analyzer.terms(text);
        if tokens.is_empty() {
            return;
        }
        self.delta_total_len += tokens.len() as u64;
        self.doc_len.insert(id.to_owned(), tokens.len() as u32);
        for token in tokens {
            *self
                .postings
                .entry(token)
                .or_default()
                .entry(id.to_owned())
                .or_insert(0) += 1;
        }
    }

    fn add_positioned(&mut self, id: &str, text: &str) {
        let tokens = self.spec.analyzer.positioned_terms(text);
        if tokens.is_empty() {
            return;
        }
        self.delta_total_len += tokens.len() as u64;
        self.doc_len.insert(id.to_owned(), tokens.len() as u32);
        let mut by_term: HashMap<String, Vec<u32>> = HashMap::new();
        for (term, position) in tokens {
            by_term.entry(term).or_default().push(position);
        }
        for (term, positions) in by_term {
            self.postings
                .entry(term.clone())
                .or_default()
                .insert(id.to_owned(), positions.len() as u32);
            self.positions
                .entry(term)
                .or_default()
                .insert(id.to_owned(), positions.into_boxed_slice());
        }
    }

    /// Un-index a document given its previous content.
    pub fn remove(&mut self, id: &str, old_text: &str) {
        if let Some(len) = self.doc_len.remove(id) {
            self.delta_total_len = self.delta_total_len.saturating_sub(len as u64);
            for token in self.spec.analyzer.terms(old_text) {
                if let Some(ids) = self.postings.get_mut(&token) {
                    ids.remove(id);
                    if ids.is_empty() {
                        self.postings.remove(&token);
                    }
                }
                if let Some(ids) = self.positions.get_mut(&token) {
                    ids.remove(id);
                    if ids.is_empty() {
                        self.positions.remove(&token);
                    }
                }
            }
            return;
        }
        let len = self.spec.analyzer.terms(old_text).len() as u64;
        if (!self.runs.is_empty() || self.frozen.is_some())
            && len > 0
            && self.removed.insert(id.to_owned())
        {
            self.removed_total_len += len;
            let mut terms = self.spec.analyzer.terms(old_text);
            terms.sort_unstable();
            terms.dedup();
            for term in terms {
                self.removed_postings
                    .entry(term)
                    .or_default()
                    .insert(id.to_owned());
            }
        }
    }

    /// Exact BM25 top-k with memory proportional to query terms plus `limit`,
    /// not to the number of matching documents. Posting streams are merged by
    /// document id so each score can be finalized and discarded immediately.
    /// One pass per query term: every visible posting (runs, frozen and
    /// mutable deltas merged) is copied out so that scoring and ranking can
    /// run after the caller releases the state lock. Returns `None` when the
    /// query touches more than `max_postings` postings; the caller then uses
    /// the streaming `search_top_k` under the lock instead. Scores are
    /// bit-identical to `search_top_k`: same df, idf and summation order.
    pub(crate) fn collect_query(
        &self,
        query: &str,
        max_postings: usize,
    ) -> Result<Option<CollectedQuery>> {
        let n = self.doc_count() as f32;
        let mut terms = self.spec.analyzer.terms(query);
        terms.sort_unstable();
        terms.dedup();
        let mut collected = CollectedQuery {
            terms: Vec::new(),
            arena: String::new(),
            avg_len: if n == 0.0 {
                1.0
            } else {
                self.total_len() as f32 / n
            },
        };
        if n == 0.0 {
            return Ok(Some(collected));
        }
        let mut total = 0usize;
        for term in &terms {
            let mut stream = TermStream::new(self, term)?;
            let mut postings = Vec::new();
            while let Some(posting) = stream.next_into(&mut collected.arena)? {
                total += 1;
                if total > max_postings {
                    return Ok(None);
                }
                postings.push(posting);
            }
            if postings.is_empty() {
                continue;
            }
            let df = postings.len() as f32;
            collected.terms.push(CollectedTerm {
                idf: (1.0 + (n - df + 0.5) / (df + 0.5)).ln(),
                postings,
            });
        }
        Ok(Some(collected))
    }

    pub fn search_top_k(
        &self,
        query: &str,
        limit: usize,
        mut accept: impl FnMut(&str) -> Result<bool>,
    ) -> Result<Vec<(String, f32)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let n = self.doc_count() as f32;
        if n == 0.0 {
            return Ok(Vec::new());
        }
        let avg_len = self.total_len() as f32 / n;
        let mut terms = self.spec.analyzer.terms(query);
        terms.sort_unstable();
        terms.dedup();

        let mut streams = Vec::new();
        for term in &terms {
            let mut counter = TermStream::new(self, term)?;
            let mut df = 0usize;
            while counter.next()?.is_some() {
                df += 1;
                // A common term has a posting per document: honour the
                // statement deadline while counting them.
                if df.is_multiple_of(DEADLINE_CHECK_POSTINGS) {
                    crate::query_control::check_current()?;
                }
            }
            let df = df as f32;
            if df == 0.0 {
                continue;
            }
            let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
            let mut stream = TermStream::new(self, term)?;
            let head = stream.next()?;
            streams.push((idf, stream, head));
        }

        let mut best = BinaryHeap::with_capacity(limit.saturating_add(1));
        let mut merged = 0usize;
        loop {
            merged += 1;
            if merged.is_multiple_of(DEADLINE_CHECK_POSTINGS) {
                crate::query_control::check_current()?;
            }
            let Some(id) = streams
                .iter()
                .filter_map(|(_, _, head)| head.as_ref().map(|posting| posting.id.as_str()))
                .min()
                .map(str::to_owned)
            else {
                break;
            };
            let mut score = 0.0f32;
            for (idf, stream, head) in &mut streams {
                if head.as_ref().is_some_and(|posting| posting.id == id) {
                    let posting = head.take().expect("matching head");
                    score += *idf * bm25_norm(posting.tf, posting.dl, avg_len);
                    *head = stream.next()?;
                }
            }
            // Validate lazily: `accept` (a visibility lookup, held under the
            // shared state lock by the caller) runs only for candidates that
            // would enter the top-k, not for every posting of every term.
            let candidate = Ranked { id, score };
            if best.len() < limit {
                if !accept(&candidate.id)? {
                    continue;
                }
                best.push(candidate);
            } else if best
                .peek()
                .is_some_and(|worst| candidate.better_than(worst))
            {
                if !accept(&candidate.id)? {
                    continue;
                }
                best.pop();
                best.push(candidate);
            }
        }
        let mut ranked: Vec<(String, f32)> = best
            .into_iter()
            .map(|candidate| (candidate.id, candidate.score))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(ranked)
    }

    /// Top-k for a query with operators (phrases, exclusions, `OR`,
    /// `match_all`). Every term's postings (excluded ones too) are merged by
    /// document id in one streaming pass, as in [`TextIdx::search_top_k`]:
    /// memory is proportional to the query terms plus `limit`.
    ///
    /// The score is the BM25 sum over the non-excluded terms a document
    /// contains. Term presence rules most documents out before anything is
    /// decoded; a phrase is then checked on positions, from the index when
    /// it stores them, otherwise from `doc_terms(id)`, which re-analyzes the
    /// stored text (`None`: the document is not visible). Either check runs
    /// only for a candidate that would enter the top-k.
    pub(crate) fn search_query_top_k(
        &self,
        query: &crate::text_query::ParsedQuery,
        limit: usize,
        mut doc_terms: impl FnMut(&str) -> Result<Option<Vec<(String, u32)>>>,
        mut accept: impl FnMut(&str) -> Result<bool>,
    ) -> Result<Vec<(String, f32)>> {
        if limit == 0 || !query.has_positive() {
            return Ok(Vec::new());
        }
        let n = self.doc_count() as f32;
        if n == 0.0 {
            return Ok(Vec::new());
        }
        let avg_len = self.total_len() as f32 / n;
        // Per term: idf (0 for excluded terms), stream, head, positions.
        struct Slot<'a> {
            idf: f32,
            positive: bool,
            stream: TermStream<'a>,
            head: Option<PostingAt>,
            head_positions: Vec<u32>,
            arena: String,
        }
        let mut slots = Vec::with_capacity(query.terms.len());
        for term in &query.terms {
            let mut idf = 0.0;
            if term.positive {
                let mut counter = TermStream::new(self, &term.text)?;
                let mut df = 0usize;
                while counter.next()?.is_some() {
                    df += 1;
                    if df.is_multiple_of(DEADLINE_CHECK_POSTINGS) {
                        crate::query_control::check_current()?;
                    }
                }
                let df = df as f32;
                if df > 0.0 {
                    idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                }
            }
            let mut stream = TermStream::with_positions(self, &term.text, term.in_phrase)?;
            let mut arena = String::new();
            let head = stream.next_into(&mut arena)?;
            let head_positions = std::mem::take(&mut stream.positions);
            slots.push(Slot {
                idf,
                positive: term.positive,
                stream,
                head,
                head_positions,
                arena,
            });
        }
        let positions_in_index = self.spec.positions;
        let mut positions: Vec<Vec<u32>> = vec![Vec::new(); slots.len()];
        let mut best = BinaryHeap::with_capacity(limit.saturating_add(1));
        let mut merged = 0usize;
        let mut id = String::new();
        loop {
            merged += 1;
            if merged.is_multiple_of(DEADLINE_CHECK_POSTINGS) {
                crate::query_control::check_current()?;
            }
            let Some(next) = slots
                .iter()
                .filter_map(|slot| slot.head.as_ref().map(|p| p.id.of(&slot.arena)))
                .min()
            else {
                break;
            };
            id.clear();
            id.push_str(next);
            let mut mask = 0u64;
            let mut score = 0.0f32;
            for (i, slot) in slots.iter_mut().enumerate() {
                let matches = slot
                    .head
                    .as_ref()
                    .is_some_and(|p| p.id.of(&slot.arena) == id);
                if !matches {
                    continue;
                }
                let posting = slot.head.take().expect("matching head");
                mask |= 1 << i;
                if slot.positive {
                    score += slot.idf * bm25_norm(posting.tf, posting.dl, avg_len);
                }
                std::mem::swap(&mut positions[i], &mut slot.head_positions);
                slot.arena.clear();
                slot.head = slot.stream.next_into(&mut slot.arena)?;
                slot.head_positions.clear();
                slot.head_positions
                    .extend_from_slice(&slot.stream.positions);
            }
            if !query.may_match(mask) {
                continue;
            }
            let candidate = Ranked {
                id: id.clone(),
                score,
            };
            let enters = best.len() < limit
                || best
                    .peek()
                    .is_some_and(|worst| candidate.better_than(worst));
            if !enters {
                continue;
            }
            if query.needs_positions(mask) {
                let exact = if positions_in_index {
                    query.matches(mask, &|t| positions[t].as_slice())
                } else {
                    let Some(doc) = doc_terms(&candidate.id)? else {
                        continue;
                    };
                    let mut from_text: Vec<Vec<u32>> = vec![Vec::new(); query.terms.len()];
                    for (term, position) in doc {
                        if let Ok(t) = query.terms.binary_search_by(|q| q.text.as_str().cmp(&term))
                        {
                            from_text[t].push(position);
                        }
                    }
                    query.matches(mask, &|t| from_text[t].as_slice())
                };
                if !exact {
                    continue;
                }
            }
            if !accept(&candidate.id)? {
                continue;
            }
            if best.len() >= limit {
                best.pop();
            }
            best.push(candidate);
        }
        let mut ranked: Vec<(String, f32)> = best
            .into_iter()
            .map(|candidate| (candidate.id, candidate.score))
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(ranked)
    }

    pub(crate) fn write_delta_paged(
        &self,
        target: &Path,
        temp_dir: &Path,
        dump_version: u64,
        budget: usize,
    ) -> Result<()> {
        let mut writer = ExternalPagedWriter::new(target, temp_dir, dump_version, budget)?;
        write_format(&mut writer, self.spec)?;
        for (id, &dl) in &self.doc_len {
            writer.add(&doc_key(id), &document_value(dump_version, ADD, dl))?;
        }
        for id in &self.removed {
            writer.add(&doc_key(id), &document_value(dump_version, DELETE, 0))?;
        }
        let mut value = Vec::new();
        for (term, ids) in &self.postings {
            let term_positions = self.positions.get(term);
            for (id, &tf) in ids {
                let dl = *self.doc_len.get(id).unwrap_or(&1);
                let positions = term_positions.and_then(|p| p.get(id)).map(|p| &p[..]);
                posting_value_into(&mut value, dump_version, ADD, tf, dl, positions);
                writer.add(&posting_key(term, id), &value)?;
            }
        }
        for (term, ids) in &self.removed_postings {
            for id in ids {
                writer.add(
                    &posting_key(term, id),
                    &posting_value(dump_version, DELETE, 0, 0),
                )?;
            }
        }
        writer.finish()
    }

    pub(crate) fn write_frozen_delta_paged(
        frozen: &FrozenTextDelta,
        target: &Path,
        temp_dir: &Path,
        budget: usize,
    ) -> Result<()> {
        let mut writer = ExternalPagedWriter::new(target, temp_dir, frozen.generation, budget)?;
        write_format(&mut writer, frozen.spec)?;
        for (id, &dl) in &frozen.doc_len {
            writer.add(&doc_key(id), &document_value(frozen.generation, ADD, dl))?;
        }
        for id in &frozen.removed {
            writer.add(&doc_key(id), &document_value(frozen.generation, DELETE, 0))?;
        }
        let mut value = Vec::new();
        for (term, ids) in &frozen.postings {
            let term_positions = frozen.positions.get(term);
            for (id, &tf) in ids {
                let dl = *frozen.doc_len.get(id).unwrap_or(&1);
                let positions = term_positions.and_then(|p| p.get(id)).map(|p| &p[..]);
                posting_value_into(&mut value, frozen.generation, ADD, tf, dl, positions);
                writer.add(&posting_key(term, id), &value)?;
            }
        }
        for (term, ids) in &frozen.removed_postings {
            for id in ids {
                writer.add(
                    &posting_key(term, id),
                    &posting_value(frozen.generation, DELETE, 0, 0),
                )?;
            }
        }
        writer.finish()
    }

    pub(crate) fn freeze_delta_background(
        &mut self,
        generation: u64,
    ) -> Option<Arc<FrozenTextDelta>> {
        if self.frozen.is_some() || self.delta_memory_bytes() == 0 {
            return None;
        }
        let next_doc_count = self.doc_count();
        let next_total_len = self.total_len();
        let frozen = Arc::new(FrozenTextDelta {
            spec: self.spec,
            generation,
            doc_count: next_doc_count,
            total_len: next_total_len,
            postings: std::mem::take(&mut self.postings),
            doc_len: std::mem::take(&mut self.doc_len),
            removed: std::mem::take(&mut self.removed),
            removed_postings: std::mem::take(&mut self.removed_postings),
            positions: std::mem::take(&mut self.positions),
        });
        self.delta_total_len = 0;
        self.removed_total_len = 0;
        self.persisted_doc_count = next_doc_count;
        self.persisted_total_len = next_total_len;
        self.frozen = Some(frozen.clone());
        Some(frozen)
    }

    pub(crate) fn frozen_matches(&self, frozen: &Arc<FrozenTextDelta>) -> bool {
        self.frozen
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, frozen))
    }

    pub(crate) fn frozen_delta(&self) -> Option<Arc<FrozenTextDelta>> {
        self.frozen.clone()
    }

    pub(crate) fn frozen_doc_stats(&self) -> (u64, u64) {
        self.frozen.as_ref().map_or(
            (self.persisted_doc_count, self.persisted_total_len),
            |frozen| (frozen.doc_count, frozen.total_len),
        )
    }

    pub(crate) fn clear_frozen(&mut self, frozen: &Arc<FrozenTextDelta>) {
        if self.frozen_matches(frozen) {
            self.frozen = None;
        }
    }

    pub(crate) fn freeze_delta(&mut self, generation: u64) {
        self.persisted_doc_count = self.doc_count();
        self.persisted_total_len = self.total_len();
        self.generation = generation;
        self.postings.clear();
        self.doc_len.clear();
        self.delta_total_len = 0;
        self.removed.clear();
        self.removed_postings.clear();
        self.removed_total_len = 0;
        self.frozen = None;
        self.positions.clear();
    }

    pub(crate) fn write_document(
        writer: &mut ExternalPagedWriter,
        spec: TextSpec,
        id: &str,
        text: &str,
        version: u64,
    ) -> Result<Option<u32>> {
        if spec.positions {
            let tokens = spec.analyzer.positioned_terms(text);
            if tokens.is_empty() {
                return Ok(None);
            }
            let dl = tokens.len() as u32;
            let mut by_term = HashMap::<String, Vec<u32>>::new();
            for (term, position) in tokens {
                by_term.entry(term).or_default().push(position);
            }
            let mut value = Vec::new();
            for (term, positions) in by_term {
                posting_value_into(
                    &mut value,
                    version,
                    ADD,
                    positions.len() as u32,
                    dl,
                    Some(&positions),
                );
                writer.add(&posting_key(&term, id), &value)?;
            }
            writer.add(&doc_key(id), &document_value(version, ADD, dl))?;
            return Ok(Some(dl));
        }
        let tokens = spec.analyzer.terms(text);
        if tokens.is_empty() {
            return Ok(None);
        }
        let dl = tokens.len() as u32;
        let mut frequencies = HashMap::<String, u32>::new();
        for token in tokens {
            *frequencies.entry(token).or_insert(0) += 1;
        }
        for (term, tf) in frequencies {
            writer.add(
                &posting_key(&term, id),
                &posting_value(version, ADD, tf, dl),
            )?;
        }
        writer.add(&doc_key(id), &document_value(version, ADD, dl))?;
        Ok(Some(dl))
    }

    pub(crate) fn write_format(writer: &mut ExternalPagedWriter, spec: TextSpec) -> Result<()> {
        write_format(writer, spec)
    }

    pub(crate) fn doc_stats(&self) -> (u64, u64) {
        (self.doc_count(), self.total_len())
    }

    fn doc_count(&self) -> u64 {
        self.persisted_doc_count
            .saturating_sub(self.removed.len() as u64)
            .saturating_add(self.doc_len.len() as u64)
    }

    fn total_len(&self) -> u64 {
        self.persisted_total_len
            .saturating_sub(self.removed_total_len)
            .saturating_add(self.delta_total_len)
    }
}

struct Posting {
    id: String,
    tf: u32,
    dl: u32,
}

struct TermStream<'a> {
    index: &'a TextIdx,
    persisted: Vec<TextPostingCursor<'a>>,
    delta: Option<btree_map::Iter<'a, String, u32>>,
    delta_head: Option<PostingRef<'a>>,
    frozen_delta: Option<btree_map::Iter<'a, String, u32>>,
    frozen_head: Option<PostingRef<'a>>,
    /// The id being merged, held across the point where the heads have to be
    /// advanced. One buffer for the whole stream instead of a `String` per
    /// posting: a common term has one posting per document that holds it.
    scratch: String,
    /// Whether positions are decoded (only for phrase terms of an index
    /// that stores them).
    want_positions: bool,
    delta_positions: Option<&'a HashMap<String, Box<[u32]>>>,
    frozen_positions: Option<&'a HashMap<String, Box<[u32]>>>,
    /// Raw positions of the newest persisted version seen for the current id.
    newest_raw: Vec<u8>,
    /// Positions of the posting last returned, when `want_positions`.
    positions: Vec<u32>,
}

/// A posting whose id is still borrowed from the overlay that holds it.
struct PostingRef<'a> {
    id: &'a str,
    tf: u32,
    dl: u32,
}

/// A posting whose id lives in the arena its batch was collected into.
struct PostingAt {
    id: IdSpan,
    tf: u32,
    dl: u32,
}

struct TextPostingCursor<'a> {
    cursor: PagedPrefixCursor<'a>,
    prefix: Vec<u8>,
    /// Id of the head posting, in a buffer the cursor refills. A common term
    /// has a posting per document that holds it, and every one of those ids
    /// was allocated only to be compared against the merge head and dropped.
    id: String,
    head: Option<(u64, u8, u32, u32)>,
    /// Raw positions of the head posting, copied only when wanted.
    want_positions: bool,
    positions: Vec<u8>,
}

impl<'a> TextPostingCursor<'a> {
    fn new(index: &'a PagedIndex, term: &str, want_positions: bool) -> Result<Self> {
        let prefix = posting_prefix(term);
        let mut cursor = Self {
            cursor: index.prefix_cursor(&prefix),
            prefix,
            id: String::new(),
            head: None,
            want_positions,
            positions: Vec::new(),
        };
        cursor.advance()?;
        Ok(cursor)
    }

    /// The id the cursor sits on, or `None` once the run is exhausted.
    fn head_id(&self) -> Option<&str> {
        self.head.map(|_| self.id.as_str())
    }

    fn advance(&mut self) -> Result<()> {
        self.head = None;
        self.id.clear();
        let Some((key, value)) = self.cursor.next()? else {
            return Ok(());
        };
        let id = key
            .strip_prefix(self.prefix.as_slice())
            .ok_or_else(|| Error::Corrupt("text index: invalid posting prefix".into()))?;
        let id = std::str::from_utf8(id)
            .map_err(|_| Error::Corrupt("text index: invalid id utf8".into()))?;
        let (version, operation, tf, dl) = parse_posting_value(value)?;
        if self.want_positions {
            self.positions.clear();
            self.positions.extend_from_slice(&value[17..]);
        }
        self.id.push_str(id);
        self.head = Some((version, operation, tf, dl));
        Ok(())
    }
}

impl<'a> TermStream<'a> {
    fn new(index: &'a TextIdx, term: &str) -> Result<Self> {
        Self::with_positions(index, term, false)
    }

    /// A stream that also decodes each posting's positions (into
    /// [`TermStream::positions`]) when the index stores them.
    fn with_positions(index: &'a TextIdx, term: &str, want_positions: bool) -> Result<Self> {
        let want_positions = want_positions && index.spec.positions;
        let mut stream = Self {
            index,
            persisted: index
                .runs
                .iter()
                .filter(|run| run.index.may_contain_prefix(&posting_prefix(term)))
                .map(|run| TextPostingCursor::new(&run.index, term, want_positions))
                .collect::<Result<Vec<_>>>()?,
            delta: index.postings.get(term).map(BTreeMap::iter),
            delta_head: None,
            frozen_delta: index
                .frozen
                .as_ref()
                .and_then(|frozen| frozen.postings.get(term).map(BTreeMap::iter)),
            frozen_head: None,
            scratch: String::new(),
            want_positions,
            delta_positions: if want_positions {
                index.positions.get(term)
            } else {
                None
            },
            frozen_positions: if want_positions {
                index
                    .frozen
                    .as_ref()
                    .and_then(|frozen| frozen.positions.get(term))
            } else {
                None
            },
            newest_raw: Vec::new(),
            positions: Vec::new(),
        };
        stream.advance_frozen();
        stream.advance_delta();
        Ok(stream)
    }

    /// The next visible posting of the term, with its id appended to `arena`.
    fn next_into(&mut self, arena: &mut String) -> Result<Option<PostingAt>> {
        loop {
            let next_persisted = self
                .persisted
                .iter()
                .filter_map(TextPostingCursor::head_id)
                .min();
            let next_delta = self.delta_head.as_ref().map(|posting| posting.id);
            let next_frozen = self.frozen_head.as_ref().map(|posting| posting.id);
            let Some(found) = next_persisted
                .into_iter()
                .chain(next_frozen)
                .chain(next_delta)
                .min()
            else {
                return Ok(None);
            };
            // Copied out so the heads can be advanced below; the buffer is
            // the same one on every pass.
            self.scratch.clear();
            self.scratch.push_str(found);
            let id = std::mem::take(&mut self.scratch);
            let mut newest: Option<(u64, u8, u32, u32)> = None;
            // Where the newest version's positions are: 0 persisted (in
            // `newest_raw`), 1 frozen overlay, 2 mutable overlay.
            let mut source = 0u8;
            for cursor in &mut self.persisted {
                while cursor.head_id() == Some(id.as_str()) {
                    let (version, operation, tf, dl) =
                        cursor.head.take().expect("matching posting head");
                    if newest.is_none_or(|current| (version, operation, tf, dl) > current) {
                        newest = Some((version, operation, tf, dl));
                        if self.want_positions {
                            self.newest_raw.clear();
                            self.newest_raw.extend_from_slice(&cursor.positions);
                        }
                    }
                    cursor.advance()?;
                }
            }
            if self
                .frozen_head
                .as_ref()
                .is_some_and(|posting| posting.id == id.as_str())
            {
                let posting = self.frozen_head.take().expect("matching frozen posting");
                let generation = self
                    .index
                    .frozen
                    .as_ref()
                    .expect("frozen iterator has generation")
                    .generation;
                newest = Some((generation, ADD, posting.tf, posting.dl));
                source = 1;
                self.advance_frozen();
            } else if self
                .index
                .frozen
                .as_ref()
                .is_some_and(|frozen| frozen.removed.contains(&id))
            {
                let generation = self
                    .index
                    .frozen
                    .as_ref()
                    .expect("checked above")
                    .generation;
                newest = Some((generation, DELETE, 0, 0));
            }
            if self
                .delta_head
                .as_ref()
                .is_some_and(|posting| posting.id == id.as_str())
            {
                let posting = self.delta_head.take().expect("matching delta posting");
                newest = Some((u64::MAX, ADD, posting.tf, posting.dl));
                source = 2;
                self.advance_delta();
            } else if self.index.removed.contains(&id) {
                newest = Some((u64::MAX, DELETE, 0, 0));
            }
            // Give the buffer back whether the posting survives or not.
            self.scratch = id;
            let Some((_, operation, tf, dl)) = newest else {
                continue;
            };
            if operation == ADD {
                if self.want_positions {
                    let overlay = match source {
                        1 => self.frozen_positions,
                        2 => self.delta_positions,
                        _ => None,
                    };
                    if source == 0 {
                        decode_positions(&self.newest_raw, &mut self.positions)?;
                    } else {
                        self.positions.clear();
                        if let Some(p) = overlay.and_then(|m| m.get(self.scratch.as_str())) {
                            self.positions.extend_from_slice(p);
                        }
                    }
                }
                let id = push_id(arena, &self.scratch);
                return Ok(Some(PostingAt { id, tf, dl }));
            }
        }
    }

    /// `next_into` for the fallback ranking path, which wants owned ids.
    fn next(&mut self) -> Result<Option<Posting>> {
        let mut arena = String::new();
        let Some(posting) = self.next_into(&mut arena)? else {
            return Ok(None);
        };
        Ok(Some(Posting {
            id: posting.id.of(&arena).to_owned(),
            tf: posting.tf,
            dl: posting.dl,
        }))
    }

    fn advance_delta(&mut self) {
        self.delta_head = self
            .delta
            .as_mut()
            .and_then(Iterator::next)
            .map(|(id, &tf)| PostingRef {
                id,
                tf,
                dl: *self.index.doc_len.get(id).unwrap_or(&1),
            });
    }

    fn advance_frozen(&mut self) {
        self.frozen_head = self
            .frozen_delta
            .as_mut()
            .and_then(Iterator::next)
            .map(|(id, &tf)| PostingRef {
                id,
                tf,
                dl: self
                    .index
                    .frozen
                    .as_ref()
                    .and_then(|frozen| frozen.doc_len.get(id))
                    .copied()
                    .unwrap_or(1),
            });
    }
}

/// Postings of one query term copied out of the index (see `collect_query`).
pub(crate) struct CollectedTerm {
    idf: f32,
    postings: Vec<PostingAt>,
}

pub(crate) struct CollectedQuery {
    terms: Vec<CollectedTerm>,
    /// Ids of every posting of every term, packed end to end. A common term
    /// has a posting per document that holds it, and each of those ids used
    /// to be its own `String` on the way to the score accumulator.
    arena: String,
    avg_len: f32,
}

impl CollectedQuery {
    /// Every candidate with its BM25 score, best first (score descending,
    /// then id ascending), the order `search_top_k` produces.
    ///
    /// The candidates borrow their ids from this query's arena, so only the
    /// handful the caller takes is ever copied.
    pub(crate) fn ranked(&self) -> RankedCandidates<'_> {
        let mut scores: HashMap<&str, f32, BuildScoreHasher> = HashMap::default();
        for term in &self.terms {
            for posting in &term.postings {
                *scores.entry(posting.id.of(&self.arena)).or_insert(0.0) +=
                    term.idf * bm25_norm(posting.tf, posting.dl, self.avg_len);
            }
        }
        // The caller wants the best handful, not the whole ranking: a term
        // that matches a tenth of the table used to be sorted in full to
        // return ten rows. Heapifying is linear and each row taken costs one
        // sift, so the ranking beyond what is consumed is never paid for.
        RankedCandidates {
            heap: scores
                .into_iter()
                .map(|(id, score)| Reverse(RankedRef { id, score }))
                .collect(),
        }
    }
}

/// Hasher for the per-query score accumulator.
///
/// The keys are the engine's own record ids, never attacker-chosen material
/// that reaches a long-lived table, so the default SipHash buys nothing here
/// and costs a measurable share of a text query. This is the multiply-xor
/// hash rustc uses for the same reason.
#[derive(Default, Clone, Copy)]
pub(crate) struct BuildScoreHasher;

impl std::hash::BuildHasher for BuildScoreHasher {
    type Hasher = ScoreHasher;

    fn build_hasher(&self) -> ScoreHasher {
        ScoreHasher(0)
    }
}

pub(crate) struct ScoreHasher(u64);

impl ScoreHasher {
    const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

    #[inline]
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::SEED);
    }
}

impl std::hash::Hasher for ScoreHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, tail) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.add(u64::from_le_bytes(*chunk));
        }
        if !tail.is_empty() {
            let mut buf = [0u8; 8];
            buf[..tail.len()].copy_from_slice(tail);
            self.add(u64::from_le_bytes(buf));
        }
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

/// Scored documents handed out best first.
pub(crate) struct RankedCandidates<'a> {
    heap: BinaryHeap<Reverse<RankedRef<'a>>>,
}

impl<'a> RankedCandidates<'a> {
    pub(crate) fn len(&self) -> usize {
        self.heap.len()
    }

    /// The best remaining candidate: highest score, ties broken by the
    /// smaller id, which is the order a full sort produced.
    pub(crate) fn next_best(&mut self) -> Option<(&'a str, f32)> {
        self.heap.pop().map(|Reverse(best)| (best.id, best.score))
    }
}

/// A scored candidate whose id is borrowed from its query's arena.
struct RankedRef<'a> {
    id: &'a str,
    score: f32,
}

impl PartialEq for RankedRef<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.score.to_bits() == other.score.to_bits() && self.id == other.id
    }
}

impl Eq for RankedRef<'_> {}

impl PartialOrd for RankedRef<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The same inverted order as `Ranked`: a better candidate compares *less*,
/// so a `BinaryHeap<Reverse<_>>` of these pops the best first.
impl Ord for RankedRef<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.id.cmp(other.id))
    }
}

struct Ranked {
    id: String,
    score: f32,
}

impl Ranked {
    fn better_than(&self, other: &Self) -> bool {
        self.score > other.score || (self.score == other.score && self.id < other.id)
    }
}

impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.score.to_bits() == other.score.to_bits() && self.id == other.id
    }
}

impl Eq for Ranked {}

impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .score
            .total_cmp(&self.score)
            .then_with(|| self.id.cmp(&other.id))
    }
}

fn bm25_norm(tf: u32, dl: u32, avg_len: f32) -> f32 {
    let tf = tf as f32;
    let dl = dl as f32;
    tf * (BM25_K1 + 1.0) / (tf + BM25_K1 * (1.0 - BM25_B + BM25_B * dl / avg_len))
}

fn posting_prefix(term: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(5 + term.len());
    key.push(POSTING_TAG);
    key.extend_from_slice(&(term.len() as u32).to_be_bytes());
    key.extend_from_slice(term.as_bytes());
    key
}

fn posting_key(term: &str, id: &str) -> Vec<u8> {
    let mut key = posting_prefix(term);
    key.extend_from_slice(id.as_bytes());
    key
}

fn doc_key(id: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(1 + id.len());
    key.push(DOC_TAG);
    key.extend_from_slice(id.as_bytes());
    key
}

fn posting_value(version: u64, operation: u8, tf: u32, dl: u32) -> [u8; 17] {
    let mut value = [0; 17];
    value[..8].copy_from_slice(&version.to_be_bytes());
    value[8] = operation;
    value[9..13].copy_from_slice(&tf.to_be_bytes());
    value[13..].copy_from_slice(&dl.to_be_bytes());
    value
}

/// A posting value followed, for an index with positions, by the term's
/// positions in the document as LEB128 varints of their gaps.
fn posting_value_into(
    out: &mut Vec<u8>,
    version: u64,
    operation: u8,
    tf: u32,
    dl: u32,
    positions: Option<&[u32]>,
) {
    out.clear();
    out.extend_from_slice(&posting_value(version, operation, tf, dl));
    if let Some(positions) = positions {
        let mut previous = 0u32;
        for &position in positions {
            let mut gap = position.wrapping_sub(previous);
            previous = position;
            loop {
                let byte = (gap & 0x7f) as u8;
                gap >>= 7;
                if gap == 0 {
                    out.push(byte);
                    break;
                }
                out.push(byte | 0x80);
            }
        }
    }
}

/// Decodes the positions that follow a posting value into `out`.
fn decode_positions(bytes: &[u8], out: &mut Vec<u32>) -> Result<()> {
    out.clear();
    let mut previous = 0u32;
    let mut gap = 0u32;
    let mut shift = 0u32;
    for &byte in bytes {
        if shift >= 32 {
            return Err(Error::Corrupt("text index: invalid position".into()));
        }
        gap |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            previous = previous.wrapping_add(gap);
            out.push(previous);
            gap = 0;
            shift = 0;
        } else {
            shift += 7;
        }
    }
    if shift != 0 {
        return Err(Error::Corrupt("text index: truncated position".into()));
    }
    Ok(())
}

fn positions_memory_bytes(positions: &DeltaPositions) -> usize {
    positions
        .iter()
        .map(|(term, ids)| {
            term.len()
                + 96
                + ids
                    .iter()
                    .map(|(id, p)| id.len() + 64 + p.len() * 4)
                    .sum::<usize>()
        })
        .sum()
}

fn parse_posting_value(value: &[u8]) -> Result<(u64, u8, u32, u32)> {
    if value.len() < 17 || !matches!(value[8], DELETE | ADD) {
        return Err(Error::Corrupt("text index: invalid posting value".into()));
    }
    Ok((
        u64::from_be_bytes(value[..8].try_into().expect("eight bytes")),
        value[8],
        u32::from_be_bytes(value[9..13].try_into().expect("four bytes")),
        u32::from_be_bytes(value[13..17].try_into().expect("four bytes")),
    ))
}

fn document_value(version: u64, operation: u8, dl: u32) -> [u8; 13] {
    let mut value = [0; 13];
    value[..8].copy_from_slice(&version.to_be_bytes());
    value[8] = operation;
    value[9..].copy_from_slice(&dl.to_be_bytes());
    value
}

fn write_format(writer: &mut ExternalPagedWriter, spec: TextSpec) -> Result<()> {
    writer.add(FORMAT_KEY, &spec.format_value())
}

/// Checks that a run was written by this format and with the analyzer the
/// catalog declares: a run tokenized one way can never be read as another.
pub(crate) fn validate_run(index: &PagedIndex, spec: TextSpec) -> Result<()> {
    let expected = spec.format_value();
    let mut found: Option<Vec<u8>> = None;
    index.visit_key(FORMAT_KEY, |value| {
        found = Some(value.to_vec());
        Ok(false)
    })?;
    match found {
        Some(value) if value == expected => Ok(()),
        Some(value) if value.starts_with(FORMAT_VALUE) || value.starts_with(FORMAT_VALUE_V3) => {
            Err(Error::Corrupt(format!(
                "text index: run written with a different analyzer ({}), catalog expects {}",
                String::from_utf8_lossy(&value),
                String::from_utf8_lossy(&expected)
            )))
        }
        _ => Err(Error::Corrupt("text index: unsupported run format".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_index_definition_serializes_as_before() {
        let def = TextIndexDef::new("body");
        assert_eq!(serde_json::to_string(&def).unwrap(), r#"{"column":"body"}"#);
        let old: TextIndexDef = serde_json::from_str(r#"{"column":"body"}"#).unwrap();
        assert_eq!(old, def);
        let spanish = TextIndexDef {
            analyzer: TextAnalyzer::Spanish,
            positions: true,
            ..TextIndexDef::new("body")
        };
        let json = serde_json::to_string(&spanish).unwrap();
        assert_eq!(
            json,
            r#"{"column":"body","analyzer":"spanish","positions":true}"#
        );
        assert_eq!(
            serde_json::from_str::<TextIndexDef>(&json).unwrap(),
            spanish
        );
    }

    #[test]
    fn format_entry_records_the_analyzer() {
        assert_eq!(TextSpec::default().format_value(), FORMAT_VALUE);
        let spec = TextSpec {
            analyzer: TextAnalyzer::Spanish,
            positions: false,
        };
        assert_eq!(
            spec.format_value(),
            b"ESQLTID3 analyzer=es positions=0".to_vec()
        );
    }

    #[test]
    fn runs_written_with_another_analyzer_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.tidx");
        let spanish = TextSpec {
            analyzer: TextAnalyzer::Spanish,
            positions: true,
        };
        let mut writer = ExternalPagedWriter::new(&path, dir.path(), 1, 1 << 20).unwrap();
        TextIdx::write_format(&mut writer, spanish).unwrap();
        TextIdx::write_document(&mut writer, spanish, "a", "Elecciones en el Perú", 1).unwrap();
        writer.finish().unwrap();
        let index = PagedIndex::open(&path).unwrap();
        validate_run(&index, spanish).unwrap();
        let error = validate_run(&index, TextSpec::default()).unwrap_err();
        assert!(error.to_string().contains("different analyzer"), "{error}");
    }

    #[test]
    fn positions_round_trip_through_posting_values() {
        let mut value = Vec::new();
        let positions = [0u32, 3, 127, 128, 70_000, u32::MAX];
        posting_value_into(&mut value, 9, ADD, 6, 10, Some(&positions));
        assert_eq!(parse_posting_value(&value).unwrap(), (9, ADD, 6, 10));
        let mut decoded = Vec::new();
        decode_positions(&value[17..], &mut decoded).unwrap();
        assert_eq!(decoded, positions);
        assert!(decode_positions(&[0x80], &mut decoded).is_err());
    }
}
