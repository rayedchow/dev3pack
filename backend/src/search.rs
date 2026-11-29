//! Gym search, two ways (`lib/search.ts`).
//!
//! Exact: every word typed must appear in the Gym's text. Predictable; what you
//! type is what you get.
//!
//! By meaning: words are widened to related ideas before matching, so "excel"
//! finds the Spreadsheet Gym and "fix failing tests" finds Repo Repair. This is
//! a local concept-and-weight ranker, not a language model. To use embeddings,
//! replace `rank_by_meaning` and keep the same return shape.
//!
//! Filters (category, tags, status, grading method, price) are always exact and
//! apply in both modes. A Gym must carry every selected tag.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::catalog::{gyms, Gym};

#[derive(Debug, Clone, Default)]
pub struct SearchFilters {
    pub category: Option<String>,
    /// The Gym must carry every one of these tags.
    pub tags: Vec<String>,
    pub status: Option<String>,
    pub grading: Option<String>,
    pub max_price: Option<f64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SearchHit {
    pub id: String,
    pub score: f64,
    pub why: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Meaning,
    Exact,
}

/// Groups of words that mean roughly the same thing to someone looking for a Gym,
/// and the words too common to search on (`data/search.json`).
#[derive(Deserialize)]
struct Vocabulary {
    concepts: Vec<Vec<String>>,
    stop: HashSet<String>,
}

fn vocabulary() -> &'static Vocabulary {
    static DATA: OnceLock<Vocabulary> = OnceLock::new();
    DATA.get_or_init(|| serde_json::from_str(include_str!("../data/search.json")).expect("data/search.json"))
}

/// Lower-case, split, and trim common endings so "tests", "testing" and "test" meet.
fn stem(word: &str) -> String {
    for end in ["ing", "ies", "es", "ed", "s"] {
        if word.len() > end.len() + 2 && word.ends_with(end) {
            let base = &word[..word.len() - end.len()];
            return if end == "ies" { format!("{base}y") } else { base.to_string() };
        }
    }
    word.to_string()
}

/// Lower-cases and splits text into words: anything but `a-z 0-9 &` and whitespace
/// becomes a space, and words split on whitespace and dashes.
fn words(text: &str) -> Vec<String> {
    let cleaned: String = text
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '&' || c == '-' || c.is_whitespace() { c } else { ' ' })
        .collect();
    cleaned.split(|c: char| c.is_whitespace() || c == '-').map(String::from).collect()
}

fn tokens(text: &str) -> Vec<String> {
    let stop = &vocabulary().stop;
    words(text).into_iter().filter(|w| w.len() > 1 && !stop.contains(w)).map(|w| stem(&w)).collect()
}

/// Text of a Gym, with how much each part counts. A hit in the name beats a hit in a sample task.
fn fields(gym: &Gym) -> Vec<(String, f64)> {
    vec![
        (gym.name.clone(), 3.0),
        (gym.task_type.clone(), 3.0),
        (gym.tags.join(" "), 2.5),
        (gym.keywords.join(" "), 2.5),
        (gym.purpose.clone(), 2.0),
        (gym.tools.join(" "), 1.5),
        (gym.best_for.clone(), 1.0),
        (gym.sample_tasks.join(" "), 1.0),
        (format!("{} {}", gym.grading.method, gym.grading.detail), 0.8),
        (gym.why_hard.clone(), 0.6),
    ]
}

struct Doc {
    gym: &'static Gym,
    /// Each stemmed word's strongest field weight.
    weight: HashMap<String, f64>,
    /// The first original spelling of each stemmed word, for explanations.
    original: HashMap<String, String>,
    text: String,
}

struct Index {
    docs: Vec<Doc>,
    /// For each stemmed word, the concept groups it belongs to.
    concept_of: HashMap<String, Vec<usize>>,
    /// How many Gyms use each stemmed word.
    rarity: HashMap<String, usize>,
}

fn index() -> &'static Index {
    static INDEX: OnceLock<Index> = OnceLock::new();
    INDEX.get_or_init(|| {
        let stop = &vocabulary().stop;
        let docs: Vec<Doc> = gyms()
            .iter()
            .map(|gym| {
                let mut weight = HashMap::new();
                let mut original = HashMap::new();
                for (text, w) in fields(gym) {
                    for word in words(&text) {
                        if word.len() < 2 || stop.contains(&word) {
                            continue;
                        }
                        let key = stem(&word);
                        let best = weight.entry(key.clone()).or_insert(0.0);
                        *best = f64::max(*best, w);
                        original.entry(key).or_insert(word);
                    }
                }
                let text = fields(gym).iter().map(|(t, _)| t.to_lowercase()).collect::<Vec<_>>().join(" \n ");
                Doc { gym, weight, original, text }
            })
            .collect();
        let mut concept_of: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, group) in vocabulary().concepts.iter().enumerate() {
            for word in group {
                concept_of.entry(stem(word)).or_default().push(i);
            }
        }
        let mut rarity = HashMap::new();
        for doc in &docs {
            for key in doc.weight.keys() {
                *rarity.entry(key.clone()).or_insert(0) += 1;
            }
        }
        Index { docs, concept_of, rarity }
    })
}

/// Rarer words say more: a word found in one Gym counts for more than one found in ten.
fn idf(ix: &Index, key: &str) -> f64 {
    let n = ix.docs.len() as f64;
    (1.0 + n / ix.rarity.get(key).map_or(n, |&r| r as f64)).ln()
}

