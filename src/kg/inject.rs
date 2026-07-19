//! Prompt injection of knowledge-graph facts.
//!
//! Before a turn, the inbound message is scanned for entity mentions
//! (slug/alias SQL lookups only — NO embedding calls on the hot path) and the
//! matched entities' current facts are appended to the system prompt as a
//! compact "Known facts" block.

use crate::db::KnowledgeGraphStore;
use crate::kg::normalize::slugify;
use crate::kg::store::{FactDirection, KgFact};
use crate::kg::types::FactObject;

/// Cap on candidate slugs looked up per message.
const MAX_CANDIDATES: usize = 20;

/// Cap on matched entities rendered.
const MAX_ENTITIES: usize = 5;

/// Extract candidate entity references from a message: every 1-3 word
/// window, slugified; returns deduped slugs (only windows with >= 3 chars).
pub fn candidate_slugs(message: &str) -> Vec<String> {
    let words: Vec<&str> = message.split_whitespace().collect();
    let mut seen = std::collections::HashSet::new();
    let mut slugs = Vec::new();
    for window in 1..=3usize {
        for chunk in words.windows(window) {
            let slug = slugify(&chunk.join(" "));
            if slug.len() >= 3 && seen.insert(slug.clone()) {
                slugs.push(slug);
            }
        }
    }
    slugs
}

fn render_fact(fact: &KgFact, entity_names: &std::collections::HashMap<String, String>) -> String {
    let object = match &fact.object {
        FactObject::Entity(id) => entity_names
            .get(&id.to_string())
            .cloned()
            .unwrap_or_else(|| id.to_string()),
        FactObject::Literal(v) => v.clone(),
    };
    let since = match fact.valid_from {
        Some(ts) => format!(" (since {})", ts.format("%Y-%m-%d")),
        None => String::new(),
    };
    format!("{}: {}{}", fact.predicate.as_str(), object, since)
}

/// Format current facts for entities mentioned in `message`, hard-capped at
/// `max_chars` (~300 tokens = 1200 chars). Entities are ordered by match
/// position; facts newest-first. Returns `None` when nothing matched.
///
/// DB errors are debug-logged and skipped — degraded prompt beats failed turn.
pub async fn build_fact_block(
    kg: &dyn KnowledgeGraphStore,
    user_id: &str,
    message: &str,
    max_chars: usize,
) -> Option<String> {
    let mut matched: Vec<crate::kg::store::KgEntity> = Vec::new();
    let mut matched_ids = std::collections::HashSet::new();

    for slug in candidate_slugs(message).into_iter().take(MAX_CANDIDATES) {
        if matched.len() >= MAX_ENTITIES {
            break;
        }
        // silent-ok: prompt enrichment, degraded prompt beats failed turn
        let by_slug = kg.find_entity_by_slug(user_id, &slug).await.ok().flatten();
        let entity = match by_slug {
            Some(e) => Some(e),
            // silent-ok: prompt enrichment, degraded prompt beats failed turn
            None => kg.find_entity_by_alias(user_id, &slug).await.ok().flatten(),
        };
        if let Some(entity) = entity
            && matched_ids.insert(entity.id)
        {
            matched.push(entity);
        }
    }

    if matched.is_empty() {
        return None;
    }

    let mut lines: Vec<String> = Vec::new();
    let mut entity_names = std::collections::HashMap::new();
    for entity in &matched {
        entity_names.insert(entity.id.to_string(), entity.name.clone());
    }

    for entity in &matched {
        let facts = match kg
            .facts_for_entity(user_id, entity.id, None, FactDirection::Outgoing, false)
            .await
        {
            Ok(f) => f,
            Err(e) => {
                // silent-ok: prompt enrichment, degraded prompt beats failed turn
                tracing::debug!("kg inject: facts_for_entity failed: {e}");
                continue;
            }
        };
        if facts.is_empty() {
            continue;
        }
        // Resolve names for entity-valued objects so the block reads naturally.
        for fact in &facts {
            if let FactObject::Entity(id) = &fact.object
                && !entity_names.contains_key(&id.to_string())
            {
                // silent-ok: prompt enrichment, id shown when lookup fails
                if let Ok(Some(obj)) = kg.get_entity(*id).await {
                    entity_names.insert(id.to_string(), obj.name);
                }
            }
        }
        let mut newest_first = facts;
        newest_first.sort_by_key(|f| std::cmp::Reverse(f.recorded_at));
        for fact in &newest_first {
            lines.push(format!(
                "- {} — {}",
                entity.name.to_lowercase(),
                render_fact(fact, &entity_names)
            ));
        }
    }

    if lines.is_empty() {
        return None;
    }

    let mut block = String::from("## Known facts (knowledge graph)\n");
    for line in lines {
        if block.len() + line.len() + 1 > max_chars {
            break;
        }
        block.push_str(&line);
        block.push('\n');
    }
    if block.lines().count() <= 1 {
        return None;
    }
    Some(block.trim_end().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidate_slugs_include_multiword_windows() {
        let slugs = candidate_slugs("what model does the prime box run?");
        assert!(slugs.contains(&"prime_box".to_string()));
        assert!(slugs.contains(&"prime".to_string()));
        assert!(slugs.contains(&"the_prime_box".to_string()));
        // Short windows (< 3 chars) are dropped.
        assert!(!slugs.iter().any(|s| s.len() < 3));
        // Deduped.
        let mut sorted = slugs.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), slugs.len());
    }

    #[test]
    fn candidate_slugs_empty_message() {
        assert!(candidate_slugs("").is_empty());
        // Single-char windows are dropped; only the 2-word window survives.
        assert_eq!(candidate_slugs("a b"), vec!["a_b".to_string()]);
    }
}
