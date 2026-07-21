//! Knowledge-graph extraction hook — mines durable facts from a session's
//! conversation on session end and asserts them into the temporal KG.
//!
//! Runs ONLY on the cheap/worker provider (never the primary): extraction is
//! a background enrichment, not worth primary-model latency or cost. Design:
//! docs/plans/2026-07-16-temporal-knowledge-graph-design.md.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Semaphore;

use ironclaw_llm::{ChatMessage, CompletionRequest, LlmProvider};

use crate::db::{ConversationStore, KnowledgeGraphStore};
use crate::hooks::hook::{
    Hook, HookContext, HookError, HookEvent, HookFailureMode, HookOutcome, HookPoint,
};
use crate::kg::extraction::{KG_EXTRACTION_PROMPT, parse_extraction};
use crate::kg::normalize::normalize_timestamp;
use crate::kg::resolution::EntityResolver;
use crate::kg::store::AssertFact;
use crate::kg::types::{FactObject, FactSource, PredicateName};

/// Character cap on the transcript sent for extraction (~8K tokens).
const MAX_TRANSCRIPT_CHARS: usize = 32_000;

/// Token budget for the extraction reply (30 facts of JSON fit comfortably).
const MAX_EXTRACTION_TOKENS: u32 = 2_000;

pub struct KgExtractionHook {
    conversations: Arc<dyn ConversationStore>,
    kg: Arc<dyn KnowledgeGraphStore>,
    resolver: Arc<EntityResolver>,
    llm: Arc<dyn LlmProvider>,
    semaphore: Arc<Semaphore>,
}

impl KgExtractionHook {
    pub fn new(
        conversations: Arc<dyn ConversationStore>,
        kg: Arc<dyn KnowledgeGraphStore>,
        resolver: Arc<EntityResolver>,
        llm: Arc<dyn LlmProvider>,
    ) -> Self {
        Self {
            conversations,
            kg,
            resolver,
            llm,
            semaphore: Arc::new(Semaphore::new(1)),
        }
    }
}

#[async_trait]
impl Hook for KgExtractionHook {
    fn name(&self) -> &str {
        "kg_extraction"
    }

    fn hook_points(&self) -> &[HookPoint] {
        &[HookPoint::OnSessionEnd]
    }

    fn failure_mode(&self) -> HookFailureMode {
        HookFailureMode::FailOpen
    }

    fn timeout(&self) -> Duration {
        // CPU prompt-eval headroom: the cheap provider may be a local
        // RAM-resident model with slow prefill on long transcripts.
        Duration::from_secs(240)
    }

    async fn execute(
        &self,
        event: &HookEvent,
        _ctx: &HookContext,
    ) -> Result<HookOutcome, HookError> {
        let (user_id, thread_ids) = match event {
            HookEvent::SessionEnd {
                user_id,
                thread_ids,
                ..
            } => (user_id, thread_ids),
            _ => return Ok(HookOutcome::ok()),
        };

        // Pick the meatiest thread of the session (same heuristic as
        // session_summary); fall back to the most recent conversation.
        let (conversation_id, messages) = if !thread_ids.is_empty() {
            let mut best = (None, Vec::new());
            for tid in thread_ids {
                match self.conversations.list_conversation_messages(*tid).await {
                    Ok(msgs) if msgs.len() >= 3 && msgs.len() > best.1.len() => {
                        best = (Some(*tid), msgs);
                    }
                    _ => {}
                }
            }
            best
        } else {
            let conversations = self
                .conversations
                .list_conversations_all_channels(user_id, 1)
                .await
                .map_err(|e| HookError::ExecutionFailed {
                    reason: format!("Failed to list conversations: {e}"),
                })?;
            match conversations.first() {
                Some(c) => {
                    let msgs = self
                        .conversations
                        .list_conversation_messages(c.id)
                        .await
                        .map_err(|e| HookError::ExecutionFailed {
                            reason: format!("Failed to load messages: {e}"),
                        })?;
                    (Some(c.id), msgs)
                }
                None => return Ok(HookOutcome::ok()),
            }
        };

        if messages.len() < 3 {
            tracing::debug!(
                user_id = %user_id,
                message_count = messages.len(),
                "kg extraction: too few messages, skipping"
            );
            return Ok(HookOutcome::ok());
        }

        let transcript: String = messages
            .iter()
            .map(|m| format!("{}: {}", m.role, m.content))
            .collect::<Vec<_>>()
            .join("\n");
        let truncated = if transcript.len() > MAX_TRANSCRIPT_CHARS {
            &transcript[..transcript.floor_char_boundary(MAX_TRANSCRIPT_CHARS)] // safety: floor_char_boundary clamps to a char boundary
        } else {
            &transcript
        };

        let request = CompletionRequest::new(vec![
            ChatMessage::system(KG_EXTRACTION_PROMPT),
            ChatMessage::user(truncated.to_string()),
        ])
        .with_max_tokens(MAX_EXTRACTION_TOKENS);

        let _permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| HookError::ExecutionFailed {
                reason: "Semaphore closed".to_string(),
            })?;

