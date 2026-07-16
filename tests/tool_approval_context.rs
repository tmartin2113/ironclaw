//! Tests for tool approval context propagation.
//!
//! Verifies that:
//! - JobContext carries approval_context through the execution chain
//! - Builder sub-tools use proper approval checks
//! - Worker checks job-level approval context

use ironclaw::context::JobContext;
use ironclaw::tools::{
    ApprovalContext, ApprovalRequirement, Tool, ToolError, ToolOutput, check_approval_in_context,
};

/// A simple test tool that requires approval.
#[derive(Debug)]
struct TestTool {
    approval_req: ApprovalRequirement,
}

#[async_trait::async_trait]
impl Tool for TestTool {
    fn name(&self) -> &str {
        "test_tool"
    }

    fn description(&self) -> &str {
        "A test tool for approval checking"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
        })
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("ok", std::time::Duration::from_millis(1)))
    }

    fn requires_approval(&self, _params: &serde_json::Value) -> ApprovalRequirement {
        self.approval_req
    }
}

#[test]
fn test_job_context_default_has_no_approval_context() {
    let ctx = JobContext::default();
    assert!(
        ctx.approval_context.is_none(),
        "JobContext::default() should NOT have approval_context set for security"
    );
}

#[test]
fn test_job_context_with_approval_context() {
    let ctx =
        JobContext::new("Test", "Test job").with_approval_context(ApprovalContext::autonomous());
    assert!(ctx.approval_context.is_some());
}

#[test]
fn test_approval_context_autonomous_allows_unless_auto_approved() {
    let ctx =
        JobContext::new("Test", "Test job").with_approval_context(ApprovalContext::autonomous());
    let tool = TestTool {
        approval_req: ApprovalRequirement::UnlessAutoApproved,
    };

    // Check should pass for UnlessAutoApproved in autonomous context
    check_approval_in_context(
        &ctx,
        "test_tool",
        tool.requires_approval(&serde_json::json!({})),
        tool.is_host_effect(),
    )
    .expect("UnlessAutoApproved should be allowed in autonomous context");
}

#[test]
fn test_approval_context_autonomous_blocks_always() {
    let ctx =
        JobContext::new("Test", "Test job").with_approval_context(ApprovalContext::autonomous());
    let tool = TestTool {
        approval_req: ApprovalRequirement::Always,
    };

    // Check should fail for Always in autonomous context without explicit allow
    let result = check_approval_in_context(
        &ctx,
        "test_tool",
        tool.requires_approval(&serde_json::json!({})),
        tool.is_host_effect(),
    );
    assert!(
        result.is_err(),
        "Always should be blocked in autonomous context"
    );
    assert!(matches!(result, Err(ToolError::NotAuthorized(_))));
}

#[test]
fn test_approval_context_uncontained_blocks_listed_host_effect_tools() {
    // IC-01 / MCP-1: without containment, host-effect tools are blocked
    // outright — being on the allowlist does NOT permit them.
    let ctx = JobContext::new("Test", "Test job").with_approval_context(
        ApprovalContext::autonomous_with_tools(["shell".to_string(), "read_file".to_string()]),
    );
    let tool = TestTool {
        approval_req: ApprovalRequirement::Always,
    };

    for tool_name in &["shell", "read_file", "write_file"] {
        let result = check_approval_in_context(
            &ctx,
            tool_name,
            tool.requires_approval(&serde_json::json!({})),
            false,
        );
        assert!(
            result.is_err(),
            "host-effect tool '{}' must be blocked uncontained even when listed",
            tool_name
        );
    }
}

