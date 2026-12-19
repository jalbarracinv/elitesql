//! Text analysis for full-text indexes: how a column value and a query are
//! turned into the terms the inverted index stores.
//!
//! Two analyzers exist, chosen per index when it is created and recorded in
//! the catalog and in every run file of the index:
//!
//! - [`TextAnalyzer::Simple`], the default and the only behaviour before
//!   analyzers existed: split on anything that is not alphanumeric, keep
//!   pieces of 2..=64 bytes, lowercase them. Nothing else, so an index built
//!   by an earlier release reads back unchanged.
//! - [`TextAnalyzer::Spanish`] (`language="es"`): the same split, then accents
//!   folded with the collation's own table (`ñ` stays a letter of its own, as
//!   it does in `ORDER BY`), Spanish stop words dropped and the remaining
//!   words reduced to their Snowball stem, so `Elecciones en el Perú` and
//!   `eleccion peru` meet on the terms `eleccion` and `peru`.
//!
//! ## Why the stemmer runs on folded text
//!
//! The Snowball Spanish algorithm is written for accented input: its suffix
//! tables contain `ación`, `logía`, `ía`, `ió`… A query typed without accents
//! (`organizacion`, the usual case on a phone keyboard) would then keep its
//! `-acion` while the accented document word lost its `-ación`, and the two
//! would never meet. Folding first makes the stem independent of whether the
//! writer used accents. The suffix tables below are therefore the Snowball
//! ones with accents removed, minus the few accented verb endings whose
//! unaccented spelling is a common noun or adjective ending (`-ía`, `-ías`,
//! `-ió`, `-era`, `-ería`, `-aría`, `-ís`…): folded, those would have split
//! `precio`/`precios`, `primera`/`primero` or `propia`/`propio` into
//! different stems. Every other rule (regions RV/R1/R2, the five steps, the
//! `gu` handling) is the published algorithm.
//!
//! The stop word list is Snowball's Spanish list (the one PostgreSQL's
//! `spanish` configuration uses), folded, without `estado`/`estados`/
//! `estada`/`estadas`: in news text "el Estado" and "estado de emergencia"
//! are content, not grammar.

use serde::{Deserialize, Serialize};

use crate::collate::search_fold;
use crate::error::{Error, Result};

/// How a full-text index turns text into terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextAnalyzer {
    /// Split on non-alphanumerics, keep 2..=64-byte pieces, lowercase.
    #[default]
    Simple,
    /// Simple split, accents folded (keeping `ñ`), Spanish stop words
    /// removed, Snowball Spanish stemming.
    Spanish,
}

impl TextAnalyzer {
    /// Parses a `language` argument: `None`, `""`, `"simple"` or `"default"`
    /// select the default analyzer; `"es"`, `"spa"` or `"spanish"` the
    /// Spanish one.
    pub fn from_language(language: Option<&str>) -> Result<TextAnalyzer> {
        match language.map(|l| l.trim().to_ascii_lowercase()) {
            None => Ok(TextAnalyzer::Simple),
            Some(l) if l.is_empty() || l == "simple" || l == "default" => Ok(TextAnalyzer::Simple),
            Some(l) if l == "es" || l == "spa" || l == "spanish" || l == "español" => {
                Ok(TextAnalyzer::Spanish)
            }
            Some(other) => Err(Error::InvalidArgument(format!(
                "unsupported text index language '{other}' (supported: 'es', or none for the default analyzer)"
            ))),
        }
    }

