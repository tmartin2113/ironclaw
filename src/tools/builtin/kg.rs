//! Knowledge-graph tools: temporal facts about entities.
//!
//! Write path: `kg_assert` (dedup/supersede-aware fact assertion) and
//! `kg_invalidate` (close open facts without a successor). Design:
//! docs/plans/2026-07-16-temporal-knowledge-graph-design.md.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::context::JobContext;
use crate::db::KnowledgeGraphStore;
use crate::kg::normalize::normalize_timestamp;
use crate::kg::resolution::EntityResolver;
use crate::kg::store::AssertFact;
use crate::kg::types::{FactObject, FactSource, KgError, PredicateName};
use crate::tools::tool::{Tool, ToolError, ToolOutput, ToolRateLimitConfig, require_str};

fn kg_err(e: KgError) -> ToolError {
    // KgError messages are user-safe (no paths, no internal identifiers
    // beyond the ids the tool returns anyway).
    ToolError::ExecutionFailed(format!("knowledge graph: {e}"))
}

fn parse_opt_timestamp(
    params: &serde_json::Value,
    name: &str,
) -> Result<Option<DateTime<Utc>>, ToolError> {
    match params.get(name).and_then(|v| v.as_str()) {
        Some(raw) => normalize_timestamp(raw)
            .map(Some)
            .map_err(|e| ToolError::InvalidParameters(e.to_string())),
        None => Ok(None),
    }
}

fn provenance_for(ctx: &JobContext) -> serde_json::Value {
    match ctx.conversation_id {
        Some(id) => serde_json::json!({ "conversation_id": id }),
        None => serde_json::json!({}),
    }
}

fn object_json(object: &FactObject) -> serde_json::Value {
    match object {
        FactObject::Entity(id) => serde_json::json!({ "kind": "entity", "id": id.to_string() }),
        FactObject::Literal(v) => serde_json::json!({ "kind": "literal", "value": v }),
    }
}

/// Shared dependencies for the KG tool family.
struct KgToolInner {
    store: Arc<dyn KnowledgeGraphStore>,
    resolver: Arc<EntityResolver>,
}

impl KgToolInner {
    /// Resolve the tool's `object` parameter: an existing entity name/alias
    /// resolves to that entity; anything else (or `object_is_literal: true`)
    /// is a literal value.
    async fn resolve_object(
        &self,
        user_id: &str,
        object: &str,
        is_literal: bool,
        create_entity_type: Option<&str>,
        create_if_missing: bool,
    ) -> Result<FactObject, ToolError> {
        if is_literal {
            return Ok(FactObject::Literal(object.to_string()));
        }
        if create_if_missing {
            let resolved = self
                .resolver
                .resolve_or_create(user_id, object, create_entity_type)
                .await
                .map_err(kg_err)?;
            Ok(FactObject::Entity(resolved.entity.id))
        } else {
            match self
                .resolver
                .resolve_existing(user_id, object)
                .await
                .map_err(kg_err)?
            {
                Some(entity) => Ok(FactObject::Entity(entity.id)),
                None => Ok(FactObject::Literal(object.to_string())),
            }
        }
    }
}

// ── kg_assert ──────────────────────────────────────────────────────

pub struct KgAssertTool {
    inner: KgToolInner,
}

impl KgAssertTool {
    pub fn new(store: Arc<dyn KnowledgeGraphStore>, resolver: Arc<EntityResolver>) -> Self {
        Self {
            inner: KgToolInner { store, resolver },
        }
    }
}

#[async_trait]
impl Tool for KgAssertTool {
    fn name(&self) -> &str {
        "kg_assert"
    }

    fn description(&self) -> &str {
        "Assert a fact in the temporal knowledge graph: subject-predicate-object \
         with optional validity window. Re-asserting an identical fact dedupes; \
         asserting with exclusive=true closes any other open fact for the same \
         subject+predicate (e.g. a host runs ONE primary model). Subjects and \
         entity objects are resolved by name (aliases and fuzzy matches \
         included) and created when new. Use object_is_literal=true for plain \
         values like '62 GiB'."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "subject": {
                    "type": "string",
                    "description": "Subject entity name (e.g. 'Prime Box'). Resolved or created."
                },
                "predicate": {
                    "type": "string",
                    "description": "Short snake_case verb phrase (e.g. runs_model, lives_in, status). Free text is normalized."
                },
                "object": {
                    "type": "string",
                    "description": "Object: an entity name, or a literal value when object_is_literal=true."
                },
                "object_is_literal": {
                    "type": "boolean",
                    "description": "Treat object as a plain value instead of an entity.",
                    "default": false
                },
                "entity_type": {
                    "type": "string",
                    "description": "Type hint for the subject when it has to be created (person|project|service|tool|host|place|org|concept|unknown)."
                },
                "object_entity_type": {
                    "type": "string",
                    "description": "Type hint for the object entity when it has to be created."
                },
                "exclusive": {
                    "type": "boolean",
                    "description": "True when the subject can have only ONE current value for this predicate; supersedes other open facts.",
                    "default": false
                },
                "valid_from": {
                    "type": "string",
                    "description": "When the fact became true: RFC3339, YYYY-MM-DD, YYYY-MM, or YYYY. Omit if unknown."
                },
                "confidence": {
                    "type": "number",
                    "description": "0.0-1.0 confidence in the fact.",
                    "default": 1.0
                }
            },
            "required": ["subject", "predicate", "object"]
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = Instant::now();
        let user_id = ctx.user_id.as_str();

