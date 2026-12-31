//! The default recall backend: an in-RAM content cache scanned per query.
//!
//! Holds each note's body in memory keyed by clean virtual path and answers
//! queries by case-insensitive substring and/or regex matching. It does not rank
//! by BM25 (the score is a match count) and does not support frontmatter property
//! filters — those require the tantivy backend.

use std::collections::BTreeMap;

use super::{BackendIndex, CompiledQuery, RawHit, ScanResult, SourceMeta};

/// An in-memory map of clean virtual path → note body.
#[derive(Default)]
pub(crate) struct SimpleIndex {
    docs: BTreeMap<String, String>,
}

impl BackendIndex for SimpleIndex {
    /// The stat metadata is ignored: this index lives only in RAM, so it has
    /// nothing to recover a manifest from and no reason to store it.
    fn upsert(&mut self, clean_path: &str, body: &str, _meta: SourceMeta) {
        self.docs.insert(clean_path.to_string(), body.to_string());
    }

    fn remove(&mut self, clean_path: &str) {
        self.docs.remove(clean_path);
    }

    fn query(&self, query: &CompiledQuery, byte_cap: usize) -> ScanResult {
        let mut hits = Vec::new();
        let mut truncated = false;
        // Only regex scans are byte-capped; substring matching is cheap.
        let cap_applies = query.regex.is_some();
        let mut scanned: usize = 0;

        // Deterministic iteration order (the engine re-sorts, but this keeps
        // truncation reproducible under the byte cap).
        for (path, body) in &self.docs {
            if cap_applies && scanned >= byte_cap {
                truncated = true;
                break;
            }
            scanned = scanned.saturating_add(body.len());

            if let Some(score) = score_doc(path, body, query)
                && score > 0.0
            {
                hits.push(RawHit {
                    clean_path: path.clone(),
                    raw_score: score,
                    snippets: query.line_snippets(path, body, |line| query.matches(line)),
                });
            }
        }

        ScanResult { hits, truncated }
    }
}

