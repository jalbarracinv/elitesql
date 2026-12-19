//! Native vector indexing: an engine-owned HNSW implementation.
//!
//! Spike outcome (Phase 3): the plan preferred an existing crate, but
//! `hnsw_rs` 0.3.4 failed the acceptance criterion — its upper-layer descent
//! performs a single greedy hop per layer instead of iterating to the local
//! minimum (see `search_filter` in its hnsw.rs), which measured as recall@10
//! of 0.47-0.77 at ef=128 on 100K clustered vectors, non-monotonic in ef.
//! `usearch` was rejected for its C++ build chain (hurts the future WASM
//! target). This module implements the standard HNSW algorithm (Malkov &
//! Yashunin 2016) with the neighbor-selection heuristic; recall is validated
//! against brute-force ground truth in tests and benchmarks.
//!
//! The graph is a derived structure: vectors live in canonical segments and
//! the index is rebuilt from them on open and compaction, so a lost graph
//! can never lose data. Deletes/updates are logical (HNSW does not remove
//! nodes): stale labels are tombstoned, filtered at search time, and dropped
//! for real when compaction rebuilds.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use memmap2::{Advice, Mmap, UncheckedAdvice};
use serde::{Deserialize, Serialize};

use crate::distance::{
    bytes_as_i8, dot_f32, dot_f32_i8, dot_f32_le_bytes, dot_i8, l2_squared_f32, l2_squared_f32_i8,
    l2_squared_f32_le_bytes, l2_squared_i8_scaled,
};
use crate::error::{Error, Result};
use crate::run_manifest::DerivedRunMeta;
use crate::value::{read_u16, read_u32, read_u64, read_u8};

/// Distance metric for a vector index. Scores returned by searches are
/// distances: lower is closer (`cosine` and `dot` return `1 - similarity`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VectorMetric {
    Cosine,
    Dot,
    L2,
}

/// When a committed vector becomes searchable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexingMode {
    /// Searchable as soon as the commit returns.
    Sync,
    /// The commit returns fast; the vector enters the index in background.
    Async,
}

/// Persisted definition of a vector index (stored in the catalog).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorIndexDef {
    pub column: String,
    pub metric: VectorMetric,
    #[serde(default = "default_m")]
    pub m: usize,
    #[serde(default = "default_ef_construction")]
    pub ef_construction: usize,
    #[serde(default = "default_mode")]
    pub mode: IndexingMode,
    /// Store vectors as int8 with a per-vector scale: ~4x less memory and
    /// disk at a small recall cost. Canonical f32 data is untouched.
    #[serde(default)]
    pub quantized: bool,
}

fn default_m() -> usize {
    16
}
fn default_ef_construction() -> usize {
    200
}
fn default_mode() -> IndexingMode {
    IndexingMode::Sync
}

/// Options for [`crate::Db::create_vector_index`].
#[derive(Debug, Clone)]
pub struct VectorIndexOptions {
    pub metric: VectorMetric,
    pub mode: IndexingMode,
    /// HNSW max connections per node (typical: 12-48).
    pub m: usize,
    /// HNSW construction beam width (typical: 100-400).
    pub ef_construction: usize,
    /// int8 scalar quantization of the in-index vectors.
    pub quantized: bool,
}

impl Default for VectorIndexOptions {
    fn default() -> Self {
        VectorIndexOptions {
            metric: VectorMetric::Cosine,
            mode: IndexingMode::Sync,
            m: default_m(),
            ef_construction: default_ef_construction(),
            quantized: false,
        }
    }
}

/// Options for [`crate::Db::search_vector`].
#[derive(Debug, Clone, Default)]
pub struct VectorSearchOptions {
    /// Logical search effort; higher = better recall, slower. The engine
    /// calibrates this across immutable graph generations. Default
    /// max(64, 2*top_k).
    pub ef_search: Option<usize>,
    /// Equality filters on other columns of the record (metadata filter).
    pub filter: Option<crate::Record>,
    /// Range conditions on other columns (`>=`, `<=`, `BETWEEN`…).
    pub ranges: Vec<crate::RangeFilter>,
}

/// One vector search hit: lower `distance` is closer.
#[derive(Debug, Clone)]
pub struct VectorHit {
    pub id: String,
    pub distance: f32,
    pub record: crate::Record,
}

// --- visited sets ------------------------------------------------------------------

/// Reusable visited bitmap for one beam search. Marking a label is a shift and
/// a mask instead of a hash-table probe, and resetting clears only the words
/// touched by the previous search, so the cost does not grow with the graph.
/// The buffer lives in a thread-local so searches on `&self` and inserts on
/// `&mut self` share it without allocating per call.
#[derive(Default)]
struct Visited {
    words: Vec<u64>,
    touched: Vec<u32>,
}

impl Visited {
    fn reset(&mut self, len: usize) {
        for &word in &self.touched {
            self.words[word as usize] = 0;
        }
        self.touched.clear();
        let words = len.div_ceil(64);
        if self.words.len() < words {
            self.words.resize(words, 0);
        }
    }

    /// Marks `label`, returning `true` when it had not been visited yet. A
    /// label outside the graph reports "visited" so a corrupt neighbor list
    /// is skipped rather than followed.
    #[inline]
    fn insert(&mut self, label: u32) -> bool {
        let index = (label >> 6) as usize;
        let bit = 1u64 << (label & 63);
        let Some(word) = self.words.get_mut(index) else {
            return false;
        };
        if *word & bit != 0 {
            return false;
        }
        if *word == 0 {
            self.touched.push(index as u32);
        }
        *word |= bit;
        true
    }
}

thread_local! {
    static VISITED: RefCell<Visited> = RefCell::new(Visited::default());
}

fn with_visited<R>(len: usize, f: impl FnOnce(&mut Visited) -> R) -> R {
    let mut f = Some(f);
    let shared = VISITED.try_with(|cell| {
        let mut visited = cell.try_borrow_mut().ok()?;
        visited.reset(len);
        let f = f.take().expect("closure is available on first use");
        Some(f(&mut visited))
    });
    match shared {
        Ok(Some(result)) => result,
        // Re-entrant use or thread teardown: fall back to a private buffer.
        Ok(None) | Err(_) => {
            let f = f.take().expect("closure was not consumed");
            let mut visited = Visited::default();
            visited.reset(len);
            f(&mut visited)
        }
    }
}

// --- Prefetch -----------------------------------------------------------------

/// Neighbour lists are expanded in chunks of this many labels: every
/// unvisited label's vector is prefetched first, then the distances are
/// computed in the same order the one-pass loop used. `m0` is 32 for the
/// default `m`, so one chunk usually covers a whole list.
const PREFETCH_BATCH: usize = 32;

/// Start loading one cache line without waiting for it. Beam search spends
/// most of its time on neighbour vectors that are not in cache; issuing the
/// loads for a whole neighbour list before computing any distance lets the
/// core overlap the misses instead of taking them one at a time.
#[inline(always)]
fn prefetch_line(ptr: *const u8) {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: PRFM is a hint. It has no architectural side effects and never
    // faults, whatever the address.
    unsafe {
        std::arch::asm!(
            "prfm pldl1keep, [{ptr}]",
            ptr = in(reg) ptr,
            options(nostack, preserves_flags, readonly)
        );
    }
    #[cfg(target_arch = "x86_64")]
    // SAFETY: PREFETCHT0 is a hint with no side effects on any address.
    unsafe {
        std::arch::x86_64::_mm_prefetch(ptr.cast::<i8>(), std::arch::x86_64::_MM_HINT_T0);
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    let _ = ptr;
}

/// Prefetch the first and last cache lines of one stored vector.
#[inline(always)]
fn prefetch_slice<T>(values: &[T]) {
    if let (Some(first), Some(last)) = (values.first(), values.last()) {
        prefetch_line((first as *const T).cast::<u8>());
        prefetch_line((last as *const T).cast::<u8>());
    }
}

// --- HNSW ------------------------------------------------------------------------

/// Candidate ordered by distance; total order via `total_cmp`.
#[derive(PartialEq)]
struct Cand(f32, u32);

impl Eq for Cand {}
impl PartialOrd for Cand {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Cand {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0).then(self.1.cmp(&other.1))
    }
}

/// In-index vector storage: full f32, or int8 with a per-vector scale
/// (x ≈ q * scale), which cuts memory and dump size ~4x.
enum VecStore {
    F32 {
        dim: usize,
        values: Vec<f32>,
    },
    I8 {
        dim: usize,
        values: Vec<i8>,
        scales: Vec<f32>,
    },
}

impl VecStore {
    fn len(&self) -> usize {
        match self {
            VecStore::F32 { dim: 0, .. } | VecStore::I8 { dim: 0, .. } => 0,
            VecStore::F32 { dim, values } => values.len() / dim,
            VecStore::I8 { dim, scales, .. } => {
                debug_assert_eq!(scales.len(), self.raw_len() / dim);
                scales.len()
            }
        }
    }

    fn raw_len(&self) -> usize {
        match self {
            VecStore::F32 { values, .. } => values.len(),
            VecStore::I8 { values, .. } => values.len(),
        }
    }

    fn f32_at(&self, index: usize) -> &[f32] {
        let VecStore::F32 { dim, values } = self else {
            unreachable!("f32 accessor on quantized store")
        };
        &values[index * dim..(index + 1) * dim]
    }

    fn i8_at(&self, index: usize) -> (&[i8], f32) {
        let VecStore::I8 {
            dim,
            values,
            scales,
        } = self
        else {
            unreachable!("i8 accessor on f32 store")
        };
        (&values[index * dim..(index + 1) * dim], scales[index])
    }

    /// Append, returning the stored vector's norm (of what was stored,
    /// i.e. post-quantization, so cosine stays self-consistent).
    fn push(&mut self, v: &[f32]) -> f32 {
        match self {
            VecStore::F32 { dim, values } => {
                if *dim == 0 {
                    *dim = v.len();
                }
                debug_assert_eq!(*dim, v.len());
                values.extend_from_slice(v);
                v.iter().map(|x| x * x).sum::<f32>().sqrt()
            }
            VecStore::I8 {
                dim,
                values,
                scales,
            } => {
                if *dim == 0 {
                    *dim = v.len();
                }
                debug_assert_eq!(*dim, v.len());
                let max_abs = v.iter().fold(0.0f32, |a, x| a.max(x.abs()));
                let scale = if max_abs == 0.0 { 1.0 } else { max_abs / 127.0 };
                let start = values.len();
                values.extend(
                    v.iter()
                        .map(|x| (x / scale).round().clamp(-127.0, 127.0) as i8),
                );
                let sumsq: i64 = values[start..].iter().map(|&b| b as i64 * b as i64).sum();
                scales.push(scale);
                scale * (sumsq as f32).sqrt()
            }
        }
    }
}