        let subject = require_str(&params, "subject")?;
        let predicate_raw = require_str(&params, "predicate")?;
        let object_raw = require_str(&params, "object")?;
        let object_is_literal = params
            .get("object_is_literal")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let exclusive = params
            .get("exclusive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let confidence = params
            .get("confidence")
            .and_then(|v| v.as_f64())
            .unwrap_or(1.0)
            .clamp(0.0, 1.0) as f32;
        let entity_type = params.get("entity_type").and_then(|v| v.as_str());
        let object_entity_type = params.get("object_entity_type").and_then(|v| v.as_str());

        let predicate = PredicateName::new(predicate_raw)
            .map_err(|e| ToolError::InvalidParameters(e.to_string()))?;
        let valid_from = parse_opt_timestamp(&params, "valid_from")?;

        let subject_resolved = self
            .inner
            .resolver
            .resolve_or_create(user_id, subject, entity_type)
            .await
            .map_err(kg_err)?;
        let object = self
            .inner
            .resolve_object(
                user_id,
                object_raw,
                object_is_literal,
                object_entity_type,
                true,
            )
            .await?;

        let outcome = self
            .inner
            .store
            .assert_fact(AssertFact {
                user_id: user_id.to_string(),
                subject_id: subject_resolved.entity.id,
                predicate,
                object: object.clone(),
                exclusive,
                valid_from,
                confidence,
                source: FactSource::AgentTool,
                provenance: provenance_for(ctx),
            })
            .await
            .map_err(kg_err)?;

        Ok(ToolOutput::success(
            serde_json::json!({
                "fact_id": outcome.fact_id.to_string(),
                "deduped": outcome.deduped,
                "superseded": outcome
                    .superseded
                    .iter()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>(),
                "subject_id": subject_resolved.entity.id.to_string(),
                "subject_created": subject_resolved.created,
                "object": object_json(&object),
            }),
            start.elapsed(),
        ))
    }

    fn requires_sanitization(&self) -> bool {
        false // Output is our own DB content.
    }

    fn rate_limit_config(&self) -> Option<ToolRateLimitConfig> {
        Some(ToolRateLimitConfig::new(20, 200))
    }
}

// ── kg_invalidate ──────────────────────────────────────────────────

pub struct KgInvalidateTool {
    inner: KgToolInner,
}

impl KgInvalidateTool {
    pub fn new(store: Arc<dyn KnowledgeGraphStore>, resolver: Arc<EntityResolver>) -> Self {
        Self {
            inner: KgToolInner { store, resolver },
        }
    }
}

#[async_trait]
impl Tool for KgInvalidateTool {
    fn name(&self) -> &str {
        "kg_invalidate"
    }

    fn description(&self) -> &str {
        "Close open knowledge-graph facts (mark them no longer true) without \
         asserting a replacement. Matches subject+predicate, optionally \
         narrowed to a specific object. WARNING: omitting 'object' closes ALL \
         open facts for that subject+predicate."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "subject": {
                    "type": "string",
                    "description": "Subject entity name."
                },
                "predicate": {
                    "type": "string",
                    "description": "Predicate to close (snake_case; free text is normalized)."
                },
                "object": {
                    "type": "string",
                    "description": "Only close the fact with this object (entity name or literal). Omit to close ALL open facts for subject+predicate."
                },
                "ended": {
                    "type": "string",
                    "description": "When the fact stopped being true (RFC3339 or partial date). Defaults to now."
                }
            },
            "required": ["subject", "predicate"]
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = Instant::now();
        let user_id = ctx.user_id.as_str();

        let subject = require_str(&params, "subject")?;
        let predicate_raw = require_str(&params, "predicate")?;
        let predicate = PredicateName::new(predicate_raw)
            .map_err(|e| ToolError::InvalidParameters(e.to_string()))?;
        let ended = parse_opt_timestamp(&params, "ended")?.unwrap_or_else(Utc::now);

