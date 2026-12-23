//! Local pagination and BM25 passage ranking for fetched page text.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// A single paginated slice of page text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageSlice {
    pub text: String,
    pub offset: usize,
    pub total_chars: usize,
    pub next_offset: Option<usize>,
    pub truncated: bool,
}

/// Slice `text` at char `offset`, keeping up to `max_chars`.
pub fn paginate(text: &str, offset: usize, max_chars: usize) -> PageSlice {
    let total_chars = text.chars().count();
    let start = offset.min(total_chars);
    let end = start.saturating_add(max_chars).min(total_chars);
    let slice: String = text.chars().skip(start).take(end - start).collect();
    let next_offset = if end < total_chars { Some(end) } else { None };
    PageSlice {
        text: slice,
        offset: start,
        total_chars,
        next_offset,
        truncated: next_offset.is_some(),
    }
}

/// A ranked passage match returned by [`find_passages`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Passage {
    pub score: f64,
    pub offset: usize,
    pub end_offset: usize,
    pub text: String,
}

impl Passage {
    pub fn to_json(&self) -> Value {
        json!({
            "score": (self.score * 1000.0).round() / 1000.0,
            "offset": self.offset,
            "end_offset": self.end_offset,
            "text": self.text,
        })
    }
}

/// Split `text` into paragraph-aware chunks with char offsets.
fn chunk_text(text: &str, chunk_chars: usize) -> Vec<(usize, usize, String)> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_start = 0usize;
    let mut cursor = 0usize;

    for line in text.split_inclusive('\n') {
        let line_len = line.chars().count();
        if !current.is_empty() && current.chars().count() + line_len > chunk_chars {
            let trimmed = current.trim_end();
            let trimmed_len = trimmed.chars().count();
            if trimmed_len > 0 {
                chunks.push((
                    current_start,
                    current_start + trimmed_len,
                    trimmed.to_string(),
                ));
            }
            current.clear();
            current_start = cursor;
        }
        if line.trim().is_empty()
            && !current.is_empty()
            && current.chars().count() >= chunk_chars / 2
        {
            let trimmed = current.trim_end();
            let trimmed_len = trimmed.chars().count();
            if trimmed_len > 0 {
                chunks.push((
                    current_start,
                    current_start + trimmed_len,
                    trimmed.to_string(),
                ));
            }
            current.clear();
            cursor += line_len;
            current_start = cursor;
            continue;
        }
        if current.is_empty() {
            current_start = cursor;
        }
        current.push_str(line);
        cursor += line_len;
    }

    let trimmed = current.trim_end();
    let trimmed_len = trimmed.chars().count();
    if trimmed_len > 0 {
        chunks.push((
            current_start,
            current_start + trimmed_len,
            trimmed.to_string(),
        ));
    }
    chunks
}

fn tokenize(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.chars().count() >= 2)
        .map(str::to_string)
        .collect()
}

/// Rank passages against `query` using BM25.
pub fn find_passages(text: &str, query: &str, top_k: usize, chunk_chars: usize) -> Vec<Passage> {
    let query_terms: Vec<String> = {
        let mut seen = HashSet::new();
        tokenize(query)
            .into_iter()
            .filter(|t| seen.insert(t.clone()))
            .collect()
    };
    if query_terms.is_empty() || top_k == 0 || chunk_chars == 0 {
        return Vec::new();
    }

    let raw_chunks = chunk_text(text, chunk_chars);
    if raw_chunks.is_empty() {
        return Vec::new();
    }

    let n = raw_chunks.len() as f64;
    let mut doc_freqs: Vec<HashMap<String, usize>> = Vec::with_capacity(raw_chunks.len());
    let mut doc_lens: Vec<f64> = Vec::with_capacity(raw_chunks.len());
    let mut df: HashMap<String, usize> = HashMap::new();

    for (_, _, chunk) in &raw_chunks {
        let tokens = tokenize(chunk);
        doc_lens.push(tokens.len() as f64);
        let mut tf: HashMap<String, usize> = HashMap::new();
        for tok in tokens {
            *tf.entry(tok).or_insert(0) += 1;
        }
        for term in &query_terms {
            if tf.contains_key(term) {
                *df.entry(term.clone()).or_insert(0) += 1;
            }
        }
        doc_freqs.push(tf);
    }

    let avgdl = (doc_lens.iter().sum::<f64>() / n).max(1.0);
    let k1 = 1.2;
    let b = 0.75;

    let mut scored: Vec<Passage> = Vec::new();
    for (idx, (start, end, chunk)) in raw_chunks.into_iter().enumerate() {
        let tf = &doc_freqs[idx];
        let dl = doc_lens[idx];
        let mut score = 0.0;
        for term in &query_terms {
            let f = *tf.get(term).unwrap_or(&0) as f64;
            if f == 0.0 {
                continue;
            }
            let term_df = *df.get(term).unwrap_or(&0) as f64;
            let idf = ((n - term_df + 0.5) / (term_df + 0.5) + 1.0).ln();
            let norm = f * (k1 + 1.0) / (f + k1 * (1.0 - b + b * dl / avgdl));
            score += idf * norm;
        }
        if score > 0.0 {
            scored.push(Passage {
                score,
                offset: start,
                end_offset: end,
                text: chunk,
            });
        }
    }

    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.offset.cmp(&b.offset))
    });
    scored.truncate(top_k);
    scored
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paginate_slices_and_reports_next_offset() {
        let text = "abcdefghij";
        let p1 = paginate(text, 0, 4);
        assert_eq!(p1.text, "abcd");
        assert_eq!(p1.offset, 0);
        assert_eq!(p1.total_chars, 10);
        assert_eq!(p1.next_offset, Some(4));
        assert!(p1.truncated);

        let p2 = paginate(text, 8, 4);
        assert_eq!(p2.text, "ij");
        assert_eq!(p2.next_offset, None);
        assert!(!p2.truncated);
    }

    #[test]
    fn find_passages_ranks_relevant_chunk_first() {
        let doc = "Introductory paragraph about weather and clouds.\n\n\
                   Rust ownership enforces memory safety without a garbage collector.\n\n\
                   Footer with unrelated copyright notices.\n";
        let hits = find_passages(doc, "rust memory safety", 2, 100);
        assert!(!hits.is_empty());
        assert!(hits[0].text.contains("Rust ownership"));
        assert!(hits[0].end_offset > hits[0].offset);
    }
}
