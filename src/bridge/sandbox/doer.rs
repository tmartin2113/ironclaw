//! Route B — contained doer workspace.
//!
//! A Paperclip *doer* run arrives over `/v1/responses` carrying a **positive
//! marker** at `message.metadata["context"]["paperclip"].{project_id,
//! agent_id}`. When that marker is present (and the [`doer_sandbox_enabled`]
//! kill-switch is on) the turn is bound to a per-project rootless-podman
//! container: every filesystem/shell tool routes into the container under
//! `/project/`, writes are confined there, and egress is denied at the
//! network layer (`network_mode = none`, see [`super::lifecycle`]).
//!
//! Everything here is **fail-closed**. A marker that is present but invalid
//! (missing/oversized/traversing `project_id` or `agent_id`), or a container
//! that cannot be created (image missing, podman socket unreachable), REFUSES
//! the turn with a [`crate::error::ToolError::Sandbox`] error rather than
//! downgrading to host execution. Only the *absence* of the marker namespace
//! yields the normal assistant path (`sandbox_session = None`).
//!
//! The heavy lifting is reused unchanged:
//! - [`ProjectSandboxManager`] owns one container per project.
//! - [`ContainerizedFilesystemBackend`] implements the path-jailed
//!   read/write/list/patch/shell ops over the daemon.
//! - [`maybe_intercept`] does the vetted path extraction + dispatch; here its
//!   `FellThrough` outcome (which on the assistant path means "run on host")
//!   is treated as a **refusal**, so nothing ever escapes the container.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ironclaw_engine::{MountError, ProjectId, ProjectMountFactory, ProjectMounts, WorkspaceMounts};
use tokio::sync::OnceCell;

use crate::channels::IncomingMessage;
use crate::error::{Error, ToolError};

use super::containerized_backend::ContainerizedFilesystemBackend;
use super::intercept::{InterceptOutcome, SANDBOX_TOOL_NAMES, maybe_intercept};
use super::manager::ProjectSandboxManager;
use super::transport::SandboxTransport;

/// A resolved per-turn binding to a project's sandbox container.
///
/// Present on [`crate::context::JobContext`] only for Paperclip doer runs;
/// assistant turns leave it `None`. Wrapped in `Arc` on the context so the
/// parallel tool-exec path (which clones `JobContext`) shares the one
/// container rather than spinning up a second.
#[derive(Clone, Debug)]
pub struct SandboxSession {
    /// Live NDJSON transport into the project's `sandbox_daemon`.
    pub transport: Arc<dyn SandboxTransport>,
    /// Engine project id (stable v5 derivation of `(user_id, project_id)`),
    /// used for container naming and mount resolution.
    pub project_id: ProjectId,
    /// Host bind-mount source (`~/.ironclaw/projects/<user>/<project>/`).
    pub host_project_root: PathBuf,
}

/// Kill-switch reader — delegates to the canonical [`crate::config`] accessor.
pub fn doer_sandbox_enabled() -> bool {
    crate::config::doer_sandbox_enabled()
}

/// Whether `tool_name` is one of the fs/shell tools permitted inside a
/// contained doer workspace. Everything else is stripped from the model
/// surface and refused at execute time.
pub fn is_doer_allowed_tool(tool_name: &str) -> bool {
    SANDBOX_TOOL_NAMES.contains(&tool_name)
}

/// Process-wide manager for doer containers. Lazily connects to the podman /
/// docker socket on the first doer turn; only a *successful* connection is
/// cached, so a transient socket outage is retried on the next turn.
static DOER_MANAGER: OnceCell<Arc<ProjectSandboxManager>> = OnceCell::const_new();

