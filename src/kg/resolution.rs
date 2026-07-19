//! Entity resolution: map a free-text surface form ("the prime machine") to a
//! canonical `KgEntity`, creating one only when nothing plausible exists.
//!
//! Resolution order (design doc "Entity resolution"):
//! 1. exact slug match
//! 2. alias match
//! 3. embedding similarity >= [`SIMILARITY_THRESHOLD`] (records the surface
//!    form as a new alias on the matched entity)
//! 4. create (entity type defaults to `"unknown"`)

use std::sync::Arc;

use ironclaw_embeddings::EmbeddingProvider;

use crate::db::KnowledgeGraphStore;
use crate::kg::normalize::slugify;
use crate::kg::store::KgEntity;
use crate::kg::types::KgError;

/// Minimum cosine similarity for an embedding-based match.
pub const SIMILARITY_THRESHOLD: f32 = 0.85;

/// How many nearest entities to consider for an embedding match.
const EMBEDDING_CANDIDATES: i64 = 5;

pub struct EntityResolver {
    store: Arc<dyn KnowledgeGraphStore>,
    embeddings: Option<Arc<dyn EmbeddingProvider>>,
}

pub struct Resolved {
    pub entity: KgEntity,
    pub created: bool,
}

impl EntityResolver {
    pub fn new(
        store: Arc<dyn KnowledgeGraphStore>,
        embeddings: Option<Arc<dyn EmbeddingProvider>>,
    ) -> Self {
        Self { store, embeddings }
    }

    /// Embed the canonical resolution text for an entity name/type pair.
    ///
    /// Embedding failures degrade to `None` (resolution proceeds without the
    /// vector) instead of failing the write path.
    async fn try_embed(&self, name: &str, entity_type: &str) -> Option<Vec<f32>> {
        let provider = self.embeddings.as_ref()?;
        let text = format!("{name} ({entity_type})");
        match provider.embed(&text).await {
            Ok(v) => Some(v),
            Err(e) => {
                // silent-ok: embedding enrichment; a degraded (vector-less)
                // entity beats a failed fact write. Backfillable later.
                tracing::debug!("kg: embedding failed for '{text}': {e}");
                None
            }
        }
    }

    /// Resolve WITHOUT creating: slug -> alias -> miss returns `None`.
    ///
    /// Read paths (queries, invalidation matching) use this so a lookup of an
    /// unknown name never mints a phantom entity. No embedding step: SQL only.
    pub async fn resolve_existing(
        &self,
        user_id: &str,
        name: &str,
    ) -> Result<Option<KgEntity>, KgError> {
        let slug = slugify(name);
        if let Some(entity) = self.store.find_entity_by_slug(user_id, &slug).await? {
            return Ok(Some(entity));
        }
        self.store.find_entity_by_alias(user_id, &slug).await
    }

