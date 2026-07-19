//! libSQL implementation of `KnowledgeGraphStore` (design:
//! docs/plans/2026-07-16-temporal-knowledge-graph-design.md).
//!
//! Dialect mapping vs `src/db/postgres_kg.rs`: UUID -> TEXT, TIMESTAMPTZ ->
//! TEXT RFC3339 (written with `fmt_ts`, so lexicographic comparison in SQL is
//! valid), JSONB -> TEXT, VECTOR -> BLOB of little-endian f32s with cosine
//! similarity computed in Rust (entity counts per user are small).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::db::libsql::{LibSqlBackend, fmt_opt_ts, fmt_ts, get_json, get_opt_ts, get_ts};
use crate::kg::store::{
    AssertFact, AssertOutcome, FactDirection, KgEntity, KgFact, KgStats, KnowledgeGraphStore,
};
use crate::kg::types::{EntityId, FactId, FactObject, FactSource, KgError, PredicateName};

fn db_err(e: impl std::fmt::Display) -> KgError {
    KgError::Database {
        reason: e.to_string(),
    }
}

fn parse_uuid(raw: &str, what: &str) -> Result<Uuid, KgError> {
    Uuid::parse_str(raw).map_err(|e| KgError::Database {
        reason: format!("invalid {what} uuid '{raw}': {e}"),
    })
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

fn embedding_to_blob(embedding: &[f32]) -> Vec<u8> {
    embedding.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn blob_to_embedding(blob: &[u8]) -> Vec<f32> {
    blob.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

/// Column order shared by every entity SELECT below.
const ENTITY_COLUMNS: &str =
    "id, user_id, name, slug, entity_type, properties, created_at, updated_at";

fn row_to_entity(row: &libsql::Row) -> Result<KgEntity, KgError> {
    let id_raw: String = row.get(0).map_err(db_err)?;
    Ok(KgEntity {
        id: EntityId(parse_uuid(&id_raw, "entity")?),
        user_id: row.get(1).map_err(db_err)?,
        name: row.get(2).map_err(db_err)?,
        slug: row.get(3).map_err(db_err)?,
        entity_type: row.get(4).map_err(db_err)?,
        properties: get_json(row, 5),
        created_at: get_ts(row, 6),
        updated_at: get_ts(row, 7),
    })
}

/// Column order shared by every fact SELECT below.
const FACT_COLUMNS: &str = "id, user_id, subject_id, predicate, object_id, object_value, \
     valid_from, valid_to, recorded_at, superseded_by, confidence, source, provenance";

fn row_to_fact(row: &libsql::Row) -> Result<KgFact, KgError> {
    let id_raw: String = row.get(0).map_err(db_err)?;
    let subject_raw: String = row.get(2).map_err(db_err)?;
    let predicate_raw: String = row.get(3).map_err(db_err)?;
    let object_id_raw: Option<String> = row.get(4).map_err(db_err)?;
    let object_value: Option<String> = row.get(5).map_err(db_err)?;
    let superseded_raw: Option<String> = row.get(9).map_err(db_err)?;
    let confidence: f64 = row.get(10).map_err(db_err)?;
    let source_raw: String = row.get(11).map_err(db_err)?;

    let object = match (object_id_raw, object_value) {
        (Some(id), None) => FactObject::Entity(EntityId(parse_uuid(&id, "object")?)),
        (None, Some(v)) => FactObject::Literal(v),
        _ => {
            return Err(KgError::Database {
                reason: "fact row violates object XOR invariant".to_string(),
            });
        }
    };

    Ok(KgFact {
        id: FactId(parse_uuid(&id_raw, "fact")?),
        user_id: row.get(1).map_err(db_err)?,
        subject_id: EntityId(parse_uuid(&subject_raw, "subject")?),
        predicate: PredicateName::new(predicate_raw)?,
        object,
        valid_from: get_opt_ts(row, 6),
        valid_to: get_opt_ts(row, 7),
        recorded_at: get_ts(row, 8),
        superseded_by: superseded_raw
            .map(|s| parse_uuid(&s, "superseded_by").map(FactId))
            .transpose()?,
        confidence: confidence as f32,
        source: parse_fact_source(&source_raw)?,
        provenance: get_json(row, 12),
    })
}

fn object_columns(object: &FactObject) -> (libsql::Value, libsql::Value) {
    match object {
        FactObject::Entity(id) => (
            libsql::Value::Text(id.as_uuid().to_string()),
            libsql::Value::Null,
        ),
        FactObject::Literal(v) => (libsql::Value::Null, libsql::Value::Text(v.clone())),
    }
}

#[async_trait]
impl KnowledgeGraphStore for LibSqlBackend {
    async fn create_entity(
        &self,
        user_id: &str,
        name: &str,
        slug: &str,
        entity_type: &str,
        embedding: Option<&[f32]>,
    ) -> Result<KgEntity, KgError> {
        let conn = self.connect().await.map_err(db_err)?;
        let id = EntityId::new_random();
        let now = Utc::now();
        let embedding_val = match embedding {
            Some(e) => libsql::Value::Blob(embedding_to_blob(e)),
            None => libsql::Value::Null,
        };
        conn.execute(
            "INSERT INTO kg_entities \
                (id, user_id, name, slug, entity_type, properties, embedding, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, '{}', ?6, ?7, ?7)",
            libsql::params![
                id.as_uuid().to_string(),
                user_id,
                name,
                slug,
                entity_type,
                embedding_val,
                fmt_ts(&now),
            ],
        )
        .await
        .map_err(db_err)?;

        Ok(KgEntity {
            id,
            user_id: user_id.to_string(),
            name: name.to_string(),
            slug: slug.to_string(),
            entity_type: entity_type.to_string(),
            properties: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        })
    }

    async fn find_entity_by_slug(
        &self,
        user_id: &str,
        slug: &str,
    ) -> Result<Option<KgEntity>, KgError> {
        let conn = self.connect().await.map_err(db_err)?;
        let sql =
            format!("SELECT {ENTITY_COLUMNS} FROM kg_entities WHERE user_id = ?1 AND slug = ?2");
        let mut rows = conn
            .query(&sql, libsql::params![user_id, slug])
            .await
            .map_err(db_err)?;
        match rows.next().await.map_err(db_err)? {
            Some(row) => Ok(Some(row_to_entity(&row)?)),
            None => Ok(None),
        }
    }

    async fn find_entity_by_alias(
        &self,
        user_id: &str,
        alias_slug: &str,
    ) -> Result<Option<KgEntity>, KgError> {
        let conn = self.connect().await.map_err(db_err)?;
        let sql = "SELECT e.id, e.user_id, e.name, e.slug, e.entity_type, e.properties, \
                    e.created_at, e.updated_at \
             FROM kg_entities e \
             JOIN kg_entity_aliases a ON a.entity_id = e.id \
             WHERE a.user_id = ?1 AND a.alias_slug = ?2";
        let mut rows = conn
            .query(sql, libsql::params![user_id, alias_slug])
            .await
            .map_err(db_err)?;
        match rows.next().await.map_err(db_err)? {
            Some(row) => Ok(Some(row_to_entity(&row)?)),
            None => Ok(None),
        }
    }

    async fn add_alias(
        &self,
        entity_id: EntityId,
        user_id: &str,
        alias: &str,
        alias_slug: &str,
    ) -> Result<(), KgError> {
        let conn = self.connect().await.map_err(db_err)?;
        conn.execute(
            "INSERT INTO kg_entity_aliases (id, entity_id, user_id, alias, alias_slug, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT (user_id, alias_slug) DO NOTHING",
            libsql::params![
                Uuid::new_v4().to_string(),
                entity_id.as_uuid().to_string(),
                user_id,
                alias,
                alias_slug,
                fmt_ts(&Utc::now()),
            ],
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
        let conn = self.connect().await.map_err(db_err)?;
        // Entity counts per user are small: fetch all embedded entities and
        // rank by cosine in Rust (same fallback the workspace vector search
        // uses when no index is available).
        let sql = format!(
            "SELECT {ENTITY_COLUMNS}, embedding FROM kg_entities \
             WHERE user_id = ?1 AND embedding IS NOT NULL"
        );
        let mut rows = conn
            .query(&sql, libsql::params![user_id])
            .await
            .map_err(db_err)?;

        let mut scored: Vec<(KgEntity, f32)> = Vec::new();
        while let Some(row) = rows.next().await.map_err(db_err)? {
            let entity = row_to_entity(&row)?;
            let blob: Vec<u8> = row.get(8).map_err(db_err)?;
            let stored = blob_to_embedding(&blob);
            scored.push((entity, cosine_similarity(embedding, &stored)));
        }
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(usize::try_from(limit.max(0)).unwrap_or(0));
        Ok(scored)
    }

    async fn get_entity(&self, id: EntityId) -> Result<Option<KgEntity>, KgError> {
        let conn = self.connect().await.map_err(db_err)?;
        let sql = format!("SELECT {ENTITY_COLUMNS} FROM kg_entities WHERE id = ?1");
        let mut rows = conn
            .query(&sql, libsql::params![id.as_uuid().to_string()])
            .await
            .map_err(db_err)?;
        match rows.next().await.map_err(db_err)? {
            Some(row) => Ok(Some(row_to_entity(&row)?)),
            None => Ok(None),
        }
    }

    async fn assert_fact(&self, input: AssertFact) -> Result<AssertOutcome, KgError> {
        let conn = self.connect().await.map_err(db_err)?;
        let tx = conn.transaction().await.map_err(db_err)?;

        let predicate_str = input.predicate.as_str().to_string();
        let subject_str = input.subject_id.as_uuid().to_string();

        // Collect the open facts for (user, subject, predicate). The result
        // set is fully drained inside this block so it is dropped before the
        // writes below (open cursors lock the table in SQLite).
        let open_facts: Vec<(FactId, Option<String>, Option<String>)> = {
            let mut rows = tx
                .query(
                    "SELECT id, object_id, object_value FROM kg_facts \
                     WHERE user_id = ?1 AND subject_id = ?2 AND predicate = ?3 \
                       AND valid_to IS NULL",
                    libsql::params![
                        input.user_id.clone(),
                        subject_str.clone(),
                        predicate_str.clone()
                    ],
                )
                .await
                .map_err(db_err)?;
            let mut collected = Vec::new();
            while let Some(row) = rows.next().await.map_err(db_err)? {
                let id_raw: String = row.get(0).map_err(db_err)?;
                collected.push((
                    FactId(parse_uuid(&id_raw, "fact")?),
                    row.get(1).map_err(db_err)?,
                    row.get(2).map_err(db_err)?,
                ));
            }
            collected
        };

        let (new_object_id, new_object_value): (Option<String>, Option<String>) =
            match &input.object {
                FactObject::Entity(id) => (Some(id.as_uuid().to_string()), None),
                FactObject::Literal(v) => (None, Some(v.clone())),
            };

        // Dedup: an identical open fact (same object) already exists.
        if let Some((existing_id, _, _)) = open_facts
            .iter()
            .find(|(_, oid, oval)| *oid == new_object_id && *oval == new_object_value)
        {
            let existing_id = *existing_id;
            tx.execute(
                "UPDATE kg_facts \
                 SET confidence = MAX(confidence, ?1), \
                     provenance = json_patch(provenance, ?2) \
                 WHERE id = ?3",
                libsql::params![
                    f64::from(input.confidence),
                    input.provenance.to_string(),
                    existing_id.as_uuid().to_string(),
                ],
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
        let (object_id_val, object_value_val) = object_columns(&input.object);
        tx.execute(
            "INSERT INTO kg_facts \
                (id, user_id, subject_id, predicate, object_id, object_value, \
                 valid_from, recorded_at, confidence, source, provenance) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            libsql::params![
                new_id.as_uuid().to_string(),
                input.user_id.clone(),
                subject_str,
                predicate_str,
                object_id_val,
                object_value_val,
                fmt_opt_ts(&input.valid_from),
                fmt_ts(&Utc::now()),
                f64::from(input.confidence),
                input.source.as_str(),
                input.provenance.to_string(),
            ],
        )
        .await
        .map_err(db_err)?;

        let mut superseded = Vec::new();
        if input.exclusive && !open_facts.is_empty() {
            let ended = input.valid_from.unwrap_or_else(Utc::now);
            for (open_id, _, _) in &open_facts {
                tx.execute(
                    "UPDATE kg_facts SET valid_to = ?1, superseded_by = ?2 WHERE id = ?3",
                    libsql::params![
                        fmt_ts(&ended),
                        new_id.as_uuid().to_string(),
                        open_id.as_uuid().to_string(),
                    ],
                )
                .await
                .map_err(db_err)?;
            }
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
        let conn = self.connect().await.map_err(db_err)?;
        let tx = conn.transaction().await.map_err(db_err)?;

        let subject_str = subject_id.as_uuid().to_string();
        let mut sql = "SELECT id FROM kg_facts \
                       WHERE user_id = ?1 AND subject_id = ?2 AND predicate = ?3 \
                         AND valid_to IS NULL"
            .to_string();
        let mut params: Vec<libsql::Value> = vec![
            libsql::Value::Text(user_id.to_string()),
            libsql::Value::Text(subject_str),
            libsql::Value::Text(predicate.as_str().to_string()),
        ];
        match object {
            Some(FactObject::Entity(id)) => {
                sql.push_str(" AND object_id = ?4");
                params.push(libsql::Value::Text(id.as_uuid().to_string()));
            }
            Some(FactObject::Literal(v)) => {
                sql.push_str(" AND object_value = ?4");
                params.push(libsql::Value::Text(v.clone()));
            }
            None => {}
        }

        // Drain the SELECT before issuing UPDATEs (cursor lock).
        let ids: Vec<FactId> = {
            let mut rows = tx.query(&sql, params).await.map_err(db_err)?;
            let mut collected = Vec::new();
            while let Some(row) = rows.next().await.map_err(db_err)? {
                let raw: String = row.get(0).map_err(db_err)?;
                collected.push(FactId(parse_uuid(&raw, "fact")?));
            }
            collected
        };

        for id in &ids {
            tx.execute(
                "UPDATE kg_facts SET valid_to = ?1 WHERE id = ?2",
                libsql::params![fmt_ts(&ended), id.as_uuid().to_string()],
            )
            .await
            .map_err(db_err)?;
        }

        tx.commit().await.map_err(db_err)?;
        Ok(ids)
    }

    async fn facts_for_entity(
        &self,
        user_id: &str,
        entity_id: EntityId,
        as_of: Option<DateTime<Utc>>,
        direction: FactDirection,
        include_expired: bool,
    ) -> Result<Vec<KgFact>, KgError> {
        let conn = self.connect().await.map_err(db_err)?;
        let id_str = entity_id.as_uuid().to_string();

        let direction_clause = match direction {
            FactDirection::Outgoing => "subject_id = ?1",
            FactDirection::Incoming => "object_id = ?1",
            FactDirection::Both => "(subject_id = ?1 OR object_id = ?1)",
        };

        let mut sql = format!(
            "SELECT {FACT_COLUMNS} FROM kg_facts WHERE user_id = ?2 AND {direction_clause}"
        );
        let mut params: Vec<libsql::Value> = vec![
            libsql::Value::Text(id_str),
            libsql::Value::Text(user_id.to_string()),
        ];
        if let Some(as_of_ts) = as_of {
            // Valid RFC3339-UTC strings compare lexicographically in
            // chronological order, so string comparison is correct here.
            sql.push_str(
                " AND (valid_from IS NULL OR valid_from <= ?3) \
                 AND (valid_to IS NULL OR valid_to >= ?3)",
            );
            params.push(libsql::Value::Text(fmt_ts(&as_of_ts)));
        } else if !include_expired {
            sql.push_str(" AND valid_to IS NULL");
        }
        sql.push_str(" ORDER BY recorded_at ASC");

        let mut rows = conn.query(&sql, params).await.map_err(db_err)?;
        let mut facts = Vec::new();
        while let Some(row) = rows.next().await.map_err(db_err)? {
            facts.push(row_to_fact(&row)?);
        }
        Ok(facts)
    }

    async fn timeline(
        &self,
        user_id: &str,
        entity_id: Option<EntityId>,
        limit: i64,
    ) -> Result<Vec<KgFact>, KgError> {
        let conn = self.connect().await.map_err(db_err)?;
        let (sql, params): (String, Vec<libsql::Value>) = match entity_id {
            Some(id) => (
                format!(
                    "SELECT {FACT_COLUMNS} FROM kg_facts \
                     WHERE user_id = ?1 AND (subject_id = ?2 OR object_id = ?2) \
                     ORDER BY recorded_at DESC LIMIT ?3"
                ),
                vec![
                    libsql::Value::Text(user_id.to_string()),
                    libsql::Value::Text(id.as_uuid().to_string()),
                    libsql::Value::Integer(limit),
                ],
            ),
            None => (
                format!(
                    "SELECT {FACT_COLUMNS} FROM kg_facts \
                     WHERE user_id = ?1 ORDER BY recorded_at DESC LIMIT ?2"
                ),
                vec![
                    libsql::Value::Text(user_id.to_string()),
                    libsql::Value::Integer(limit),
                ],
            ),
        };

        let mut rows = conn.query(&sql, params).await.map_err(db_err)?;
        let mut facts = Vec::new();
        while let Some(row) = rows.next().await.map_err(db_err)? {
            facts.push(row_to_fact(&row)?);
        }
        Ok(facts)
    }

    async fn stats(&self, user_id: &str) -> Result<KgStats, KgError> {
        let conn = self.connect().await.map_err(db_err)?;

        let (entities, facts, current_facts, expired_facts) = {
            let mut rows = conn
                .query(
                    "SELECT \
                        (SELECT COUNT(*) FROM kg_entities WHERE user_id = ?1) AS entities, \
                        COUNT(*) AS facts, \
                        SUM(CASE WHEN valid_to IS NULL THEN 1 ELSE 0 END) AS current_facts, \
                        SUM(CASE WHEN valid_to IS NOT NULL THEN 1 ELSE 0 END) AS expired_facts \
                     FROM kg_facts WHERE user_id = ?1",
                    libsql::params![user_id],
                )
                .await
                .map_err(db_err)?;
            let row = rows
                .next()
                .await
                .map_err(db_err)?
                .ok_or_else(|| KgError::Database {
                    reason: "stats aggregate returned no row".to_string(),
                })?;
            // SUM over zero rows is NULL — read via Option and default to 0.
            let entities: i64 = row.get(0).map_err(db_err)?;
            let facts: i64 = row.get(1).map_err(db_err)?;
            let current: Option<i64> = row.get(2).map_err(db_err)?;
            let expired: Option<i64> = row.get(3).map_err(db_err)?;
            (entities, facts, current.unwrap_or(0), expired.unwrap_or(0))
        };

        let mut top_predicates = Vec::new();
        let mut rows = conn
            .query(
                "SELECT predicate, COUNT(*) AS count FROM kg_facts \
                 WHERE user_id = ?1 GROUP BY predicate ORDER BY count DESC LIMIT 10",
                libsql::params![user_id],
            )
            .await
            .map_err(db_err)?;
        while let Some(row) = rows.next().await.map_err(db_err)? {
            let predicate: String = row.get(0).map_err(db_err)?;
            let count: i64 = row.get(1).map_err(db_err)?;
            top_predicates.push((predicate, count));
        }

        Ok(KgStats {
            entities,
            facts,
            current_facts,
            expired_facts,
            top_predicates,
        })
    }
}