fn round2(x: f64) -> f64 {
    crate::js::round(x * 100.0) / 100.0
}

fn rank_by_meaning(query: &str, docs: &[&Doc]) -> Vec<SearchHit> {
    let ix = index();
    let mut terms: Vec<String> = Vec::new();
    for t in tokens(query) {
        if !terms.contains(&t) {
            terms.push(t);
        }
    }
    if terms.is_empty() {
        return vec![];
    }
    let mut hits: Vec<SearchHit> = docs
        .iter()
        .map(|doc| {
            let mut score = 0.0;
            // Insertion-ordered, like a JavaScript Map: re-setting a word keeps its place.
            let mut why: Vec<(String, f64)> = Vec::new();
            let mut note = |word: String, s: f64| match why.iter_mut().find(|(w, _)| *w == word) {
                Some(slot) => slot.1 = s,
                None => why.push((word, s)),
            };
            for term in &terms {
                // The word itself, at full strength.
                if let Some(&direct) = doc.weight.get(term).filter(|w| **w != 0.0) {
                    let s = direct * idf(ix, term);
                    score += s;
                    note(doc.original[term].clone(), s);
                    continue;
                }
                // Otherwise the best related word, at reduced strength.
                let mut best = 0.0;
                let mut best_word = String::new();
                for &group in ix.concept_of.get(term).into_iter().flatten() {
                    for word in &vocabulary().concepts[group] {
                        let key = stem(word);
                        if let Some(&w) = doc.weight.get(&key) {
                            let s = w * idf(ix, &key) * 0.55;
                            if w != 0.0 && s > best {
                                best = s;
                                best_word = doc.original[&key].clone();
                            }
                        }
                    }
                }
                if best != 0.0 {
                    score += best;
                    note(best_word, best);
                }
            }
            why.sort_by(|a, b| b.1.total_cmp(&a.1));
            SearchHit {
                id: doc.gym.id.clone(),
                score: round2(score),
                why: why.into_iter().take(3).map(|(w, _)| w).collect(),
            }
        })
        .filter(|hit| hit.score > 0.0)
        .collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    // Drop the long tail: a Gym that only brushes the query is noise, not a result.
    let top = hits.first().map_or(0.0, |h| h.score);
    hits.retain(|hit| hit.score >= top * 0.3);
    hits
}

fn match_exact(query: &str, docs: &[&Doc]) -> Vec<SearchHit> {
    let lower = query.to_lowercase();
    let words: Vec<String> = lower.split_whitespace().map(String::from).collect();
    docs.iter()
        .filter(|doc| words.iter().all(|w| doc.text.contains(w.as_str())))
        .map(|doc| SearchHit { id: doc.gym.id.clone(), score: 1.0, why: words.clone() })
        .collect()
}

pub fn search_gyms(query: &str, mode: SearchMode, filters: &SearchFilters) -> Vec<SearchHit> {
    let docs: Vec<&Doc> = index()
        .docs
        .iter()
        .filter(|Doc { gym, .. }| {
            filters.category.as_ref().is_none_or(|c| gym.category == *c)
                && filters.tags.iter().all(|tag| gym.tags.contains(tag))
                && filters.status.as_ref().is_none_or(|s| gym.status == *s)
                && filters.grading.as_ref().is_none_or(|g| gym.grading.method == *g)
                && filters.max_price.is_none_or(|max| gym.price_per_rep <= max)
        })
        .collect();
    let q = query.trim();
    // No query: the filters alone decide, in catalogue order.
    if q.is_empty() {
        return docs.iter().map(|doc| SearchHit { id: doc.gym.id.clone(), score: 0.0, why: vec![] }).collect();
    }
    match mode {
        SearchMode::Exact => match_exact(q, &docs),
        SearchMode::Meaning => rank_by_meaning(q, &docs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: &str, score: f64, why: &[&str]) -> SearchHit {
        SearchHit { id: id.into(), score, why: why.iter().map(|w| w.to_string()).collect() }
    }

    #[test]
    fn ranks_by_meaning_like_typescript() {
        // Reference results computed with lib/search.ts.
        let none = SearchFilters::default();
        assert_eq!(
            search_gyms("fix failing tests", SearchMode::Meaning, &none),
            vec![
                hit("repo-repair", 10.74, &["tests", "fix", "fail"]),
                hit("reward-hack-judge", 5.52, &["fix", "tests", "failing"]),
                hit("terminal-ops", 4.51, &["broken", "failed"]),
                hit("spreadsheets", 3.55, &["repair", "fail"]),
            ]
        );
        assert_eq!(search_gyms("excel", SearchMode::Meaning, &none), vec![hit("spreadsheets", 7.36, &["excel"])]);
    }

    #[test]
    fn exact_mode_needs_every_word() {
        let none = SearchFilters::default();
        assert_eq!(
            search_gyms("solana wallet", SearchMode::Exact, &none),
            vec![hit("solana-transactions", 1.0, &["solana", "wallet"])]
        );
        assert!(search_gyms("solana zebra", SearchMode::Exact, &none).is_empty());
    }

    #[test]
    fn filters_apply_without_a_query() {
        let all = search_gyms("", SearchMode::Meaning, &SearchFilters::default());
        assert_eq!(all.len(), gyms().len());
        let cheap = SearchFilters { max_price: Some(0.05), ..Default::default() };
        assert!(search_gyms(" ", SearchMode::Meaning, &cheap).iter().all(|h| crate::catalog::gym_by_id(&h.id).unwrap().price_per_rep <= 0.05));
    }
}