        let response =
            self.llm
                .complete(request)
                .await
                .map_err(|e| HookError::ExecutionFailed {
                    reason: format!("KG extraction LLM call failed: {e}"),
                })?;

        let facts = parse_extraction(&response.content);
        if facts.is_empty() {
            tracing::debug!(user_id = %user_id, "kg extraction: no facts extracted");
            return Ok(HookOutcome::ok());
        }

        let provenance = serde_json::json!({
            "conversation_id": conversation_id,
            "hook": "kg_extraction",
        });

        let mut asserted = 0usize;
        for fact in facts {
            // Per-fact failures are logged and skipped: one bad extraction
            // must not lose the rest of the batch.
            let predicate = match PredicateName::new(&fact.predicate) {
                Ok(p) => p,
                Err(e) => {
                    tracing::debug!("kg extraction: bad predicate: {e}");
                    continue;
                }
            };
            let valid_from = match &fact.valid_from {
                Some(raw) => match normalize_timestamp(raw) {
                    Ok(ts) => Some(ts),
                    Err(e) => {
                        tracing::debug!("kg extraction: bad valid_from: {e}");
                        None
                    }
                },
                None => None,
            };
            let subject = match self
                .resolver
                .resolve_or_create(user_id, &fact.subject, fact.subject_type.as_deref())
                .await
            {
                Ok(r) => r.entity,
                Err(e) => {
                    tracing::debug!("kg extraction: subject resolution failed: {e}");
                    continue;
                }
            };
            let object = if fact.object_is_literal {
                FactObject::Literal(fact.object.clone())
            } else {
                match self
                    .resolver
                    .resolve_or_create(user_id, &fact.object, fact.object_type.as_deref())
                    .await
                {
                    Ok(r) => FactObject::Entity(r.entity.id),
                    Err(e) => {
                        tracing::debug!("kg extraction: object resolution failed: {e}");
                        continue;
                    }
                }
            };

            match self
                .kg
                .assert_fact(AssertFact {
                    user_id: user_id.clone(),
                    subject_id: subject.id,
                    predicate,
                    object,
                    exclusive: fact.exclusive,
                    valid_from,
                    confidence: fact.confidence.clamp(0.0, 1.0),
                    source: FactSource::AutoExtract,
                    provenance: provenance.clone(),
                })
                .await
            {
                Ok(_) => asserted += 1,
                Err(e) => {
                    tracing::debug!("kg extraction: assert failed: {e}");
                }
            }
        }

        tracing::debug!(
            user_id = %user_id,
            asserted,
            "kg extraction: facts asserted from session"
        );
        Ok(HookOutcome::ok())
    }
}

#[cfg(feature = "libsql")]
#[cfg(test)]
mod tests {
    use chrono::Utc;
    use rust_decimal::Decimal;
    use uuid::Uuid;

    use ironclaw_llm::{
        CompletionResponse, FinishReason, LlmError, ToolCompletionRequest, ToolCompletionResponse,
    };

