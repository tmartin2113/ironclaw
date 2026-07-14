use async_trait::async_trait;
use std::sync::Arc;

use crate::context::JobContext;
use crate::pairing::PairingStore;
use crate::tools::tool::{ApprovalRequirement, Tool, ToolError, ToolOutput, require_str};

const CHANNEL: &str = "slack-relay";

pub struct PairingApproveTool {
    store: Arc<PairingStore>,
}

impl PairingApproveTool {
    pub fn new(store: Arc<PairingStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Tool for PairingApproveTool {
    fn name(&self) -> &str {
        "pairing_approve"
    }

    fn description(&self) -> &str {
        "Approve a Slack pairing code to bind the user's Slack account to their IronClaw user. The user receives the code in Slack and provides it here."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "The pairing code received in Slack (e.g. WZG8LQAB)"
                }
            },
            "required": ["code"]
        })
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &JobContext,
    ) -> Result<ToolOutput, ToolError> {
        let start = std::time::Instant::now();

        let code = require_str(&params, "code")?;
        let channel = CHANNEL;

        let user_id =
            crate::ownership::UserId::new(&ctx.user_id, crate::ownership::UserRole::Regular)
                .map_err(|e| ToolError::ExecutionFailed(format!("invalid user_id: {e}")))?;

        match self.store.approve(channel, code, &user_id).await {
            Ok(approval) => {
                let msg = format!(
                    "Pairing approved! Your {} account (external ID: {}) is now linked to your IronClaw user.",
                    approval.channel, approval.external_id
                );
                Ok(ToolOutput::text(&msg, start.elapsed()))
            }
            Err(e) => {
                let msg = format!(
                    "Pairing failed: {e}. Make sure the code is correct and hasn't expired."
                );
                Ok(ToolOutput::text(&msg, start.elapsed()))
            }
        }
    }

    fn requires_sanitization(&self) -> bool {
        false
    }

    fn requires_approval(&self, _params: &serde_json::Value) -> ApprovalRequirement {
        ApprovalRequirement::Always
    }

    /// Throttle pairing-approval attempts to defeat brute force.
    ///
    /// Pairing codes are 8 chars over a 32-symbol alphabet (~40 bits) with a
    /// 15-minute validity window. Without a cap, an attacker could hammer wrong
    /// codes at machine speed and search a meaningful fraction of the keyspace
    /// before expiry. Capping to 5/min and 20/hour per caller bounds an
    /// attacker to at most ~75 guesses across the 15-minute window
    /// (5 * 15 = 75, further clamped by the 20/hour ceiling to 20), which is a
    /// ~2^-34 chance against a 40-bit code — brute force is infeasible. The
    /// gate (`src/gate/approval.rs`) enforces this per-user, per-tool via the
    /// shared sliding-window `RateLimiter`.
    fn rate_limit_config(&self) -> Option<crate::tools::tool::ToolRateLimitConfig> {
        Some(crate::tools::tool::ToolRateLimitConfig::new(5, 20))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::registry::is_protected_tool_name;

    #[test]
    fn tool_metadata() {
        let store = Arc::new(PairingStore::new_noop());
        let tool = PairingApproveTool::new(store);
        assert_eq!(tool.name(), "pairing_approve");
        assert!(tool.description().contains("Slack"));
        let schema = tool.parameters_schema();
        assert!(schema["properties"]["code"].is_object());
        assert!(schema["properties"]["channel"].is_null());
    }

    #[test]
    fn always_requires_approval() {
        let store = Arc::new(PairingStore::new_noop());
        let tool = PairingApproveTool::new(store);
        assert_eq!(
            tool.requires_approval(&serde_json::json!({})),
            ApprovalRequirement::Always
        );
    }

    #[test]
    fn is_protected_builtin() {
        assert!(is_protected_tool_name("pairing_approve"));
    }

    #[test]
    fn channel_is_slack_relay() {
        assert_eq!(CHANNEL, "slack-relay");
    }

    #[test]
    fn approval_is_brute_force_rate_limited() {
        // Pairing codes are ~40 bits over a 15-minute window. Without a
        // per-caller cap, an attacker can hammer wrong codes at machine
        // speed. Assert the tool advertises a tight throttle so the gate
        // (src/gate/approval.rs) denies repeated attempts per user.
        let store = Arc::new(PairingStore::new_noop());
        let tool = PairingApproveTool::new(store);

        let config = tool
            .rate_limit_config()
            .expect("pairing_approve must declare a rate limit to resist brute force");

        assert_eq!(config.requests_per_minute, 5);
        assert_eq!(config.requests_per_hour, 20);
    }

    #[tokio::test]
    async fn rate_limiter_blocks_repeated_pairing_attempts() {
        // Drive the config through the real sliding-window limiter the gate
        // uses, proving the cap actually throttles a burst of attempts for a
        // single caller (per-user, per-tool key).
        use crate::tools::rate_limiter::RateLimiter;

        let store = Arc::new(PairingStore::new_noop());
        let tool = PairingApproveTool::new(store);
        let config = tool
            .rate_limit_config()
            .expect("pairing_approve must declare a rate limit");

        let limiter = RateLimiter::new();
        let user = "attacker";
        let name = tool.name();

        // Exhaust the per-minute cap.
        for _ in 0..config.requests_per_minute {
            let r = limiter.check_and_record(user, name, &config).await;
            assert!(r.is_allowed(), "attempts within the cap must be allowed");
        }

        // The next attempt for the same caller is throttled.
        let blocked = limiter.check_and_record(user, name, &config).await;
        assert!(
            !blocked.is_allowed(),
            "attempts beyond the per-minute cap must be rate limited"
        );

        // A different caller is unaffected (per-user isolation).
        let other = limiter
            .check_and_record("someone-else", name, &config)
            .await;
        assert!(other.is_allowed(), "the cap is per-caller, not global");
    }
}