struct HnswIndex {
    metric: VectorMetric,
    m: usize,
    m0: usize,
    ef_construction: usize,
    /// Level multiplier 1/ln(m).
    ml: f64,
    store: VecStore,
    norms: Vec<f32>,
    /// node -> level -> neighbor labels.
    links: Vec<Vec<Vec<u32>>>,
    entry: Option<u32>,
    top_level: u8,
    rng: u64,
    /// Running total of neighbor entries across `links`, so memory accounting
    /// is O(1) per call instead of walking every adjacency list; callers such
    /// as index builds check the budget after every insert.
    link_entries: usize,
    /// Number of adjacency lists (one per node level) in `links`.
    link_lists: usize,
    /// Layer-0 links pointing at each node. Used to break distance ties; see
    /// `order_ties_by_in_degree`.
    in_degree: Vec<u32>,
}

/// Layer-0 in-degree of every node, counted from its adjacency lists.
fn layer0_in_degree(links: &[Vec<Vec<u32>>]) -> Vec<u32> {
    let mut in_degree = vec![0u32; links.len()];
    for levels in links {
        if let Some(level0) = levels.first() {
            for &neighbor in level0 {
                in_degree[neighbor as usize] += 1;
            }
        }
    }
    in_degree
}

/// Of the neighbors a node selects at one distance, at most this many may be
/// exact duplicates of it (distance zero) in the diversity pass. Without a
/// cap the rule accepts every duplicate, since each is exactly as far from
/// the others as from the new node, and a vector repeated many times ends up
/// linked only to its copies.
const MAX_ZERO_DISTANCE_NEIGHBORS: usize = 2;

impl HnswIndex {
    fn new(metric: VectorMetric, m: usize, ef_construction: usize, quantized: bool) -> HnswIndex {
        let m = m.clamp(2, 256);
        HnswIndex {
            metric,
            m,
            m0: m * 2,
            ef_construction: ef_construction.max(m),
            ml: 1.0 / (m as f64).ln(),
            store: if quantized {
                VecStore::I8 {
                    dim: 0,
                    values: Vec::new(),
                    scales: Vec::new(),
                }
            } else {
                VecStore::F32 {
                    dim: 0,
                    values: Vec::new(),
                }
            },
            norms: Vec::new(),
            links: Vec::new(),
            entry: None,
            top_level: 0,
            rng: 0x9E37_79B9_7F4A_7C15,
            in_degree: Vec::new(),
            link_entries: 0,
            link_lists: 0,
        }
    }

    fn random_level(&mut self) -> u8 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        let unit = ((self.rng >> 11) as f64 / (1u64 << 53) as f64).max(1e-12);
        ((-unit.ln() * self.ml) as usize).min(31) as u8
    }

    fn dist_between(&self, a: u32, b: u32) -> f32 {
        match &self.store {
            VecStore::F32 { .. } => {
                self.dist_raw(self.store.f32_at(a as usize), self.norms[a as usize], b)
            }
            VecStore::I8 { .. } => {
                let (qa, sa) = self.store.i8_at(a as usize);
                let (qb, sb) = self.store.i8_at(b as usize);
                match self.metric {
                    VectorMetric::Cosine => {
                        let dot = dot_i8(qa, qb) as f32 * sa * sb;
                        1.0 - dot
                            / (self.norms[a as usize] * self.norms[b as usize]).max(f32::EPSILON)
                    }
                    VectorMetric::Dot => 1.0 - dot_i8(qa, qb) as f32 * sa * sb,
                    VectorMetric::L2 => l2_squared_i8_scaled(qa, sa, qb, sb).sqrt(),
                }
            }
        }
    }

    /// Start loading the stored vector for `label`; see [`prefetch_line`].
    #[inline]
    fn prefetch(&self, label: u32) {
        let index = label as usize;
        match &self.store {
            VecStore::F32 { dim, values } => {
                if let Some(vector) = values.get(index * dim..(index + 1) * dim) {
                    prefetch_slice(vector);
                }
            }
            VecStore::I8 { dim, values, .. } => {
                if let Some(vector) = values.get(index * dim..(index + 1) * dim) {
                    prefetch_slice(vector);
                }
            }
        }
    }

    fn dist_raw(&self, v: &[f32], vnorm: f32, label: u32) -> f32 {
        match &self.store {
            VecStore::F32 { .. } => {
                let w = self.store.f32_at(label as usize);
                match self.metric {
                    VectorMetric::Cosine => {
                        1.0 - dot_f32(v, w) / (vnorm * self.norms[label as usize]).max(f32::EPSILON)
                    }
                    VectorMetric::Dot => 1.0 - dot_f32(v, w),
                    VectorMetric::L2 => l2_squared_f32(v, w).sqrt(),
                }
            }
            VecStore::I8 { .. } => {
                let (q, scale) = self.store.i8_at(label as usize);
                match self.metric {
                    VectorMetric::Cosine => {
                        let dot = dot_f32_i8(v, q) * scale;
                        1.0 - dot / (vnorm * self.norms[label as usize]).max(f32::EPSILON)
                    }
                    VectorMetric::Dot => 1.0 - dot_f32_i8(v, q) * scale,
                    VectorMetric::L2 => l2_squared_f32_i8(v, q, scale).sqrt(),
                }
            }
        }
    }

    /// Greedy within-layer walk to the local minimum (the step hnsw_rs got
    /// wrong: it must loop until no neighbor improves, not scan once).
    fn greedy_descend(
        &self,
        v: &[f32],
        vnorm: f32,
        mut ep: u32,
        mut ep_dist: f32,
        layer: usize,
    ) -> (u32, f32) {
        loop {
            let mut improved = false;
            let neighbours = &self.links[ep as usize][layer];
            for &n in neighbours {
                self.prefetch(n);
            }
            for &n in neighbours {
                let d = self.dist_raw(v, vnorm, n);
                if d < ep_dist {
                    ep = n;
                    ep_dist = d;
                    improved = true;
                }
            }
            if !improved {
                return (ep, ep_dist);
            }
        }
    }

    /// Algorithm 2: beam search within one layer. `eps` seeds the beam;
    /// returns up to `ef` closest, ascending.
    fn search_layer(
        &self,
        v: &[f32],
        vnorm: f32,
        eps: &[(f32, u32)],
        ef: usize,
        layer: usize,
    ) -> Vec<(f32, u32)> {
        with_visited(self.links.len(), |visited| {
            let mut candidates: BinaryHeap<Reverse<Cand>> = BinaryHeap::with_capacity(ef);
            let mut results: BinaryHeap<Cand> = BinaryHeap::with_capacity(ef); // max-heap of best ef
            for &(d, l) in eps {
                if visited.insert(l) {
                    candidates.push(Reverse(Cand(d, l)));
                    results.push(Cand(d, l));
                }
            }
            while results.len() > ef {
                results.pop();
            }
            while let Some(Reverse(Cand(cd, cl))) = candidates.pop() {
                let worst = results.peek().map(|c| c.0).unwrap_or(f32::INFINITY);
                if cd > worst && results.len() >= ef {
                    break;
                }
                for chunk in self.links[cl as usize][layer].chunks(PREFETCH_BATCH) {
                    // Mark and prefetch first; the decisions below then run
                    // in the original order over the same unvisited labels.
                    let mut pending = [0u32; PREFETCH_BATCH];
                    let mut count = 0usize;
                    for &n in chunk {
                        if visited.insert(n) {
                            self.prefetch(n);
                            pending[count] = n;
                            count += 1;
                        }
                    }
                    for &n in &pending[..count] {
                        let d = self.dist_raw(v, vnorm, n);
                        let worst = results.peek().map(|c| c.0).unwrap_or(f32::INFINITY);
                        if results.len() < ef || d < worst {
                            candidates.push(Reverse(Cand(d, n)));
                            results.push(Cand(d, n));
                            if results.len() > ef {
                                results.pop();
                            }
                        }
                    }
                }
            }
            let mut out: Vec<(f32, u32)> = results.into_iter().map(|Cand(d, l)| (d, l)).collect();
            out.sort_by(|a, b| a.0.total_cmp(&b.0));
            out
        })
    }

    /// Stable-sort runs of equal distance so the least-linked node comes
    /// first. Distances only tie in practice between exact duplicates, and
    /// there the old order (insertion order) kept every link to the oldest
    /// copies: once their lists were full, a new copy lost each backlink it
    /// got, and the last copies of a vector repeated fifty times ended with no
    /// incoming link at all, members of the index that no search could reach.
    fn order_ties_by_in_degree(&self, candidates: &mut [(f32, u32)]) {
        candidates.sort_by(|a, b| {
            a.0.total_cmp(&b.0).then_with(|| {
                let degree = |label: u32| self.in_degree.get(label as usize).copied().unwrap_or(0);
                degree(a.1).cmp(&degree(b.1))
            })
        });
    }

    /// Algorithm 4: diversity-preserving neighbor selection, with pruned
    /// candidates kept as fill so nodes never end up under-connected.
    fn select_neighbors(&self, candidates: &[(f32, u32)], m: usize) -> Vec<u32> {
        let mut selected: Vec<(f32, u32)> = Vec::with_capacity(m);
        let mut skipped: Vec<(f32, u32)> = Vec::new();
        let mut zero_distance = 0usize;
        for &(d, c) in candidates {
            if selected.len() >= m {
                break;
            }
            if d <= 0.0 {
                if zero_distance >= MAX_ZERO_DISTANCE_NEIGHBORS {
                    skipped.push((d, c));
                    continue;
                }
                zero_distance += 1;
            }
            let diverse = selected.iter().all(|&(_, s)| self.dist_between(c, s) >= d);
            if diverse {
                selected.push((d, c));
            } else {
                skipped.push((d, c));
            }
        }
        for &(d, c) in &skipped {
            if selected.len() >= m {
                break;
            }
            selected.push((d, c));
        }
        selected.into_iter().map(|(_, c)| c).collect()
    }

    fn insert(&mut self, v: &[f32]) -> u32 {
        let label = self.store.len() as u32;
        let level = self.random_level();
        let stored_norm = self.store.push(v);
        // Query-side norm stays the exact f32 norm; the stored norm reflects
        // what the index will compare against.
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        self.norms.push(stored_norm);
        self.links
            .push((0..=level as usize).map(|_| Vec::new()).collect());
        self.in_degree.push(0);
        self.link_lists += level as usize + 1;

        let Some(entry) = self.entry else {
            self.entry = Some(label);
            self.top_level = level;
            return label;
        };

        let mut ep = entry;
        let mut ep_dist = self.dist_raw(v, norm, ep);
        // Descend through layers above the new node's level.
        if self.top_level > level {
            for l in ((level as usize + 1)..=self.top_level as usize).rev() {
                (ep, ep_dist) = self.greedy_descend(v, norm, ep, ep_dist, l);
            }
        }
        // Connect on each layer from min(level, top) down to 0.
        let mut eps = vec![(ep_dist, ep)];
        for l in (0..=level.min(self.top_level) as usize).rev() {
            let mut candidates = self.search_layer(v, norm, &eps, self.ef_construction, l);
            let mmax = if l == 0 { self.m0 } else { self.m };
            if l == 0 {
                self.order_ties_by_in_degree(&mut candidates);
            }
            let neighbors = self.select_neighbors(&candidates, self.m);
            for &n in &neighbors {
                self.links[n as usize][l].push(label);
                self.link_entries += 1;
                if l == 0 {
                    self.in_degree[label as usize] += 1;
                }
                if self.links[n as usize][l].len() > mmax {
                    self.prune(n, l, mmax);
                }
            }
            self.link_entries += neighbors.len();
            if l == 0 {
                for &n in &neighbors {
                    self.in_degree[n as usize] += 1;
                }
            }
            self.links[label as usize][l] = neighbors;
            eps = candidates;
        }
        if level > self.top_level {
            self.top_level = level;
            self.entry = Some(label);
        }
        label
    }

    fn prune(&mut self, node: u32, layer: usize, mmax: usize) {
        let current = std::mem::take(&mut self.links[node as usize][layer]);
        self.link_entries -= current.len();
        let mut with_dist: Vec<(f32, u32)> = current
            .into_iter()
            .map(|n| (self.dist_between(node, n), n))
            .collect();
        if layer == 0 {
            for &(_, n) in &with_dist {
                self.in_degree[n as usize] -= 1;
            }
            self.order_ties_by_in_degree(&mut with_dist);
        } else {
            with_dist.sort_by(|a, b| a.0.total_cmp(&b.0));
        }
        let selected = self.select_neighbors(&with_dist, mmax);
        if layer == 0 {
            for &n in &selected {
                self.in_degree[n as usize] += 1;
            }
        }
        self.link_entries += selected.len();
        self.links[node as usize][layer] = selected;
    }

    fn search(&self, v: &[f32], k: usize, ef: usize) -> Vec<(u32, f32)> {
        let Some(entry) = self.entry else {
            return Vec::new();
        };
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        let mut ep = entry;
        let mut ep_dist = self.dist_raw(v, norm, ep);
        for l in (1..=self.top_level as usize).rev() {
            (ep, ep_dist) = self.greedy_descend(v, norm, ep, ep_dist, l);
        }
        let results = self.search_layer(v, norm, &[(ep_dist, ep)], ef.max(k), 0);
        results.into_iter().take(k).map(|(d, l)| (l, d)).collect()
    }
}

