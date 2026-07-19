//! `KnowledgeGraphStore` trait: the backend-agnostic persistence surface for
//! the temporal knowledge graph (design:
//! docs/plans/2026-07-16-temporal-knowledge-graph-design.md).

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::kg::types::{EntityId, FactId, FactObject, FactSource, KgError, PredicateName};

#[derive(Debug, Clone)]
pub struct KgEntity {
    pub id: EntityId,
    pub user_id: String,
    pub name: String,
    pub slug: String,
    pub entity_type: String,
    pub properties: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct KgFact {
    pub id: FactId,
    pub user_id: String,
    pub subject_id: EntityId,
    pub predicate: PredicateName,
    pub object: FactObject,
    pub valid_from: Option<DateTime<Utc>>,
    pub valid_to: Option<DateTime<Utc>>,
    pub recorded_at: DateTime<Utc>,
    pub superseded_by: Option<FactId>,
    pub confidence: f32,
    pub source: FactSource,
    pub provenance: serde_json::Value,
}

/// Input for the atomic assert (see spec "Write semantics").
#[derive(Debug, Clone)]
pub struct AssertFact {
    pub user_id: String,
    pub subject_id: EntityId,
    pub predicate: PredicateName,
    pub object: FactObject,
    pub exclusive: bool,
    pub valid_from: Option<DateTime<Utc>>,
    pub confidence: f32,
    pub source: FactSource,
    pub provenance: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct AssertOutcome {
    pub fact_id: FactId,
    pub deduped: bool,
    pub superseded: Vec<FactId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactDirection {
    Outgoing,
    Incoming,
    Both,
}

#[derive(Debug, Clone, Default)]
pub struct KgStats {
    pub entities: i64,
    pub facts: i64,
    pub current_facts: i64,
    pub expired_facts: i64,
    pub top_predicates: Vec<(String, i64)>,
}

#[async_trait]
pub trait KnowledgeGraphStore: Send + Sync {
    async fn create_entity(
        &self,
        user_id: &str,
        name: &str,
        slug: &str,
        entity_type: &str,
        embedding: Option<&[f32]>,
    ) -> Result<KgEntity, KgError>;
    async fn find_entity_by_slug(
        &self,
        user_id: &str,
        slug: &str,
    ) -> Result<Option<KgEntity>, KgError>;
    async fn find_entity_by_alias(
        &self,
        user_id: &str,
        alias_slug: &str,
    ) -> Result<Option<KgEntity>, KgError>;
    async fn add_alias(
        &self,
        entity_id: EntityId,
        user_id: &str,
        alias: &str,
        alias_slug: &str,
    ) -> Result<(), KgError>;
    /// Entities ranked by cosine similarity to `embedding`; returns (entity, similarity).
    async fn entities_by_embedding(
        &self,
        user_id: &str,
        embedding: &[f32],
        limit: i64,
    ) -> Result<Vec<(KgEntity, f32)>, KgError>;
    async fn get_entity(&self, id: EntityId) -> Result<Option<KgEntity>, KgError>;
    /// The atomic dedup/supersede/insert described in the spec. Single transaction.
    async fn assert_fact(&self, input: AssertFact) -> Result<AssertOutcome, KgError>;
    /// Stamp valid_to on open facts matching subject(+predicate)(+object). No successor.
    async fn invalidate_facts(
        &self,
        user_id: &str,
        subject_id: EntityId,
        predicate: &PredicateName,
        object: Option<&FactObject>,
        ended: DateTime<Utc>,
    ) -> Result<Vec<FactId>, KgError>;
    async fn facts_for_entity(
        &self,
        user_id: &str,
        entity_id: EntityId,
        as_of: Option<DateTime<Utc>>,
        direction: FactDirection,
        include_expired: bool,
    ) -> Result<Vec<KgFact>, KgError>;
    async fn timeline(
        &self,
        user_id: &str,
        entity_id: Option<EntityId>,
        limit: i64,
    ) -> Result<Vec<KgFact>, KgError>;
    async fn stats(&self, user_id: &str) -> Result<KgStats, KgError>;
}