/// How long a project container may sit idle before the reaper stops it.
/// Anti-persistence: a doer container should not outlive the burst of turns
/// that needed it. Override with `DOER_SANDBOX_IDLE_SECS` (default 600s).
fn idle_reap_after() -> Duration {
    let secs = std::env::var("DOER_SANDBOX_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(600);
    Duration::from_secs(secs)
}

/// How often the idle reaper sweeps. Default 120s.
fn idle_reap_interval() -> Duration {
    let secs = std::env::var("DOER_SANDBOX_REAP_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(120);
    Duration::from_secs(secs)
}

async fn doer_sandbox_manager() -> Result<Arc<ProjectSandboxManager>, MountError> {
    DOER_MANAGER
        .get_or_try_init(|| async {
            let docker = crate::sandbox::container::connect_docker()
                .await
                .map_err(|e| MountError::Backend {
                    reason: format!("connect to container socket: {e}"),
                })?;
            let manager = Arc::new(ProjectSandboxManager::new(docker));

            // Anti-persistence idle reaper. Owned by the manager Arc; spawned
            // exactly once here (this init closure runs at most once).
            let reaper = Arc::clone(&manager);
            tokio::spawn(async move {
                let interval = idle_reap_interval();
                loop {
                    tokio::time::sleep(interval).await;
                    let reaped = reaper.reap_idle(idle_reap_after()).await;
                    if reaped > 0 {
                        tracing::debug!(reaped, "doer sandbox idle reaper stopped containers");
                    }
                }
            });

            Ok(manager)
        })
        .await
        .cloned()
}

/// Sanitize a Paperclip identifier component. Enforces
/// `^[A-Za-z0-9_-]{1,64}$` so it can never contain `.`, `/`, `\`, or path
/// traversal — it is used both as a host path component and as the seed for a
/// stable engine [`ProjectId`].
fn sanitize_marker_component(value: &str) -> Option<String> {
    if value.is_empty() || value.len() > 64 {
        return None;
    }
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        Some(value.to_string())
    } else {
        None
    }
}

fn refuse(reason: impl Into<String>) -> Error {
    ToolError::Sandbox {
        name: "doer_workspace".to_string(),
        reason: reason.into(),
    }
    .into()
}

/// Resolve a doer sandbox session from the inbound message marker.
///
/// Returns:
/// - `Ok(None)` — no `paperclip` marker namespace (normal assistant turn), or
///   the kill-switch is off (doers behave as pre-change).
/// - `Ok(Some(session))` — valid marker + container ready.
/// - `Err(_)` — **fail-closed refusal**: marker present but invalid, or the
///   image/socket is unreachable. The caller propagates this so the turn is
///   refused; it MUST NOT fall through to host execution.
///
/// The marker is read from `message.metadata["context"]["paperclip"]` via
/// serde `.get()` chains (never index-panic). Note the discriminator lives on
/// **`message.metadata`**, not on `job_ctx.metadata` — the latter nests the
/// inbound metadata under `notify_metadata` (see
/// `agent_loop::chat_tool_execution_metadata`), so reading it there would
/// silently never match.
pub async fn resolve_doer_session(
    message: &IncomingMessage,
    user_id: &str,
) -> Result<Option<Arc<SandboxSession>>, Error> {
    let Some(marker) = message
        .metadata
        .get("context")
        .and_then(|c| c.get("paperclip"))
    else {
        // No marker namespace at all → normal assistant path.
        return Ok(None);
    };

    // Kill-switch: when disabled, a marked doer run behaves exactly as before
    // this feature (host assistant path, no container).
    if !doer_sandbox_enabled() {
        tracing::debug!("doer marker present but DOER_SANDBOX_ENABLED is off; running on host");
        return Ok(None);
    }

    // Containment keys on the project_id/agent_id PAIR. If NEITHER key is
    // present, this paperclip marker is not a containment request — it may carry
    // only `reasoning` for the thinking toggle — so run un-contained (assistant
    // path). But a PARTIAL pair (one present, the other missing) is a malformed
    // doer marker → refuse fail-closed, never silently downgrade to host. Both
    // present-and-valid → contained.
    if marker.get("project_id").is_none() && marker.get("agent_id").is_none() {
        return Ok(None);
    }
    let raw_project = marker
        .get("project_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| refuse("paperclip marker missing 'project_id'"))?;
    let raw_agent = marker
        .get("agent_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| refuse("paperclip marker missing 'agent_id'"))?;

    let project_slug = sanitize_marker_component(raw_project)
        .ok_or_else(|| refuse("paperclip 'project_id' is not a safe identifier"))?;
    // agent_id is validated (defense in depth) but not used for path scoping.
    let _agent_id = sanitize_marker_component(raw_agent)
        .ok_or_else(|| refuse("paperclip 'agent_id' is not a safe identifier"))?;

    // Host workspace root: ~/.ironclaw/projects/<user_id>/<project_slug>/.
    // Namespaced by user (via the shared path helper) so tenants never collide.
    let host_project_root =
        super::workspace_path::project_workspace_path_for_slug(user_id, &project_slug);

    // Create the host dir (0700) if needed. NOTE (deliverable-readability
    // gotcha): the container root maps to host uid 994 via subuid, so files
    // the doer writes are 994-owned and NOT readable by the interactive user
    // (uid 1000) even though this dir is created by the host process. Making
    // deliverables user-readable is a host-provisioning concern (group ACL or
    // setgid on the projects tree), intentionally left out of the binary.
    super::workspace_path::ensure_dir_at(&host_project_root)
        .map_err(|e| refuse(format!("prepare host project dir: {e}")))?;

    // Stable engine ProjectId derived from (user_id, slug): the same doer
    // project always resolves to the same container so build caches persist
    // across turns.
    let project_id = ProjectId::from_slug(user_id, &project_slug);

    // Fail-closed: any failure to reach the socket or create the container
    // (missing image, podman down) refuses the turn.
    let manager = doer_sandbox_manager()
        .await
        .map_err(|e| refuse(format!("container runtime unavailable: {e}")))?;
    let transport = manager
        .transport_for(project_id, host_project_root.clone())
        .await
        .map_err(|e| refuse(format!("could not start doer container: {e}")))?;

    tracing::debug!(
        project = %project_slug,
        project_id = %project_id,
        "bound contained doer sandbox session"
    );

    Ok(Some(Arc::new(SandboxSession {
        transport,
        project_id,
        host_project_root,
    })))
}

/// A [`ProjectMountFactory`] that vends a single `/project/` mount backed by
/// an already-established container transport. Lets us reuse the vetted
/// [`maybe_intercept`] dispatch path without re-establishing a container.
#[derive(Debug)]
struct DoerMountFactory {
    transport: Arc<dyn SandboxTransport>,
}

#[async_trait]
impl ProjectMountFactory for DoerMountFactory {
    async fn build(&self, _project_id: ProjectId) -> Result<ProjectMounts, MountError> {
        let mut mounts = ProjectMounts::new();
        mounts.add(
            "/project/",
            Arc::new(ContainerizedFilesystemBackend::new(self.transport.clone())),
        );
        Ok(mounts)
    }
}

/// Execute a tool for a contained doer turn.
///
/// This is the fail-closed choke point (called from
/// `execute_tool_with_safety`). It:
/// 1. refuses any tool outside the fs/shell allowlist (defense in depth — the
///    model surface was already stripped in `before_llm_call`), and
/// 2. routes allowlisted tools into the container via [`maybe_intercept`],
///    treating `FellThrough` (a non-`/project` path) as a **refusal** rather
///    than a host fallthrough.
///
/// Returns the pretty-JSON tool output, matching what
/// `execute_tool_with_safety` returns on the assistant path so the downstream
/// sanitize → wrap → tool_result pipeline is unchanged.
pub async fn dispatch_doer_tool(
    session: &SandboxSession,
    tool_name: &str,
    params: &serde_json::Value,
) -> Result<String, Error> {
    if !is_doer_allowed_tool(tool_name) {
        return Err(ToolError::Sandbox {
            name: tool_name.to_string(),
            reason: "tool is not permitted inside the contained doer workspace".to_string(),
        }
        .into());
    }

    let factory = DoerMountFactory {
        transport: session.transport.clone(),
    };
    let mounts = WorkspaceMounts::new(Arc::new(factory));

    match maybe_intercept(tool_name, params, session.project_id, &mounts).await {
        Ok(InterceptOutcome::Handled(json)) => Ok(json),
        // On the assistant path FellThrough means "run on host". For a
        // contained doer that is a containment escape — refuse instead.
        Ok(InterceptOutcome::FellThrough) => Err(ToolError::Sandbox {
            name: tool_name.to_string(),
            reason: "contained doer tools must operate on a path under /project".to_string(),
        }
        .into()),
        Err(e) => Err(ToolError::Sandbox {
            name: tool_name.to_string(),
            reason: format!("sandbox dispatch failed: {e}"),
        }
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg_with_metadata(metadata: serde_json::Value) -> IncomingMessage {
        let mut m = IncomingMessage::new("gateway", "user-1", "hi");
        m.metadata = metadata;
        m
    }

    #[test]
    fn sanitize_rejects_traversal_and_specials() {
        assert!(sanitize_marker_component("../etc").is_none());
        assert!(sanitize_marker_component("a/b").is_none());
        assert!(sanitize_marker_component("a\\b").is_none());
        assert!(sanitize_marker_component("a.b").is_none());
        assert!(sanitize_marker_component("").is_none());
        assert!(sanitize_marker_component(&"x".repeat(65)).is_none());
        assert_eq!(
            sanitize_marker_component("proj_ABC-123").as_deref(),
            Some("proj_ABC-123")
        );
    }

    #[test]
    fn is_doer_allowed_tool_matches_sandbox_surface() {
        for t in [
            "file_read",
            "file_write",
            "read_file",
            "write_file",
            "list_dir",
            "apply_patch",
            "shell",
        ] {
            assert!(is_doer_allowed_tool(t), "{t} should be allowed");
        }
        for t in ["http", "web_fetch", "memory_write", "create_job", "message"] {
            assert!(!is_doer_allowed_tool(t), "{t} must be stripped");
        }
    }

    #[tokio::test]
    async fn no_marker_yields_assistant_path() {
        let m = msg_with_metadata(json!({"user_id": "user-1"}));
        let out = resolve_doer_session(&m, "user-1").await.unwrap();
        assert!(out.is_none(), "no paperclip marker → assistant (None)");
    }

    #[tokio::test]
    async fn marker_missing_agent_id_refuses() {
        let m = msg_with_metadata(json!({
            "context": {"paperclip": {"project_id": "proj-1"}}
        }));
        // Kill-switch must be on for the refusal path (default). Guard against a
        // hostile ambient env by asserting only when enabled.
        if doer_sandbox_enabled() {
            let out = resolve_doer_session(&m, "user-1").await;
            assert!(out.is_err(), "present-but-incomplete marker must refuse");
        }
    }

    #[tokio::test]
    async fn marker_invalid_project_id_refuses() {
        let m = msg_with_metadata(json!({
            "context": {"paperclip": {"project_id": "../escape", "agent_id": "a1"}}
        }));
        if doer_sandbox_enabled() {
            let out = resolve_doer_session(&m, "user-1").await;
            assert!(out.is_err(), "traversing project_id must refuse");
        }
    }

    #[tokio::test]
    async fn dispatch_refuses_non_allowlisted_tool() {
        // Uses a throwaway session; the allowlist check short-circuits before
        // any transport call, so a dummy transport is never dispatched to.
        #[derive(Debug)]
        struct DeadTransport;
        #[async_trait]
        impl SandboxTransport for DeadTransport {
            async fn dispatch(
                &self,
                _r: super::super::protocol::Request,
            ) -> Result<super::super::protocol::Response, MountError> {
                panic!("must not dispatch a non-allowlisted tool");
            }
        }
        let session = SandboxSession {
            transport: Arc::new(DeadTransport),
            project_id: ProjectId::from_slug("u", "p"),
            host_project_root: PathBuf::from("/tmp/doer-test"),
        };
        let err = dispatch_doer_tool(&session, "http", &json!({"url": "http://x"}))
            .await
            .unwrap_err();
        assert!(err.to_string().to_lowercase().contains("not permitted"));
    }
}
