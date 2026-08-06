//! Job scheduler for parallel execution.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{RwLock, mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::agent::task::{Task, TaskContext, TaskOutput};
use crate::channels::IncomingMessage;
use crate::config::AgentConfig;
use crate::context::{ContextManager, JobContext, JobState};
use crate::error::{Error, JobError};
use crate::extensions::ExtensionManager;
use crate::hooks::HookRegistry;
use crate::orchestrator::job_manager::{
    ContainerJobManager, ContainerState, JobCreationParams, JobMode,
};
use crate::tenant::SystemScope;
use crate::tools::{
    ApprovalContext, ToolRegistry, autonomous_allowed_tool_names, autonomous_unavailable_error,
    prepare_tool_params,
};
use crate::worker::job::{Worker, WorkerDeps};
use crate::worker::mcp_job::{McpCaller, McpJobDeps, McpJobSpec, run_mcp_job};
use ironclaw_llm::LlmProvider;
use ironclaw_safety::SafetyLayer;

/// Message to send to a worker.
#[derive(Debug)]
pub enum WorkerMessage {
    /// Start working on the job.
    Start,
    /// Stop the job.
    Stop,
    /// Check health.
    Ping,
    /// Inject a follow-up user message into the worker's reasoning context.
    UserMessage(String),
}

/// Status of a scheduled job.
#[derive(Debug)]
pub struct ScheduledJob {
    pub handle: JoinHandle<()>,
    pub tx: mpsc::Sender<WorkerMessage>,
}

/// Status of a scheduled sub-task.
struct ScheduledSubtask {
    handle: JoinHandle<Result<TaskOutput, Error>>,
}

/// Prepared inputs for a container job, computed OUTSIDE the `jobs` write lock
/// (blocking fs + context fetch) and handed to `spawn_container_supervisor`,
/// which then only spawns the supervisor task under the lock.
struct ContainerJobPrep {
    description: String,
    workspace: std::path::PathBuf,
    manager: Arc<ContainerJobManager>,
}

/// Shared scheduler-owned dependencies that are forwarded into autonomous runs.
pub struct SchedulerDeps {
    pub tools: Arc<ToolRegistry>,
    pub extension_manager: Option<Arc<ExtensionManager>>,
    pub store: Option<SystemScope>,
    pub hooks: Arc<HookRegistry>,
}

/// How an autonomous job should execute.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ContainerDecision {
    /// Run on the host, in-process (current behavior; `autonomous_sandbox` off).
    HostAllowed,
    /// Route into a worker container (containment on).
    Containerize,
    /// Containment is required but no worker manager is available — the job
    /// MUST NOT fall back to host execution; park it (fail-closed).
    MustParkFailClosed,
}

/// Decide how an autonomous job runs. Fail-closed: `autonomous_sandbox` with no
/// container manager parks the job rather than running it unsandboxed.
pub(crate) fn should_containerize_autonomous(
    autonomous_sandbox: bool,
    has_manager: bool,
) -> ContainerDecision {
    if !autonomous_sandbox {
        ContainerDecision::HostAllowed
    } else if has_manager {
        ContainerDecision::Containerize
    } else {
        ContainerDecision::MustParkFailClosed
    }
}

/// One poll cycle's decision for the container-job supervisor.
#[derive(Debug)]
pub(crate) enum SupervisorOutcome {
    /// Terminal: transition the job to this state (with a reason), tear the
    /// container down, and stop supervising.
    Finish(JobState, String),
    /// The container handle is gone — stop supervising; nothing to reap.
    Stop,
    /// Not terminal and not timed out — keep polling.
    KeepPolling,
}

/// Decide what the supervisor should do given the container's last observed
/// state, the worker's reported completion result (if any), and how long the
/// job has been running.
///
/// A **finished** container (`Stopped` — only ever set by `complete_job` once
/// the worker POSTs its result, or by `stop_job`) is authoritative: honor the
/// worker's reported success/failure, NOT the wall-clock. A completed job that
/// lands at or after the deadline must still be `Completed`, not reaped as a
/// timeout failure — and its status must reflect the worker's result, not the
/// container's teardown exit code (`complete_job` SIGKILLs the worker on
/// cleanup, so the container exit is 137 even on success).
///
/// The elapsed-vs-timeout check is a hard safety net (H9) that applies ONLY
/// while the container is still `Creating`/`Running`: a worker that crashes,
/// OOMs, or hangs without ever reporting would otherwise hold a scheduler
/// concurrency slot forever, so once it exceeds `timeout` it is reaped `Failed`.
pub(crate) fn supervisor_poll_outcome(
    state: Option<ContainerState>,
    completion_success: Option<bool>,
    elapsed: Duration,
    timeout: Duration,
) -> SupervisorOutcome {
    match state {
        // Worker finished. Honor its reported result regardless of elapsed.
        Some(ContainerState::Stopped) => match completion_success {
            Some(false) => {
                SupervisorOutcome::Finish(JobState::Failed, "worker reported failure".to_string())
            }
            // Reported success, or reached Stopped without an explicit report
            // (only complete_job/stop_job set Stopped) → completed.
            _ => {
                SupervisorOutcome::Finish(JobState::Completed, "container job finished".to_string())
            }
        },
        Some(ContainerState::Failed) => {
            SupervisorOutcome::Finish(JobState::Failed, "container job failed".to_string())
        }
        // Still creating/running, or the handle has vanished: apply the H9
        // timeout net here (and only here) so a hung/crashed worker — or an
        // orphaned job whose handle disappeared — can't hold a scheduler slot
        // forever. A job that FINISHED (Stopped, above) is never reaped.
        other => {
            if elapsed >= timeout {
                SupervisorOutcome::Finish(
                    JobState::Failed,
                    format!(
                        "container job exceeded {}s timeout without completing — reaped",
                        timeout.as_secs()
                    ),
                )
            } else if other.is_none() {
                // Handle gone before the deadline → nothing left to supervise.
                SupervisorOutcome::Stop
            } else {
                SupervisorOutcome::KeepPolling
            }
        }
    }
}

/// Schedules and manages parallel job execution.
pub struct Scheduler {
    config: AgentConfig,
    context_manager: Arc<ContextManager>,
    llm: Arc<dyn LlmProvider>,
    safety: Arc<SafetyLayer>,
    tools: Arc<ToolRegistry>,
    extension_manager: Option<Arc<ExtensionManager>>,
    store: Option<SystemScope>,
    hooks: Arc<HookRegistry>,
    /// SSE manager for live job event streaming.
    sse_tx: Option<Arc<crate::channels::web::sse::SseManager>>,
    /// HTTP interceptor for trace recording/replay (propagated to workers).
    http_interceptor: Option<Arc<dyn ironclaw_llm::recording::HttpInterceptor>>,
    /// Resolved runtime policy propagated to per-job workers so the
    /// model-facing tool list filter applies to background jobs too.
    /// `None` in tests / before `Config::with_runtime_overrides` runs.
    runtime_policy: Option<ironclaw_host_api::runtime_policy::EffectiveRuntimePolicy>,
    /// Semantic tool retriever propagated to per-job workers so background-job
    /// tool lists are narrowed (core+top-K) the same way the dispatcher does,
    /// instead of shipping the full tool schema every iteration. `None`/default
    /// = no narrowing (fail-safe to full capability).
    retriever: Option<Arc<crate::tools::retrieval::ToolRetriever>>,
    embeddings: Option<Arc<dyn ironclaw_embeddings::EmbeddingProvider>>,
    retrieval: crate::config::RetrievalConfig,
    /// Caller used by `dispatch_mcp_job` to invoke MCP tools. `None` until
    /// wired (MCP background jobs disabled). Held as a trait object so it is
    /// injectable in tests (production wires `StoreMcpCaller`).
    mcp_caller: Option<Arc<dyn McpCaller>>,
    /// Injection channel into the agent loop — how a finished MCP job resumes
    /// the originating thread. Same `mpsc::Sender` the channels feed.
    inject_tx: Option<mpsc::Sender<IncomingMessage>>,
    /// Container job manager for autonomous-sandbox routing. `None` = not wired
    /// (autonomous jobs run on the host). Set via `set_container_job_manager`.
    container_job_manager: Option<Arc<ContainerJobManager>>,
    /// Running jobs (main LLM-driven jobs).
    jobs: Arc<RwLock<HashMap<Uuid, ScheduledJob>>>,
    /// Running sub-tasks (tool executions, background tasks).
    subtasks: Arc<RwLock<HashMap<Uuid, ScheduledSubtask>>>,
}