    use super::*;
    use crate::history::{ConversationMessage, ConversationSummary};
    use crate::kg::store::FactDirection;

    struct MockConversations {
        messages: Vec<ConversationMessage>,
    }

    #[async_trait]
    impl ConversationStore for MockConversations {
        async fn create_conversation(
            &self,
            _channel: &str,
            _user_id: &str,
            _thread_id: Option<&str>,
        ) -> Result<Uuid, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn touch_conversation(&self, _id: Uuid) -> Result<(), crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn add_conversation_message(
            &self,
            _conversation_id: Uuid,
            _role: &str,
            _content: &str,
        ) -> Result<Uuid, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn add_conversation_message_if_empty(
            &self,
            _conversation_id: Uuid,
            _role: &str,
            _content: &str,
        ) -> Result<bool, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn ensure_conversation(
            &self,
            _id: Uuid,
            _channel: &str,
            _user_id: &str,
            _thread_id: Option<&str>,
            _source_channel: Option<&str>,
        ) -> Result<bool, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn list_conversations_with_preview(
            &self,
            _user_id: &str,
            _channel: &str,
            _limit: i64,
        ) -> Result<Vec<ConversationSummary>, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn list_conversations_all_channels(
            &self,
            _user_id: &str,
            _limit: i64,
        ) -> Result<Vec<ConversationSummary>, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn get_or_create_routine_conversation(
            &self,
            _routine_id: Uuid,
            _routine_name: &str,
            _user_id: &str,
        ) -> Result<Uuid, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn find_routine_conversation(
            &self,
            _routine_id: Uuid,
            _user_id: &str,
        ) -> Result<Option<Uuid>, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn get_or_create_heartbeat_conversation(
            &self,
            _user_id: &str,
        ) -> Result<Uuid, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn get_or_create_assistant_conversation(
            &self,
            _user_id: &str,
            _channel: &str,
        ) -> Result<Uuid, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn create_conversation_with_metadata(
            &self,
            _channel: &str,
            _user_id: &str,
            _metadata: &serde_json::Value,
        ) -> Result<Uuid, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn list_conversation_messages_paginated(
            &self,
            _conversation_id: Uuid,
            _before: Option<chrono::DateTime<Utc>>,
            _limit: i64,
        ) -> Result<(Vec<ConversationMessage>, bool), crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn update_conversation_metadata_field(
            &self,
            _id: Uuid,
            _key: &str,
            _value: &serde_json::Value,
        ) -> Result<(), crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn get_conversation_metadata(
            &self,
            _id: Uuid,
        ) -> Result<Option<serde_json::Value>, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn list_conversation_messages(
            &self,
            _conversation_id: Uuid,
        ) -> Result<Vec<ConversationMessage>, crate::error::DatabaseError> {
            Ok(self.messages.clone())
        }
        async fn conversation_belongs_to_user(
            &self,
            _conversation_id: Uuid,
            _user_id: &str,
        ) -> Result<bool, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn get_conversation_source_channel(
            &self,
            _conversation_id: Uuid,
        ) -> Result<Option<String>, crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn upsert_heartbeat_state(
            &self,
            _state: &crate::db::HeartbeatLiveness,
        ) -> Result<(), crate::error::DatabaseError> {
            unimplemented!()
        }
        async fn get_heartbeat_state(
            &self,
            _user_id: &str,
            _agent_id: Option<&str>,
        ) -> Result<Option<crate::db::HeartbeatLiveness>, crate::error::DatabaseError> {
            unimplemented!()
        }
    }

    /// LLM stub returning a canned extraction reply.
    struct StubLlm {
        reply: String,
    }

    #[async_trait]
    impl LlmProvider for StubLlm {
        fn model_name(&self) -> &str {
            "stub"
        }
        fn cost_per_token(&self) -> (Decimal, Decimal) {
            (Decimal::ZERO, Decimal::ZERO)
        }
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, LlmError> {
            Ok(CompletionResponse {
                content: self.reply.clone(),
                input_tokens: 0,
                output_tokens: 0,
                finish_reason: FinishReason::Stop,
                reasoning: None,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
            })
        }
        async fn complete_with_tools(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, LlmError> {
            unimplemented!()
        }
    }