    /// The `language` value that selects this analyzer, `None` for the
    /// default.
    pub fn language(&self) -> Option<&'static str> {
        match self {
            TextAnalyzer::Simple => None,
            TextAnalyzer::Spanish => Some("es"),
        }
    }

    pub(crate) fn is_simple(&self) -> bool {
        *self == TextAnalyzer::Simple
    }

    /// Calls `f(term, position, byte_range)` for every indexed term of
    /// `text`, in order. `position` counts every word of the text, dropped
    /// ones (stop words, too short or too long) included, so a phrase keeps
    /// its gaps: `elecciones en el Perú` puts `peru` three positions after
    /// `eleccion`. `byte_range` locates the original word in `text`.
    pub(crate) fn for_each_token(
        &self,
        text: &str,
        mut f: impl FnMut(&str, u32, std::ops::Range<usize>),
    ) {
        let mut position = 0u32;
        self.for_each_word(text, |term, range| {
            if let Some(term) = term {
                f(term, position, range);
            }
            position = position.saturating_add(1);
        });
    }

    /// Calls `f(term, byte_range)` for every word of `text`, with `None` as
    /// the term of a word the index does not keep.
    pub(crate) fn for_each_word(
        &self,
        text: &str,
        mut f: impl FnMut(Option<&str>, std::ops::Range<usize>),
    ) {
        let mut term = String::new();
        let mut start: Option<usize> = None;
        let spanish = *self == TextAnalyzer::Spanish;
        let is_word = |c: char| c.is_alphanumeric() || (spanish && is_combining_mark(c));
        let mut emit = |begin: usize, end: usize, term: &mut String| {
            let word = &text[begin..end];
            term.clear();
            let keep = match self {
                TextAnalyzer::Simple => {
                    if word.len() >= 2 && word.len() <= 64 {
                        term.extend(word.chars().flat_map(char::to_lowercase));
                        true
                    } else {
                        false
                    }
                }
                TextAnalyzer::Spanish => spanish_term(word, term),
            };
            f(keep.then_some(term.as_str()), begin..end);
        };
        for (i, c) in text.char_indices() {
            if is_word(c) {
                if start.is_none() {
                    start = Some(i);
                }
            } else if let Some(begin) = start.take() {
                emit(begin, i, &mut term);
            }
        }
        if let Some(begin) = start {
            emit(begin, text.len(), &mut term);
        }
    }

    /// The terms of `text`, in order (stop words and out-of-range pieces
    /// dropped). For [`TextAnalyzer::Simple`] this is exactly what the index
    /// always stored.
    pub(crate) fn terms(&self, text: &str) -> Vec<String> {
        match self {
            TextAnalyzer::Simple => simple_tokenize(text),
            TextAnalyzer::Spanish => {
                let mut out = Vec::new();
                self.for_each_token(text, |term, _, _| out.push(term.to_owned()));
                out
            }
        }
    }

    /// Terms with their positions.
    pub(crate) fn positioned_terms(&self, text: &str) -> Vec<(String, u32)> {
        let mut out = Vec::new();
        self.for_each_token(text, |term, pos, _| out.push((term.to_owned(), pos)));
        out
    }
}

/// The historical tokenizer, kept byte for byte: indexes built by earlier
/// releases were written with it.
pub(crate) fn simple_tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 2 && t.len() <= 64)
        .map(|t| t.to_lowercase())
        .collect()
}

fn is_combining_mark(c: char) -> bool {
    ('\u{300}'..='\u{36f}').contains(&c)
}

/// Folds, filters and stems one word into `out`. Returns whether the word
/// is indexed at all.
fn spanish_term(word: &str, out: &mut String) -> bool {
    let mut folded: Vec<char> = Vec::with_capacity(word.len());
    for c in word.chars() {
        if is_combining_mark(c) {
            continue;
        }
        folded.push(search_fold(c));
    }
    let bytes: usize = folded.iter().map(|c| c.len_utf8()).sum();
    if !(2..=64).contains(&bytes) {
        return false;
    }
    out.extend(folded.iter());
    if is_spanish_stop_word(out) {
        out.clear();
        return false;
    }
    spanish_stem(&mut folded);
    out.clear();
    out.extend(folded.iter());
    true
}

// --- Stop words -------------------------------------------------------------