    /// slug -> alias -> embedding >= threshold (records surface form as a new
    /// alias) -> create.
    pub async fn resolve_or_create(
        &self,
        user_id: &str,
        name: &str,
        entity_type: Option<&str>,
    ) -> Result<Resolved, KgError> {
        let slug = slugify(name);
        if let Some(entity) = self.store.find_entity_by_slug(user_id, &slug).await? {
            return Ok(Resolved {
                entity,
                created: false,
            });
        }
        if let Some(entity) = self.store.find_entity_by_alias(user_id, &slug).await? {
            return Ok(Resolved {
                entity,
                created: false,
            });
        }

        let ty = entity_type.unwrap_or("unknown");
        let embedding = self.try_embed(name, ty).await;

        if let Some(query) = embedding.as_deref() {
            let candidates = self
                .store
                .entities_by_embedding(user_id, query, EMBEDDING_CANDIDATES)
                .await?;
            if let Some((entity, similarity)) = candidates.into_iter().next()
                && similarity >= SIMILARITY_THRESHOLD
            {
                // Remember this surface form so the next resolution is a
                // cheap alias hit instead of an embedding call.
                self.store
                    .add_alias(entity.id, user_id, name, &slug)
                    .await?;
                return Ok(Resolved {
                    entity,
                    created: false,
                });
            }
        }

        let entity = self
            .store
            .create_entity(user_id, name, &slug, ty, embedding.as_deref())
            .await?;
        Ok(Resolved {
            entity,
            created: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use ironclaw_embeddings::EmbeddingError;

    use super::*;
    use crate::kg::store::{AssertFact, AssertOutcome, FactDirection, KgFact, KgStats};
    use crate::kg::types::{EntityId, FactId, FactObject, PredicateName};

    /// In-memory store: only the four methods resolution touches are real.
    #[derive(Default)]
    struct MockKgStore {
        entities: Mutex<Vec<KgEntity>>,
        aliases: Mutex<HashMap<String, EntityId>>, // alias_slug -> entity
        embeddings: Mutex<HashMap<String, Vec<f32>>>, // entity slug -> vector
    }

    #[async_trait]
    impl KnowledgeGraphStore for MockKgStore {
        async fn create_entity(
            &self,
            user_id: &str,
            name: &str,
            slug: &str,
            entity_type: &str,
            embedding: Option<&[f32]>,
        ) -> Result<KgEntity, KgError> {
            let entity = KgEntity {
                id: EntityId::new_random(),
                user_id: user_id.to_string(),
                name: name.to_string(),
                slug: slug.to_string(),
                entity_type: entity_type.to_string(),
                properties: serde_json::json!({}),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };
            if let Some(e) = embedding {
                self.embeddings
                    .lock()
                    .unwrap()
                    .insert(slug.to_string(), e.to_vec());
            }
            self.entities.lock().unwrap().push(entity.clone());
            Ok(entity)
        }

        async fn find_entity_by_slug(
            &self,
            _user_id: &str,
            slug: &str,
        ) -> Result<Option<KgEntity>, KgError> {
            Ok(self
                .entities
                .lock()
                .unwrap()
                .iter()
                .find(|e| e.slug == slug)
                .cloned())
        }

        async fn find_entity_by_alias(
            &self,
            _user_id: &str,
            alias_slug: &str,
        ) -> Result<Option<KgEntity>, KgError> {
            let id = self.aliases.lock().unwrap().get(alias_slug).copied();
            Ok(id.and_then(|id| {
                self.entities
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|e| e.id == id)
                    .cloned()
            }))
        }

        async fn add_alias(
            &self,
            entity_id: EntityId,
            _user_id: &str,
            _alias: &str,
            alias_slug: &str,
        ) -> Result<(), KgError> {
            self.aliases
                .lock()
                .unwrap()
                .insert(alias_slug.to_string(), entity_id);
            Ok(())
        }

        async fn entities_by_embedding(
            &self,
            _user_id: &str,
            embedding: &[f32],
            limit: i64,
        ) -> Result<Vec<(KgEntity, f32)>, KgError> {
            fn cosine(a: &[f32], b: &[f32]) -> f32 {
                let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
                let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
                let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
                if na == 0.0 || nb == 0.0 {
                    0.0
                } else {
                    dot / (na * nb)
                }
            }
            let vectors = self.embeddings.lock().unwrap().clone();
            let mut scored: Vec<(KgEntity, f32)> = self
                .entities
                .lock()
                .unwrap()
                .iter()
                .filter_map(|e| {
                    vectors
                        .get(&e.slug)
                        .map(|v| (e.clone(), cosine(embedding, v)))
                })
                .collect();
            scored.sort_by(|a, b| b.1.total_cmp(&a.1));
            scored.truncate(limit as usize);
            Ok(scored)
        }

        async fn get_entity(&self, _id: EntityId) -> Result<Option<KgEntity>, KgError> {
            unimplemented!("not used by resolution")
        }

        async fn assert_fact(&self, _input: AssertFact) -> Result<AssertOutcome, KgError> {
            unimplemented!("not used by resolution")
        }

        async fn invalidate_facts(
            &self,
            _user_id: &str,
            _subject_id: EntityId,
            _predicate: &PredicateName,
            _object: Option<&FactObject>,
            _ended: DateTime<Utc>,
        ) -> Result<Vec<FactId>, KgError> {
            unimplemented!("not used by resolution")
        }

        async fn facts_for_entity(
            &self,
            _user_id: &str,
            _entity_id: EntityId,
            _as_of: Option<DateTime<Utc>>,
            _direction: FactDirection,
            _include_expired: bool,
        ) -> Result<Vec<KgFact>, KgError> {
            unimplemented!("not used by resolution")
        }

        async fn timeline(
            &self,
            _user_id: &str,
            _entity_id: Option<EntityId>,
            _limit: i64,
        ) -> Result<Vec<KgFact>, KgError> {
            unimplemented!("not used by resolution")
        }

        async fn stats(&self, _user_id: &str) -> Result<KgStats, KgError> {
            unimplemented!("not used by resolution")
        }
    }

    /// Fixed vectors keyed by input text; unknown inputs get an orthogonal
    /// vector so they never cross the similarity threshold.
    struct MockEmbeddings {
        vectors: HashMap<String, Vec<f32>>,
    }

    #[async_trait]
    impl EmbeddingProvider for MockEmbeddings {
        fn dimension(&self) -> usize {
            3
        }
        fn model_name(&self) -> &str {
            "mock"
        }
        fn max_input_length(&self) -> usize {
            1024
        }
        async fn embed(&self, text: &str) -> Result<Vec<f32>, EmbeddingError> {
            Ok(self
                .vectors
                .get(text)
                .cloned()
                .unwrap_or_else(|| vec![0.0, 0.0, 1.0]))
        }
    }

    fn resolver_with(store: Arc<MockKgStore>, vectors: &[(&str, [f32; 3])]) -> EntityResolver {
        let embeddings = MockEmbeddings {
            vectors: vectors
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_vec()))
                .collect(),
        };
        EntityResolver::new(store, Some(Arc::new(embeddings)))
    }

