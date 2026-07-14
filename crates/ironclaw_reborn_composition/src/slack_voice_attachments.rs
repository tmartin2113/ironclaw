//! Extracts audio files from inbound Slack events into
//! [`ironclaw_common::IncomingAttachment`]s by downloading their bytes.
//!
//! This module is standalone: it does not hook into the live Slack turn
//! assembly (`SlackEventsWebhookDispatcher::process_verified_webhook_immediate_ack`)
//! or invoke transcription middleware. It exists so a future call site can
//! turn a Slack event's `files[]` array into downloaded audio attachments
//! without adding a second HTTP stack.
//!
//! ## Confirm-first note on the input type
//!
//! The brief asked for `fn slack_audio_attachments(event: &SlackEvent, ...)`.
//! The real Slack event JSON is parsed by
//! `ironclaw_slack_v2_adapter::payload::parse_slack_event`, but its
//! `SlackEvent` / `SlackFile` types are private to that crate and are not
//! re-exported (`ironclaw_slack_v2_adapter::lib.rs` only exports
//! `parse_slack_event`, the returned `ParsedProductInbound`, and related
//! error/challenge types). Additionally the existing `SlackFile` struct
//! does not carry `url_private_download` at all, since the adapter never
//! previously needed to download file bytes. Reusing or widening that
//! private type is out of scope for this task, so this module defines its
//! own minimal input type, [`SlackAudioFileRef`], carrying only the fields
//! this function needs (`id`, `mimetype`, `url_private_download`, `name`,
//! `size`). A future task can convert from the real parsed Slack event into
//! `SlackAudioFileRef` at the call site.

use ironclaw_common::{AttachmentKind, IncomingAttachment};
use ironclaw_network::{NetworkHttpTransport, NetworkTransportRequest};

/// Size cap per downloaded audio file, matching
/// `slack_serve::SLACK_EVENTS_BODY_LIMIT_BYTES` (1 MiB).
const MAX_AUDIO_BYTES: u64 = 1024 * 1024;

/// Minimal subset of a Slack `files[]` entry needed to download and wrap an
/// audio attachment. See the module doc for why this is a local type rather
/// than the crate-private `ironclaw_slack_v2_adapter` `SlackFile`.
#[derive(Debug, Clone)]
pub struct SlackAudioFileRef {
    pub id: String,
    pub mimetype: String,
    pub url_private_download: String,
    pub name: String,
    pub size: Option<u64>,
}

/// Downloads every audio file referenced in `files` and returns one
/// [`IncomingAttachment`] per successfully downloaded file.
///
/// Fail-soft: any file that is not audio (`mimetype` doesn't start with
/// `audio/`), exceeds [`MAX_AUDIO_BYTES`], or fails to download (non-2xx
/// response or transport error) is skipped — this function never panics
/// and never propagates a download error. The Slack bot `token` and
/// downloaded audio bytes are never logged.
pub async fn slack_audio_attachments(
    files: &[SlackAudioFileRef],
    token: &str,
    transport: &dyn NetworkHttpTransport,
) -> Vec<IncomingAttachment> {
    let mut attachments = Vec::new();
    for file in files {
        if !file.mimetype.starts_with("audio/") {
            continue;
        }
        if let Some(size) = file.size
            && size > MAX_AUDIO_BYTES
        {
            tracing::debug!(
                file_id = %file.id,
                size,
                "skipping Slack audio file: exceeds size cap"
            );
            continue;
        }

        let Some(data) = download_audio_file(file, token, transport).await else {
            continue;
        };

        if data.len() as u64 > MAX_AUDIO_BYTES {
            tracing::debug!(
                file_id = %file.id,
                downloaded_bytes = data.len(),
                "skipping Slack audio file: downloaded body exceeds size cap"
            );
            continue;
        }

        attachments.push(IncomingAttachment {
            id: file.id.clone(),
            kind: AttachmentKind::Audio,
            mime_type: file.mimetype.clone(),
            filename: Some(file.name.clone()),
            size_bytes: file.size,
            source_url: None,
            storage_key: None,
            local_path: None,
            extracted_text: None,
            data,
            duration_secs: None,
        });
    }
    attachments
}