/// Snowball's Spanish stop words, folded and sorted (binary searched).
/// `estado`, `estados`, `estada` and `estadas` are left out on purpose; see
/// the module documentation.
const SPANISH_STOP_WORDS: &[&str] = &[
    "a",
    "al",
    "algo",
    "algunas",
    "algunos",
    "ante",
    "antes",
    "como",
    "con",
    "contra",
    "cual",
    "cuando",
    "de",
    "del",
    "desde",
    "donde",
    "durante",
    "e",
    "el",
    "ella",
    "ellas",
    "ellos",
    "en",
    "entre",
    "era",
    "erais",
    "eramos",
    "eran",
    "eras",
    "eres",
    "es",
    "esa",
    "esas",
    "ese",
    "eso",
    "esos",
    "esta",
    "estaba",
    "estabais",
    "estabamos",
    "estaban",
    "estabas",
    "estad",
    "estais",
    "estamos",
    "estan",
    "estando",
    "estar",
    "estara",
    "estaran",
    "estaras",
    "estare",
    "estareis",
    "estaremos",
    "estaria",
    "estariais",
    "estariamos",
    "estarian",
    "estarias",
    "estas",
    "este",
    "esteis",
    "estemos",
    "esten",
    "estes",
    "esto",
    "estos",
    "estoy",
    "estuve",
    "estuviera",
    "estuvierais",
    "estuvieramos",
    "estuvieran",
    "estuvieras",
    "estuvieron",
    "estuviese",
    "estuvieseis",
    "estuviesemos",
    "estuviesen",
    "estuvieses",
    "estuvimos",
    "estuviste",
    "estuvisteis",
    "estuvo",
    "fue",
    "fuera",
    "fuerais",
    "fueramos",
    "fueran",
    "fueras",
    "fueron",
    "fuese",
    "fueseis",
    "fuesemos",
    "fuesen",
    "fueses",
    "fui",
    "fuimos",
    "fuiste",
    "fuisteis",
    "ha",
    "habeis",
    "habia",
    "habiais",
    "habiamos",
    "habian",
    "habias",
    "habida",
    "habidas",
    "habido",
    "habidos",
    "habiendo",
    "habra",
    "habran",
    "habras",
    "habre",
    "habreis",
    "habremos",
    "habria",
    "habriais",
    "habriamos",
    "habrian",
    "habrias",
    "han",
    "has",
    "hasta",
    "hay",
    "haya",
    "hayais",
    "hayamos",
    "hayan",
    "hayas",
    "he",
    "hemos",
    "hube",
    "hubiera",
    "hubierais",
    "hubieramos",
    "hubieran",
    "hubieras",
    "hubieron",
    "hubiese",
    "hubieseis",
    "hubiesemos",
    "hubiesen",
    "hubieses",
    "hubimos",
    "hubiste",
    "hubisteis",
    "hubo",
    "la",
    "las",
    "le",
    "les",
    "lo",
    "los",
    "mas",
    "me",
    "mi",
    "mia",
    "mias",
    "mio",
    "mios",
    "mis",
    "mucho",
    "muchos",
    "muy",
    "nada",
    "ni",
    "no",
    "nos",
    "nosotras",
    "nosotros",
    "nuestra",
    "nuestras",
    "nuestro",
    "nuestros",
    "o",
    "os",
    "otra",
    "otras",
    "otro",
    "otros",
    "para",
    "pero",
    "poco",
    "por",
    "porque",
    "que",
    "quien",
    "quienes",
    "se",
    "sea",
    "seais",
    "seamos",
    "sean",
    "seas",
    "sera",
    "seran",
    "seras",
    "sere",
    "sereis",
    "seremos",
    "seria",
    "seriais",
    "seriamos",
    "serian",
    "serias",
    "si",
    "sido",
    "siendo",
    "sin",
    "sobre",
    "sois",
    "somos",
    "son",
    "soy",
    "su",
    "sus",
    "suya",
    "suyas",
    "suyo",
    "suyos",
    "tambien",
    "tanto",
    "te",
    "tendra",
    "tendran",
    "tendras",
    "tendre",
    "tendreis",
    "tendremos",
    "tendria",
    "tendriais",
    "tendriamos",
    "tendrian",
    "tendrias",
    "tened",
    "teneis",
    "tenemos",
    "tenga",
    "tengais",
    "tengamos",
    "tengan",
    "tengas",
    "tengo",
    "tenia",
    "teniais",
    "teniamos",
    "tenian",
    "tenias",
    "tenida",
    "tenidas",
    "tenido",
    "tenidos",
    "teniendo",
    "ti",
    "tiene",
    "tienen",
    "tienes",
    "todo",
    "todos",
    "tu",
    "tus",
    "tuve",
    "tuviera",
    "tuvierais",
    "tuvieramos",
    "tuvieran",
    "tuvieras",
    "tuvieron",
    "tuviese",
    "tuvieseis",
    "tuviesemos",
    "tuviesen",
    "tuvieses",
    "tuvimos",
    "tuviste",
    "tuvisteis",
    "tuvo",
    "tuya",
    "tuyas",
    "tuyo",
    "tuyos",
    "un",
    "una",
    "uno",
    "unos",
    "vosotras",
    "vosotros",
    "vuestra",
    "vuestras",
    "vuestro",
    "vuestros",
    "y",
    "ya",
    "yo",
];