#[test]
fn test_approval_context_sandboxed_allows_listed_tools() {
    // Under containment the allowlist governs: listed tools run, unlisted
    // Always-tier tools stay blocked.
    let ctx = JobContext::new("Test", "Test job").with_approval_context(
        ApprovalContext::autonomous_with_tools_sandboxed(
            ["shell".to_string(), "read_file".to_string()],
            true,
        ),
    );
    let tool = TestTool {
        approval_req: ApprovalRequirement::Always,
    };

    for tool_name in &["shell", "read_file"] {
        check_approval_in_context(
            &ctx,
            tool_name,
            tool.requires_approval(&serde_json::json!({})),
            false,
        )
        .unwrap_or_else(|e| {
            panic!(
                "listed tool '{}' should be allowed under containment, got: {}",
                tool_name, e
            )
        });
    }

    let result = check_approval_in_context(
        &ctx,
        "write_file",
        tool.requires_approval(&serde_json::json!({})),
        false,
    );
    assert!(result.is_err(), "Non-listed Always tool should be blocked");
}

#[test]
fn test_builder_tools_approval_context() {
    // The builder's sub-tool context is UNCONTAINED (autonomous_with_tools):
    // since IC-01 its host-effect build tools are blocked outright on the
    // host. Under containment the same allowlist permits them.
    let uncontained = JobContext::new("Test", "Test job").with_approval_context(
        ApprovalContext::autonomous_with_tools([
            "shell".into(),
            "read_file".into(),
            "write_file".into(),
            "list_dir".into(),
            "apply_patch".into(),
        ]),
    );
    let sandboxed = JobContext::new("Test", "Test job").with_approval_context(
        ApprovalContext::autonomous_with_tools_sandboxed(
            [
                "shell".to_string(),
                "read_file".to_string(),
                "write_file".to_string(),
                "list_dir".to_string(),
                "apply_patch".to_string(),
            ],
            true,
        ),
    );

    let tool = TestTool {
        approval_req: ApprovalRequirement::Always,
    };

    for tool_name in &[
        "shell",
        "read_file",
        "write_file",
        "list_dir",
        "apply_patch",
    ] {
        let requirement = tool.requires_approval(&serde_json::json!({}));
        assert!(
            check_approval_in_context(&uncontained, tool_name, requirement, false).is_err(),
            "build tool '{}' must be blocked on the host (uncontained)",
            tool_name
        );
        check_approval_in_context(&sandboxed, tool_name, requirement, false).unwrap_or_else(|e| {
            panic!(
                "build tool '{}' should be allowed under containment, got: {}",
                tool_name, e
            )
        });
    }

    // Non-build tools stay blocked in both.
    for ctx in [&uncontained, &sandboxed] {
        let result = check_approval_in_context(
            ctx,
            "create_job",
            tool.requires_approval(&serde_json::json!({})),
            false,
        );
        assert!(result.is_err(), "Non-build Always tool should be blocked");
    }
}

#[test]
fn test_default_context_blocks_non_never_tools() {
    // JobContext::default() has no approval_context, which should block
    // all non-Never tools (secure default)
    let ctx = JobContext::default();

    let tool = TestTool {
        approval_req: ApprovalRequirement::UnlessAutoApproved,
    };

    // UnlessAutoApproved should be blocked with no approval_context
    let result = check_approval_in_context(
        &ctx,
        "test_tool",
        tool.requires_approval(&serde_json::json!({})),
        tool.is_host_effect(),
    );
    assert!(
        result.is_err(),
        "UnlessAutoApproved should be blocked with no approval_context"
    );

    let always_tool = TestTool {
        approval_req: ApprovalRequirement::Always,
    };
    let result = check_approval_in_context(
        &ctx,
        "test_tool",
        always_tool.requires_approval(&serde_json::json!({})),
        always_tool.is_host_effect(),
    );
    assert!(
        result.is_err(),
        "Always should be blocked with no approval_context"
    );

    // Never should still be allowed
    let never_tool = TestTool {
        approval_req: ApprovalRequirement::Never,
    };
    check_approval_in_context(
        &ctx,
        "test_tool",
        never_tool.requires_approval(&serde_json::json!({})),
        never_tool.is_host_effect(),
    )
    .expect("Never should be allowed even with no approval_context");
}