impl Scheduler {
    /// Create a new scheduler.
    pub fn new(
        config: AgentConfig,
        context_manager: Arc<ContextManager>,
        llm: Arc<dyn LlmProvider>,
        safety: Arc<SafetyLayer>,
        deps: SchedulerDeps,
    ) -> Self {
        Self {
            config,
            context_manager,
            llm,
            safety,
            tools: deps.tools,
            extension_manager: deps.extension_manager,
            store: deps.store,
            hooks: deps.hooks,
            sse_tx: None,
            http_interceptor: None,
            runtime_policy: None,
            retriever: None,
            embeddings: None,
            retrieval: crate::config::RetrievalConfig::default(),
            mcp_caller: None,
            inject_tx: None,
            container_job_manager: None,
            jobs: Arc::new(RwLock::new(HashMap::new())),
            subtasks: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Set the SSE manager for live job event streaming.
    pub fn set_sse_sender(&mut self, sse: Arc<crate::channels::web::sse::SseManager>) {
        self.sse_tx = Some(sse);
    }

    /// Wire the container job manager so autonomous jobs are routed into a
    /// worker container when `agent.autonomous_sandbox` is enabled.
    pub fn set_container_job_manager(&mut self, mgr: Arc<ContainerJobManager>) {
        self.container_job_manager = Some(mgr);
    }

    /// Wire the dependencies MCP background jobs need: the `McpCaller` that
    /// invokes tools and the injection channel that resumes the originating
    /// thread on completion. Until this is called, `dispatch_mcp_job` errors.
    pub fn set_mcp_deps(
        &mut self,
        caller: Arc<dyn McpCaller>,
        inject_tx: mpsc::Sender<IncomingMessage>,
    ) {
        self.mcp_caller = Some(caller);
        self.inject_tx = Some(inject_tx);
    }

    /// Set the HTTP interceptor for trace recording/replay.
    pub fn set_http_interceptor(
        &mut self,
        interceptor: Arc<dyn ironclaw_llm::recording::HttpInterceptor>,
    ) {
        self.http_interceptor = Some(interceptor);
    }

    /// Propagate the resolved runtime policy to spawned workers so background
    /// jobs see the same model-facing tool surface as the dispatcher
    /// (#3243 HIGH iteration-2 gap).
    pub fn set_runtime_policy(
        &mut self,
        policy: ironclaw_host_api::runtime_policy::EffectiveRuntimePolicy,
    ) {
        self.runtime_policy = Some(policy);
    }

    /// Wire the shared tool retriever so background-job workers narrow their
    /// model-facing tool list (core+top-K on the job description) instead of
    /// carrying the full tool schema every iteration. All three pieces must be
    /// present for narrowing; otherwise the worker falls back to full tools.
    pub fn set_tool_retrieval(
        &mut self,
        retriever: Option<Arc<crate::tools::retrieval::ToolRetriever>>,
        embeddings: Option<Arc<dyn ironclaw_embeddings::EmbeddingProvider>>,
        retrieval: crate::config::RetrievalConfig,
    ) {
        self.retriever = retriever;
        self.embeddings = embeddings;
        self.retrieval = retrieval;
    }

    /// Create, persist, and schedule a job in one shot.
    ///
    /// This is the preferred entry point for dispatching new jobs. It:
    /// 1. Creates the job context via `ContextManager`
    /// 2. Optionally applies metadata (e.g. `max_iterations`)
    /// 3. Persists the job to the database (so FK references from
    ///    `job_actions` / `llm_calls` work immediately)
    /// 4. Schedules the job for worker execution
    ///
    /// Returns the new job ID.
    pub async fn dispatch_job(
        &self,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
    ) -> Result<Uuid, JobError> {
        let approval_context = self.autonomous_approval_context(user_id).await;
        self.dispatch_job_inner(
            user_id,
            title,
            description,
            metadata,
            Some(approval_context),
        )
        .await
    }

    /// Dispatch a job with an explicit approval context for autonomous execution.
    ///
    /// Same as `dispatch_job`, but the worker will use the given `ApprovalContext`
    /// to determine the explicit autonomous allowlist for that job.
    pub async fn dispatch_job_with_context(
        &self,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
        approval_context: ApprovalContext,
    ) -> Result<Uuid, JobError> {
        self.dispatch_job_inner(
            user_id,
            title,
            description,
            metadata,
            Some(approval_context),
        )
        .await
    }

    /// Shared implementation for `dispatch_job` and `dispatch_job_with_context`.
    async fn dispatch_job_inner(
        &self,
        user_id: &str,
        title: &str,
        description: &str,
        metadata: Option<serde_json::Value>,
        approval_context: Option<ApprovalContext>,
    ) -> Result<Uuid, JobError> {
        let job_id = self
            .context_manager
            .create_job_for_user(user_id, title, description)
            .await?;

        // Apply metadata and token budget in a single atomic update.
        // This prevents concurrent workers from observing partial state.
        // Cap user-supplied max_tokens at the configured limit (Issue #815).
        let user_max_tokens = metadata
            .as_ref()
            .and_then(|m| m.get("max_tokens"))
            .and_then(|v| v.as_u64());

        let max_tokens = user_max_tokens
            .map(|user_val| {
                if self.config.max_tokens_per_job == 0 {
                    // Config is "unlimited": use the user-supplied value directly.
                    user_val
                } else {
                    std::cmp::min(user_val, self.config.max_tokens_per_job)
                }
            })
            .unwrap_or(self.config.max_tokens_per_job);

        // Apply metadata, token budget, and approval context in one closure
        // (Issue #813: atomic update). Use update_context_and_get to ensure atomicity:
        // no gap where concurrent workers can modify the context between update and
        // DB persist (Issue #807).
        let needs_update = metadata.is_some() || max_tokens > 0 || approval_context.is_some();
        let ctx = if needs_update {
            self.context_manager
                .update_context_and_get(job_id, |ctx| {
                    if let Some(meta) = metadata {
                        ctx.metadata = meta;
                    }
                    if max_tokens > 0 {
                        ctx.max_tokens = max_tokens;
                    }
                    if let Some(ref approval) = approval_context {
                        ctx.approval_context = Some(approval.clone());
                    }
                })
                .await?
        } else {
            // Currently unreachable via dispatch_job() which always provides
            // Some(approval_context), but kept as a safe fallback.
            self.context_manager.get_context(job_id).await?
        };

        // Persist to DB before scheduling so the worker's FK references are valid.
        // The context was read under the same lock as the update (atomic), preventing
        // concurrent worker interference (Issue #807: non-transactional context updates).
        if let Some(ref store) = self.store {
            store.save_job(&ctx).await.map_err(|e| JobError::Failed {
                id: job_id,
                reason: format!("failed to persist job: {e}"),
            })?;
        }

        self.schedule_with_context(job_id, approval_context).await?;
        Ok(job_id)
    }

    /// Dispatch a single MCP tool call as a durable background job: persist the
    /// job (so the runner's FK references are valid) then spawn the non-LLM
    /// [`run_mcp_job`] runner. Unlike LLM jobs there is no `Worker` and no
    /// scheduling here — and we do NOT transition to `InProgress`, because
    /// `run_mcp_job` owns that transition. Returns the new job id.
    pub async fn dispatch_mcp_job(&self, spec: McpJobSpec) -> Result<Uuid, JobError> {
        // Check config before creating a job so we never leave an orphan.
        let caller = self.mcp_caller.clone().ok_or_else(|| JobError::Failed {
            id: Uuid::nil(),
            reason: "MCP background jobs are not configured".to_string(),
        })?;

        let title = format!(
            "{}{}/{}",
            crate::worker::mcp_job::MCP_JOB_TITLE_PREFIX,
            spec.server,
            spec.tool
        );
        let description = format!("Background MCP tool call: {}", spec.tool);
        let job_id = self
            .context_manager
            .create_job_for_user(&spec.user_id, &title, &description)
            .await?;

        // Persist the `mcp_tool` metadata atomically and read the context back
        // for an FK-valid DB row before spawning (mirrors `dispatch_job_inner`).
        let ctx = self
            .context_manager
            .update_context_and_get(job_id, |c| {
                c.metadata = spec.to_metadata();
            })
            .await?;
        if let Some(ref store) = self.store {
            store.save_job(&ctx).await.map_err(|e| JobError::Failed {
                id: job_id,
                reason: format!("failed to persist mcp job: {e}"),
            })?;
        }

        let deps = McpJobDeps {
            context_manager: self.context_manager.clone(),
            store: self.store.clone(),
            sse_tx: self.sse_tx.clone(),
            inject_tx: self.inject_tx.clone(),
            caller,
            safety: self.safety.clone(),
        };
        tokio::spawn(run_mcp_job(job_id, spec, deps));
        Ok(job_id)
    }

    async fn autonomous_approval_context(&self, user_id: &str) -> ApprovalContext {
        // Tie destructive (Always-tier) autonomous execution to containment: when
        // `autonomous_sandbox` is off there is no container and no human, so those
        // tools are blocked outright; when on, the contained worker governs. (MCP-1)
        ApprovalContext::autonomous_with_tools_sandboxed(
            autonomous_allowed_tool_names(&self.tools, self.extension_manager.as_ref(), user_id)
                .await,
            self.config.autonomous_sandbox,
        )
    }

    /// Schedule a job for execution.
    pub async fn schedule(&self, job_id: Uuid) -> Result<(), JobError> {
        self.schedule_with_context(job_id, None).await
    }

    /// Schedule a job with an optional approval context.
    async fn schedule_with_context(
        &self,
        job_id: Uuid,
        approval_context: Option<ApprovalContext>,
    ) -> Result<(), JobError> {
        // Route decision depends only on config + manager presence, both
        // available without any lock — compute it up front so container prep
        // (blocking fs + context I/O) happens OUTSIDE the `jobs` write lock.
        let decision = should_containerize_autonomous(
            self.config.autonomous_sandbox,
            self.container_job_manager.is_some(),
        );

        // For the container path, do the blocking workspace creation and the
        // context fetch BEFORE taking the `jobs` write lock. Holding the write
        // lock across disk + DB I/O would serialize all job scheduling behind
        // it (see src/agent/CLAUDE.md: callers must not hold other locks). The
        // prepared inputs are owned values with no dependency on the `jobs`
        // map, so moving them out does not affect check-insert atomicity.
        let container_prep = if matches!(decision, ContainerDecision::Containerize) {
            Some(self.prepare_container_job(job_id).await?)
        } else {
            None
        };

        // Hold write lock for the entire check-insert sequence to prevent
        // TOCTOU races where two concurrent calls both pass the checks.
        {
            let mut jobs = self.jobs.write().await;

            if jobs.contains_key(&job_id) {
                return Ok(());
            }

            if jobs.len() >= self.config.max_parallel_jobs {
                return Err(JobError::MaxJobsExceeded {
                    max: self.config.max_parallel_jobs,
                });
            }

            // Per-user concurrency check — only count jobs consuming a parallel
            // execution slot (Pending/InProgress/Stuck), not Completed/Submitted.
            if let Some(max_per_user) = self.config.max_jobs_per_user
                && let Ok(ctx) = self.context_manager.get_context(job_id).await
            {
                let user_blocking = self
                    .context_manager
                    .parallel_blocking_count_for(&ctx.user_id)
                    .await;
                if user_blocking >= max_per_user {
                    return Err(JobError::MaxJobsExceeded { max: max_per_user });
                }
            }

            // Transition job to in_progress
            self.context_manager
                .update_context(job_id, |ctx| {
                    ctx.transition_to(
                        JobState::InProgress,
                        Some("Scheduled for execution".to_string()),
                    )
                })
                .await?
                .map_err(|s| JobError::ContextError {
                    id: job_id,
                    reason: s,
                })?;

            // Route: host (default) vs contained worker container vs
            // fail-closed park (containment required but unavailable). The
            // decision was computed above the lock; container prep (if any) is
            // already done and carried in `container_prep`.
            match decision {
                ContainerDecision::HostAllowed => {
                    // Create worker channel
                    let (tx, rx) = mpsc::channel(16);

                    // Create worker with shared dependencies
                    let deps = WorkerDeps {
                        context_manager: self.context_manager.clone(),
                        llm: self.llm.clone(),
                        safety: self.safety.clone(),
                        tools: self.tools.clone(),
                        store: self.store.clone(),
                        hooks: self.hooks.clone(),
                        timeout: self.config.job_timeout,
                        use_planning: self.config.use_planning,
                        sse_tx: self.sse_tx.clone(),
                        approval_context,
                        http_interceptor: self.http_interceptor.clone(),
                        multi_tenant: self.config.multi_tenant,
                        runtime_policy: self.runtime_policy.clone(),
                        retriever: self.retriever.clone(),
                        embeddings: self.embeddings.clone(),
                        retrieval: self.retrieval.clone(),
                    };
                    let worker = Worker::new(job_id, deps);

                    // Spawn worker task
                    let handle = tokio::spawn(async move {
                        if let Err(e) = worker.run(rx).await {
                            tracing::error!("Worker for job {} failed: {}", job_id, e);
                        }
                    });

                    // Start the worker
                    if tx.send(WorkerMessage::Start).await.is_err() {
                        tracing::error!(job_id = %job_id, "Worker died before receiving Start message");
                    }

                    // Insert while still holding the write lock
                    jobs.insert(job_id, ScheduledJob { handle, tx });
                }
                ContainerDecision::Containerize => {
                    // Run inside a worker container behind a local supervisor
                    // task that presents the same ScheduledJob shape. The
                    // workspace + description were prepared above the lock;
                    // `spawn_container_supervisor` only spawns the task here (no
                    // blocking fs / context I/O under the lock).
                    let prep = container_prep.ok_or(JobError::NotFound { id: job_id })?;
                    let scheduled = self.spawn_container_supervisor(job_id, prep);
                    jobs.insert(job_id, scheduled);
                }
                ContainerDecision::MustParkFailClosed => {
                    // Do NOT run unsandboxed. Release the lock and park.
                    drop(jobs);
                    self.park_autonomous_job(job_id).await;
                    return Ok(());
                }
            }
        }

        // Cleanup task for this job to avoid capacity leaks
        let jobs = Arc::clone(&self.jobs);
        tokio::spawn(async move {
            loop {
                let finished = {
                    let jobs_read = jobs.read().await;
                    match jobs_read.get(&job_id) {
                        Some(scheduled) => scheduled.handle.is_finished(),
                        None => true,
                    }
                };

                if finished {
                    jobs.write().await.remove(&job_id);
                    break;
                }

                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });

        tracing::info!("Scheduled job {} for execution", job_id);
        Ok(())
    }

    /// Fail-closed handling: an autonomous job requires containment but no
    /// worker manager is available. It must NOT run on the host — mark it
    /// Failed with a clear reason and log for the operator.
    async fn park_autonomous_job(&self, job_id: Uuid) {
        tracing::warn!(
            job_id = %job_id,
            "autonomous_sandbox is on but no container manager is wired — parking job (fail-closed; NOT run on host)"
        );
        let _ = self
            .context_manager
            .update_context(job_id, |c| {
                c.transition_to(
                    JobState::Failed,
                    Some(
                        "parked: autonomous containment required but no sandbox is available"
                            .to_string(),
                    ),
                )
            })
            .await;
    }

    /// Blocking/async preparation for a container job, done BEFORE the `jobs`
    /// write lock is taken so disk + DB I/O never serializes job scheduling.
    ///
    /// Fetches the job context (for description) and creates the per-job
    /// workspace with async fs. Returns owned inputs that
    /// `spawn_container_supervisor` consumes without any further I/O. Keeping
    /// this off the lock preserves check-insert atomicity: the returned values
    /// don't depend on the `jobs` map.
    async fn prepare_container_job(&self, job_id: Uuid) -> Result<ContainerJobPrep, JobError> {
        let ctx = match self.context_manager.get_context(job_id).await {
            Ok(c) => c,
            Err(_) => return Err(JobError::NotFound { id: job_id }),
        };
        let description = ctx.description.clone();
        let user_id = ctx.user_id.clone();

        // Per-job workspace under ~/.ironclaw/projects/<user>/<job_id>/ — the
        // only host path the container bind-mounts. Async fs so it never blocks
        // the executor (and, above the lock, never blocks other schedulers).
        let workspace = crate::bootstrap::ironclaw_base_dir()
            .join("projects")
            .join(&user_id)
            .join(job_id.to_string());
        tokio::fs::create_dir_all(&workspace)
            .await
            .map_err(|e| JobError::ContextError {
                id: job_id,
                reason: format!("create workspace {}: {e}", workspace.display()),
            })?;

        let manager = Arc::clone(
            self.container_job_manager
                .as_ref()
                .ok_or(JobError::NotFound { id: job_id })?,
        );

        Ok(ContainerJobPrep {
            description,
            workspace,
            manager,
        })
    }

    /// Run an autonomous job inside a worker container behind a local
    /// supervisor task. The supervisor presents the same
    /// `ScheduledJob { handle, tx }` shape as a host worker, so the scheduler's
    /// concurrency counting, per-job cleanup, listing, and stop all work
    /// unchanged — the container just runs behind a task that looks like a
    /// worker. Only reached when a container manager is present (the decision
    /// helper guarantees it).
    ///
    /// Synchronous: all blocking fs + context I/O is done up front in
    /// `prepare_container_job` (above the `jobs` write lock). This function only
    /// spawns the supervisor task, so it is safe to call while holding the lock.
    fn spawn_container_supervisor(&self, job_id: Uuid, prep: ContainerJobPrep) -> ScheduledJob {
        let ContainerJobPrep {
            description,
            workspace,
            manager,
        } = prep;
        let context_manager = self.context_manager.clone();
        // The store handle lets the supervisor persist the job's TERMINAL status
        // to `agent_jobs`. `update_context` only mutates the in-memory JobContext;
        // without a matching `update_job_status`, a finished container job's DB
        // row stays `running` forever (until a restart's cleanup flips it to
        // `interrupted`), so a successful contained job surfaces as Failed.
        let store = self.store.clone();
        // Wall-clock deadline is the H9 safety net (reap a hung/crashed worker so
        // it can't hold a scheduler slot forever). A container worker legitimately
        // takes far longer than a host job: image startup + a full agentic loop +
        // LLM round-trips proxied through the orchestrator. The host `job_timeout`
        // default (30s) would reap a healthy job mid-work, so apply a generous
        // floor for the container path — the net still bounds a truly stuck job.
        let job_timeout = self.config.job_timeout.max(Duration::from_secs(600));
        let (tx, mut rx) = mpsc::channel::<WorkerMessage>(16);

        let handle = tokio::spawn(async move {
            // Launch the container job.
            if let Err(e) = manager
                .create_job(
                    job_id,
                    &description,
                    Some(workspace),
                    JobMode::Worker,
                    JobCreationParams {
                        credential_grants: Vec::new(),
                        mcp_servers: None,
                        max_iterations: None,
                        acp_agent: None,
                        master_mcp_config: None,
                    },
                )
                .await
            {
                tracing::error!(job_id = %job_id, "container job create failed: {e}");
                // Finalize to Failed in the store; a dropped write would leave
                // the job InProgress with no trace, so log both the lookup
                // error and any transition error.
                match context_manager
                    .update_context(job_id, |c| {
                        c.transition_to(
                            JobState::Failed,
                            Some(format!("container create failed: {e}")),
                        )
                    })
                    .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(transition_err)) => {
                        tracing::warn!(job_id = %job_id, "failed to transition job to Failed after container create failure: {transition_err}");
                    }
                    Err(update_err) => {
                        tracing::warn!(job_id = %job_id, "failed to persist Failed state after container create failure: {update_err}");
                    }
                }
                // Persist the terminal status to agent_jobs too (in-memory context
                // alone leaves the DB row `running`).
                if let Some(store) = &store {
                    let reason = format!("container create failed: {e}");
                    if let Err(e2) = store
                        .update_job_status(job_id, JobState::Failed, Some(reason.as_str()))
                        .await
                    {
                        tracing::warn!(job_id = %job_id, "failed to persist Failed to agent_jobs after container create failure: {e2}");
                    }
                }
                return;
            }

            // Supervise: poll for a terminal container state or the deadline, or
            // handle Stop. `started` anchors the wall-clock timeout (H9).
            let started = tokio::time::Instant::now();
            let mut ticker = tokio::time::interval(Duration::from_secs(2));
            loop {
                tokio::select! {
                    msg = rx.recv() => match msg {
                        Some(WorkerMessage::Stop) | None => {
                            if let Err(e) = manager.stop_job(job_id).await {
                                tracing::warn!(job_id = %job_id, "failed to stop container on Stop signal: {e}");
                            }
                            manager.cleanup_job(job_id).await;
                            break;
                        }
                        // Ping/Start/UserMessage are no-ops for container jobs.
                        _ => {}
                    },
                    _ = ticker.tick() => {
                        let handle = manager.get_handle(job_id).await;
                        let state = handle.as_ref().map(|h| h.state);
                        // The worker's reported result is authoritative for a
                        // finished (Stopped) container — the container exit code
                        // is unreliable (complete_job SIGKILLs on cleanup → 137).
                        let completion_success = handle
                            .as_ref()
                            .and_then(|h| h.completion_result.as_ref())
                            .map(|r| r.success);
                        match supervisor_poll_outcome(state, completion_success, started.elapsed(), job_timeout) {
                            SupervisorOutcome::Finish(final_state, reason) => {
                                // Update the in-memory JobContext...
                                match context_manager
                                    .update_context(job_id, |c| {
                                        c.transition_to(final_state, Some(reason.clone()))
                                    })
                                    .await
                                {
                                    Ok(Ok(())) => {}
                                    Ok(Err(transition_err)) => {
                                        tracing::warn!(job_id = %job_id, "failed to finalize container job to {final_state:?}: {transition_err}");
                                    }
                                    Err(update_err) => {
                                        tracing::warn!(job_id = %job_id, "failed to persist finalize state for container job: {update_err}");
                                    }
                                }
                                // ...and PERSIST the terminal status to the store
                                // (agent_jobs). Without this the DB row stays
                                // `running` and a restart flips it to `interrupted`
                                // ("Process restarted"), surfacing a successful
                                // contained job as Failed. Mirrors the host path.
                                if let Some(store) = &store {
                                    if let Err(e) = store
                                        .update_job_status(
                                            job_id,
                                            final_state,
                                            Some(reason.as_str()),
                                        )
                                        .await
                                    {
                                        tracing::warn!(job_id = %job_id, "failed to persist container job terminal status to agent_jobs: {e}");
                                    }
                                }
                                // Always tear the container down — on a timeout the
                                // worker is still running and MUST be killed, not
                                // just detached, or it keeps consuming the host.
                                if let Err(e) = manager.stop_job(job_id).await {
                                    tracing::warn!(job_id = %job_id, "failed to stop container on finalize: {e}");
                                }
                                manager.cleanup_job(job_id).await;
                                break;
                            }
                            SupervisorOutcome::Stop => break,
                            SupervisorOutcome::KeepPolling => {}
                        }
                    },
                }
            }
        });

        ScheduledJob { handle, tx }
    }

    /// Schedule a sub-task from within a worker.
    ///
    /// Sub-tasks are lightweight tasks that don't go through the full job lifecycle.
    /// They're used for parallel tool execution and background computations.
    ///
    /// Returns a oneshot receiver to get the result.
    pub async fn spawn_subtask(
        &self,
        parent_id: Uuid,
        task: Task,
    ) -> Result<oneshot::Receiver<Result<TaskOutput, Error>>, JobError> {
        let task_id = Uuid::new_v4();
        let (result_tx, result_rx) = oneshot::channel();

        let handle = match task {
            Task::Job { .. } => {
                // Jobs should go through schedule(), not spawn_subtask
                return Err(JobError::ContextError {
                    id: parent_id,
                    reason: "Use schedule() for Job tasks, not spawn_subtask()".to_string(),
                });
            }

            Task::ToolExec {
                parent_id: tool_parent_id,
                tool_name,
                params,
            } => {
                let tools = self.tools.clone();
                let context_manager = self.context_manager.clone();
                let safety = self.safety.clone();

                // TODO: propagate parent job's ApprovalContext here when subtasks
                // are used in autonomous/routine paths (currently only used in tests).
                tokio::spawn(async move {
                    let result = Self::execute_tool_task(
                        tools,
                        context_manager,
                        safety,
                        None,
                        tool_parent_id,
                        &tool_name,
                        params,
                    )
                    .await;

                    // Send result (ignore if receiver dropped)
                    let _ = result_tx.send(result);
                })
            }

            Task::Background { id: _, handler } => {
                let ctx = TaskContext::new(task_id).with_parent(parent_id);

                tokio::spawn(async move {
                    let result = handler.run(ctx).await;
                    let _ = result_tx.send(result);
                })
            }
        };

        // Track the subtask
        self.subtasks.write().await.insert(
            task_id,
            ScheduledSubtask {
                handle: tokio::spawn(async move {
                    // Wrap the handle to get its result
                    match handle.await {
                        Ok(()) => Err(Error::Job(JobError::ContextError {
                            id: task_id,
                            reason: "Subtask completed but result not captured".to_string(),
                        })),
                        Err(e) => Err(Error::Job(JobError::ContextError {
                            id: task_id,
                            reason: format!("Subtask panicked: {}", e),
                        })),
                    }
                }),
            },
        );

        // Cleanup task for subtask tracking
        let subtasks = Arc::clone(&self.subtasks);
        tokio::spawn(async move {
            loop {
                let finished = {
                    let subtasks_read = subtasks.read().await;
                    match subtasks_read.get(&task_id) {
                        Some(scheduled) => scheduled.handle.is_finished(),
                        None => true,
                    }
                };

                if finished {
                    subtasks.write().await.remove(&task_id);
                    break;
                }

                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });

        tracing::debug!(
            parent_id = %parent_id,
            task_id = %task_id,
            "Spawned subtask"
        );

        Ok(result_rx)
    }

    /// Schedule multiple tasks in parallel and wait for all to complete.
    ///
    /// Returns results in the same order as the input tasks.
    pub async fn spawn_batch(
        &self,
        parent_id: Uuid,
        tasks: Vec<Task>,
    ) -> Vec<Result<TaskOutput, Error>> {
        if tasks.is_empty() {
            return Vec::new();
        }

        let mut receivers = Vec::with_capacity(tasks.len());

        // Spawn all tasks
        for task in tasks {
            match self.spawn_subtask(parent_id, task).await {
                Ok(rx) => receivers.push(Some(rx)),
                Err(e) => {
                    // Store the error directly
                    receivers.push(None);
                    tracing::warn!(
                        parent_id = %parent_id,
                        error = %e,
                        "Failed to spawn subtask in batch"
                    );
                }
            }
        }

        // Collect results
        let mut results = Vec::with_capacity(receivers.len());
        for rx in receivers {
            let result = match rx {
                Some(receiver) => match receiver.await {
                    Ok(task_result) => task_result,
                    Err(_) => Err(Error::Job(JobError::ContextError {
                        id: parent_id,
                        reason: "Subtask channel closed unexpectedly".to_string(),
                    })),
                },
                None => Err(Error::Job(JobError::ContextError {
                    id: parent_id,
                    reason: "Subtask failed to spawn".to_string(),
                })),
            };
            results.push(result);
        }

        results
    }

    /// Execute a single tool as a subtask.
    ///
    /// Performs scheduler-specific checks (approval, cancellation) then
    /// delegates to the shared `execute_tool_with_safety` pipeline.
    async fn execute_tool_task(
        tools: Arc<ToolRegistry>,
        context_manager: Arc<ContextManager>,
        safety: Arc<SafetyLayer>,
        approval_context: Option<ApprovalContext>,
        job_id: Uuid,
        tool_name: &str,
        params: serde_json::Value,
    ) -> Result<TaskOutput, Error> {
        let start = std::time::Instant::now();

        // Get the tool for approval check
        let tool = tools.get(tool_name).await.ok_or_else(|| {
            Error::Tool(crate::error::ToolError::NotFound {
                name: tool_name.to_string(),
            })
        })?;

        // Get job context
        let job_ctx: JobContext = context_manager.get_context(job_id).await?;
        if job_ctx.state == JobState::Cancelled {
            return Err(crate::error::ToolError::ExecutionFailed {
                name: tool_name.to_string(),
                reason: "Job is cancelled".to_string(),
            }
            .into());
        }

        let normalized_params = prepare_tool_params(tool.as_ref(), &params);

        // Scheduler-specific approval check. Uses the uncapped floor so the MCP
        // local-trust interactive cap can't bypass the sandbox allowlist gate.
        // (audit 2026-07-16 finding 🟡-1)
        let requirement = tool.autonomous_approval_requirement(&normalized_params);
        let blocked = ApprovalContext::is_blocked_or_default(
            &approval_context,
            tool_name,
            requirement,
            tool.is_host_effect(),
        );
        if blocked {
            return Err(autonomous_unavailable_error(tool_name, &job_ctx.user_id).into());
        }

        // Delegate to shared tool execution pipeline
        let output_str = crate::tools::execute::execute_tool_with_safety(
            &tools, &safety, tool_name, params, &job_ctx,
        )
        .await?;

        // Parse back to Value for TaskOutput; this should be infallible given
        // `execute_tool_with_safety` uses `serde_json::to_string_pretty`, but if it
        // ever fails we surface a clear error instead of silently changing types.
        let result_value: serde_json::Value = serde_json::from_str(&output_str).map_err(|e| {
            Error::Tool(crate::error::ToolError::ExecutionFailed {
                name: tool_name.to_string(),
                reason: format!("Failed to parse tool output as JSON: {}", e),
            })
        })?;

        Ok(TaskOutput::new(result_value, start.elapsed()))
    }

    /// Stop a running job.
    pub async fn stop(&self, job_id: Uuid) -> Result<(), JobError> {
        let mut jobs = self.jobs.write().await;

        if let Some(scheduled) = jobs.remove(&job_id) {
            // Send stop signal
            let _ = scheduled.tx.send(WorkerMessage::Stop).await;

            // Give it a moment to clean up
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

            // Abort if still running
            if !scheduled.handle.is_finished() {
                scheduled.handle.abort();
            }

            // Update job state
            self.context_manager
                .update_context(job_id, |ctx| {
                    if let Err(e) = ctx.transition_to(
                        JobState::Cancelled,
                        Some("Stopped by scheduler".to_string()),
                    ) {
                        tracing::warn!(
                            job_id = %job_id,
                            error = %e,
                            "Failed to transition job to Cancelled state"
                        );
                    }
                })
                .await?;

            // Persist cancellation (fire-and-forget)
            if let Some(ref store) = self.store {
                let store = store.clone();
                tokio::spawn(async move {
                    if let Err(e) = store
                        .update_job_status(
                            job_id,
                            JobState::Cancelled,
                            Some("Stopped by scheduler"),
                        )
                        .await
                    {
                        tracing::warn!("Failed to persist cancellation for job {}: {}", job_id, e);
                    }
                });
            }

            tracing::info!("Stopped job {}", job_id);
        }

        Ok(())
    }

    /// Send a follow-up user message to a running job.
    ///
    /// Returns `Ok(())` if the message was queued, `Err` if the job is not running.
    pub async fn send_message(&self, job_id: Uuid, content: String) -> Result<(), JobError> {
        // Clone the sender while holding the lock, then release before the
        // async send to avoid blocking scheduler writes during backpressure.
        let tx = {
            let jobs = self.jobs.read().await;
            let scheduled = jobs.get(&job_id).ok_or(JobError::NotFound { id: job_id })?;
            scheduled.tx.clone()
        };
        tx.send(WorkerMessage::UserMessage(content))
            .await
            .map_err(|_| JobError::Failed {
                id: job_id,
                reason: "Worker channel closed".to_string(),
            })?;
        Ok(())
    }

    /// Check if a job is running.
    pub async fn is_running(&self, job_id: Uuid) -> bool {
        self.jobs.read().await.contains_key(&job_id)
    }

    /// Get count of running jobs.
    pub async fn running_count(&self) -> usize {
        self.jobs.read().await.len()
    }

    /// Get count of running subtasks.
    pub async fn subtask_count(&self) -> usize {
        self.subtasks.read().await.len()
    }

    /// Get all running job IDs.
    pub async fn running_jobs(&self) -> Vec<Uuid> {
        self.jobs.read().await.keys().cloned().collect()
    }

    /// Clean up finished jobs and subtasks.
    pub async fn cleanup_finished(&self) {
        // Clean up jobs
        {
            let mut jobs = self.jobs.write().await;
            let mut finished = Vec::new();

            for (id, scheduled) in jobs.iter() {
                if scheduled.handle.is_finished() {
                    finished.push(*id);
                }
            }

            for id in finished {
                jobs.remove(&id);
                tracing::debug!("Cleaned up finished job {}", id);
            }
        }

        // Clean up subtasks
        {
            let mut subtasks = self.subtasks.write().await;
            let mut finished = Vec::new();

            for (id, scheduled) in subtasks.iter() {
                if scheduled.handle.is_finished() {
                    finished.push(*id);
                }
            }

            for id in finished {
                subtasks.remove(&id);
                tracing::trace!("Cleaned up finished subtask {}", id);
            }
        }
    }

    /// Stop all jobs.
    pub async fn stop_all(&self) {
        let job_ids: Vec<Uuid> = self.jobs.read().await.keys().cloned().collect();

        for job_id in job_ids {
            let _ = self.stop(job_id).await;
        }

        // Abort all subtasks
        let mut subtasks = self.subtasks.write().await;
        for (_, scheduled) in subtasks.drain() {
            scheduled.handle.abort();
        }
    }

    /// Get access to the tools registry.
    pub fn tools(&self) -> &Arc<ToolRegistry> {
        &self.tools
    }

    /// Get access to the context manager.
    pub fn context_manager(&self) -> &Arc<ContextManager> {
        &self.context_manager
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autonomous_routing_decision_matrix() {
        // Flag off → host path, regardless of manager (back-compat).
        assert_eq!(
            should_containerize_autonomous(false, false),
            ContainerDecision::HostAllowed
        );
        assert_eq!(
            should_containerize_autonomous(false, true),
            ContainerDecision::HostAllowed
        );
        // Flag on + manager present → containerize.
        assert_eq!(
            should_containerize_autonomous(true, true),
            ContainerDecision::Containerize
        );
        // Flag on + NO manager → fail-closed park (must never run on host).
        assert_eq!(
            should_containerize_autonomous(true, false),
            ContainerDecision::MustParkFailClosed
        );
    }

    #[test]
    fn supervisor_reaps_hung_container_on_timeout() {
        // H9: a container still "Running" (or whose handle has vanished) past the
        // job timeout must be reaped as Failed so its scheduler slot is freed —
        // otherwise a crashed/hung worker leaks the slot forever.
        let timeout = Duration::from_secs(30);
        let at_deadline = supervisor_poll_outcome(
            Some(ContainerState::Running),
            None,
            Duration::from_secs(30),
            timeout,
        );
        assert!(
            matches!(at_deadline, SupervisorOutcome::Finish(JobState::Failed, _)),
            "expected Failed reap at the deadline, got {at_deadline:?}"
        );
        let past_deadline = supervisor_poll_outcome(None, None, Duration::from_secs(120), timeout);
        assert!(
            matches!(
                past_deadline,
                SupervisorOutcome::Finish(JobState::Failed, _)
            ),
            "timeout must win even when the handle is already gone, got {past_deadline:?}"
        );
    }

    #[test]
    fn supervisor_honors_worker_result_not_exit_code_or_timeout() {
        // Regression (Phase 2 G3): a FINISHED (Stopped) container reflects the
        // worker's reported result — NOT the container teardown exit code
        // (complete_job SIGKILLs on cleanup → 137) and NOT the wall-clock. A job
        // that completes at/after the deadline must be Completed, not reaped.
        let timeout = Duration::from_secs(30);
        assert!(
            matches!(
                supervisor_poll_outcome(
                    Some(ContainerState::Stopped),
                    Some(true),
                    Duration::from_secs(45), // past the deadline
                    timeout,
                ),
                SupervisorOutcome::Finish(JobState::Completed, _)
            ),
            "a worker that reported success must be Completed even past the deadline"
        );
        assert!(
            matches!(
                supervisor_poll_outcome(
                    Some(ContainerState::Stopped),
                    Some(false),
                    Duration::from_secs(5),
                    timeout,
                ),
                SupervisorOutcome::Finish(JobState::Failed, _)
            ),
            "a worker that reported failure must be Failed"
        );
    }

    #[test]
    fn supervisor_maps_container_states_before_timeout() {
        let timeout = Duration::from_secs(300);
        let short = Duration::from_secs(5);
        assert!(matches!(
            supervisor_poll_outcome(Some(ContainerState::Stopped), Some(true), short, timeout),
            SupervisorOutcome::Finish(JobState::Completed, _)
        ));
        assert!(matches!(
            supervisor_poll_outcome(Some(ContainerState::Failed), None, short, timeout),
            SupervisorOutcome::Finish(JobState::Failed, _)
        ));
        assert!(matches!(
            supervisor_poll_outcome(Some(ContainerState::Running), None, short, timeout),
            SupervisorOutcome::KeepPolling
        ));
        assert!(matches!(
            supervisor_poll_outcome(Some(ContainerState::Creating), None, short, timeout),
            SupervisorOutcome::KeepPolling
        ));
        // Handle vanished before the deadline → stop supervising, nothing to reap.
        assert!(matches!(
            supervisor_poll_outcome(None, None, short, timeout),
            SupervisorOutcome::Stop
        ));
    }
    use crate::config::SafetyConfig;
    use crate::tools::{ApprovalRequirement, Tool, ToolError, ToolOutput};
    use ironclaw_llm::{
        CompletionRequest, CompletionResponse, LlmError, LlmProvider, ToolCompletionRequest,
        ToolCompletionResponse,
    };
    use ironclaw_safety::SafetyLayer;
    use rust_decimal_macros::dec;

    /// Minimal LLM provider stub for scheduler tests that don't exercise LLM calls.
    struct StubLlm;

    #[async_trait::async_trait]
    impl LlmProvider for StubLlm {
        fn model_name(&self) -> &str {
            "stub"
        }
        fn cost_per_token(&self) -> (rust_decimal::Decimal, rust_decimal::Decimal) {
            (dec!(0), dec!(0))
        }
        async fn complete(&self, _req: CompletionRequest) -> Result<CompletionResponse, LlmError> {
            Err(LlmError::RequestFailed {
                provider: "stub".into(),
                reason: "not implemented".into(),
            })
        }
        async fn complete_with_tools(
            &self,
            _req: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, LlmError> {
            Err(LlmError::RequestFailed {
                provider: "stub".into(),
                reason: "not implemented".into(),
            })
        }
    }

    /// Create a Scheduler for token-budget tests. The LLM stub will fail if a
    /// worker actually tries to call it, but `dispatch_job` sets the token
    /// budget *before* spawning the worker so we can inspect the context
    /// immediately after dispatch.
    fn make_test_scheduler(max_tokens_per_job: u64) -> Scheduler {
        let config = AgentConfig {
            name: "test".to_string(),
            max_parallel_jobs: 5,
            job_timeout: std::time::Duration::from_secs(30),
            stuck_threshold: std::time::Duration::from_secs(300),
            repair_check_interval: std::time::Duration::from_secs(3600),
            max_repair_attempts: 0,
            use_planning: false,
            session_idle_timeout: std::time::Duration::from_secs(3600),
            allow_local_tools: true,
            max_cost_per_day_cents: None,
            max_actions_per_hour: None,
            max_cost_per_user_per_day_cents: None,
            max_tool_iterations: 10,
            auto_approve_tools: true,
            default_timezone: "UTC".to_string(),
            max_jobs_per_user: None,
            max_tokens_per_job,
            multi_tenant: false,
            max_llm_concurrent_per_user: None,
            max_jobs_concurrent_per_user: None,
            engine_v2: false,
            autonomous_sandbox: false,
        };
        let cm = Arc::new(ContextManager::new(5));
        let llm: Arc<dyn LlmProvider> = Arc::new(StubLlm);
        let safety = Arc::new(SafetyLayer::new(&SafetyConfig {
            max_output_length: 100_000,
            injection_check_enabled: false,
        }));
        let tools = Arc::new(ToolRegistry::new());
        let hooks = Arc::new(HookRegistry::default());

        Scheduler::new(
            config,
            cm,
            llm,
            safety,
            SchedulerDeps {
                tools,
                extension_manager: None,
                store: None,
                hooks,
            },
        )
    }

    #[tokio::test]
    async fn test_dispatch_job_caps_user_max_tokens() {
        let sched = make_test_scheduler(1000);
        let meta = serde_json::json!({ "max_tokens": 5000 });
        let job_id = sched
            .dispatch_job("user1", "test", "desc", Some(meta))
            .await
            .unwrap();

        let ctx = sched.context_manager.get_context(job_id).await.unwrap();
        assert_eq!(ctx.max_tokens, 1000, "should cap at configured limit");
    }

    #[tokio::test]
    async fn test_dispatch_job_unlimited_config_preserves_user_tokens() {
        let sched = make_test_scheduler(0); // 0 = unlimited
        let meta = serde_json::json!({ "max_tokens": 5000 });
        let job_id = sched
            .dispatch_job("user1", "test", "desc", Some(meta))
            .await
            .unwrap();

        let ctx = sched.context_manager.get_context(job_id).await.unwrap();
        assert_eq!(
            ctx.max_tokens, 5000,
            "unlimited config should preserve user value"
        );
    }

    #[tokio::test]
    async fn test_dispatch_job_no_user_tokens_uses_config() {
        let sched = make_test_scheduler(2000);
        let job_id = sched
            .dispatch_job("user1", "test", "desc", None)
            .await
            .unwrap();

        let ctx = sched.context_manager.get_context(job_id).await.unwrap();
        assert_eq!(
            ctx.max_tokens, 2000,
            "should use config default when no user value"
        );
    }

    #[tokio::test]
    async fn test_dispatch_job_atomic_metadata_and_tokens() {
        let sched = make_test_scheduler(10_000);
        let meta = serde_json::json!({
            "max_tokens": 3000,
            "custom_key": "custom_value"
        });
        let job_id = sched
            .dispatch_job("user1", "test", "desc", Some(meta))
            .await
            .unwrap();

        let ctx = sched.context_manager.get_context(job_id).await.unwrap();
        assert_eq!(ctx.max_tokens, 3000, "should use user value within limit");
        assert_eq!(
            ctx.metadata.get("custom_key").and_then(|v| v.as_str()),
            Some("custom_value"),
            "metadata should be set atomically with token budget"
        );
    }

    #[tokio::test]
    async fn test_dispatch_job_no_metadata_no_user_tokens_edge_case() {
        // Edge case coverage: when metadata=None AND max_tokens=0 (config),
        // the else branch calls get_context() directly (not update_context_and_get).
        // This test verifies that path works correctly (Issue #807: full branch coverage).
        let sched = make_test_scheduler(0); // 0 = unlimited, but user provides None
        let job_id = sched
            .dispatch_job("user1", "test", "desc", None) // None metadata
            .await
            .unwrap(); // safety: test code

        let ctx = sched.context_manager.get_context(job_id).await.unwrap(); // safety: test code
        // No metadata was set, should have default empty metadata
        assert!(ctx.metadata.is_null() || ctx.metadata == serde_json::json!({})); // safety: test code
        // No user tokens AND unlimited config means max_tokens stays at default
        assert_eq!(ctx.max_tokens, 0, "unlimited config"); // safety: test code
    }

    #[tokio::test]
    async fn schedule_host_path_registers_job_in_jobs_map() {
        // Regression guard for the MED-1 lock-scope refactor: with
        // autonomous_sandbox off (HostAllowed), the check-insert under the
        // `jobs` write lock must still register the job. The StubLlm worker
        // will fail its first LLM call, but scheduling (insert) happens before
        // any worker output, so the job is registered synchronously.
        let sched = make_test_scheduler(0);
        let job_id = sched
            .dispatch_job("user1", "test", "desc", None)
            .await
            .unwrap();
        assert!(
            sched.is_running(job_id).await,
            "host-path job must be registered in the jobs map after dispatch"
        );
    }

    fn test_mcp_spec() -> McpJobSpec {
        McpJobSpec {
            server: "msbsandbox".into(),
            tool: "run_python".into(),
            params: serde_json::json!({"code":"print(1)"}),
            user_id: "u1".into(),
            channel: "gateway".into(),
            thread_id: None,
        }
    }

    #[tokio::test]
    async fn dispatch_mcp_job_creates_completes_and_injects() {
        struct FakeCaller;
        #[async_trait::async_trait]
        impl McpCaller for FakeCaller {
            async fn call(
                &self,
                _user_id: &str,
                _server: &str,
                _tool: &str,
                _params: serde_json::Value,
            ) -> Result<String, String> {
                Ok("RESULT_OK".into())
            }
        }

        let mut sched = make_test_scheduler(0);
        let (tx, mut rx) = mpsc::channel(4);
        sched.set_mcp_deps(Arc::new(FakeCaller), tx);

        let job_id = sched.dispatch_mcp_job(test_mcp_spec()).await.unwrap();

        // Dispatch tagged the job with the mcp_tool mode.
        let ctx = sched.context_manager.get_context(job_id).await.unwrap();
        assert_eq!(
            ctx.metadata.get("mode").and_then(|v| v.as_str()),
            Some("mcp_tool")
        );

        // The spawned runner completes and injects the wrapped result — waiting
        // on the inject channel is the completion signal.
        let msg = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("runner should inject within 5s")
            .expect("an inject message");
        assert!(msg.content.contains("RESULT_OK"), "body: {}", msg.content);

        let ctx = sched.context_manager.get_context(job_id).await.unwrap();
        assert_eq!(ctx.state, JobState::Completed);
    }

    #[tokio::test]
    async fn dispatch_mcp_job_without_caller_errors() {
        // No set_mcp_deps → MCP jobs unconfigured → clean error, no orphan job.
        let sched = make_test_scheduler(0);
        assert!(sched.dispatch_mcp_job(test_mcp_spec()).await.is_err());
    }

    #[test]
    fn test_scheduler_creation() {
        // Would need to mock dependencies for proper testing
    }

    #[tokio::test]
    async fn test_spawn_batch_empty() {
        // This test would need mock dependencies.
        // For now just verify the empty case doesn't panic.
    }

    /// A tool that returns `UnlessAutoApproved`.
    struct SoftApprovalTool;

    #[async_trait::async_trait]
    impl Tool for SoftApprovalTool {
        fn name(&self) -> &str {
            "soft_gate"
        }
        fn description(&self) -> &str {
            "needs soft approval"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &JobContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text(
                "soft_ok",
                std::time::Instant::now().elapsed(),
            ))
        }
        fn requires_approval(&self, _params: &serde_json::Value) -> ApprovalRequirement {
            ApprovalRequirement::UnlessAutoApproved
        }
        fn requires_sanitization(&self) -> bool {
            false
        }
    }

    /// A tool that returns `Always`.
    struct HardApprovalTool;

    #[async_trait::async_trait]
    impl Tool for HardApprovalTool {
        fn name(&self) -> &str {
            "hard_gate"
        }
        fn description(&self) -> &str {
            "needs hard approval"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &JobContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text(
                "hard_ok",
                std::time::Instant::now().elapsed(),
            ))
        }
        fn requires_approval(&self, _params: &serde_json::Value) -> ApprovalRequirement {
            ApprovalRequirement::Always
        }
        fn requires_sanitization(&self) -> bool {
            false
        }
    }

    async fn setup_tools_and_job() -> (
        Arc<ToolRegistry>,
        Arc<ContextManager>,
        Arc<SafetyLayer>,
        Uuid,
    ) {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(SoftApprovalTool)).await;
        registry.register(Arc::new(HardApprovalTool)).await;

        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm.create_job("test", "approval test").await.unwrap();
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap()
            .unwrap();

        let safety = Arc::new(SafetyLayer::new(&SafetyConfig {
            max_output_length: 100_000,
            injection_check_enabled: false,
        }));

        (Arc::new(registry), cm, safety, job_id)
    }

    #[tokio::test]
    async fn test_execute_tool_task_blocks_without_context() {
        let (tools, cm, safety, job_id) = setup_tools_and_job().await;

        // Without approval context, UnlessAutoApproved is blocked
        let result = Scheduler::execute_tool_task(
            tools.clone(),
            cm.clone(),
            safety.clone(),
            None,
            job_id,
            "soft_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(
            result.is_err(),
            "soft_gate should be blocked without context"
        );

        // Always is also blocked
        let result = Scheduler::execute_tool_task(
            tools,
            cm,
            safety,
            None,
            job_id,
            "hard_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(
            result.is_err(),
            "hard_gate should be blocked without context"
        );
    }

    #[tokio::test]
    async fn test_execute_tool_task_autonomous_unblocks_soft() {
        let (tools, cm, safety, job_id) = setup_tools_and_job().await;

        // Autonomous execution only allows tools explicitly in scope.
        let result = Scheduler::execute_tool_task(
            tools.clone(),
            cm.clone(),
            safety.clone(),
            Some(ApprovalContext::autonomous_with_tools([
                "soft_gate".to_string()
            ])),
            job_id,
            "soft_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(
            result.is_ok(),
            "soft_gate should pass with autonomous context"
        );

        // But still blocks Always
        let result = Scheduler::execute_tool_task(
            tools,
            cm,
            safety,
            Some(ApprovalContext::autonomous()),
            job_id,
            "hard_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(
            result.is_err(),
            "hard_gate should still be blocked without explicit permission"
        );
    }

    #[tokio::test]
    async fn test_execute_tool_task_autonomous_with_permissions() {
        let (tools, cm, safety, job_id) = setup_tools_and_job().await;

        // Contained autonomous context with explicit permission for both tools
        // (Always-tier tools only run autonomously under containment). (MCP-1)
        let ctx = ApprovalContext::autonomous_with_tools_sandboxed(
            ["soft_gate".to_string(), "hard_gate".to_string()],
            true,
        );

        let result = Scheduler::execute_tool_task(
            tools.clone(),
            cm.clone(),
            safety.clone(),
            Some(ctx.clone()),
            job_id,
            "soft_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(result.is_ok(), "soft_gate should pass");

        let result = Scheduler::execute_tool_task(
            tools,
            cm,
            safety,
            Some(ctx),
            job_id,
            "hard_gate",
            serde_json::json!({}),
        )
        .await;
        assert!(
            result.is_ok(),
            "hard_gate should pass with explicit permission"
        );
    }

    struct NormalizedApprovalTool;

    #[async_trait::async_trait]
    impl Tool for NormalizedApprovalTool {
        fn name(&self) -> &str {
            "normalized_gate"
        }
        fn description(&self) -> &str {
            "approval depends on normalized params"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "safe": { "type": "boolean" }
                }
            })
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &JobContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text(
                "normalized_ok",
                std::time::Instant::now().elapsed(),
            ))
        }
        fn requires_approval(&self, params: &serde_json::Value) -> ApprovalRequirement {
            if params.get("safe").and_then(|v| v.as_bool()) == Some(true) {
                ApprovalRequirement::Never
            } else {
                ApprovalRequirement::Always
            }
        }
        fn requires_sanitization(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn test_execute_tool_task_normalizes_params_before_approval() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(NormalizedApprovalTool)).await;

        let cm = Arc::new(ContextManager::new(5));
        let job_id = cm.create_job("test", "normalized approval").await.unwrap(); // safety: test-only setup
        cm.update_context(job_id, |ctx| ctx.transition_to(JobState::InProgress, None))
            .await
            .unwrap() // safety: test-only setup
            .unwrap(); // safety: test-only setup

        let safety = Arc::new(SafetyLayer::new(&SafetyConfig {
            max_output_length: 100_000,
            injection_check_enabled: false,
        }));

        let result = Scheduler::execute_tool_task(
            Arc::new(registry),
            cm,
            safety,
            None,
            job_id,
            "normalized_gate",
            serde_json::json!({"safe": "true"}),
        )
        .await;

        #[rustfmt::skip]
        assert!( // safety: test-only assertion
            result.is_ok(),
            "stringified boolean should normalize before approval: {result:?}"
        );
    }

    #[test]
    fn container_supervisor_persists_terminal_status_to_store() {
        // Regression: the container-job supervisor previously finalized only the
        // in-memory JobContext (update_context) and never wrote the terminal
        // status to the store, so finished container jobs stayed `running` in
        // agent_jobs — a restart then flipped them to `interrupted`, surfacing a
        // successful contained job as Failed. Both container-supervisor terminal
        // exits (normal finish + container-create failure) must persist via
        // store.update_job_status, in addition to the host-path cancel call.
        // Source-asserted: the full spawned supervisor + container-manager path
        // is impractical to unit-test.
        let src = include_str!("scheduler.rs");
        let calls = src.matches(".update_job_status(").count();
        assert!(
            calls >= 3,
            "expected >=3 store persist calls in scheduler.rs (host cancel + \
             container finish + container create-failure); found {calls} — a \
             container-supervisor terminal site may have stopped persisting"
        );
    }
}