/// One in-memory vector index over (table, column). Rebuilt from canonical
/// data on open and on compaction; never a source of truth.
pub(crate) struct VecIdx {
    /// Immutable on-disk graph. New indexes remain resident until first dump;
    /// reopened indexes query this mapping plus the mutable backend below.
    mapped: Vec<MappedHnsw>,
    backend: HnswIndex,
    /// label -> record id.
    labels: Vec<Arc<str>>,
    /// record id -> current (latest) label.
    id_to_label: HashMap<Arc<str>, usize>,
    /// Labels superseded by updates or deletes. `Vec<bool>` is a packed bitmap,
    /// avoiding one hash-table entry per tombstone.
    deleted: Vec<bool>,
    /// Resident HNSW generation owned by background publication.
    frozen: Option<Arc<VecIdx>>,
    frozen_generation: Option<u64>,
    /// Newer updates/deletes that hide ids still present in `frozen`. Every
    /// member is also a key of `frozen.id_to_label`.
    frozen_removed: HashSet<Arc<str>>,
    /// Estimated heap bytes of `labels`, maintained incrementally.
    label_bytes: usize,
    /// Estimated heap bytes of `frozen_removed`, maintained incrementally.
    frozen_removed_bytes: usize,
    /// Commit version the durable run set on disk covers completely, as
    /// recorded by the last published or loaded run manifest.
    pub(crate) durable_generation: Option<u64>,
}

/// Live `(id, label)` pairs of one immutable run, as captured for a merge.
pub(crate) type LiveLabels = Vec<(Arc<str>, usize)>;

/// One immutable run as seen by merge planning.
pub(crate) struct MappedRunSummary {
    pub file: String,
    pub bytes: u64,
    pub nodes: usize,
    /// Ids whose current vector lives in this run.
    pub live: usize,
}

impl VecIdx {
    pub fn new(def: VectorIndexDef) -> VecIdx {
        VecIdx {
            mapped: Vec::new(),
            backend: HnswIndex::new(def.metric, def.m, def.ef_construction, def.quantized),
            labels: Vec::new(),
            id_to_label: HashMap::new(),
            deleted: Vec::new(),
            frozen: None,
            frozen_generation: None,
            frozen_removed: HashSet::new(),
            label_bytes: 0,
            frozen_removed_bytes: 0,
            durable_generation: None,
        }
    }

    /// Hide `id` from the frozen generation when it is still present there.
    fn hide_frozen(&mut self, id: &str) {
        if self
            .frozen
            .as_ref()
            .is_some_and(|frozen| frozen.id_to_label.contains_key(id))
            && self.frozen_removed.insert(Arc::from(id))
        {
            self.frozen_removed_bytes += id.len() + 48;
        }
    }

    /// Index (or re-index) the vector for a record. A previous vector for
    /// the same id is tombstoned.
    pub fn insert(&mut self, id: &str, v: &[f32]) {
        for mapped in &mut self.mapped {
            mapped.remove(id);
        }
        self.hide_frozen(id);
        if let Some(old) = self.id_to_label.get(id) {
            self.deleted[*old] = true;
        }
        let label = self.backend.insert(v) as usize;
        debug_assert_eq!(label, self.labels.len());
        let id: Arc<str> = Arc::from(id);
        self.label_bytes += id.len() + 40;
        self.labels.push(id.clone());
        self.deleted.push(false);
        self.id_to_label.insert(id, label);
    }

    /// Tombstone a record's vector (delete, or update that removed it).
    pub fn remove(&mut self, id: &str) {
        for mapped in &mut self.mapped {
            mapped.remove(id);
        }
        if let Some(label) = self.id_to_label.remove(id) {
            self.deleted[label] = true;
        }
        self.hide_frozen(id);
    }

    pub fn live_len(&self) -> usize {
        self.mapped.iter().map(MappedHnsw::live_len).sum::<usize>()
            + self.id_to_label.len()
            + self.frozen.as_ref().map_or(0, |frozen| {
                // Every hidden id is a key of the frozen map, so the live
                // count is a subtraction rather than a filtered walk.
                frozen
                    .id_to_label
                    .len()
                    .saturating_sub(self.frozen_removed.len())
            })
    }

    /// Total labels in the backend, including tombstoned ones. Over-fetch
    /// escalation must cap here, not at `live_len`, or a search could give
    /// up while only tombstones have been pulled.
    pub fn total_len(&self) -> usize {
        self.mapped.iter().map(MappedHnsw::len).sum::<usize>()
            + self.labels.len()
            + self.frozen.as_ref().map_or(0, |frozen| frozen.labels.len())
    }

    /// Whether `id` currently has a live vector in any generation.
    #[cfg(test)]
    pub(crate) fn contains_id(&self, id: &str) -> bool {
        self.mapped
            .iter()
            .any(|run| run.id_to_label.contains_key(id))
            || self.id_to_label.contains_key(id)
            || self.frozen.as_ref().is_some_and(|frozen| {
                frozen.id_to_label.contains_key(id) && !self.frozen_removed.contains(id)
            })
    }

    /// Raw ANN candidates with tombstones and stale labels filtered out,
    /// sorted by ascending distance. May return fewer than `fetch_k`.
    pub fn search_raw(&self, q: &[f32], fetch_k: usize, ef: usize) -> Vec<(String, f32)> {
        if self.total_len() == 0 {
            return Vec::new();
        }
        let k = fetch_k.min(self.total_len());
        let mut out = Vec::new();
        for mapped in &self.mapped {
            out.extend(mapped.search(q, k, ef.max(k)));
        }
        if let Some(frozen) = &self.frozen {
            out.extend(
                frozen
                    .search_raw(q, k, ef.max(k))
                    .into_iter()
                    .filter(|(id, _)| !self.frozen_removed.contains(id.as_str())),
            );
        }
        let raw = self.backend.search(q, k, ef.max(k));
        for (label, distance) in raw {
            let label = label as usize;
            if self.deleted.get(label).copied().unwrap_or(true) {
                continue;
            }
            let Some(id) = self.labels.get(label) else {
                continue;
            };
            // Guard against stale labels not yet tombstoned.
            if self.id_to_label.get(id.as_ref()) != Some(&label) {
                continue;
            }
            out.push((id.to_string(), distance));
        }
        out.sort_by(|left, right| {
            left.1
                .total_cmp(&right.1)
                .then_with(|| left.0.cmp(&right.0))
        });
        out.truncate(k);
        out
    }

    pub(crate) fn has_mapped_base(&self) -> bool {
        !self.mapped.is_empty()
    }

    /// Heap retained by the mutable overlay: what a publication can turn into
    /// an immutable run. The navigation caches of the mapped runs are not
    /// counted here. They are a resident index of the graph, proportional to
    /// the vectors it holds however many runs they are spread over, and the
    /// base run's cache was never charged to the delta pool; now that every
    /// run is durable and background merges bound their number, all of them
    /// are accounted like the base. See [`Self::mapped_metadata_bytes`].
    pub(crate) fn delta_memory_bytes(&self) -> usize {
        let vector_bytes = match &self.backend.store {
            VecStore::F32 { values, .. } => values.len() * std::mem::size_of::<f32>(),
            VecStore::I8 { values, scales, .. } => {
                values.len() + scales.len() * std::mem::size_of::<f32>()
            }
        };
        let link_bytes = self
            .backend
            .link_entries
            .saturating_mul(std::mem::size_of::<u32>())
            .saturating_add(self.backend.link_lists.saturating_mul(24));
        let label_bytes = self.label_bytes;
        vector_bytes
            .saturating_add(link_bytes)
            .saturating_add(label_bytes)
            .saturating_add(self.backend.norms.len() * std::mem::size_of::<f32>())
            .saturating_add(self.backend.in_degree.len() * std::mem::size_of::<u32>())
            .saturating_add(self.deleted.len().div_ceil(8))
            .saturating_add(self.frozen_removed_bytes)
    }

    /// Estimated heap of the mapped runs' navigation caches and id maps.
    /// Reported for observability; not part of the mutable delta.
    pub(crate) fn mapped_metadata_bytes(&self) -> usize {
        self.mapped
            .iter()
            .map(MappedHnsw::metadata_memory_bytes)
            .sum()
    }