    fn messages(n: usize) -> Vec<ConversationMessage> {
        (0..n)
            .map(|i| ConversationMessage {
                id: Uuid::new_v4(),
                role: if i % 2 == 0 { "user" } else { "assistant" }.into(),
                content: format!("message {i} about the prime box and its models"),
                created_at: Utc::now(),
            })
            .collect()
    }

    async fn kg_backend() -> Arc<dyn KnowledgeGraphStore> {
        let tmp = tempfile::tempdir().expect("tempdir");
        let backend = crate::db::libsql::LibSqlBackend::new_local(&tmp.path().join("kg.db"))
            .await
            .expect("local libsql");
        use crate::db::Database as _;
        backend.run_migrations().await.expect("migrations");
        std::mem::forget(tmp);
        Arc::new(backend)
    }

    #[tokio::test]
    async fn extracts_and_asserts_facts_idempotently() {
        let kg = kg_backend().await;
        let resolver = Arc::new(EntityResolver::new(Arc::clone(&kg), None));
        let conv_id = Uuid::new_v4();
        let reply = r#"[
            {"subject": "Prime Box", "subject_type": "host", "predicate": "runs_model",
             "object": "qwen3.6:27b", "object_type": "tool", "exclusive": true, "confidence": 0.95},
            {"subject": "Prime Box", "predicate": "ram",
             "object": "62 GiB", "object_is_literal": true, "confidence": 0.9}
        ]"#;

        let hook = KgExtractionHook::new(
            Arc::new(MockConversations {
                messages: messages(4),
            }),
            Arc::clone(&kg),
            Arc::clone(&resolver),
            Arc::new(StubLlm {
                reply: reply.to_string(),
            }),
        );

        let event = HookEvent::SessionEnd {
            user_id: "kg_hook_user".into(),
            session_id: "sess1".into(),
            thread_ids: vec![conv_id],
        };
        let ctx = HookContext::default();
        hook.execute(&event, &ctx).await.unwrap();

        // Two current facts with source=auto_extract.
        let prime = kg
            .find_entity_by_slug("kg_hook_user", "prime_box")
            .await
            .unwrap()
            .expect("subject entity created");
        let facts = kg
            .facts_for_entity(
                "kg_hook_user",
                prime.id,
                None,
                FactDirection::Outgoing,
                false,
            )
            .await
            .unwrap();
        assert_eq!(facts.len(), 2);
        assert!(facts.iter().all(|f| f.source == FactSource::AutoExtract));
        assert!(
            facts
                .iter()
                .all(|f| f.provenance["hook"] == "kg_extraction")
        );

        // Re-fire: identical facts dedupe, still 2.
        hook.execute(&event, &ctx).await.unwrap();
        let facts_again = kg
            .facts_for_entity(
                "kg_hook_user",
                prime.id,
                None,
                FactDirection::Outgoing,
                false,
            )
            .await
            .unwrap();
        assert_eq!(facts_again.len(), 2, "re-fire must be idempotent");
    }

    #[tokio::test]
    async fn non_json_reply_is_a_clean_noop() {
        let kg = kg_backend().await;
        let resolver = Arc::new(EntityResolver::new(Arc::clone(&kg), None));
        let hook = KgExtractionHook::new(
            Arc::new(MockConversations {
                messages: messages(4),
            }),
            Arc::clone(&kg),
            resolver,
            Arc::new(StubLlm {
                reply: "no durable facts here, sorry".to_string(),
            }),
        );
        let event = HookEvent::SessionEnd {
            user_id: "kg_hook_user2".into(),
            session_id: "sess2".into(),
            thread_ids: vec![Uuid::new_v4()],
        };
        let outcome = hook.execute(&event, &HookContext::default()).await.unwrap();
        assert!(matches!(outcome, HookOutcome::Continue { modified: None }));
        let stats = kg.stats("kg_hook_user2").await.unwrap();
        assert_eq!(stats.facts, 0);
    }
}
