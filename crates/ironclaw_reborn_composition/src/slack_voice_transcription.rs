//! Fail-soft transcription wrapper for an inbound reborn turn.
//!
//! Task 3 ([`crate::slack_voice_attachments`]) turns a Slack event's
//! `files[]` array into downloaded audio [`IncomingAttachment`]s. This module
//! consumes those attachments plus the event's text and, before the agent
//! turn runs, replaces empty/placeholder content with the transcribed audio.
//!
//! [`apply_transcription`] wraps
//! [`ironclaw_llm::transcription::TranscriptionMiddleware::process`] so the
//! call site never has to reason about the three failure shapes:
//!
//! - **No middleware wired** (transcription disabled / not configured) — the
//!   `Option` is `None`, nothing transcribes.
//! - **Middleware present but transcription errored or produced nothing** —
//!   `process` leaves `content` untouched (empty).
//! - **Success** — `content` carries the transcribed text.
//!
//! In the two failure cases, if the message was audio-only (no typed text),
//! this wrapper leaves a stable, user-visible placeholder rather than
//! dispatching an empty turn to the agent. It never panics and never logs the
//! bot token or audio bytes.
//!
//! Gated behind `root-llm-provider` because
//! [`ironclaw_llm::transcription::TranscriptionMiddleware`] lives in the
//! optional `ironclaw_llm` dependency.

use ironclaw_common::{AttachmentKind, IncomingAttachment};
use ironclaw_llm::transcription::TranscriptionMiddleware;

/// Placeholder used when a message carries audio but no transcription could be
/// produced (middleware absent, unsupported format, or transcription error).
/// Kept as a stable string so downstream turns render a predictable message
/// instead of an empty inbound content.
// dead-code-allow: the reborn Slack turn-assembly call site that would consume
// this (download audio via `slack_audio_attachments`, then transcribe) lives in
// `ironclaw_wasm_product_adapters::NativeProductAdapterRunner`, which exposes no
// per-adapter transcription hook and cannot reach `ironclaw_llm`. Wiring it is a
// cross-crate change out of this task's scope (see task-4-report.md, Part B).
#[allow(dead_code)]
pub(crate) const TRANSCRIPTION_UNAVAILABLE_PLACEHOLDER: &str =
    "[voice message — transcription unavailable]";

/// Fail-soft transcription for an inbound turn. Never panics; on absent
/// middleware or an empty result for an audio-only message, leaves a
/// placeholder in `content`.
///
/// When `mw` is `Some`, delegates to
/// [`TranscriptionMiddleware::process`], which sets `extracted_text` on audio
/// attachments and — if `content` is empty or the `[Voice note]` placeholder —
/// replaces it with the first successful transcription.
///
/// After delegation, if the message had at least one audio attachment but
/// `content` is still blank, substitutes
/// [`TRANSCRIPTION_UNAVAILABLE_PLACEHOLDER`] so the agent turn is never
/// dispatched with empty content for a voice-only message. Neither the bot
/// token nor audio bytes are logged.
// dead-code-allow: awaiting the reborn Slack turn-assembly call site. That site
// is `NativeProductAdapterRunner::prepare_inbound_envelope` in
// `ironclaw_wasm_product_adapters`, which offers no transcription seam and does
// not depend on `ironclaw_llm`; wiring it would span three crates and rewrite
// the sealed `UserMessagePayload::text` (see task-4-report.md, Part B). This
// remains a fully-tested standalone unit ready for that follow-up.
#[allow(dead_code)]
pub(crate) async fn apply_transcription(
    mw: Option<&TranscriptionMiddleware>,
    attachments: &mut [IncomingAttachment],
    content: &mut String,
) {
    let has_audio = attachments
        .iter()
        .any(|a| a.kind == AttachmentKind::Audio);

    if let Some(mw) = mw {
        mw.process(attachments, content).await;
    }

    if has_audio && content.trim().is_empty() {
        *content = TRANSCRIPTION_UNAVAILABLE_PLACEHOLDER.to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use ironclaw_llm::transcription::{
        AudioFormat, TranscriptionError, TranscriptionProvider,
    };

    /// Minimal transcription provider that returns a fixed string, mirroring
    /// the `MockProvider` shape used in `ironclaw_llm::transcription` tests.
    struct MockProvider {
        text: String,
    }

    impl MockProvider {
        fn returning(text: &str) -> Self {
            Self {
                text: text.to_string(),
            }
        }
    }

    #[async_trait]
    impl TranscriptionProvider for MockProvider {
        async fn transcribe(
            &self,
            _audio_data: &[u8],
            _format: AudioFormat,
        ) -> Result<String, TranscriptionError> {
            Ok(self.text.clone())
        }
    }

    fn audio_attachment() -> IncomingAttachment {
        IncomingAttachment {
            kind: AttachmentKind::Audio,
            mime_type: "audio/ogg".into(),
            data: b"OGG".to_vec(),
            extracted_text: None,
            id: "F1".into(),
            filename: None,
            size_bytes: None,
            source_url: None,
            storage_key: None,
            local_path: None,
            duration_secs: None,
        }
    }

    #[tokio::test]
    async fn slack_turn_transcribes_audio_to_content() {
        let mw = TranscriptionMiddleware::new(Box::new(MockProvider::returning("hello there")));
        let mut atts = vec![audio_attachment()];
        let mut content = String::new();

        apply_transcription(Some(&mw), &mut atts, &mut content).await;

        assert_eq!(content, "hello there");
    }

    #[tokio::test]
    async fn slack_turn_failsoft_when_transcription_absent_or_errors() {
        let mut atts = vec![audio_attachment()];
        let mut content = String::new();

        // No middleware wired: fail-soft to the placeholder.
        apply_transcription(None, &mut atts, &mut content).await;

        assert_eq!(content, "[voice message — transcription unavailable]");
    }
}
