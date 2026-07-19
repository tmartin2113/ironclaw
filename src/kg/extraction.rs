//! Fault-tolerant parsing of LLM fact-extraction replies.
//!
//! The extraction hook prompts a cheap model with [`KG_EXTRACTION_PROMPT`]
//! and expects a JSON array back. Models wrap output in code fences, leak
//! thinking remnants, and emit occasional malformed items — the parser
//! tolerates all of that: it finds the first JSON array in the reply and
//! deserializes items INDIVIDUALLY, skipping bad ones with a debug log.

use serde::Deserialize;

/// Hard cap on facts accepted from a single session extraction.
pub const MAX_FACTS_PER_SESSION: usize = 30;

/// System prompt for the extraction call.
pub const KG_EXTRACTION_PROMPT: &str =
    include_str!("../../crates/ironclaw_engine/prompts/kg_extraction.md");

#[derive(Debug, Deserialize)]
pub struct ExtractedFact {
    pub subject: String,
    #[serde(default)]
    pub subject_type: Option<String>,
    pub predicate: String,
    pub object: String,
    #[serde(default)]
    pub object_is_literal: bool,
    #[serde(default)]
    pub object_type: Option<String>,
    #[serde(default)]
    pub exclusive: bool,
    #[serde(default)]
    pub valid_from: Option<String>,
    #[serde(default = "default_confidence")]
    pub confidence: f32,
}

fn default_confidence() -> f32 {
    0.7
}

/// How many `[` candidates to try before giving up. Guards against
/// pathological inputs while still skipping prose brackets ("[my] facts").
const MAX_ARRAY_CANDIDATES: usize = 16;

/// Extract a bracket-balanced array fragment starting at byte offset `start`.
fn balanced_array_at(reply: &str, start: usize) -> Option<&str> {
    let bytes = reply.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, &b) in bytes[start..].iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'[' if !in_string => depth += 1,
            b']' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some(&reply[start..=start + offset]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Locate the first fragment of `reply` that parses as a JSON array.
///
/// Tries each `[` position in turn (prose brackets and thinking remnants
/// produce fragments that fail to parse and are skipped), so fences and
/// chatter before/after the array are ignored.
fn first_json_array(reply: &str) -> Option<serde_json::Value> {
    reply
        .char_indices()
        .filter(|(_, c)| *c == '[')
        .take(MAX_ARRAY_CANDIDATES)
        .filter_map(|(start, _)| balanced_array_at(reply, start))
        .find_map(|fragment| {
            serde_json::from_str::<serde_json::Value>(fragment)
                .ok()
                .filter(|v| v.is_array())
        })
}

/// Parse the model's reply into extracted facts.
///
/// One malformed item is skipped (with a debug log); the rest survive. A
/// reply with no parseable JSON array yields an empty vec. Output is capped
/// at [`MAX_FACTS_PER_SESSION`].
pub fn parse_extraction(reply: &str) -> Vec<ExtractedFact> {
    let Some(serde_json::Value::Array(items)) = first_json_array(reply) else {
        tracing::debug!("kg extraction: no parseable JSON array in reply");
        return Vec::new();
    };

    let mut facts = Vec::new();
    for (idx, item) in items.into_iter().enumerate() {
        match serde_json::from_value::<ExtractedFact>(item) {
            Ok(fact) => facts.push(fact),
            Err(e) => {
                tracing::debug!("kg extraction: skipping malformed item {idx}: {e}");
            }
        }
        if facts.len() >= MAX_FACTS_PER_SESSION {
            break;
        }
    }
    facts
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE_FACT: &str = r#"{"subject": "Prime Box", "predicate": "runs_model",
        "object": "qwen3.6:27b", "exclusive": true, "confidence": 0.95}"#;

    #[test]
    fn clean_array_parses() {
        let facts = parse_extraction(&format!("[{ONE_FACT}]"));
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].subject, "Prime Box");
        assert!(facts[0].exclusive);
        assert!(!facts[0].object_is_literal);
        assert_eq!(facts[0].confidence, 0.95);
    }

    #[test]
    fn fenced_array_parses() {
        let reply = format!("Here are the facts:\n```json\n[{ONE_FACT}]\n```\nDone.");
        let facts = parse_extraction(&reply);
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].predicate, "runs_model");
    }

    #[test]
    fn malformed_item_among_three_yields_two() {
        let reply = format!(
            r#"[{ONE_FACT}, {{"subject": "missing predicate and object"}}, {{"subject": "snflwr", "predicate": "status", "object": "live", "object_is_literal": true}}]"#
        );
        let facts = parse_extraction(&reply);
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[1].subject, "snflwr");
        // Defaulted fields on the minimal item.
        assert_eq!(facts[1].confidence, 0.7);
        assert!(!facts[1].exclusive);
    }

    #[test]
    fn non_json_reply_yields_empty() {
        assert!(parse_extraction("I could not find any durable facts.").is_empty());
        assert!(parse_extraction("").is_empty());
    }

    #[test]
    fn over_cap_truncates_to_max() {
        let item = r#"{"subject": "s", "predicate": "p", "object": "o"}"#;
        let many = format!("[{}]", vec![item; 40].join(","));
        let facts = parse_extraction(&many);
        assert_eq!(facts.len(), MAX_FACTS_PER_SESSION);
    }

    #[test]
    fn brackets_inside_strings_do_not_confuse_the_scanner() {
        let reply = r#"thinking [not json...
        [{"subject": "a [weird] name", "predicate": "p", "object": "o"}]"#;
        let facts = parse_extraction(reply);
        // The prose "[not json..." candidate fails to parse and is skipped;
        // the scanner walks forward to the real array.
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].subject, "a [weird] name");
    }
}