/// Downloads a single file's bytes via `GET url_private_download` with a
/// bearer token. Returns `None` (skip) on any transport error or non-2xx
/// response; never logs `token`.
async fn download_audio_file(
    file: &SlackAudioFileRef,
    token: &str,
    transport: &dyn NetworkHttpTransport,
) -> Option<Vec<u8>> {
    let request = NetworkTransportRequest {
        method: ironclaw_host_api::NetworkMethod::Get,
        url: file.url_private_download.clone(),
        headers: vec![("authorization".to_string(), format!("Bearer {token}"))],
        body: Vec::new(),
        resolved_ips: Vec::new(),
        response_body_limit: Some(MAX_AUDIO_BYTES),
        timeout_ms: None,
    };

    match transport.execute(request).await {
        Ok(response) if (200..300).contains(&response.status) => Some(response.body),
        Ok(response) => {
            tracing::debug!(
                file_id = %file.id,
                status = response.status,
                "skipping Slack audio file: non-2xx download response"
            );
            None
        }
        Err(error) => {
            tracing::debug!(
                file_id = %file.id,
                error = %error,
                "skipping Slack audio file: download transport error"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use ironclaw_network::{NetworkHttpError, NetworkHttpResponse, NetworkUsage};
    use std::sync::Mutex;

    struct StubTransport {
        response: Result<NetworkHttpResponse, NetworkHttpError>,
        requests: Mutex<Vec<NetworkTransportRequest>>,
    }

    impl StubTransport {
        fn returning(bytes: Vec<u8>) -> Self {
            Self {
                response: Ok(NetworkHttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: bytes,
                    usage: NetworkUsage::default(),
                }),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn returning_status(status: u16) -> Self {
            Self {
                response: Ok(NetworkHttpResponse {
                    status,
                    headers: Vec::new(),
                    body: Vec::new(),
                    usage: NetworkUsage::default(),
                }),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn failing(error: NetworkHttpError) -> Self {
            Self {
                response: Err(error),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl NetworkHttpTransport for StubTransport {
        async fn execute(
            &self,
            request: NetworkTransportRequest,
        ) -> Result<NetworkHttpResponse, NetworkHttpError> {
            self.requests
                .lock()
                .expect("stub transport requests lock")
                .push(NetworkTransportRequest {
                    method: request.method,
                    url: request.url.clone(),
                    headers: request.headers.clone(),
                    body: request.body.clone(),
                    resolved_ips: request.resolved_ips.clone(),
                    response_body_limit: request.response_body_limit,
                    timeout_ms: request.timeout_ms,
                });
            self.response.clone()
        }
    }

    fn sample_files_with_audio_file() -> Vec<SlackAudioFileRef> {
        vec![SlackAudioFileRef {
            id: "F123AUDIO".to_string(),
            mimetype: "audio/ogg".to_string(),
            url_private_download: "https://files.slack.com/files-pri/T1-F123/voice.ogg".to_string(),
            name: "voice.ogg".to_string(),
            size: Some(7),
        }]
    }

    #[tokio::test]
    async fn extracts_audio_files_from_slack_event() {
        let files = sample_files_with_audio_file();
        let token = "xoxb-test";
        let transport = StubTransport::returning(b"OGGDATA".to_vec());

        let atts = slack_audio_attachments(&files, token, &transport).await;

        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].kind, AttachmentKind::Audio);
        assert_eq!(atts[0].mime_type, "audio/ogg");
        assert_eq!(atts[0].data, b"OGGDATA");
        assert_eq!(atts[0].id, "F123AUDIO");
        assert_eq!(atts[0].filename, Some("voice.ogg".to_string()));
    }

    #[tokio::test]
    async fn sends_authorization_bearer_header_and_never_logs_it_in_the_request_url() {
        let files = sample_files_with_audio_file();
        let transport = StubTransport::returning(b"OGGDATA".to_vec());

        let _ = slack_audio_attachments(&files, "xoxb-secret-token", &transport).await;

        let requests = transport
            .requests
            .lock()
            .expect("stub transport requests lock");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, files[0].url_private_download);
        assert!(
            requests[0]
                .headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("authorization")
                    && value == "Bearer xoxb-secret-token")
        );
    }

    #[tokio::test]
    async fn skips_non_audio_files() {
        let files = vec![SlackAudioFileRef {
            id: "F456IMG".to_string(),
            mimetype: "image/png".to_string(),
            url_private_download: "https://files.slack.com/files-pri/T1-F456/pic.png".to_string(),
            name: "pic.png".to_string(),
            size: Some(100),
        }];
        let transport = StubTransport::returning(b"PNGDATA".to_vec());

        let atts = slack_audio_attachments(&files, "xoxb-test", &transport).await;

        assert!(atts.is_empty());
        assert!(
            transport
                .requests
                .lock()
                .expect("stub transport requests lock")
                .is_empty(),
            "non-audio files must not trigger a download"
        );
    }

    #[tokio::test]
    async fn skips_files_over_the_declared_size_cap_without_downloading() {
        let files = vec![SlackAudioFileRef {
            id: "F789BIG".to_string(),
            mimetype: "audio/mp4".to_string(),
            url_private_download: "https://files.slack.com/files-pri/T1-F789/big.mp4".to_string(),
            name: "big.mp4".to_string(),
            size: Some(MAX_AUDIO_BYTES + 1),
        }];
        let transport = StubTransport::returning(b"SHOULD_NOT_BE_FETCHED".to_vec());

        let atts = slack_audio_attachments(&files, "xoxb-test", &transport).await;

        assert!(atts.is_empty());
        assert!(
            transport
                .requests
                .lock()
                .expect("stub transport requests lock")
                .is_empty(),
            "oversize files (by declared size) must not trigger a download"
        );
    }

    #[tokio::test]
    async fn skips_files_whose_downloaded_body_exceeds_the_cap_when_size_is_unknown() {
        let files = vec![SlackAudioFileRef {
            id: "FUNKNOWN".to_string(),
            mimetype: "audio/webm".to_string(),
            url_private_download: "https://files.slack.com/files-pri/T1-FU/clip.webm".to_string(),
            name: "clip.webm".to_string(),
            size: None,
        }];
        let oversized_body = vec![0u8; (MAX_AUDIO_BYTES + 1) as usize];
        let transport = StubTransport::returning(oversized_body);

        let atts = slack_audio_attachments(&files, "xoxb-test", &transport).await;

        assert!(atts.is_empty());
    }

    #[tokio::test]
    async fn skips_files_on_non_2xx_download_response() {
        let files = sample_files_with_audio_file();
        let transport = StubTransport::returning_status(404);

        let atts = slack_audio_attachments(&files, "xoxb-test", &transport).await;

        assert!(atts.is_empty());
    }

    #[tokio::test]
    async fn skips_files_on_transport_error() {
        let files = sample_files_with_audio_file();
        let transport = StubTransport::failing(NetworkHttpError::Transport {
            reason: "connection reset".to_string(),
            request_bytes: 0,
            response_bytes: 0,
        });

        let atts = slack_audio_attachments(&files, "xoxb-test", &transport).await;

        assert!(atts.is_empty());
    }

    #[tokio::test]
    async fn returns_one_attachment_per_audio_file_and_skips_others() {
        let files = vec![
            SlackAudioFileRef {
                id: "F1".to_string(),
                mimetype: "audio/ogg".to_string(),
                url_private_download: "https://files.slack.com/files-pri/T1-F1/a.ogg".to_string(),
                name: "a.ogg".to_string(),
                size: Some(3),
            },
            SlackAudioFileRef {
                id: "F2".to_string(),
                mimetype: "application/pdf".to_string(),
                url_private_download: "https://files.slack.com/files-pri/T1-F2/doc.pdf".to_string(),
                name: "doc.pdf".to_string(),
                size: Some(3),
            },
        ];
        let transport = StubTransport::returning(b"ABC".to_vec());

        let atts = slack_audio_attachments(&files, "xoxb-test", &transport).await;

        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].id, "F1");
    }
}