pub(crate) fn is_spanish_stop_word(folded: &str) -> bool {
    SPANISH_STOP_WORDS.binary_search(&folded).is_ok()
}

// --- Snowball Spanish stemmer (on folded text) ------------------------------

fn is_vowel(c: char) -> bool {
    matches!(c, 'a' | 'e' | 'i' | 'o' | 'u')
}

struct Regions {
    rv: usize,
    r1: usize,
    r2: usize,
}

fn regions(w: &[char]) -> Regions {
    let n = w.len();
    let rv = if n < 2 {
        n
    } else if !is_vowel(w[1]) {
        // Second letter a consonant: after the next vowel.
        (2..n).find(|&i| is_vowel(w[i])).map_or(n, |i| i + 1)
    } else if is_vowel(w[0]) {
        // Two leading vowels: after the next consonant.
        (2..n).find(|&i| !is_vowel(w[i])).map_or(n, |i| i + 1)
    } else {
        // Consonant then vowel: after the third letter.
        3.min(n)
    };
    let after_vc = |from: usize| -> usize {
        ((from + 1)..n)
            .find(|&i| is_vowel(w[i - 1]) && !is_vowel(w[i]))
            .map_or(n, |i| i + 1)
    };
    let r1 = after_vc(0);
    let r2 = if r1 >= n { n } else { after_vc(r1) };
    Regions { rv, r1, r2 }
}

fn ends_with(w: &[char], suffix: &str) -> bool {
    let len = suffix.chars().count();
    w.len() >= len && w[w.len() - len..].iter().copied().eq(suffix.chars())
}

/// The longest suffix of `w` among `suffixes`, as (index in list, start).
fn longest<'a>(w: &[char], suffixes: &[&'a str]) -> Option<(&'a str, usize)> {
    suffixes
        .iter()
        .filter(|s| ends_with(w, s))
        .max_by_key(|s| s.chars().count())
        .map(|s| (*s, w.len() - s.chars().count()))
}

fn truncate_to(w: &mut Vec<char>, start: usize) {
    w.truncate(start);
}

fn replace_suffix(w: &mut Vec<char>, start: usize, with: &str) {
    w.truncate(start);
    w.extend(with.chars());
}

/// Step 0: attached pronoun (`dándole` → `dando`, `haciéndola` → `haciendo`).
fn attached_pronoun(w: &mut Vec<char>, r: &Regions) -> bool {
    const PRONOUNS: &[&str] = &[
        "me", "se", "sela", "selo", "selas", "selos", "la", "le", "lo", "las", "les", "los", "nos",
    ];
    const VERB: &[&str] = &["iendo", "ando", "ar", "er", "ir", "yendo"];
    let Some((_, p)) = longest(w, PRONOUNS) else {
        return false;
    };
    let stem = &w[..p];
    let Some((verb, v)) = longest(stem, VERB) else {
        return false;
    };
    if v < r.rv {
        return false;
    }
    if verb == "yendo" && !(v > 0 && w[v - 1] == 'u') {
        return false;
    }
    truncate_to(w, p);
    true
}

