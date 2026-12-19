//! Full-text query syntax and highlighting.
//!
//! The syntax is the one PostgreSQL's `websearch_to_tsquery` and SQLite FTS5
//! users already know:
//!
//! - `"elecciones en el Perú"`: a phrase, its words consecutive and in order
//!   (stop words inside it keep their place: the phrase above matches
//!   `Elecciones en el Perú` but not `elecciones del Perú y Bolivia`);
//! - `-lima`, `-"paro de transportistas"`: exclusion;
//! - `congreso OR parlamento`: either one (`OR` in capitals; a lowercase `or`
//!   is a word);
//! - anything else is a word.
//!
//! How the remaining clauses combine depends on `match_all`. With it, every
//! clause (or `OR` group) must match, which is `websearch_to_tsquery`. Without
//! it (the default) any clause may match and BM25 ranks documents that match
//! more of them higher, which is how plain queries always behaved. A query
//! with no operator and no `match_all` takes the historical path unchanged.

use crate::analysis::TextAnalyzer;
use crate::error::{Error, Result};

/// Most distinct terms a query may use (matches are tracked in a 64-bit set).
pub(crate) const MAX_QUERY_TERMS: usize = 64;

/// One clause: a single term or a phrase of terms at relative positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Clause {
    Term(usize),
    /// (offset from the phrase's first word, term index), first offset 0.
    Phrase(Vec<(u32, usize)>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QueryTerm {
    pub(crate) text: String,
    /// Contributes to the score (appears in a non-excluded clause).
    pub(crate) positive: bool,
    /// Part of some phrase, so its positions matter.
    pub(crate) in_phrase: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedQuery {
    /// Distinct terms, sorted, indexed by the clauses.
    pub(crate) terms: Vec<QueryTerm>,
    /// Each group is an `OR` of clauses.
    pub(crate) groups: Vec<Vec<Clause>>,
    pub(crate) excluded: Vec<Clause>,
    pub(crate) match_all: bool,
    /// No operator and no `match_all`: the historical bag-of-words path.
    pub(crate) plain: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Lexeme {
    Or,
    Item {
        negated: bool,
        quoted: bool,
        text: String,
    },
}

fn lex(query: &str) -> Vec<Lexeme> {
    let chars: Vec<char> = query.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let mut negated = false;
        if chars[i] == '-' {
            // A lone `-` (or one before a space) is not an operator.
            if i + 1 < chars.len() && !chars[i + 1].is_whitespace() && chars[i + 1] != '-' {
                negated = true;
            }
            i += 1;
            if !negated {
                continue;
            }
        }
        if chars[i] == '"' {
            i += 1;
            let start = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            i += 1; // the closing quote, if any
            out.push(Lexeme::Item {
                negated,
                quoted: true,
                text,
            });
            continue;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '"' {
            i += 1;
        }
        let text: String = chars[start..i].iter().collect();
        if !negated && text == "OR" {
            out.push(Lexeme::Or);
        } else {
            out.push(Lexeme::Item {
                negated,
                quoted: false,
                text,
            });
        }
    }
    out
}

struct Builder {
    terms: Vec<QueryTerm>,
}

impl Builder {
    fn intern(&mut self, text: String, positive: bool, in_phrase: bool) -> usize {
        if let Some(i) = self.terms.iter().position(|t| t.text == text) {
            self.terms[i].positive |= positive;
            self.terms[i].in_phrase |= in_phrase;
            return i;
        }
        self.terms.push(QueryTerm {
            text,
            positive,
            in_phrase,
        });
        self.terms.len() - 1
    }

    /// A word or quoted text as a clause: one term, a phrase when it
    /// analyzes to several (`"en el Perú"`, `covid-19`), nothing when every
    /// word is dropped (stop words).
    fn clause(&mut self, analyzer: TextAnalyzer, text: &str, positive: bool) -> Option<Clause> {
        let terms = analyzer.positioned_terms(text);
        match terms.len() {
            0 => None,
            1 => {
                let term = terms.into_iter().next().expect("one term").0;
                Some(Clause::Term(self.intern(term, positive, false)))
            }
            _ => {
                let first = terms[0].1;
                Some(Clause::Phrase(
                    terms
                        .into_iter()
                        .map(|(term, position)| {
                            (position - first, self.intern(term, positive, true))
                        })
                        .collect(),
                ))
            }
        }
    }
}

impl ParsedQuery {
    pub(crate) fn parse(
        query: &str,
        analyzer: TextAnalyzer,
        match_all: bool,
    ) -> Result<ParsedQuery> {
        let lexemes = lex(query);
        let plain = !match_all
            && lexemes.iter().all(|l| {
                matches!(
                    l,
                    Lexeme::Item {
                        negated: false,
                        quoted: false,
                        ..
                    }
                )
            });
        let mut builder = Builder { terms: Vec::new() };
        let mut groups: Vec<Vec<Clause>> = Vec::new();
        let mut excluded = Vec::new();
        let mut join_next = false;
        for lexeme in lexemes {
            match lexeme {
                Lexeme::Or => join_next = !groups.is_empty(),
                Lexeme::Item {
                    negated: true,
                    text,
                    ..
                } => {
                    if let Some(clause) = builder.clause(analyzer, &text, false) {
                        excluded.push(clause);
                    }
                    join_next = false;
                }
                Lexeme::Item {
                    negated: false,
                    text,
                    ..
                } => {
                    let Some(clause) = builder.clause(analyzer, &text, true) else {
                        continue;
                    };
                    match groups.last_mut() {
                        Some(group) if join_next => group.push(clause),
                        _ => groups.push(vec![clause]),
                    }
                    join_next = false;
                }
            }
        }
        if builder.terms.len() > MAX_QUERY_TERMS {
            return Err(Error::InvalidArgument(format!(
                "text query uses {} distinct terms; at most {MAX_QUERY_TERMS} are supported",
                builder.terms.len()
            )));
        }
        // Sort terms (the scoring order of the historical path) and remap.
        let mut order: Vec<usize> = (0..builder.terms.len()).collect();
        order.sort_by(|&a, &b| builder.terms[a].text.cmp(&builder.terms[b].text));
        let mut remap = vec![0; order.len()];
        for (new, &old) in order.iter().enumerate() {
            remap[old] = new;
        }
        let remap_clause = |clause: &mut Clause| match clause {
            Clause::Term(t) => *t = remap[*t],
            Clause::Phrase(parts) => parts.iter_mut().for_each(|(_, t)| *t = remap[*t]),
        };
        groups.iter_mut().flatten().for_each(remap_clause);
        excluded.iter_mut().for_each(remap_clause);
        let terms = order
            .into_iter()
            .map(|i| builder.terms[i].clone())
            .collect();
        Ok(ParsedQuery {
            terms,
            groups,
            excluded,
            match_all,
            plain,
        })
    }

    /// Whether some clause can match at all.
    pub(crate) fn has_positive(&self) -> bool {
        !self.groups.is_empty()
    }

    fn clause_maybe(clause: &Clause, mask: u64) -> bool {
        match clause {
            Clause::Term(t) => mask & (1 << t) != 0,
            Clause::Phrase(parts) => parts.iter().all(|(_, t)| mask & (1 << t) != 0),
        }
    }

    /// Cheap check from term presence alone: false means the document
    /// cannot match; true means it does unless a phrase (positive or
    /// excluded) turns out not to be consecutive.
    pub(crate) fn may_match(&self, mask: u64) -> bool {
        if self
            .excluded
            .iter()
            .any(|c| matches!(c, Clause::Term(t) if mask & (1 << t) != 0))
        {
            return false;
        }
        let group_ok = |g: &Vec<Clause>| g.iter().any(|c| Self::clause_maybe(c, mask));
        if self.match_all {
            self.groups.iter().all(group_ok)
        } else {
            self.groups.iter().any(group_ok)
        }
    }

    /// Whether deciding the match needs positions: some phrase has all of
    /// its terms in the document.
    pub(crate) fn needs_positions(&self, mask: u64) -> bool {
        self.groups
            .iter()
            .flatten()
            .chain(&self.excluded)
            .any(|c| matches!(c, Clause::Phrase(_)) && Self::clause_maybe(c, mask))
    }

    fn clause_exact<'p>(
        clause: &Clause,
        mask: u64,
        positions: &dyn Fn(usize) -> &'p [u32],
    ) -> bool {
        match clause {
            Clause::Term(t) => mask & (1 << t) != 0,
            Clause::Phrase(parts) => {
                if !Self::clause_maybe(clause, mask) {
                    return false;
                }
                let (_, first) = parts[0];
                positions(first).iter().any(|&start| {
                    parts[1..].iter().all(|&(offset, t)| {
                        start
                            .checked_add(offset)
                            .is_some_and(|want| positions(t).binary_search(&want).is_ok())
                    })
                })
            }
        }
    }

    /// The exact decision, with each term's sorted positions in the document.
    pub(crate) fn matches<'p>(&self, mask: u64, positions: &dyn Fn(usize) -> &'p [u32]) -> bool {
        if self
            .excluded
            .iter()
            .any(|c| Self::clause_exact(c, mask, positions))
        {
            return false;
        }
        let group_ok = |g: &Vec<Clause>| g.iter().any(|c| Self::clause_exact(c, mask, positions));
        if self.match_all {
            self.groups.iter().all(group_ok)
        } else {
            self.groups.iter().any(group_ok)
        }
    }

    /// Terms worth highlighting: those of non-excluded clauses.
    pub(crate) fn highlight_terms(&self) -> Vec<&str> {
        self.terms
            .iter()
            .filter(|t| t.positive)
            .map(|t| t.text.as_str())
            .collect()
    }
}

/// How a highlighted fragment is produced (see [`crate::Db::search_text_with`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightOptions {
    /// Inserted before each matching word. Default `<b>`.
    pub start: String,
    /// Inserted after each matching word. Default `</b>`.
    pub stop: String,
    /// Longest fragment, in words. Default 35 (as PostgreSQL's `ts_headline`).
    pub max_words: usize,
    /// Marks text cut at either end of the fragment. Default `…`.
    pub ellipsis: String,
}

