//! PostgreSQL implementation of `KnowledgeGraphStore` (design:
//! docs/plans/2026-07-16-temporal-knowledge-graph-design.md).
//!
//! Kept separate from `postgres.rs` to avoid that file growing further
//! (per `.claude/rules/architecture.md` file-size budget).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use pgvector::Vector;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use crate::db::postgres::PgBackend;
use crate::kg::store::{
    AssertFact, AssertOutcome, FactDirection, KgEntity, KgFact, KgStats, KnowledgeGraphStore,
};
use crate::kg::types::{EntityId, FactId, FactObject, FactSource, KgError, PredicateName};

fn db_err(e: impl std::fmt::Display) -> KgError {
    KgError::Database {
        reason: e.to_string(),
    }
}

fn parse_fact_source(raw: &str) -> Result<FactSource, KgError> {
    match raw {
        "agent_tool" => Ok(FactSource::AgentTool),
        "auto_extract" => Ok(FactSource::AutoExtract),
        "import" => Ok(FactSource::Import),
        other => Err(KgError::Database {
            reason: format!("unknown fact source '{other}'"),
        }),
    }
}

fn row_to_entity(row: &Row) -> KgEntity {
    KgEntity {
        id: EntityId(row.get("id")),
        user_id: row.get("user_id"),
        name: row.get("name"),
        slug: row.get("slug"),
        entity_type: row.get("entity_type"),
        properties: row.get("properties"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

/// Columns must match the `SELECT` order used everywhere below.
const FACT_COLUMNS: &str = "id, user_id, subject_id, predicate, object_id, object_value, \
     valid_from, valid_to, recorded_at, superseded_by, confidence, source, provenance";

fn row_to_fact(row: &Row) -> Result<KgFact, KgError> {
    let object_id: Option<Uuid> = row.get("object_id");
    let object_value: Option<String> = row.get("object_value");
    let object = match (object_id, object_value) {
        (Some(id), None) => FactObject::Entity(EntityId(id)),
        (None, Some(v)) => FactObject::Literal(v),
        _ => {
            return Err(KgError::Database {
                reason: "fact row violates object XOR invariant".to_string(),
            });
        }
    };
    let predicate_raw: String = row.get("predicate");
    let source_raw: String = row.get("source");

    Ok(KgFact {
        id: FactId(row.get("id")),
        user_id: row.get("user_id"),
        subject_id: EntityId(row.get("subject_id")),
        predicate: PredicateName::new(predicate_raw)?,
        object,
        valid_from: row.get("valid_from"),
        valid_to: row.get("valid_to"),
        recorded_at: row.get("recorded_at"),
        superseded_by: row.get::<_, Option<Uuid>>("superseded_by").map(FactId),
        confidence: row.get("confidence"),
        source: parse_fact_source(&source_raw)?,
        provenance: row.get("provenance"),
    })
}

#[async_trait]
impl KnowledgeGraphStore for PgBackend {
    async fn create_entity(
        &self,
        user_id: &str,
        name: &str,
        slug: &str,
        entity_type: &str,
        embedding: Option<&[f32]>,
    ) -> Result<KgEntity, KgError> {
        let conn = self.pool().get().await.map_err(db_err)?;
        let embedding_vec = embedding.map(|e| Vector::from(e.to_vec()));
        let row = conn
            .query_one(
                r#"
                INSERT INTO kg_entities (user_id, name, slug, entity_type, embedding)
                VALUES ($1, $2, $3, $4, $5)
                RETURNING id, user_id, name, slug, entity_type, properties, created_at, updated_at
                "#,
                &[&user_id, &name, &slug, &entity_type, &embedding_vec],
            )
            .await
            .map_err(db_err)?;
        Ok(row_to_entity(&row))
    }

    async fn find_entity_by_slug(
        &self,
        user_id: &str,
        slug: &str,
    ) -> Result<Option<KgEntity>, KgError> {
        let conn = self.pool().get().await.map_err(db_err)?;
        let row = conn
            .query_opt(
                r#"
                SELECT id, user_id, name, slug, entity_type, properties, created_at, updated_at
                FROM kg_entities WHERE user_id = $1 AND slug = $2
                "#,
                &[&user_id, &slug],
            )
            .await
            .map_err(db_err)?;
        Ok(row.as_ref().map(row_to_entity))
    }

    async fn find_entity_by_alias(
        &self,
        user_id: &str,
        alias_slug: &str,
    ) -> Result<Option<KgEntity>, KgError> {
        let conn = self.pool().get().await.map_err(db_err)?;
        let row = conn
            .query_opt(
                r#"
                SELECT e.id, e.user_id, e.name, e.slug, e.entity_type, e.properties,
                       e.created_at, e.updated_at
                FROM kg_entities e
                JOIN kg_entity_aliases a ON a.entity_id = e.id
                WHERE a.user_id = $1 AND a.alias_slug = $2
                "#,
                &[&user_id, &alias_slug],
            )
            .await
            .map_err(db_err)?;
        Ok(row.as_ref().map(row_to_entity))
    }

    async fn add_alias(
        &self,
        entity_id: EntityId,
        user_id: &str,
        alias: &str,
        alias_slug: &str,
    ) -> Result<(), KgError> {
        let conn = self.pool().get().await.map_err(db_err)?;
        conn.execute(
            r#"
            INSERT INTO kg_entity_aliases (entity_id, user_id, alias, alias_slug)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (user_id, alias_slug) DO NOTHING
            "#,
            &[&entity_id.as_uuid(), &user_id, &alias, &alias_slug],
        )
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn entities_by_embedding(
        &self,
        user_id: &str,
        embedding: &[f32],
        limit: i64,
    ) -> Result<Vec<(KgEntity, f32)>, KgError> {
        let conn = self.pool().get().await.map_err(db_err)?;
        let embedding_vec = Vector::from(embedding.to_vec());
        let rows = conn
            .query(
                r#"
                SELECT id, user_id, name, slug, entity_type, properties, created_at, updated_at,
                       1 - (embedding <=> $2) AS similarity
                FROM kg_entities
                WHERE user_id = $1 AND embedding IS NOT NULL
                ORDER BY embedding <=> $2
                LIMIT $3
                "#,
                &[&user_id, &embedding_vec, &limit],
            )
            .await
            .map_err(db_err)?;
        Ok(rows
            .iter()
            .map(|r| (row_to_entity(r), r.get::<_, f64>("similarity") as f32))
            .collect())
    }

    async fn get_entity(&self, id: EntityId) -> Result<Option<KgEntity>, KgError> {
        let conn = self.pool().get().await.map_err(db_err)?;
        let row = conn
            .query_opt(
                r#"
                SELECT id, user_id, name, slug, entity_type, properties, created_at, updated_at
                FROM kg_entities WHERE id = $1
                "#,
                &[&id.as_uuid()],
            )
            .await
            .map_err(db_err)?;
        Ok(row.as_ref().map(row_to_entity))
    }

    async fn assert_fact(&self, input: AssertFact) -> Result<AssertOutcome, KgError> {
        let mut client = self.pool().get().await.map_err(db_err)?;
        let tx = client.transaction().await.map_err(db_err)?;

        let predicate_str = input.predicate.as_str();
        let subject_uuid = input.subject_id.as_uuid();

        // Lock the open facts for (user, subject, predicate) so a concurrent
        // assert can't race the dedup/supersede decision below.
        let rows = tx
            .query(
                r#"
                SELECT id, object_id, object_value
                FROM kg_facts
                WHERE user_id = $1 AND subject_id = $2 AND predicate = $3 AND valid_to IS NULL
                FOR UPDATE
                "#,
                &[&input.user_id, &subject_uuid, &predicate_str],
            )
            .await
            .map_err(db_err)?;

        let open_facts: Vec<(FactId, Option<Uuid>, Option<String>)> = rows
            .iter()
            .map(|row| {
                (
                    FactId(row.get("id")),
                    row.get("object_id"),
                    row.get("object_value"),
                )
            })
            .collect();

        let (new_object_id, new_object_value): (Option<Uuid>, Option<String>) = match &input.object
        {
            FactObject::Entity(id) => (Some(id.as_uuid()), None),
            FactObject::Literal(v) => (None, Some(v.clone())),
        };

        // Dedup: an identical open fact (same object) already exists.
        if let Some((existing_id, _, _)) = open_facts
            .iter()
            .find(|(_, oid, oval)| *oid == new_object_id && *oval == new_object_value)
        {
            let existing_id = *existing_id;
            tx.execute(
                r#"
                UPDATE kg_facts
                SET confidence = GREATEST(confidence, $1), provenance = provenance || $2
                WHERE id = $3
                "#,
                &[&input.confidence, &input.provenance, &existing_id.as_uuid()],
            )
            .await
            .map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            return Ok(AssertOutcome {
                fact_id: existing_id,
                deduped: true,
                superseded: Vec::new(),
            });
        }

        // Insert the new fact first so `superseded_by` can reference its id.
        let new_id = FactId::new_random();
        tx.execute(
            r#"
            INSERT INTO kg_facts
                (id, user_id, subject_id, predicate, object_id, object_value,
                 valid_from, confidence, source, provenance)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
            "#,
            &[
                &new_id.as_uuid(),
                &input.user_id,
                &subject_uuid,
                &predicate_str,
                &new_object_id,
                &new_object_value,
                &input.valid_from,
                &input.confidence,
                &input.source.as_str(),
                &input.provenance,
            ],
        )
        .await
        .map_err(db_err)?;

        let mut superseded = Vec::new();
        if input.exclusive && !open_facts.is_empty() {
            let ended = input.valid_from.unwrap_or_else(Utc::now);
            let open_ids: Vec<Uuid> = open_facts.iter().map(|(id, _, _)| id.as_uuid()).collect();
            tx.execute(
                r#"
                UPDATE kg_facts
                SET valid_to = $1, superseded_by = $2
                WHERE id = ANY($3)
                "#,
                &[&ended, &new_id.as_uuid(), &open_ids],
            )
            .await
            .map_err(db_err)?;
            superseded = open_facts.into_iter().map(|(id, _, _)| id).collect();
        }

        tx.commit().await.map_err(db_err)?;

        Ok(AssertOutcome {
            fact_id: new_id,
            deduped: false,
            superseded,
        })
    }

    async fn invalidate_facts(
        &self,
        user_id: &str,
        subject_id: EntityId,
        predicate: &PredicateName,
        object: Option<&FactObject>,
        ended: DateTime<Utc>,
    ) -> Result<Vec<FactId>, KgError> {
        let conn = self.pool().get().await.map_err(db_err)?;
        let predicate_str = predicate.as_str();
        let subject_uuid = subject_id.as_uuid();

        let rows = match object {
            Some(FactObject::Entity(id)) => {
                conn.query(
                    r#"
                    UPDATE kg_facts SET valid_to = $1
                    WHERE user_id = $2 AND subject_id = $3 AND predicate = $4
                      AND valid_to IS NULL AND object_id = $5
                    RETURNING id
                    "#,
                    &[
                        &ended,
                        &user_id,
                        &subject_uuid,
                        &predicate_str,
                        &id.as_uuid(),
                    ],
                )
                .await
            }
            Some(FactObject::Literal(v)) => {
                conn.query(
                    r#"
                    UPDATE kg_facts SET valid_to = $1
                    WHERE user_id = $2 AND subject_id = $3 AND predicate = $4
                      AND valid_to IS NULL AND object_value = $5
                    RETURNING id
                    "#,
                    &[&ended, &user_id, &subject_uuid, &predicate_str, v],
                )
                .await
            }
            None => {
                conn.query(
                    r#"
                    UPDATE kg_facts SET valid_to = $1
                    WHERE user_id = $2 AND subject_id = $3 AND predicate = $4
                      AND valid_to IS NULL
                    RETURNING id
                    "#,
                    &[&ended, &user_id, &subject_uuid, &predicate_str],
                )
                .await
            }
        }
        .map_err(db_err)?;

        Ok(rows.iter().map(|r| FactId(r.get("id"))).collect())
    }

    async fn facts_for_entity(
        &self,
        user_id: &str,
        entity_id: EntityId,
        as_of: Option<DateTime<Utc>>,
        direction: FactDirection,
        include_expired: bool,
    ) -> Result<Vec<KgFact>, KgError> {
        let conn = self.pool().get().await.map_err(db_err)?;
        let id = entity_id.as_uuid();

        let direction_clause = match direction {
            FactDirection::Outgoing => "subject_id = $1",
            FactDirection::Incoming => "object_id = $1",
            FactDirection::Both => "(subject_id = $1 OR object_id = $1)",
        };

        let mut sql = format!(
            "SELECT {FACT_COLUMNS} FROM kg_facts WHERE user_id = $2 AND {direction_clause}"
        );

        let mut params: Vec<&(dyn ToSql + Sync)> = vec![&id, &user_id];
        if let Some(as_of_ts) = as_of.as_ref() {
            // Point-in-time: valid at `as_of`, regardless of current state.
            sql.push_str(
                " AND (valid_from IS NULL OR valid_from <= $3) \
                 AND (valid_to IS NULL OR valid_to >= $3)",
            );
            params.push(as_of_ts);
        } else if !include_expired {
            // "Current" facts only.
            sql.push_str(" AND valid_to IS NULL");
        }
        sql.push_str(" ORDER BY recorded_at ASC");

        let rows = conn.query(&sql, &params).await.map_err(db_err)?;
        rows.iter().map(row_to_fact).collect()
    }

    async fn timeline(
        &self,
        user_id: &str,
        entity_id: Option<EntityId>,
        limit: i64,
    ) -> Result<Vec<KgFact>, KgError> {
        let conn = self.pool().get().await.map_err(db_err)?;

        let rows = match entity_id {
            Some(id) => {
                let sql = format!(
                    "SELECT {FACT_COLUMNS} FROM kg_facts \
                     WHERE user_id = $1 AND (subject_id = $2 OR object_id = $2) \
                     ORDER BY recorded_at DESC LIMIT $3"
                );
                conn.query(&sql, &[&user_id, &id.as_uuid(), &limit]).await
            }
            None => {
                let sql = format!(
                    "SELECT {FACT_COLUMNS} FROM kg_facts \
                     WHERE user_id = $1 ORDER BY recorded_at DESC LIMIT $2"
                );
                conn.query(&sql, &[&user_id, &limit]).await
            }
        }
        .map_err(db_err)?;

        rows.iter().map(row_to_fact).collect()
    }

    async fn stats(&self, user_id: &str) -> Result<KgStats, KgError> {
        let conn = self.pool().get().await.map_err(db_err)?;

        let row = conn
            .query_one(
                r#"
                SELECT
                    (SELECT COUNT(*) FROM kg_entities WHERE user_id = $1) AS entities,
                    COUNT(*) AS facts,
                    COUNT(*) FILTER (WHERE valid_to IS NULL) AS current_facts,
                    COUNT(*) FILTER (WHERE valid_to IS NOT NULL) AS expired_facts
                FROM kg_facts WHERE user_id = $1
                "#,
                &[&user_id],
            )
            .await
            .map_err(db_err)?;

        let top_rows = conn
            .query(
                r#"
                SELECT predicate, COUNT(*) AS count
                FROM kg_facts WHERE user_id = $1
                GROUP BY predicate ORDER BY count DESC LIMIT 10
                "#,
                &[&user_id],
            )
            .await
            .map_err(db_err)?;

        Ok(KgStats {
            entities: row.get("entities"),
            facts: row.get("facts"),
            current_facts: row.get("current_facts"),
            expired_facts: row.get("expired_facts"),
            top_predicates: top_rows
                .iter()
                .map(|r| (r.get("predicate"), r.get("count")))
                .collect(),
        })
    }
}