/// Step 1: standard suffix removal. Returns whether it changed the word.
fn standard_suffix(w: &mut Vec<char>, r: &Regions) -> bool {
    const ALL: &[&str] = &[
        // group A
        "anza", "anzas", "ico", "ica", "icos", "icas", "ismo", "ismos", "able", "ables", "ible",
        "ibles", "ista", "istas", "oso", "osa", "osos", "osas", "amiento", "amientos", "imiento",
        "imientos", // group B
        "adora", "ador", "acion", "adoras", "adores", "aciones", "ante", "antes", "ancia",
        "ancias", // group C..I
        "logia", "logias", "ucion", "uciones", "encia", "encias", "amente", "mente", "idad",
        "idades", "iva", "ivo", "ivas", "ivos",
    ];
    let Some((suffix, start)) = longest(w, ALL) else {
        return false;
    };
    let in_r2 = |pos: usize| pos >= r.r2;
    let in_r1 = |pos: usize| pos >= r.r1;
    match suffix {
        "anza" | "anzas" | "ico" | "ica" | "icos" | "icas" | "ismo" | "ismos" | "able"
        | "ables" | "ible" | "ibles" | "ista" | "istas" | "oso" | "osa" | "osos" | "osas"
        | "amiento" | "amientos" | "imiento" | "imientos" => {
            if !in_r2(start) {
                return false;
            }
            truncate_to(w, start);
        }
        "adora" | "ador" | "acion" | "adoras" | "adores" | "aciones" | "ante" | "antes"
        | "ancia" | "ancias" => {
            if !in_r2(start) {
                return false;
            }
            truncate_to(w, start);
            if ends_with(w, "ic") && in_r2(w.len() - 2) {
                let l = w.len() - 2;
                truncate_to(w, l);
            }
        }
        "logia" | "logias" => {
            if !in_r2(start) {
                return false;
            }
            replace_suffix(w, start, "log");
        }
        "ucion" | "uciones" => {
            if !in_r2(start) {
                return false;
            }
            replace_suffix(w, start, "u");
        }
        "encia" | "encias" => {
            if !in_r2(start) {
                return false;
            }
            replace_suffix(w, start, "ente");
        }
        "amente" => {
            if !in_r1(start) {
                return false;
            }
            truncate_to(w, start);
            if let Some((s, p)) = longest(w, &["iv", "os", "ic", "ad"]) {
                if in_r2(p) {
                    truncate_to(w, p);
                    if s == "iv" && ends_with(w, "at") && in_r2(w.len() - 2) {
                        let l = w.len() - 2;
                        truncate_to(w, l);
                    }
                }
            }
        }
        "mente" => {
            if !in_r2(start) {
                return false;
            }
            truncate_to(w, start);
            if let Some((_, p)) = longest(w, &["ante", "able", "ible"]) {
                if in_r2(p) {
                    truncate_to(w, p);
                }
            }
        }
        "idad" | "idades" => {
            if !in_r2(start) {
                return false;
            }
            truncate_to(w, start);
            if let Some((_, p)) = longest(w, &["abil", "ic", "iv"]) {
                if in_r2(p) {
                    truncate_to(w, p);
                }
            }
        }
        "iva" | "ivo" | "ivas" | "ivos" => {
            if !in_r2(start) {
                return false;
            }
            truncate_to(w, start);
            if ends_with(w, "at") && in_r2(w.len() - 2) {
                let l = w.len() - 2;
                truncate_to(w, l);
            }
        }
        _ => unreachable!("every step-1 suffix has a rule"),
    }
    true
}