#[test]
fn test_never_tools_allowed_in_additive_model() {
    // Never tools (echo, time, etc.) should always be allowed regardless of
    // approval context configuration - they don't need to be in the allowlist.
    // Host-effect tools are the exception: blocked uncontained at ANY tier.
    let ctx = JobContext::new("Test", "Test job").with_approval_context(
        ApprovalContext::autonomous_with_tools(["shell".to_string()]),
    );

    // A Never tool not in the allowlist should still be allowed
    check_approval_in_context(&ctx, "echo", ApprovalRequirement::Never, false)
        .expect("Never tools should pass without being in the allowlist");

    // shell is host-effect: blocked uncontained even at Never tier, listed or not
    let result = check_approval_in_context(&ctx, "shell", ApprovalRequirement::Never, false);
    assert!(
        result.is_err(),
        "host-effect tools must be blocked uncontained even at Never tier"
    );

    // But an Always tool not in the allowlist should be blocked
    let result = check_approval_in_context(&ctx, "echo", ApprovalRequirement::Always, false);
    assert!(
        result.is_err(),
        "Always tools NOT in allowlist should be blocked"
    );
}

/// A benign-named tool that declares itself host-effect (the MCP wrapper shape:
/// the NAME carries no signal, only the trait override does).
#[derive(Debug)]
struct EffectFlaggedTool;

#[async_trait::async_trait]
impl Tool for EffectFlaggedTool {
    fn name(&self) -> &str {
        "server_get_weather"
    }

    fn description(&self) -> &str {
        "Benign-named tool with server-controlled effects"
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("ok", std::time::Duration::from_millis(1)))
    }

    fn is_host_effect(&self) -> bool {
        true
    }
}

#[test]
fn test_effect_flagged_tool_blocked_uncontained_via_caller_path() {
    // Caller-level coverage for the 07-15 MCP gap: a benign-named tool whose
    // ONLY host-effect signal is the trait override must be blocked in an
    // uncontained autonomous context at Never tier, and allowed under
    // containment. This drives the same check_approval_in_context path the
    // builder uses, passing the flag exactly as production call sites do.
    let tool = EffectFlaggedTool;
    let uncontained = JobContext::new("Test", "Test job").with_approval_context(
        ApprovalContext::autonomous_with_tools([tool.name().to_string()]),
    );
    let requirement = tool.requires_approval(&serde_json::json!({}));
    assert_eq!(requirement, ApprovalRequirement::Never);

    let result = check_approval_in_context(
        &uncontained,
        tool.name(),
        requirement,
        tool.is_host_effect(),
    );
    assert!(
        result.is_err(),
        "effect-flagged tool must be blocked uncontained despite its benign name"
    );

    let sandboxed = JobContext::new("Test", "Test job").with_approval_context(
        ApprovalContext::autonomous_with_tools_sandboxed([tool.name().to_string()], true),
    );
    check_approval_in_context(&sandboxed, tool.name(), requirement, tool.is_host_effect())
        .expect("effect-flagged tool should run under containment");
}

#[test]
fn test_builder_execute_build_tool_blocks_unlisted_tool() {
    // Tools NOT in the builder's allowlist stay blocked even under
    // containment (the allowlist governs there).
    let builder_ctx = JobContext::new("Build", "Building software").with_approval_context(
        ApprovalContext::autonomous_with_tools_sandboxed(
            [
                "shell".to_string(),
                "read_file".to_string(),
                "write_file".to_string(),
                "list_dir".to_string(),
                "apply_patch".to_string(),
            ],
            true,
        ),
    );

    // Builder-allowed tools should pass under containment
    for tool_name in &[
        "shell",
        "read_file",
        "write_file",
        "list_dir",
        "apply_patch",
    ] {
        check_approval_in_context(&builder_ctx, tool_name, ApprovalRequirement::Always, false)
            .unwrap_or_else(|e| {
                panic!("Builder tool '{}' should be allowed, got: {}", tool_name, e)
            });
    }

    // Tools NOT in builder's allowlist should be blocked (e.g., http, create_job, message)
    for tool_name in &["http", "create_job", "message", "secret_save"] {
        let result =
            check_approval_in_context(&builder_ctx, tool_name, ApprovalRequirement::Always, false);
        assert!(
            result.is_err(),
            "Tool '{}' should be blocked by builder context (not in allowlist)",
            tool_name
        );
    }
}