    pub(crate) fn frozen_delta_memory_bytes(&self) -> usize {
        self.frozen
            .as_ref()
            .map_or(0, |frozen| frozen.delta_memory_bytes())
    }

    pub(crate) fn freeze_delta_background(&mut self, generation: u64) -> Option<Arc<VecIdx>> {
        if self.frozen.is_some() || self.labels.is_empty() {
            return None;
        }
        let empty_backend = HnswIndex::new(
            self.backend.metric,
            self.backend.m,
            self.backend.ef_construction,
            matches!(self.backend.store, VecStore::I8 { .. }),
        );
        let frozen = Arc::new(VecIdx {
            mapped: Vec::new(),
            backend: std::mem::replace(&mut self.backend, empty_backend),
            labels: std::mem::take(&mut self.labels),
            id_to_label: std::mem::take(&mut self.id_to_label),
            deleted: std::mem::take(&mut self.deleted),
            frozen: None,
            frozen_generation: None,
            frozen_removed: HashSet::new(),
            label_bytes: std::mem::take(&mut self.label_bytes),
            frozen_removed_bytes: 0,
            durable_generation: None,
        });
        self.frozen_removed.clear();
        self.frozen_removed_bytes = 0;
        self.frozen = Some(frozen.clone());
        self.frozen_generation = Some(generation);
        Some(frozen)
    }

    pub(crate) fn frozen_matches(&self, frozen: &Arc<VecIdx>) -> bool {
        self.frozen
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, frozen))
    }

    pub(crate) fn frozen_delta(&self) -> Option<Arc<VecIdx>> {
        self.frozen.clone()
    }

    pub(crate) fn frozen_generation(&self) -> Option<u64> {
        self.frozen_generation
    }

    pub(crate) fn publish_frozen_loaded(
        &mut self,
        frozen: &Arc<VecIdx>,
        mut loaded: VecIdx,
    ) -> bool {
        if !self.frozen_matches(frozen) {
            return false;
        }
        let Some(mut mapped) = loaded.mapped.pop() else {
            return false;
        };
        for id in &self.frozen_removed {
            mapped.remove(id);
        }
        self.mapped.push(mapped);
        self.frozen = None;
        self.frozen_generation = None;
        self.frozen_removed.clear();
        self.frozen_removed_bytes = 0;
        true
    }

    /// Freeze the mutable overlay as another immutable mmap graph at `path`.
    /// The file is written to a temporary sibling and renamed into place, so
    /// a crash leaves either the complete run or nothing. Runs stay on disk:
    /// the vector run manifest lists them, and the next open maps the whole
    /// set instead of re-inserting every vector committed since the base.
    /// Multiple immutable runs are searched and merged exactly like a single
    /// base, keeping the write-time graph bounded without rebuilding every
    /// old vector.
    pub(crate) fn flush_delta_mmap(
        &mut self,
        path: &Path,
        table: &str,
        column: &str,
        def: &VectorIndexDef,
        dump_version: u64,
    ) -> Result<()> {
        if self.labels.is_empty() {
            return Ok(());
        }
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Error::InvalidArgument("vidx: run path has no utf8 filename".into()))?;
        let tmp = path.with_file_name(format!("{name}.tmp"));
        if let Err(error) = self.dump_file(&tmp, table, column, def, dump_version) {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
        std::fs::rename(&tmp, path)?;
        let (mut loaded, version) = match Self::load_mmap_file(path, table, column, def) {
            Ok(loaded) => loaded,
            Err(error) => {
                let _ = std::fs::remove_file(path);
                return Err(error);
            }
        };
        if version != dump_version || loaded.mapped.len() != 1 {
            let _ = std::fs::remove_file(path);
            return Err(Error::Corrupt("invalid vector delta generation".into()));
        }
        self.mapped
            .push(loaded.mapped.pop().expect("one mapped run"));
        self.backend = HnswIndex::new(def.metric, def.m, def.ef_construction, def.quantized);
        self.labels.clear();
        self.label_bytes = 0;
        self.id_to_label.clear();
        self.deleted.clear();
        Ok(())
    }

    /// Map one durable run file, remembering its name for the run manifest.
    pub(crate) fn load_mmap_file(
        path: &Path,
        table: &str,
        column: &str,
        def: &VectorIndexDef,
    ) -> Result<(Self, u64)> {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Error::InvalidArgument("vidx: run path has no utf8 filename".into()))?
            .to_owned();
        let file = File::open(path)?;
        // SAFETY: run files are immutable once published. Writers create a
        // new inode and rename it into place; nothing rewrites a mapped file.
        let mmap = unsafe { memmap2::MmapOptions::new().map(&file) }?;
        let (mut loaded, version) = Self::load_mmap(mmap, table, column, def)?;
        for mapped in &mut loaded.mapped {
            mapped.file = name.clone();
        }
        Ok((loaded, version))
    }

    /// Assemble an index from durable runs in ascending generation order. An
    /// id present in a newer run supersedes its copies in older runs, exactly
    /// as live updates tombstoned them while the previous process ran.
    pub(crate) fn from_mapped_runs(def: &VectorIndexDef, runs: Vec<VecIdx>) -> VecIdx {
        let mut mapped: Vec<MappedHnsw> = Vec::with_capacity(runs.len());
        for run in runs {
            mapped.extend(run.mapped);
        }
        for newer in 1..mapped.len() {
            let (older, rest) = mapped.split_at_mut(newer);
            for id in rest[0].id_to_label.keys() {
                for run in older.iter_mut() {
                    run.remove(id);
                }
            }
        }
        VecIdx {
            mapped,
            backend: HnswIndex::new(def.metric, def.m, def.ef_construction, def.quantized),
            labels: Vec::new(),
            id_to_label: HashMap::new(),
            deleted: Vec::new(),
            frozen: None,
            frozen_generation: None,
            frozen_removed: HashSet::new(),
            label_bytes: 0,
            frozen_removed_bytes: 0,
            durable_generation: None,
        }
    }

    /// Number of immutable runs a search has to visit.
    pub(crate) fn mapped_run_count(&self) -> usize {
        self.mapped.len()
    }

    /// Planning view of the immutable runs, in mapped order.
    pub(crate) fn mapped_run_summaries(&self) -> Vec<MappedRunSummary> {
        self.mapped
            .iter()
            .map(|run| MappedRunSummary {
                file: run.file.clone(),
                bytes: run.bytes,
                nodes: run.node_count,
                live: run.id_to_label.len(),
            })
            .collect()
    }

    /// Current live `(id, label)` pairs of the named runs, or `None` when a
    /// name is not mapped. This is the snapshot a background merge rebuilds
    /// from; anything removed afterwards is filtered again at publication.
    pub(crate) fn live_labels_of(&self, files: &[String]) -> Option<Vec<LiveLabels>> {
        files
            .iter()
            .map(|file| {
                let run = self.mapped.iter().find(|run| run.file == *file)?;
                let mut live: LiveLabels = run
                    .id_to_label
                    .iter()
                    .map(|(id, label)| (id.clone(), *label))
                    .collect();
                live.sort_unstable_by_key(|(_, label)| *label);
                Some(live)
            })
            .collect()
    }

    /// Build one resident graph holding exactly the given live vectors of the
    /// named run files, re-reading them from disk so no lock is held while
    /// the graph is constructed. Quantized components are dequantized and
    /// re-quantized to the identical bytes, because the stored scale maps the
    /// largest component to exactly 127.
    pub(crate) fn merge_runs_from_files(
        vectors_dir: &Path,
        table: &str,
        column: &str,
        def: &VectorIndexDef,
        selected: &[(String, LiveLabels)],
        budget: usize,
    ) -> Result<VecIdx> {
        let mut merged = VecIdx::new(def.clone());
        for (file, live) in selected {
            let (mut loaded, _) =
                Self::load_mmap_file(&vectors_dir.join(file), table, column, def)?;
            let run = loaded
                .mapped
                .pop()
                .ok_or_else(|| Error::Corrupt("vidx: run file holds no graph".into()))?;
            for (id, label) in live {
                if *label >= run.node_count {
                    return Err(Error::Corrupt("vidx: live label outside its run".into()));
                }
                let vector = run.vector_f32(*label);
                merged.insert(id, &vector);
                if merged.delta_memory_bytes() > budget {
                    return Err(Error::MemoryLimit(format!(
                        "merging vector runs of {table}.{column} exceeds the {budget}-byte maintenance pool; raise memory.maintenance_pool_bytes"
                    )));
                }
            }
        }
        Ok(merged)
    }

    /// Swap the named runs for `merged` (one loaded run, or `None` when the
    /// merge produced no live vector). Ids that stopped being live in the old
    /// runs since the merge snapshot are removed from the new run first, so
    /// the visible set is unchanged. Returns `false`, changing nothing, when
    /// the run set no longer matches the plan.
    pub(crate) fn replace_mapped_runs(&mut self, files: &[String], merged: Option<VecIdx>) -> bool {
        let Some(positions) = files
            .iter()
            .map(|file| self.mapped.iter().position(|run| run.file == *file))
            .collect::<Option<Vec<usize>>>()
        else {
            return false;
        };
        let mut merged_run = match merged {
            Some(mut merged) => match (merged.mapped.pop(), merged.mapped.is_empty()) {
                (Some(run), true) => Some(run),
                _ => return false,
            },
            None => None,
        };
        if let Some(run) = merged_run.as_mut() {
            let stale: Vec<Arc<str>> = run
                .id_to_label
                .keys()
                .filter(|id| {
                    !positions.iter().any(|&position| {
                        self.mapped[position].id_to_label.contains_key(id.as_ref())
                    })
                })
                .cloned()
                .collect();
            for id in stale {
                run.remove(&id);
            }
        }
        let mut descending = positions;
        descending.sort_unstable_by(|a, b| b.cmp(a));
        for position in descending {
            self.mapped.remove(position);
        }
        if let Some(run) = merged_run {
            let at = self
                .mapped
                .iter()
                .position(|existing| existing.generation > run.generation)
                .unwrap_or(self.mapped.len());
            self.mapped.insert(at, run);
        }
        true
    }

    /// Whether a durable run written at or after `version` holds `id`. A
    /// vector committed at `version` can only live in such a run, so a
    /// negative answer means the record lost its vector afterwards.
    pub(crate) fn mapped_holds_since(&self, id: &str, version: u64) -> bool {
        self.mapped
            .iter()
            .any(|run| run.generation >= version && run.id_to_label.contains_key(id))
    }

    /// Manifest entries for the immutable runs, oldest first. Runs mapped
    /// from anonymous buffers have no file and are omitted.
    pub(crate) fn mapped_run_metas(&self) -> Vec<DerivedRunMeta> {
        self.mapped
            .iter()
            .filter(|run| !run.file.is_empty())
            .map(|run| DerivedRunMeta {
                file: run.file.clone(),
                level: 0,
                bytes: run.bytes,
                generation: run.generation,
            })
            .collect()
    }

    /// True when every immutable run is backed by a named file, which is
    /// what makes a run manifest meaningful.
    pub(crate) fn mapped_runs_are_durable(&self) -> bool {
        self.mapped.iter().all(|run| !run.file.is_empty())
    }

    /// File names of the immutable runs currently mapped.
    pub(crate) fn mapped_run_files(&self) -> impl Iterator<Item = &str> {
        self.mapped
            .iter()
            .filter(|run| !run.file.is_empty())
            .map(|run| run.file.as_str())
    }

    /// Start a liveness pass over the mapped runs; see [`Self::mark_alive`].
    pub(crate) fn begin_liveness(&self) -> MappedLiveness {
        MappedLiveness {
            marks: self
                .mapped
                .iter()
                .map(|run| vec![false; run.node_count])
                .collect(),
        }
    }

    /// Record that the canonical record `id` is alive. After every live id
    /// has been marked, [`Self::remove_unmarked`] drops the mapped entries
    /// whose records vanished without a newer version (compacted-away
    /// tombstones, a table recreated under the same name).
    pub(crate) fn mark_alive(&self, id: &str, liveness: &mut MappedLiveness) {
        for (run, marks) in self.mapped.iter().zip(&mut liveness.marks) {
            if let Some(&label) = run.id_to_label.get(id) {
                marks[label] = true;
                return;
            }
        }
    }

    pub(crate) fn remove_unmarked(&mut self, liveness: &MappedLiveness) {
        for (run, marks) in self.mapped.iter_mut().zip(&liveness.marks) {
            let stale: Vec<Arc<str>> = run
                .id_to_label
                .iter()
                .filter(|(_, &label)| !marks[label])
                .map(|(id, _)| id.clone())
                .collect();
            for id in stale {
                run.remove(&id);
            }
        }
    }
}