/// Step 2a: verb suffixes beginning with `y`, after `u`.
fn y_verb_suffix(w: &mut Vec<char>, r: &Regions) -> bool {
    const Y: &[&str] = &[
        "ya", "ye", "yan", "yen", "yeron", "yendo", "yo", "yas", "yes", "yais", "yamos",
    ];
    let Some((_, start)) = longest(w, Y) else {
        return false;
    };
    if start < r.rv || start == 0 || w[start - 1] != 'u' {
        return false;
    }
    truncate_to(w, start);
    true
}

/// Step 2b: other verb suffixes.
fn verb_suffix(w: &mut Vec<char>, r: &Regions) -> bool {
    const GU: &[&str] = &["en", "es", "eis", "emos"];
    const DELETE: &[&str] = &[
        "arian", "aran", "aras", "ariais", "areis", "ariamos", "aremos", "ara", "are", "erian",
        "eran", "eriais", "ereis", "eriamos", "eremos", "ere", "irian", "iran", "iriais", "ireis",
        "iriamos", "iremos", "ire", "aba", "ada", "ida", "iera", "ad", "ed", "id", "ase", "iese",
        "aste", "iste", "an", "aban", "ieran", "asen", "iesen", "aron", "ieron", "ado", "ido",
        "ando", "iendo", "ar", "er", "ir", "as", "abas", "adas", "idas", "ieras", "ases", "ieses",
        "ais", "abais", "iais", "arais", "ierais", "aseis", "ieseis", "asteis", "isteis", "ados",
        "idos", "amos", "abamos", "iamos", "imos", "aramos", "ieramos", "iesemos", "asemos",
    ];
    // One `among` over both groups: the longest suffix wins.
    let gu = longest(w, GU);
    let del = longest(w, DELETE);
    let (is_gu, start) = match (gu, del) {
        (Some((_, a)), Some((_, b))) => {
            if a <= b {
                (true, a)
            } else {
                (false, b)
            }
        }
        (Some((_, a)), None) => (true, a),
        (None, Some((_, b))) => (false, b),
        (None, None) => return false,
    };
    if start < r.rv {
        return false;
    }
    truncate_to(w, start);
    if is_gu && ends_with(w, "gu") {
        let l = w.len() - 1;
        truncate_to(w, l);
    }
    true
}

/// Step 3: residual suffix.
fn residual_suffix(w: &mut Vec<char>, r: &Regions) {
    let Some((suffix, start)) = longest(w, &["os", "a", "o", "e"]) else {
        return;
    };
    if start < r.rv {
        return;
    }
    truncate_to(w, start);
    if suffix == "e" && ends_with(w, "gu") && w.len() > r.rv {
        let l = w.len() - 1;
        truncate_to(w, l);
    }
}