/// Score a document, or `None` if it fails any supplied matcher. The score is the
/// total match count across the supplied matchers, counted over both the clean
/// virtual path and the body with equal weight (a path match counts the same as a
/// body match).
fn score_doc(path: &str, body: &str, query: &CompiledQuery) -> Option<f32> {
    let mut score = 0usize;
    if let Some(needle) = &query.substring {
        let count = path.to_lowercase().matches(needle.as_str()).count()
            + body.to_lowercase().matches(needle.as_str()).count();
        if count == 0 {
            return None;
        }
        score += count;
    }
    if let Some(regex) = &query.regex {
        let count = regex.find_iter(path).count() + regex.find_iter(body).count();
        if count == 0 {
            return None;
        }
        score += count;
    }
    if score == 0 {
        // Neither matcher was supplied — defensive; the engine guarantees one.
        return None;
    }
    Some(score as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compiled(text: Option<&str>, regex: Option<&str>) -> CompiledQuery {
        CompiledQuery {
            raw_text: text.map(|s| s.to_string()),
            substring: text.map(|s| s.to_lowercase()),
            regex: regex.map(|r| regex::Regex::new(r).unwrap()),
            filters: Vec::new(),
        }
    }

    /// Stat metadata this backend ignores.
    fn meta() -> SourceMeta {
        SourceMeta {
            mtime: std::time::SystemTime::UNIX_EPOCH,
            identity: [0; 3],
            checksum: 0,
            size: 0,
        }
    }

    fn index() -> SimpleIndex {
        let mut idx = SimpleIndex::default();
        idx.upsert(
            "Agents/topics/rust.md",
            "The borrow checker enforces ownership.\nLifetimes are elided.",
            meta(),
        );
        idx.upsert(
            "Agents/topics/python.md",
            "The GIL serializes threads.",
            meta(),
        );
        idx
    }

    #[test]
    fn substring_match_is_case_insensitive() {
        let idx = index();
        let scan = idx.query(&compiled(Some("BORROW"), None), usize::MAX);
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].clean_path, "Agents/topics/rust.md");
        assert!(scan.hits[0].snippets[0].to_lowercase().contains("borrow"));
        assert!(!scan.truncated);
    }

    #[test]
    fn regex_match_finds_pattern() {
        let idx = index();
        let scan = idx.query(&compiled(None, Some(r"\bGIL\b")), usize::MAX);
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].clean_path, "Agents/topics/python.md");
    }

    #[test]
    fn no_match_returns_no_hits() {
        let idx = index();
        let scan = idx.query(&compiled(Some("kotlin"), None), usize::MAX);
        assert!(scan.hits.is_empty());
    }

    #[test]
    fn regex_scan_is_byte_capped() {
        let idx = index();
        // A tiny cap truncates the regex scan after the first document.
        let scan = idx.query(&compiled(None, Some("the")), 1);
        assert!(scan.truncated);
    }

    #[test]
    fn matches_path_when_body_does_not() {
        let idx = index();
        // "rust" appears in the path Agents/topics/rust.md but not in its body.
        let scan = idx.query(&compiled(Some("rust"), None), usize::MAX);
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].clean_path, "Agents/topics/rust.md");
        // The matching path is surfaced as the single snippet.
        assert_eq!(scan.hits[0].snippets, vec!["Agents/topics/rust.md"]);
    }

    #[test]
    fn regex_matches_path_when_body_does_not() {
        let mut idx = SimpleIndex::default();
        idx.upsert(
            "Agents/diary/2026-06-10.md",
            "Nothing dated in the body.",
            meta(),
        );
        let scan = idx.query(&compiled(None, Some(r"2026-06-10")), usize::MAX);
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].clean_path, "Agents/diary/2026-06-10.md");
        assert_eq!(scan.hits[0].snippets, vec!["Agents/diary/2026-06-10.md"]);
    }

    #[test]
    fn path_and_body_matches_weighted_equally() {
        let mut idx = SimpleIndex::default();
        // "alpha" matches once in this note's body only.
        idx.upsert("Agents/diary/one.md", "alpha lives in the body", meta());
        // "alpha" matches once in this note's path only.
        idx.upsert("Agents/diary/alpha.md", "beta lives in the body", meta());
        let scan = idx.query(&compiled(Some("alpha"), None), usize::MAX);
        assert_eq!(scan.hits.len(), 2);
        let body_hit = scan
            .hits
            .iter()
            .find(|h| h.clean_path == "Agents/diary/one.md")
            .unwrap();
        let path_hit = scan
            .hits
            .iter()
            .find(|h| h.clean_path == "Agents/diary/alpha.md")
            .unwrap();
        // A single path match and a single body match yield the same raw score.
        assert_eq!(body_hit.raw_score, path_hit.raw_score);
    }

    #[test]
    fn body_only_matching_still_works() {
        let idx = index();
        // "borrow" matches the body of rust.md and neither path.
        let scan = idx.query(&compiled(Some("borrow"), None), usize::MAX);
        assert_eq!(scan.hits.len(), 1);
        assert_eq!(scan.hits[0].clean_path, "Agents/topics/rust.md");
        // The body line is the snippet, not the path.
        assert!(scan.hits[0].snippets[0].to_lowercase().contains("borrow"));
        assert_ne!(scan.hits[0].snippets[0], "Agents/topics/rust.md");
        // A term in neither path nor body still returns nothing.
        let none = idx.query(&compiled(Some("kotlin"), None), usize::MAX);
        assert!(none.hits.is_empty());
    }

    #[test]
    fn remove_drops_the_doc() {
        let mut idx = index();
        idx.remove("Agents/topics/rust.md");
        let scan = idx.query(&compiled(Some("borrow"), None), usize::MAX);
        assert!(scan.hits.is_empty());
    }
}