/// Per-run liveness bitmap for a catch-up pass over mapped runs.
pub(crate) struct MappedLiveness {
    marks: Vec<Vec<bool>>,
}

// --- mmap-native graph format (V4) -----------------------------------------

const MMAP_HEADER_FIXED: usize = 72;
// For tiny immutable runs the parsed navigation tables can cost more memory
// than the graph traversal they save. Keep the cache for substantial graphs;
// small overlays use the validated mmap framing directly.
const MIN_MMAP_NAV_CACHE_NODES: usize = 256;

struct MappedHnsw {
    mmap: Mmap,
    metric: VectorMetric,
    quantized: bool,
    node_count: usize,
    directory_offset: usize,
    levels: Vec<u8>,
    nodes: Vec<MappedNodeMeta>,
    link_levels: Vec<MappedLinkLevel>,
    entry: Option<u32>,
    top_level: u8,
    id_to_label: HashMap<Arc<str>, usize>,
    deleted: Vec<bool>,
    /// Estimated heap bytes of `id_to_label`, maintained incrementally.
    id_bytes: usize,
    /// File name inside the vectors directory when this run is durable.
    /// Empty for mappings created from an anonymous buffer.
    file: String,
    /// Every vector in the run committed at or before this version.
    generation: u64,
    /// Mapped length, recorded in the run manifest.
    bytes: u64,
}

#[derive(Clone, Copy)]
struct MappedNodeMeta {
    norm: f32,
    dim: usize,
    vector_pos: usize,
    scale: f32,
    first_link_level: usize,
    level_count: u8,
}

#[derive(Clone, Copy)]
struct MappedLinkLevel {
    bytes_pos: usize,
    count: usize,
}

struct MappedNode<'a> {
    id: &'a str,
    deleted: bool,
    norm: f32,
    dim: usize,
    vector_pos: usize,
    scale: f32,
    levels_pos: usize,
    level_count: u8,
}

impl VecIdx {
    /// Stream a resident graph to a sectioned file. The node directory lives
    /// at the tail, so publication needs only O(nodes) offsets and never a
    /// second graph-sized byte buffer.
    pub(crate) fn dump_file(
        &self,
        path: &Path,
        table: &str,
        column: &str,
        def: &VectorIndexDef,
        dump_version: u64,
    ) -> Result<()> {
        let backend = &self.backend;
        let count = backend.store.len();
        let header_len = MMAP_HEADER_FIXED
            .checked_add(table.len())
            .and_then(|len| len.checked_add(column.len()))
            .ok_or_else(|| Error::InvalidArgument("vidx: header too large".into()))?;
        if table.len() > u16::MAX as usize || column.len() > u16::MAX as usize {
            return Err(Error::InvalidArgument("vidx: identity too long".into()));
        }
        let table_len = u16::try_from(table.len())
            .map_err(|_| Error::InvalidArgument("vidx: table name too long".into()))?;
        let column_len = u16::try_from(column.len())
            .map_err(|_| Error::InvalidArgument("vidx: column name too long".into()))?;
        let node_count = u32::try_from(count)
            .map_err(|_| Error::InvalidArgument("vidx: too many nodes".into()))?;
        let m = u32::try_from(def.m)
            .map_err(|_| Error::InvalidArgument("vidx: m exceeds u32::MAX".into()))?;
        let ef_construction = u32::try_from(def.ef_construction)
            .map_err(|_| Error::InvalidArgument("vidx: ef_construction exceeds u32::MAX".into()))?;
        let raw_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)?;
        let mut file = VectorDumpWriter::new(raw_file, header_len)?;
        let mut offsets = Vec::with_capacity(count.saturating_add(1));
        for node in 0..count {
            offsets.push(file.position());
            let label_len = u16::try_from(self.labels[node].len())
                .map_err(|_| Error::InvalidArgument("vidx: record id too long".into()))?;
            file.write(&label_len.to_le_bytes())?;
            file.write(self.labels[node].as_bytes())?;
            file.write(&[self.deleted[node] as u8])?;
            file.write(&backend.norms[node].to_le_bytes())?;
            match &backend.store {
                VecStore::F32 { .. } => {
                    let vector = backend.store.f32_at(node);
                    let vector_len = u32::try_from(vector.len())
                        .map_err(|_| Error::InvalidArgument("vidx: vector too large".into()))?;
                    file.write(&vector_len.to_le_bytes())?;
                    write_f32_slice(&mut file, vector)?;
                }
                VecStore::I8 { .. } => {
                    let (vector, scale) = backend.store.i8_at(node);
                    let vector_len = u32::try_from(vector.len())
                        .map_err(|_| Error::InvalidArgument("vidx: vector too large".into()))?;
                    file.write(&vector_len.to_le_bytes())?;
                    file.write(&scale.to_le_bytes())?;
                    // i8 and u8 have identical byte representation.
                    let bytes = unsafe {
                        std::slice::from_raw_parts(vector.as_ptr().cast::<u8>(), vector.len())
                    };
                    file.write(bytes)?;
                }
            }
            let levels = &backend.links[node];
            file.write(&[levels.len() as u8])?;
            for level in levels {
                file.write(&(level.len() as u32).to_le_bytes())?;
                write_u32_slice(&mut file, level)?;
            }
        }
        let directory_offset = file.position();
        offsets.push(directory_offset);
        for offset in &offsets {
            file.write(&offset.to_le_bytes())?;
        }
        let body_crc = file.body_crc();

        let mut header = Vec::with_capacity(header_len);
        header.extend_from_slice(VIDX_MAGIC);
        header.extend_from_slice(&VIDX_FORMAT_MMAP.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        header.extend_from_slice(&body_crc.to_le_bytes());
        header.extend_from_slice(&(header_len as u32).to_le_bytes());
        header.extend_from_slice(&dump_version.to_le_bytes());
        header.extend_from_slice(&node_count.to_le_bytes());
        header.extend_from_slice(&directory_offset.to_le_bytes());
        header.push(backend.top_level);
        header.push(metric_code(def.metric));
        header.push(def.quantized as u8);
        header.push(0);
        header.extend_from_slice(&backend.entry.unwrap_or(u32::MAX).to_le_bytes());
        header.extend_from_slice(&m.to_le_bytes());
        header.extend_from_slice(&ef_construction.to_le_bytes());
        header.extend_from_slice(&backend.rng.to_le_bytes());
        header.extend_from_slice(&table_len.to_le_bytes());
        header.extend_from_slice(&column_len.to_le_bytes());
        header.extend_from_slice(table.as_bytes());
        header.extend_from_slice(column.as_bytes());
        debug_assert_eq!(header.len(), header_len);
        let header_crc = crc32fast::hash(&header[16..]);
        header[12..16].copy_from_slice(&header_crc.to_le_bytes());
        file.finish(&header)
    }