        // Never create entities on the invalidation path: an unknown subject
        // has no open facts by definition.
        let Some(subject_entity) = self
            .inner
            .resolver
            .resolve_existing(user_id, subject)
            .await
            .map_err(kg_err)?
        else {
            return Ok(ToolOutput::success(
                serde_json::json!({ "closed": [], "note": "unknown subject" }),
                start.elapsed(),
            ));
        };

        let object = match params.get("object").and_then(|v| v.as_str()) {
            Some(raw) => Some(
                self.inner
                    .resolve_object(user_id, raw, false, None, false)
                    .await?,
            ),
            None => None,
        };

        let closed = self
            .inner
            .store
            .invalidate_facts(
                user_id,
                subject_entity.id,
                &predicate,
                object.as_ref(),
                ended,
            )
            .await
            .map_err(kg_err)?;

        Ok(ToolOutput::success(
            serde_json::json!({
                "closed": closed.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
            }),
            start.elapsed(),
        ))
    }

    fn requires_sanitization(&self) -> bool {
        false // Output is our own DB content.
    }

    fn rate_limit_config(&self) -> Option<ToolRateLimitConfig> {
        Some(ToolRateLimitConfig::new(20, 200))
    }
}

// ── read path ──────────────────────────────────────────────────────

impl KgToolInner {
    /// Render a fact for tool output. Entity objects are shown by name when
    /// resolvable (falling back to the id) so the model never has to join.
    async fn fact_json(&self, fact: &crate::kg::store::KgFact) -> serde_json::Value {
        let object = match &fact.object {
            FactObject::Entity(id) => {
                let name = self
                    .store
                    .get_entity(*id)
                    .await
                    .ok()
                    .flatten()
                    .map(|e| e.name);
                serde_json::json!({
                    "kind": "entity",
                    "id": id.to_string(),
                    "name": name,
                })
            }
            FactObject::Literal(v) => serde_json::json!({ "kind": "literal", "value": v }),
        };
        serde_json::json!({
            "fact_id": fact.id.to_string(),
            "subject_id": fact.subject_id.to_string(),
            "predicate": fact.predicate.as_str(),
            "object": object,
            "valid_from": fact.valid_from.map(|t| t.to_rfc3339()),
            "valid_to": fact.valid_to.map(|t| t.to_rfc3339()),
            "recorded_at": fact.recorded_at.to_rfc3339(),
            "superseded_by": fact.superseded_by.map(|id| id.to_string()),
            "current": fact.valid_to.is_none(),
            "confidence": fact.confidence,
            "source": fact.source.as_str(),
        })
    }
}

pub struct KgQueryTool {
    inner: KgToolInner,
}

impl KgQueryTool {
    pub fn new(store: Arc<dyn KnowledgeGraphStore>, resolver: Arc<EntityResolver>) -> Self {
        Self {
            inner: KgToolInner { store, resolver },
        }
    }
}

#[async_trait]
impl Tool for KgQueryTool {
    fn name(&self) -> &str {
        "kg_query"
    }

    fn description(&self) -> &str {
        "Query the temporal knowledge graph for facts about an entity. \
         Defaults to currently-true facts; pass as_of for a point-in-time \
         view ('what was true last March') or include_expired for full \
         history. Unknown entities return an empty result, not an error."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "entity": {
                    "type": "string",
                    "description": "Entity name or alias to look up."
                },
                "as_of": {
                    "type": "string",
                    "description": "Point-in-time filter: RFC3339 or partial date (YYYY[-MM[-DD]])."
                },
                "direction": {
                    "type": "string",
                    "enum": ["outgoing", "incoming", "both"],
                    "description": "Facts where the entity is the subject (outgoing), the object (incoming), or either.",
                    "default": "both"
                },
                "include_expired": {
                    "type": "boolean",
                    "description": "Include facts that are no longer true.",
                    "default": false
                }
            },
            "required": ["entity"]
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = Instant::now();
        let user_id = ctx.user_id.as_str();

        let entity_name = require_str(&params, "entity")?;
        let as_of = parse_opt_timestamp(&params, "as_of")?;
        let include_expired = params
            .get("include_expired")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let direction = match params
            .get("direction")
            .and_then(|v| v.as_str())
            .unwrap_or("both")
        {
            "outgoing" => crate::kg::store::FactDirection::Outgoing,
            "incoming" => crate::kg::store::FactDirection::Incoming,
            "both" => crate::kg::store::FactDirection::Both,
            other => {
                return Err(ToolError::InvalidParameters(format!(
                    "direction must be outgoing|incoming|both, got '{other}'"
                )));
            }
        };