/// Snowball Spanish stemming of an already folded, lowercased word.
pub(crate) fn spanish_stem(w: &mut Vec<char>) {
    if w.len() < 2 {
        return;
    }
    let r = regions(w);
    attached_pronoun(w, &r);
    let _ = standard_suffix(w, &r) || y_verb_suffix(w, &r) || verb_suffix(w, &r);
    residual_suffix(w, &r);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stem(word: &str) -> String {
        let mut term = String::new();
        assert!(spanish_term(word, &mut term), "{word} was dropped");
        term
    }

    fn terms(text: &str) -> Vec<String> {
        TextAnalyzer::Spanish.terms(text)
    }

    #[test]
    fn stop_words_are_sorted_and_folded() {
        let mut sorted = SPANISH_STOP_WORDS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(
            sorted, SPANISH_STOP_WORDS,
            "list must stay sorted for binary search"
        );
        for word in SPANISH_STOP_WORDS {
            assert!(
                word.is_ascii() || word.contains('ñ'),
                "{word} must be folded"
            );
        }
        assert!(!is_spanish_stop_word("estado"));
    }

    #[test]
    fn elections_in_peru_meet_an_unaccented_query() {
        assert_eq!(terms("Elecciones en el Perú"), vec!["eleccion", "peru"]);
        assert_eq!(terms("eleccion peru"), vec!["eleccion", "peru"]);
        assert_eq!(terms("ELECCIÓN"), vec!["eleccion"]);
    }

    #[test]
    fn snowball_reference_stems() {
        // Expected values are Snowball's own output for these words (none
        // of them depends on an accented suffix).
        for (word, expected) in [
            ("chica", "chic"),
            ("torniquete", "torniquet"),
            ("aprovechamiento", "aprovech"),
            ("congresistas", "congres"),
            ("congreso", "congres"),
            ("presidente", "president"),
            ("presidenta", "president"),
            ("rápidamente", "rapid"),
            ("felicidades", "felic"),
            ("abrazándola", "abraz"),
            ("comiéndoselo", "com"),
            ("ciudades", "ciudad"),
            ("posibilidad", "posibil"),
            ("niño", "niñ"),
            ("niños", "niñ"),
        ] {
            assert_eq!(stem(word), expected, "stem of {word}");
        }
    }

    #[test]
    fn accents_do_not_change_the_stem() {
        for (a, b) in [
            ("organización", "organizacion"),
            ("organizaciones", "organizacion"),
            ("corrupción", "corrupcion"),
            ("biología", "biologia"),
            ("solución", "solucion"),
            ("Perú", "peru"),
        ] {
            assert_eq!(stem(a), stem(b), "{a} vs {b}");
        }
        assert_eq!(stem("organización"), "organiz");
        assert_eq!(stem("biología"), "biologi");
        assert_eq!(stem("solución"), "solucion");
    }

    #[test]
    fn singular_plural_and_gender_share_a_stem() {
        for (a, b) in [
            ("precio", "precios"),
            ("edificio", "edificios"),
            ("primera", "primero"),
            ("propia", "propio"),
            ("necesaria", "necesario"),
            ("carrera", "carreras"),
            ("elección", "elecciones"),
            ("país", "países"),
            ("historia", "historias"),
        ] {
            assert_eq!(stem(a), stem(b), "{a} vs {b}");
        }
    }

    #[test]
    fn enye_is_kept_and_distinguishes_words() {
        assert_ne!(stem("año"), stem("ano"));
        assert_eq!(stem("NIÑOS"), stem("niño"));
    }

    #[test]
    fn decomposed_accents_are_folded_too() {
        // "elección" written as e + combining acute.
        let nfd = "elecci\u{6f}\u{301}n";
        assert_eq!(terms(nfd), vec!["eleccion"]);
    }

    #[test]
    fn positions_keep_the_gaps_of_dropped_words() {
        let terms = TextAnalyzer::Spanish.positioned_terms("Elecciones en el Perú");
        assert_eq!(
            terms,
            vec![("eleccion".to_owned(), 0), ("peru".to_owned(), 3)]
        );
        let simple = TextAnalyzer::Simple.positioned_terms("a bc, de");
        assert_eq!(simple, vec![("bc".to_owned(), 1), ("de".to_owned(), 2)]);
    }

    #[test]
    fn simple_analyzer_is_the_historical_tokenizer() {
        for text in ["Hello, World! a b ccc", "Elección  PERÚ--2026", "", "x"] {
            assert_eq!(TextAnalyzer::Simple.terms(text), simple_tokenize(text));
            let via_tokens: Vec<String> = TextAnalyzer::Simple
                .positioned_terms(text)
                .into_iter()
                .map(|(t, _)| t)
                .collect();
            assert_eq!(via_tokens, simple_tokenize(text));
        }
    }

    #[test]
    fn language_names() {
        assert_eq!(
            TextAnalyzer::from_language(None).unwrap(),
            TextAnalyzer::Simple
        );
        assert_eq!(
            TextAnalyzer::from_language(Some("ES")).unwrap(),
            TextAnalyzer::Spanish
        );
        assert!(TextAnalyzer::from_language(Some("fr")).is_err());
    }
}