    pub(crate) fn load_mmap(
        mmap: Mmap,
        table: &str,
        column: &str,
        def: &VectorIndexDef,
    ) -> Result<(Self, u64)> {
        if mmap.len() < MMAP_HEADER_FIXED || &mmap[..8] != VIDX_MAGIC {
            return Err(Error::Corrupt("vidx: bad mmap header".into()));
        }
        let _ = mmap.advise(Advice::Sequential);
        if fixed_u32(&mmap, 8)? != VIDX_FORMAT_MMAP {
            return Err(Error::Corrupt("vidx: unsupported mmap format".into()));
        }
        let header_len = fixed_u32(&mmap, 20)? as usize;
        if header_len < MMAP_HEADER_FIXED || header_len > mmap.len() {
            return Err(Error::Corrupt("vidx: invalid header length".into()));
        }
        if crc32fast::hash(&mmap[16..header_len]) != fixed_u32(&mmap, 12)? {
            return Err(Error::Corrupt("vidx: header crc mismatch".into()));
        }
        let dump_version = fixed_u64(&mmap, 24)?;
        let node_count = fixed_u32(&mmap, 32)? as usize;
        let directory_offset = usize::try_from(fixed_u64(&mmap, 36)?)
            .map_err(|_| Error::Corrupt("vidx: directory overflow".into()))?;
        let directory_bytes = node_count
            .checked_add(1)
            .and_then(|count| count.checked_mul(8))
            .ok_or_else(|| Error::Corrupt("vidx: directory overflow".into()))?;
        if directory_offset < header_len
            || directory_offset
                .checked_add(directory_bytes)
                .is_none_or(|end| end != mmap.len())
        {
            return Err(Error::Corrupt("vidx: invalid directory".into()));
        }
        if crc32fast::hash(&mmap[header_len..]) != fixed_u32(&mmap, 16)? {
            return Err(Error::Corrupt("vidx: body crc mismatch".into()));
        }
        let top_level = mmap[44];
        let metric = match mmap[45] {
            0 => VectorMetric::Cosine,
            1 => VectorMetric::Dot,
            2 => VectorMetric::L2,
            _ => return Err(Error::Corrupt("vidx: invalid metric".into())),
        };
        let quantized = mmap[46] != 0;
        let entry_raw = fixed_u32(&mmap, 48)?;
        let same_def = metric == def.metric
            && quantized == def.quantized
            && fixed_u32(&mmap, 52)? as usize == def.m
            && fixed_u32(&mmap, 56)? as usize == def.ef_construction;
        if !same_def {
            return Err(Error::Corrupt("vidx: index definition changed".into()));
        }
        let table_len = fixed_u16(&mmap, 68)? as usize;
        let column_len = fixed_u16(&mmap, 70)? as usize;
        let table_bytes = mmap
            .get(MMAP_HEADER_FIXED..MMAP_HEADER_FIXED + table_len)
            .ok_or_else(|| Error::Corrupt("vidx: truncated table identity".into()))?;
        let column_bytes = mmap
            .get(MMAP_HEADER_FIXED + table_len..header_len)
            .ok_or_else(|| Error::Corrupt("vidx: truncated column identity".into()))?;
        if table_bytes != table.as_bytes()
            || column_bytes != column.as_bytes()
            || MMAP_HEADER_FIXED + table_len + column_len != header_len
        {
            return Err(Error::Corrupt("vidx: identity mismatch".into()));
        }

        let mut levels = Vec::with_capacity(node_count);
        let mut nodes = Vec::with_capacity(node_count);
        let mut link_levels = Vec::new();
        let mut deleted = Vec::with_capacity(node_count);
        let mut id_to_label = HashMap::with_capacity(node_count);
        let mut id_bytes = 0usize;
        let mut dimension = None;
        for label in 0..node_count {
            let node = parse_mapped_node(&mmap, directory_offset, node_count, quantized, label)?;
            if node.level_count == 0 || node.level_count as usize > MAX_LEVELS {
                return Err(Error::Corrupt("vidx: bad level count".into()));
            }
            if dimension
                .replace(node.dim)
                .is_some_and(|dim| dim != node.dim)
            {
                return Err(Error::Corrupt("vidx: inconsistent dimensions".into()));
            }
            levels.push(node.level_count);
            let first_link_level = link_levels.len();
            let mut links_pos = node.levels_pos + 1;
            for _ in 0..node.level_count {
                let count = fixed_u32(&mmap, links_pos)? as usize;
                links_pos += 4;
                link_levels.push(MappedLinkLevel {
                    bytes_pos: links_pos,
                    count,
                });
                links_pos = links_pos
                    .checked_add(
                        count
                            .checked_mul(4)
                            .ok_or_else(|| Error::Corrupt("vidx: link count overflow".into()))?,
                    )
                    .ok_or_else(|| Error::Corrupt("vidx: link offset overflow".into()))?;
            }
            nodes.push(MappedNodeMeta {
                norm: node.norm,
                dim: node.dim,
                vector_pos: node.vector_pos,
                scale: node.scale,
                first_link_level,
                level_count: node.level_count,
            });
            deleted.push(node.deleted);
            if !node.deleted {
                id_bytes += node.id.len() + 56;
                id_to_label.insert(Arc::from(node.id), label);
            }
        }
        let entry = if entry_raw == u32::MAX {
            None
        } else if entry_raw as usize >= node_count || levels[entry_raw as usize] <= top_level {
            return Err(Error::Corrupt("vidx: invalid entry point".into()));
        } else {
            Some(entry_raw)
        };
        let bytes = mmap.len() as u64;
        let mut mapped = MappedHnsw {
            mmap,
            metric,
            quantized,
            node_count,
            directory_offset,
            levels,
            nodes,
            link_levels,
            entry,
            top_level,
            id_to_label,
            deleted,
            id_bytes,
            file: String::new(),
            generation: dump_version,
            bytes,
        };
        mapped.validate_links()?;
        if mapped.node_count < MIN_MMAP_NAV_CACHE_NODES {
            mapped.nodes.clear();
            mapped.nodes.shrink_to_fit();
            mapped.link_levels.clear();
            mapped.link_levels.shrink_to_fit();
        }
        // The global integrity pass has just touched the whole graph. Release
        // those clean file-backed pages so steady-state residency is driven by
        // actual ANN traversal, not by validation at open.
        // SAFETY: the mapping is read-only, file-backed and has no outstanding
        // slices here; discarding clean cache pages cannot change its contents.
        let _ = unsafe { mapped.mmap.unchecked_advise(UncheckedAdvice::DontNeed) };
        let _ = mapped.mmap.advise(Advice::Random);
        Ok((
            VecIdx {
                mapped: vec![mapped],
                backend: HnswIndex::new(def.metric, def.m, def.ef_construction, def.quantized),
                labels: Vec::new(),
                id_to_label: HashMap::new(),
                deleted: Vec::new(),
                frozen: None,
                frozen_generation: None,
                frozen_removed: HashSet::new(),
                label_bytes: 0,
                frozen_removed_bytes: 0,
                durable_generation: None,
            },
            dump_version,
        ))
    }
}

impl MappedHnsw {
    fn metadata_memory_bytes(&self) -> usize {
        self.levels
            .len()
            .saturating_add(
                self.nodes
                    .len()
                    .saturating_mul(std::mem::size_of::<MappedNodeMeta>()),
            )
            .saturating_add(
                self.link_levels
                    .len()
                    .saturating_mul(std::mem::size_of::<MappedLinkLevel>()),
            )
            .saturating_add(self.deleted.len().div_ceil(8))
            .saturating_add(self.id_bytes)
    }

    fn len(&self) -> usize {
        self.node_count
    }

    fn live_len(&self) -> usize {
        self.id_to_label.len()
    }

    fn remove(&mut self, id: &str) {
        if let Some(label) = self.id_to_label.remove(id) {
            self.deleted[label] = true;
            self.id_bytes = self.id_bytes.saturating_sub(id.len() + 56);
        }
    }

    /// The stored vector of `label` as f32 components. Quantized runs are
    /// dequantized; feeding the result back through quantization reproduces
    /// the same bytes, so a merged run loses no precision.
    fn vector_f32(&self, label: usize) -> Vec<f32> {
        let (vector_pos, dim, scale) = match self.nodes.get(label) {
            Some(node) => (node.vector_pos, node.dim, node.scale),
            None => {
                let node = self.node(label);
                (node.vector_pos, node.dim, node.scale)
            }
        };
        if self.quantized {
            bytes_as_i8(&self.mmap[vector_pos..vector_pos + dim])
                .iter()
                .map(|component| *component as f32 * scale)
                .collect()
        } else {
            self.mmap[vector_pos..vector_pos + dim * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|bytes| f32::from_le_bytes(*bytes))
                .collect()
        }
    }

    fn node(&self, label: usize) -> MappedNode<'_> {
        parse_mapped_node(
            &self.mmap,
            self.directory_offset,
            self.node_count,
            self.quantized,
            label,
        )
        .expect("mapped graph was validated on open")
    }

    fn validate_links(&self) -> Result<()> {
        for label in 0..self.node_count {
            for layer in 0..self.levels[label] as usize {
                for neighbor in self.neighbors(label as u32, layer) {
                    let neighbor = neighbor as usize;
                    if neighbor >= self.node_count || self.levels[neighbor] as usize <= layer {
                        return Err(Error::Corrupt("vidx: invalid neighbor layer".into()));
                    }
                }
            }
        }
        Ok(())
    }

    fn neighbors(&self, label: u32, layer: usize) -> MappedNeighbors<'_> {
        let label = label as usize;
        if label >= self.node_count {
            return MappedNeighbors { bytes: &[], pos: 0 };
        }
        if self.nodes.is_empty() {
            let node = self.node(label);
            if layer >= node.level_count as usize {
                return MappedNeighbors { bytes: &[], pos: 0 };
            }
            let mut links_pos = node.levels_pos + 1;
            for _ in 0..layer {
                let count = fixed_u32(&self.mmap, links_pos)
                    .expect("mapped graph was validated on open")
                    as usize;
                links_pos += 4 + count * 4;
            }
            let count = fixed_u32(&self.mmap, links_pos)
                .expect("mapped graph was validated on open") as usize;
            links_pos += 4;
            return MappedNeighbors {
                bytes: &self.mmap[links_pos..links_pos + count * 4],
                pos: 0,
            };
        }
        let node = self.nodes[label];
        if layer >= node.level_count as usize {
            return MappedNeighbors { bytes: &[], pos: 0 };
        }
        let links = self.link_levels[node.first_link_level + layer];
        MappedNeighbors {
            bytes: &self.mmap[links.bytes_pos..links.bytes_pos + links.count * 4],
            pos: 0,
        }
    }

    /// Start loading the mapped vector for `label`; see [`prefetch_line`].
    /// Small graphs without the navigation cache skip this: locating the
    /// vector would cost a directory parse, which is what the cache avoids.
    #[inline]
    fn prefetch(&self, label: u32) {
        let Some(node) = self.nodes.get(label as usize) else {
            return;
        };
        let len = if self.quantized {
            node.dim
        } else {
            node.dim * 4
        };
        if let Some(bytes) = self.mmap.get(node.vector_pos..node.vector_pos + len) {
            prefetch_slice(bytes);
        }
    }

    fn dist_raw(&self, query: &[f32], query_norm: f32, label: u32) -> f32 {
        let parsed;
        let node = if self.nodes.is_empty() {
            parsed = self.node(label as usize);
            MappedNodeMeta {
                norm: parsed.norm,
                dim: parsed.dim,
                vector_pos: parsed.vector_pos,
                scale: parsed.scale,
                first_link_level: 0,
                level_count: parsed.level_count,
            }
        } else {
            self.nodes[label as usize]
        };
        if self.quantized {
            let vector = bytes_as_i8(&self.mmap[node.vector_pos..node.vector_pos + node.dim]);
            match self.metric {
                VectorMetric::Cosine => {
                    let dot = dot_f32_i8(query, vector) * node.scale;
                    1.0 - dot / (query_norm * node.norm).max(f32::EPSILON)
                }
                VectorMetric::Dot => 1.0 - dot_f32_i8(query, vector) * node.scale,
                VectorMetric::L2 => l2_squared_f32_i8(query, vector, node.scale).sqrt(),
            }
        } else {
            let bytes = &self.mmap[node.vector_pos..node.vector_pos + node.dim * 4];
            match self.metric {
                VectorMetric::Cosine => {
                    let dot = dot_f32_le_bytes(query, bytes);
                    1.0 - dot / (query_norm * node.norm).max(f32::EPSILON)
                }
                VectorMetric::Dot => 1.0 - dot_f32_le_bytes(query, bytes),
                VectorMetric::L2 => l2_squared_f32_le_bytes(query, bytes).sqrt(),
            }
        }
    }

    fn greedy_descend(
        &self,
        query: &[f32],
        norm: f32,
        mut entry: u32,
        mut distance: f32,
        layer: usize,
    ) -> (u32, f32) {
        loop {
            let mut improved = false;
            for neighbor in self.neighbors(entry, layer) {
                self.prefetch(neighbor);
            }
            for neighbor in self.neighbors(entry, layer) {
                let candidate = self.dist_raw(query, norm, neighbor);
                if candidate < distance {
                    entry = neighbor;
                    distance = candidate;
                    improved = true;
                }
            }
            if !improved {
                return (entry, distance);
            }
        }
    }

    fn search_layer(
        &self,
        query: &[f32],
        norm: f32,
        entry: (f32, u32),
        ef: usize,
    ) -> Vec<(f32, u32)> {
        with_visited(self.node_count, |visited| {
            let mut candidates: BinaryHeap<Reverse<Cand>> = BinaryHeap::with_capacity(ef);
            let mut results: BinaryHeap<Cand> = BinaryHeap::with_capacity(ef);
            visited.insert(entry.1);
            candidates.push(Reverse(Cand(entry.0, entry.1)));
            results.push(Cand(entry.0, entry.1));
            while let Some(Reverse(Cand(distance, label))) = candidates.pop() {
                let worst = results
                    .peek()
                    .map(|candidate| candidate.0)
                    .unwrap_or(f32::INFINITY);
                if distance > worst && results.len() >= ef {
                    break;
                }
                let mut neighbors = self.neighbors(label, 0);
                loop {
                    // Mark and prefetch a chunk first; the decisions below
                    // then run in the original order over the same labels.
                    let mut pending = [0u32; PREFETCH_BATCH];
                    let mut count = 0usize;
                    let mut exhausted = false;
                    while count < PREFETCH_BATCH {
                        let Some(neighbor) = neighbors.next() else {
                            exhausted = true;
                            break;
                        };
                        if visited.insert(neighbor) {
                            self.prefetch(neighbor);
                            pending[count] = neighbor;
                            count += 1;
                        }
                    }
                    for &neighbor in &pending[..count] {
                        let distance = self.dist_raw(query, norm, neighbor);
                        let worst = results
                            .peek()
                            .map(|candidate| candidate.0)
                            .unwrap_or(f32::INFINITY);
                        if results.len() < ef || distance < worst {
                            candidates.push(Reverse(Cand(distance, neighbor)));
                            results.push(Cand(distance, neighbor));
                            if results.len() > ef {
                                results.pop();
                            }
                        }
                    }
                    if exhausted {
                        break;
                    }
                }
            }
            let mut output: Vec<_> = results
                .into_iter()
                .map(|Cand(distance, label)| (distance, label))
                .collect();
            output.sort_by(|left, right| left.0.total_cmp(&right.0));
            output
        })
    }

    fn search(&self, query: &[f32], k: usize, ef: usize) -> Vec<(String, f32)> {
        let Some(mut entry) = self.entry else {
            return Vec::new();
        };
        let norm = query.iter().map(|value| value * value).sum::<f32>().sqrt();
        let mut distance = self.dist_raw(query, norm, entry);
        for layer in (1..=self.top_level as usize).rev() {
            (entry, distance) = self.greedy_descend(query, norm, entry, distance, layer);
        }
        let mut output = Vec::with_capacity(k);
        for (distance, label) in self.search_layer(query, norm, (distance, entry), ef.max(k)) {
            let label = label as usize;
            if self.deleted.get(label).copied().unwrap_or(true) {
                continue;
            }
            let node = self.node(label);
            if self.id_to_label.get(node.id) != Some(&label) {
                continue;
            }
            output.push((node.id.to_owned(), distance));
            if output.len() == k {
                break;
            }
        }
        output
    }
}