        // Read path never creates entities.
        let Some(entity) = self
            .inner
            .resolver
            .resolve_existing(user_id, entity_name)
            .await
            .map_err(kg_err)?
        else {
            return Ok(ToolOutput::success(
                serde_json::json!({ "entity": null, "facts": [], "count": 0 }),
                start.elapsed(),
            ));
        };

        let facts = self
            .inner
            .store
            .facts_for_entity(user_id, entity.id, as_of, direction, include_expired)
            .await
            .map_err(kg_err)?;

        let mut rendered = Vec::with_capacity(facts.len());
        for fact in &facts {
            rendered.push(self.inner.fact_json(fact).await);
        }

        Ok(ToolOutput::success(
            serde_json::json!({
                "entity": {
                    "id": entity.id.to_string(),
                    "name": entity.name,
                    "type": entity.entity_type,
                },
                "facts": rendered,
                "count": facts.len(),
            }),
            start.elapsed(),
        ))
    }

    fn requires_sanitization(&self) -> bool {
        false // Output is our own DB content.
    }

    fn rate_limit_config(&self) -> Option<ToolRateLimitConfig> {
        Some(ToolRateLimitConfig::new(20, 200))
    }
}

pub struct KgTimelineTool {
    inner: KgToolInner,
}

impl KgTimelineTool {
    pub fn new(store: Arc<dyn KnowledgeGraphStore>, resolver: Arc<EntityResolver>) -> Self {
        Self {
            inner: KgToolInner { store, resolver },
        }
    }
}

#[async_trait]
impl Tool for KgTimelineTool {
    fn name(&self) -> &str {
        "kg_timeline"
    }

    fn description(&self) -> &str {
        "Show knowledge-graph facts in reverse-chronological order of when \
         they were learned (newest first), optionally scoped to one entity. \
         Includes superseded facts with their supersession links — useful for \
         'how did X change over time'."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "entity": {
                    "type": "string",
                    "description": "Entity name or alias to scope to. Omit for the whole graph."
                },
                "limit": {
                    "type": "number",
                    "description": "Maximum rows to return.",
                    "default": 50
                }
            },
            "required": []
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = Instant::now();
        let user_id = ctx.user_id.as_str();

        let limit = params
            .get("limit")
            .and_then(|v| v.as_i64())
            .unwrap_or(50)
            .clamp(1, 500);

        let entity_id = match params.get("entity").and_then(|v| v.as_str()) {
            Some(name) => {
                match self
                    .inner
                    .resolver
                    .resolve_existing(user_id, name)
                    .await
                    .map_err(kg_err)?
                {
                    Some(entity) => Some(entity.id),
                    None => {
                        return Ok(ToolOutput::success(
                            serde_json::json!({ "facts": [], "count": 0, "note": "unknown entity" }),
                            start.elapsed(),
                        ));
                    }
                }
            }
            None => None,
        };

        let facts = self
            .inner
            .store
            .timeline(user_id, entity_id, limit)
            .await
            .map_err(kg_err)?;

        let mut rendered = Vec::with_capacity(facts.len());
        for fact in &facts {
            rendered.push(self.inner.fact_json(fact).await);
        }

        Ok(ToolOutput::success(
            serde_json::json!({ "facts": rendered, "count": facts.len() }),
            start.elapsed(),
        ))
    }

    fn requires_sanitization(&self) -> bool {
        false // Output is our own DB content.
    }

    fn rate_limit_config(&self) -> Option<ToolRateLimitConfig> {
        Some(ToolRateLimitConfig::new(20, 200))
    }
}

pub struct KgStatsTool {
    store: Arc<dyn KnowledgeGraphStore>,
}

impl KgStatsTool {
    pub fn new(store: Arc<dyn KnowledgeGraphStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for KgStatsTool {
    fn name(&self) -> &str {
        "kg_stats"
    }

    fn description(&self) -> &str {
        "Summarize the temporal knowledge graph: entity and fact counts, \
         current vs expired facts, and the most-used predicates."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {}, "required": [] })
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = Instant::now();
        let stats = self
            .store
            .stats(ctx.user_id.as_str())
            .await
            .map_err(kg_err)?;

        Ok(ToolOutput::success(
            serde_json::json!({
                "entities": stats.entities,
                "facts": stats.facts,
                "current_facts": stats.current_facts,
                "expired_facts": stats.expired_facts,
                "top_predicates": stats
                    .top_predicates
                    .iter()
                    .map(|(p, c)| serde_json::json!({ "predicate": p, "count": c }))
                    .collect::<Vec<_>>(),
            }),
            start.elapsed(),
        ))
    }

    fn requires_sanitization(&self) -> bool {
        false // Output is our own DB content.
    }

    fn rate_limit_config(&self) -> Option<ToolRateLimitConfig> {
        Some(ToolRateLimitConfig::new(20, 200))
    }
}