impl Default for HighlightOptions {
    fn default() -> Self {
        HighlightOptions {
            start: "<b>".into(),
            stop: "</b>".into(),
            max_words: 35,
            ellipsis: "…".into(),
        }
    }
}

/// A fragment of `text` of at most `max_words` words, chosen to contain the
/// most distinct query terms (then the most matches, then the earliest), with
/// every matching word wrapped in the start/stop markers. The text is not
/// escaped: callers rendering HTML escape it themselves, or pick markers
/// their renderer understands.
pub(crate) fn highlight(
    analyzer: TextAnalyzer,
    text: &str,
    terms: &[&str],
    options: &HighlightOptions,
) -> String {
    // Every word with whether it matches (by term index).
    let mut words: Vec<(std::ops::Range<usize>, Option<usize>)> = Vec::new();
    analyzer.for_each_word(text, |term, range| {
        let hit = term.and_then(|term| terms.iter().position(|t| *t == term));
        words.push((range, hit));
    });
    if words.is_empty() {
        return String::new();
    }
    let window = options.max_words.max(1).min(words.len());
    // Sliding window over word indexes: (distinct terms, matches).
    let mut counts = vec![0usize; terms.len()];
    let mut distinct = 0usize;
    let mut matches = 0usize;
    let add = |i: usize,
               delta: isize,
               counts: &mut Vec<usize>,
               distinct: &mut usize,
               matches: &mut usize| {
        if let Some(t) = words[i].1 {
            if delta > 0 {
                if counts[t] == 0 {
                    *distinct += 1;
                }
                counts[t] += 1;
                *matches += 1;
            } else {
                counts[t] -= 1;
                if counts[t] == 0 {
                    *distinct -= 1;
                }
                *matches -= 1;
            }
        }
    };
    for i in 0..window {
        add(i, 1, &mut counts, &mut distinct, &mut matches);
    }
    let mut best = (distinct, matches, 0usize);
    for start in 1..=(words.len() - window) {
        add(start - 1, -1, &mut counts, &mut distinct, &mut matches);
        add(
            start + window - 1,
            1,
            &mut counts,
            &mut distinct,
            &mut matches,
        );
        if (distinct, matches) > (best.0, best.1) {
            best = (distinct, matches, start);
        }
    }
    // Centre the fragment on its matches instead of starting at the first.
    let mut first = best.2;
    let hits: Vec<usize> = (first..first + window)
        .filter(|&i| words[i].1.is_some())
        .collect();
    if let (Some(&lo), Some(&hi)) = (hits.first(), hits.last()) {
        let centred = (lo + hi).div_ceil(2).saturating_sub(window / 2);
        let lowest = (hi + 1).saturating_sub(window);
        let highest = lo.min(words.len() - window);
        first = centred.clamp(lowest, highest.max(lowest));
    }
    let last = first + window - 1;
    let mut out = String::new();
    if first > 0 {
        out.push_str(&options.ellipsis);
    }
    let mut cursor = words[first].0.start;
    for (range, hit) in &words[first..=last] {
        out.push_str(&text[cursor..range.start]);
        if hit.is_some() {
            out.push_str(&options.start);
            out.push_str(&text[range.clone()]);
            out.push_str(&options.stop);
        } else {
            out.push_str(&text[range.clone()]);
        }
        cursor = range.end;
    }
    if last + 1 < words.len() {
        out.push_str(&options.ellipsis);
    } else {
        // Keep closing punctuation after the last word.
        out.push_str(text[cursor..].trim_end());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(q: &str, all: bool) -> ParsedQuery {
        ParsedQuery::parse(q, TextAnalyzer::Spanish, all).unwrap()
    }

    fn term_names(q: &ParsedQuery) -> Vec<&str> {
        q.terms.iter().map(|t| t.text.as_str()).collect()
    }

    #[test]
    fn plain_queries_keep_the_historical_path() {
        assert!(parse("eleccion peru", false).plain);
        assert!(!parse("eleccion peru", true).plain);
        assert!(!parse("\"eleccion peru\"", false).plain);
        assert!(!parse("eleccion -peru", false).plain);
        assert!(!parse("eleccion OR peru", false).plain);
        assert!(parse("eleccion or peru", false).plain);
    }

    #[test]
    fn phrases_keep_stop_word_gaps() {
        let q = parse("\"Elecciones en el Perú\"", true);
        assert_eq!(term_names(&q), vec!["eleccion", "peru"]);
        assert_eq!(q.groups, vec![vec![Clause::Phrase(vec![(0, 0), (3, 1)])]]);
        assert!(q.terms.iter().all(|t| t.in_phrase && t.positive));
    }

    #[test]
    fn or_groups_and_exclusions() {
        let q = parse("congreso OR parlamento -lima \"paro\"", true);
        assert_eq!(term_names(&q), vec!["congres", "lim", "par", "parlament"]);
        assert_eq!(q.groups.len(), 2);
        assert_eq!(q.groups[0].len(), 2);
        assert_eq!(q.excluded.len(), 1);
        let lima = q.terms.iter().position(|t| t.text == "lim").unwrap();
        assert!(!q.terms[lima].positive);
    }

    #[test]
    fn stop_words_alone_vanish() {
        let q = parse("el OR la", true);
        assert!(!q.has_positive());
        let q = parse("peru OR el", true);
        assert_eq!(q.groups.len(), 1);
    }

    #[test]
    fn dangling_operators_are_ignored() {
        let q = parse("OR peru - OR", true);
        assert_eq!(term_names(&q), vec!["peru"]);
        assert_eq!(q.groups.len(), 1);
        let q = parse("\"sin cerrar", true);
        assert_eq!(term_names(&q), vec!["cerr"]);
    }

    #[test]
    fn evaluation_with_and_without_match_all() {
        // terms sorted: congres(0), lim(1), peru(2)
        let all = parse("peru congreso -lima", true);
        let any = parse("peru congreso -lima", false);
        let none: &dyn Fn(usize) -> &'static [u32] = &|_| &[];
        let bit = |name: &str, q: &ParsedQuery| {
            1u64 << q.terms.iter().position(|t| t.text == name).unwrap()
        };
        let peru = bit("peru", &all);
        let congreso = bit("congres", &all);
        let lima = bit("lim", &all);
        assert!(all.matches(peru | congreso, none));
        assert!(!all.matches(peru, none));
        assert!(!all.matches(peru | congreso | lima, none));
        assert!(any.matches(peru, none));
        assert!(!any.matches(peru | lima, none));
        assert!(!any.matches(0, none));
    }

    #[test]
    fn phrase_needs_consecutive_positions() {
        let q = parse("\"elecciones en el peru\"", true);
        let mask = 0b11;
        assert!(q.may_match(mask));
        assert!(q.needs_positions(mask));
        let adjacent = [vec![4u32], vec![7u32]];
        assert!(q.matches(mask, &|t| &adjacent[t]));
        let apart = [vec![4u32], vec![9u32]];
        assert!(!q.matches(mask, &|t| &apart[t]));
    }

    #[test]
    fn too_many_terms_is_an_error() {
        let query: String = (0..70).map(|i| format!("palabra{i} ")).collect();
        assert!(ParsedQuery::parse(&query, TextAnalyzer::Simple, false).is_err());
    }

    #[test]
    fn highlight_picks_the_densest_window() {
        let text = "Hoy hablamos de fútbol. Mañana, las elecciones en el Perú serán noticia; \
                    y después volvemos con el fútbol y más.";
        let opts = HighlightOptions {
            max_words: 8,
            ..HighlightOptions::default()
        };
        let snippet = highlight(TextAnalyzer::Spanish, text, &["eleccion", "peru"], &opts);
        assert_eq!(
            snippet,
            "…Mañana, las <b>elecciones</b> en el <b>Perú</b> serán noticia…"
        );
    }

    #[test]
    fn highlight_whole_short_text_keeps_punctuation() {
        let opts = HighlightOptions::default();
        let snippet = highlight(
            TextAnalyzer::Spanish,
            "¡Elecciones en el Perú!",
            &["peru"],
            &opts,
        );
        assert_eq!(snippet, "Elecciones en el <b>Perú</b>!");
    }
}