struct MappedNeighbors<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl Iterator for MappedNeighbors<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.bytes.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        Some(u32::from_le_bytes(bytes.try_into().expect("four bytes")))
    }
}

fn parse_mapped_node<'a>(
    mmap: &'a [u8],
    directory_offset: usize,
    node_count: usize,
    quantized: bool,
    label: usize,
) -> Result<MappedNode<'a>> {
    if label >= node_count {
        return Err(Error::Corrupt("vidx: node out of range".into()));
    }
    let start = usize::try_from(fixed_u64(mmap, directory_offset + label * 8)?)
        .map_err(|_| Error::Corrupt("vidx: node offset overflow".into()))?;
    let end = usize::try_from(fixed_u64(mmap, directory_offset + (label + 1) * 8)?)
        .map_err(|_| Error::Corrupt("vidx: node offset overflow".into()))?;
    if start >= end || start < MMAP_HEADER_FIXED || end > directory_offset {
        return Err(Error::Corrupt("vidx: invalid node bounds".into()));
    }
    let mut pos = start;
    let id_len = fixed_u16(mmap, pos)? as usize;
    pos += 2;
    let id_bytes = take_fixed(mmap, &mut pos, id_len, end)?;
    let id = std::str::from_utf8(id_bytes)
        .map_err(|_| Error::Corrupt("vidx: invalid id utf8".into()))?;
    let deleted = *take_fixed(mmap, &mut pos, 1, end)?
        .first()
        .expect("one byte")
        != 0;
    let norm = f32::from_le_bytes(
        take_fixed(mmap, &mut pos, 4, end)?
            .try_into()
            .expect("four bytes"),
    );
    let dim = fixed_u32(mmap, pos)? as usize;
    pos += 4;
    let scale = if quantized {
        let scale = f32::from_le_bytes(
            take_fixed(mmap, &mut pos, 4, end)?
                .try_into()
                .expect("four bytes"),
        );
        let vector_pos = pos;
        take_fixed(mmap, &mut pos, dim, end)?;
        (scale, vector_pos)
    } else {
        let vector_pos = pos;
        take_fixed(
            mmap,
            &mut pos,
            dim.checked_mul(4)
                .ok_or_else(|| Error::Corrupt("vidx: dimension overflow".into()))?,
            end,
        )?;
        (1.0, vector_pos)
    };
    let levels_pos = pos;
    let level_count = *take_fixed(mmap, &mut pos, 1, end)?
        .first()
        .expect("one byte");
    for _ in 0..level_count {
        let count = fixed_u32(mmap, pos)? as usize;
        pos += 4;
        let bytes = take_fixed(
            mmap,
            &mut pos,
            count
                .checked_mul(4)
                .ok_or_else(|| Error::Corrupt("vidx: link count overflow".into()))?,
            end,
        )?;
        for neighbor in bytes.as_chunks::<4>().0 {
            if u32::from_le_bytes(*neighbor) as usize >= node_count {
                return Err(Error::Corrupt("vidx: neighbor out of range".into()));
            }
        }
    }
    if pos != end {
        return Err(Error::Corrupt("vidx: trailing node bytes".into()));
    }
    Ok(MappedNode {
        id,
        deleted,
        norm,
        dim,
        vector_pos: scale.1,
        scale: scale.0,
        levels_pos,
        level_count,
    })
}

struct VectorDumpWriter {
    writer: BufWriter<File>,
    crc: crc32fast::Hasher,
    position: u64,
}

impl VectorDumpWriter {
    fn new(file: File, header_len: usize) -> Result<Self> {
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        writer.write_all(&vec![0; header_len])?;
        Ok(Self {
            writer,
            crc: crc32fast::Hasher::new(),
            position: header_len as u64,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer.write_all(bytes)?;
        self.crc.update(bytes);
        self.position = self.position.saturating_add(bytes.len() as u64);
        Ok(())
    }

    fn position(&self) -> u64 {
        self.position
    }

    fn body_crc(&mut self) -> u32 {
        std::mem::replace(&mut self.crc, crc32fast::Hasher::new()).finalize()
    }

    fn finish(mut self, header: &[u8]) -> Result<()> {
        self.writer.seek(SeekFrom::Start(0))?;
        self.writer.write_all(header)?;
        self.writer.flush()?;
        self.writer.get_ref().sync_all()?;
        Ok(())
    }
}

#[cfg(target_endian = "little")]
fn write_f32_slice(writer: &mut VectorDumpWriter, values: &[f32]) -> Result<()> {
    // SAFETY: f32 has no invalid bit patterns and the target byte order is
    // exactly the file byte order. The resulting slice does not outlive input.
    let bytes = unsafe {
        std::slice::from_raw_parts(values.as_ptr().cast::<u8>(), std::mem::size_of_val(values))
    };
    writer.write(bytes)
}

#[cfg(target_endian = "big")]
fn write_f32_slice(writer: &mut VectorDumpWriter, values: &[f32]) -> Result<()> {
    for value in values {
        writer.write(&value.to_le_bytes())?;
    }
    Ok(())
}

#[cfg(target_endian = "little")]
fn write_u32_slice(writer: &mut VectorDumpWriter, values: &[u32]) -> Result<()> {
    // SAFETY: u32 has no invalid bit patterns and the target byte order is
    // exactly the file byte order. The resulting slice does not outlive input.
    let bytes = unsafe {
        std::slice::from_raw_parts(values.as_ptr().cast::<u8>(), std::mem::size_of_val(values))
    };
    writer.write(bytes)
}

#[cfg(target_endian = "big")]
fn write_u32_slice(writer: &mut VectorDumpWriter, values: &[u32]) -> Result<()> {
    for value in values {
        writer.write(&value.to_le_bytes())?;
    }
    Ok(())
}

fn fixed_u16(bytes: &[u8], offset: usize) -> Result<u16> {
    let bytes = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| Error::Corrupt("vidx: unexpected end".into()))?;
    Ok(u16::from_le_bytes(bytes.try_into().expect("two bytes")))
}

fn fixed_u32(bytes: &[u8], offset: usize) -> Result<u32> {
    let bytes = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| Error::Corrupt("vidx: unexpected end".into()))?;
    Ok(u32::from_le_bytes(bytes.try_into().expect("four bytes")))
}

fn fixed_u64(bytes: &[u8], offset: usize) -> Result<u64> {
    let bytes = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| Error::Corrupt("vidx: unexpected end".into()))?;
    Ok(u64::from_le_bytes(bytes.try_into().expect("eight bytes")))
}

fn take_fixed<'a>(bytes: &'a [u8], pos: &mut usize, len: usize, limit: usize) -> Result<&'a [u8]> {
    let end = pos
        .checked_add(len)
        .filter(|end| *end <= limit)
        .ok_or_else(|| Error::Corrupt("vidx: unexpected end".into()))?;
    let value = &bytes[*pos..end];
    *pos = end;
    Ok(value)
}

// --- graph persistence -------------------------------------------------------
//
// File layout: 8-byte magic, u32 crc32 of the body, u64 body length, body.
// The body carries the index identity (table, column, metric, m,
// ef_construction) for validation, the commit version the dump reflects,
// and the full graph. Any validation failure means "rebuild from canonical
// data" — never an error surfaced to the user.