    #[tokio::test]
    async fn exact_slug_hit_does_not_create() {
        let store = Arc::new(MockKgStore::default());
        store
            .create_entity("u", "Prime Box", "prime_box", "host", None)
            .await
            .unwrap();
        let resolver = EntityResolver::new(Arc::clone(&store) as _, None);

        let r = resolver
            .resolve_or_create("u", "Prime Box", None)
            .await
            .unwrap();
        assert!(!r.created);
        assert_eq!(r.entity.slug, "prime_box");
        assert_eq!(store.entities.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn alias_hit_resolves_to_canonical_entity() {
        let store = Arc::new(MockKgStore::default());
        let canonical = store
            .create_entity("u", "Prime Box", "prime_box", "host", None)
            .await
            .unwrap();
        store
            .add_alias(canonical.id, "u", "the prime machine", "the_prime_machine")
            .await
            .unwrap();
        let resolver = EntityResolver::new(Arc::clone(&store) as _, None);

        let r = resolver
            .resolve_or_create("u", "The Prime Machine", None)
            .await
            .unwrap();
        assert!(!r.created);
        assert_eq!(r.entity.id, canonical.id);
    }

    #[tokio::test]
    async fn embedding_hit_records_alias_and_returns_existing() {
        let store = Arc::new(MockKgStore::default());
        store
            .create_entity(
                "u",
                "Prime Box",
                "prime_box",
                "host",
                Some(&[1.0, 0.0, 0.0]),
            )
            .await
            .unwrap();
        // "prime desktop (unknown)" embeds very close to the stored vector.
        let resolver = resolver_with(
            Arc::clone(&store),
            &[("prime desktop (unknown)", [0.99, 0.05, 0.0])],
        );

        let r = resolver
            .resolve_or_create("u", "prime desktop", None)
            .await
            .unwrap();
        assert!(!r.created);
        assert_eq!(r.entity.slug, "prime_box");
        // The surface form is now an alias for the canonical entity.
        assert!(store.aliases.lock().unwrap().contains_key("prime_desktop"));
        assert_eq!(store.entities.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn resolve_existing_never_creates() {
        let store = Arc::new(MockKgStore::default());
        let canonical = store
            .create_entity("u", "Prime Box", "prime_box", "host", None)
            .await
            .unwrap();
        store
            .add_alias(canonical.id, "u", "the prime machine", "the_prime_machine")
            .await
            .unwrap();
        let resolver = EntityResolver::new(Arc::clone(&store) as _, None);

        let by_slug = resolver.resolve_existing("u", "Prime Box").await.unwrap();
        assert_eq!(by_slug.map(|e| e.id), Some(canonical.id));
        let by_alias = resolver
            .resolve_existing("u", "the prime machine")
            .await
            .unwrap();
        assert_eq!(by_alias.map(|e| e.id), Some(canonical.id));
        let miss = resolver.resolve_existing("u", "nonexistent").await.unwrap();
        assert!(miss.is_none());
        assert_eq!(store.entities.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn no_match_creates_with_default_type() {
        let store = Arc::new(MockKgStore::default());
        store
            .create_entity(
                "u",
                "Prime Box",
                "prime_box",
                "host",
                Some(&[1.0, 0.0, 0.0]),
            )
            .await
            .unwrap();
        // Orthogonal vector: similarity 0 -> falls through to create.
        let resolver = resolver_with(
            Arc::clone(&store),
            &[("snflwr api (unknown)", [0.0, 1.0, 0.0])],
        );

        let r = resolver
            .resolve_or_create("u", "snflwr api", None)
            .await
            .unwrap();
        assert!(r.created);
        assert_eq!(r.entity.slug, "snflwr_api");
        assert_eq!(r.entity.entity_type, "unknown");
        assert_eq!(store.entities.lock().unwrap().len(), 2);
    }
}