const VIDX_MAGIC: &[u8; 8] = b"ESQLVIDX";
const VIDX_FORMAT_V3: u32 = 3;
const VIDX_FORMAT_MMAP: u32 = 4;
const MAX_LEVELS: usize = 64;

fn read_str16(buf: &[u8], pos: &mut usize) -> Result<String> {
    let len = read_u16(buf, pos)? as usize;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| Error::Corrupt("vidx: length overflow".into()))?;
    let slice = buf
        .get(*pos..end)
        .ok_or_else(|| Error::Corrupt("vidx: unexpected end".into()))?;
    *pos = end;
    std::str::from_utf8(slice)
        .map(|s| s.to_owned())
        .map_err(|_| Error::Corrupt("vidx: invalid utf8".into()))
}

fn metric_code(m: VectorMetric) -> u8 {
    match m {
        VectorMetric::Cosine => 0,
        VectorMetric::Dot => 1,
        VectorMetric::L2 => 2,
    }
}

impl VecIdx {
    /// Deserialize and validate a dump. Returns the index and the commit
    /// version it reflects. Every failure mode is `Corrupt`, which callers
    /// treat as "rebuild from canonical data".
    pub fn load_bytes(
        bytes: &[u8],
        table: &str,
        column: &str,
        def: &VectorIndexDef,
    ) -> Result<(VecIdx, u64)> {
        if bytes.len() < 20 || &bytes[..8] != VIDX_MAGIC {
            return Err(Error::Corrupt("vidx: bad magic".into()));
        }
        let stored_crc = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let body_len = u64::from_le_bytes(bytes[12..20].try_into().unwrap()) as usize;
        let body = bytes
            .get(20..20 + body_len)
            .ok_or_else(|| Error::Corrupt("vidx: truncated body".into()))?;
        if crc32fast::hash(body) != stored_crc {
            return Err(Error::Corrupt("vidx: crc mismatch".into()));
        }
        let mut pos = 0usize;
        if read_u32(body, &mut pos)? != VIDX_FORMAT_V3 {
            return Err(Error::Corrupt("vidx: unsupported format".into()));
        }
        if read_str16(body, &mut pos)? != table || read_str16(body, &mut pos)? != column {
            return Err(Error::Corrupt("vidx: identity mismatch".into()));
        }
        let same_def = read_u8(body, &mut pos)? == metric_code(def.metric)
            && read_u32(body, &mut pos)? as usize == def.m
            && read_u32(body, &mut pos)? as usize == def.ef_construction
            && read_u8(body, &mut pos)? == def.quantized as u8;
        if !same_def {
            return Err(Error::Corrupt("vidx: index definition changed".into()));
        }
        let dump_version = read_u64(body, &mut pos)?;
        let top_level = read_u8(body, &mut pos)?;
        if top_level as usize >= MAX_LEVELS {
            return Err(Error::Corrupt("vidx: implausible top level".into()));
        }
        let entry_raw = read_u32(body, &mut pos)?;
        let rng = read_u64(body, &mut pos)?;
        let n = read_u32(body, &mut pos)? as usize;
        if n as u64 > body.len() as u64 {
            return Err(Error::Corrupt("vidx: implausible node count".into()));
        }

        let mut labels: Vec<Arc<str>> = Vec::with_capacity(n);
        let mut deleted: Vec<bool> = Vec::with_capacity(n);
        let mut store = if def.quantized {
            VecStore::I8 {
                dim: 0,
                values: Vec::new(),
                scales: Vec::with_capacity(n),
            }
        } else {
            VecStore::F32 {
                dim: 0,
                values: Vec::new(),
            }
        };
        let mut norms = Vec::with_capacity(n);
        let mut links: Vec<Vec<Vec<u32>>> = Vec::with_capacity(n);
        for _ in 0..n {
            labels.push(Arc::from(read_str16(body, &mut pos)?));
            deleted.push(read_u8(body, &mut pos)? != 0);
            let dim = read_u32(body, &mut pos)? as usize;
            match &mut store {
                VecStore::F32 {
                    dim: stored_dim,
                    values,
                } => {
                    if dim.checked_mul(4).is_none_or(|b| pos + b > body.len()) {
                        return Err(Error::Corrupt("vidx: truncated vector".into()));
                    }
                    if *stored_dim == 0 {
                        *stored_dim = dim;
                        values.reserve(n.saturating_mul(dim));
                    } else if *stored_dim != dim {
                        return Err(Error::Corrupt("vidx: inconsistent dimensions".into()));
                    }
                    let start = values.len();
                    for _ in 0..dim {
                        values.push(f32::from_le_bytes(body[pos..pos + 4].try_into().unwrap()));
                        pos += 4;
                    }
                    norms.push(values[start..].iter().map(|x| x * x).sum::<f32>().sqrt());
                }
                VecStore::I8 {
                    dim: stored_dim,
                    values,
                    scales,
                } => {
                    if dim.checked_add(4).is_none_or(|b| pos + b > body.len()) {
                        return Err(Error::Corrupt("vidx: truncated vector".into()));
                    }
                    if *stored_dim == 0 {
                        *stored_dim = dim;
                        values.reserve(n.saturating_mul(dim));
                    } else if *stored_dim != dim {
                        return Err(Error::Corrupt("vidx: inconsistent dimensions".into()));
                    }
                    let scale = f32::from_le_bytes(body[pos..pos + 4].try_into().unwrap());
                    pos += 4;
                    let start = values.len();
                    values.extend(body[pos..pos + dim].iter().map(|&b| b as i8));
                    pos += dim;
                    let sumsq: i64 = values[start..].iter().map(|&b| b as i64 * b as i64).sum();
                    norms.push(scale * (sumsq as f32).sqrt());
                    scales.push(scale);
                }
            }
            let level_count = read_u8(body, &mut pos)? as usize;
            if level_count == 0 || level_count > MAX_LEVELS {
                return Err(Error::Corrupt("vidx: bad level count".into()));
            }
            let mut node_links = Vec::with_capacity(level_count);
            for _ in 0..level_count {
                let cnt = read_u32(body, &mut pos)? as usize;
                if cnt.checked_mul(4).is_none_or(|b| pos + b > body.len()) {
                    return Err(Error::Corrupt("vidx: truncated links".into()));
                }
                let mut level = Vec::with_capacity(cnt);
                for _ in 0..cnt {
                    let neighbor = read_u32(body, &mut pos)?;
                    if neighbor as usize >= n {
                        return Err(Error::Corrupt("vidx: neighbor out of range".into()));
                    }
                    level.push(neighbor);
                }
                node_links.push(level);
            }
            links.push(node_links);
        }

        // Structural invariants that keep search panic-free: the entry point
        // must reach top_level, and any node listed at layer L must have L.
        let entry = if entry_raw == u32::MAX {
            None
        } else {
            let e = entry_raw as usize;
            if e >= n || links[e].len() <= top_level as usize {
                return Err(Error::Corrupt("vidx: invalid entry point".into()));
            }
            Some(entry_raw)
        };
        for node_links in &links {
            for (layer, level) in node_links.iter().enumerate() {
                for &nb in level {
                    if links[nb as usize].len() <= layer {
                        return Err(Error::Corrupt("vidx: neighbor below its layer".into()));
                    }
                }
            }
        }

        let mut id_to_label = HashMap::with_capacity(n);
        for (i, id) in labels.iter().enumerate() {
            if !deleted[i] {
                id_to_label.insert(id.clone(), i);
            }
        }

        let m = def.m.clamp(2, 256);
        let link_lists = links.iter().map(Vec::len).sum::<usize>();
        let link_entries = links
            .iter()
            .flat_map(|levels| levels.iter())
            .map(Vec::len)
            .sum::<usize>();
        let label_bytes = labels.iter().map(|id| id.len() + 40).sum::<usize>();
        let backend = HnswIndex {
            metric: def.metric,
            m,
            m0: m * 2,
            ef_construction: def.ef_construction.max(m),
            ml: 1.0 / (m as f64).ln(),
            store,
            norms,
            in_degree: layer0_in_degree(&links),
            links,
            entry,
            top_level,
            rng,
            link_entries,
            link_lists,
        };

        Ok((
            VecIdx {
                mapped: Vec::new(),
                backend,
                labels,
                id_to_label,
                deleted,
                frozen: None,
                frozen_generation: None,
                frozen_removed: HashSet::new(),
                label_bytes,
                frozen_removed_bytes: 0,
                durable_generation: None,
            },
            dump_version,
        ))
    }
}

#[cfg(test)]
mod duplicate_reachability_tests {
    use super::*;

    fn rand_vec(seed: &mut u64, dim: usize) -> Vec<f32> {
        (0..dim)
            .map(|_| {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 7;
                *seed ^= *seed << 17;
                (*seed % 1000) as f32 / 1000.0
            })
            .collect()
    }

    /// Labels of the copies of one vector repeated `copies` times, inserted
    /// among `total` random vectors in the given arrangement.
    fn build(
        metric: VectorMetric,
        total: usize,
        copies: usize,
        arrangement: &str,
    ) -> (HnswIndex, Vec<u32>, Vec<f32>) {
        let mut index = HnswIndex::new(metric, default_m(), default_ef_construction(), false);
        let mut seed = 0x2545_F491_4F6C_DD1D_u64;
        let far = vec![9.0f32; 16];
        let mut labels = Vec::new();
        let start = match arrangement {
            "first" => 0,
            "middle" => total / 2,
            _ => total - copies,
        };
        for i in 0..total {
            let copy = if arrangement == "interleaved" {
                i % (total / copies) == 0 && labels.len() < copies
            } else {
                (start..start + copies).contains(&i)
            };
            if copy {
                labels.push(index.insert(&far));
            } else {
                index.insert(&rand_vec(&mut seed, 16));
            }
        }
        (index, labels, far)
    }

    /// A vector stored many times must stay reachable in every copy: each
    /// copy is an exact answer for a query at that vector. A background
    /// merge rebuilds a graph from its runs in order, so the copies of an
    /// updated vector usually arrive together.
    #[test]
    fn every_copy_of_a_repeated_vector_stays_reachable() {
        let mut failures = Vec::new();
        for metric in [VectorMetric::Cosine, VectorMetric::L2] {
            for arrangement in ["first", "middle", "last", "interleaved"] {
                let (index, copies, far) = build(metric, 6_000, 50, arrangement);
                let found: HashSet<u32> = index
                    .search(&far, copies.len(), copies.len())
                    .into_iter()
                    .map(|(label, _)| label)
                    .collect();
                let unreachable = copies.iter().filter(|label| !found.contains(label)).count();
                if unreachable > 0 {
                    failures.push(format!("{metric:?}/{arrangement}: {unreachable}/50"));
                }
            }
        }
        assert!(failures.is_empty(), "unreachable copies: {failures:?}");
    }
}
