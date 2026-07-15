//! Docker primitives for worker/container execution.
//!
//! This module provides the low-level Docker building blocks used by the
//! orchestrator worker path and the setup wizard:
//! - [`check_docker`] / [`detect`] — detect Docker availability and platform.
//! - [`ContainerRunner`] / [`connect_docker`] — create/run/clean up containers.
//! - [`SandboxConfig`] / [`SandboxPolicy`] / [`ResourceLimits`] — config types.
//!
//! # Network isolation
//!
//! Network egress is **no longer** enforced by an in-process allow-list proxy.
//! It is enforced by a host kernel firewall (nftables owner-match on uid
//! `ironclaw` + `DOCKER-USER` rules on the worker subnet): the agent and its
//! workers get open internet but cannot reach the internal LAN/tailnet/pg/
//! sibling containers. See
//! `docs/plans/2026-07-15-egress-lockdown-autonomous-containment-design.md`.
//! The former `SandboxManager` + `proxy` submodule were removed as dead code
//! once that firewall superseded them.
//!
//! # Container hardening (worker path, `src/orchestrator/job_manager.rs`)
//!
//! - Non-root execution (UID 1000); all Linux capabilities dropped, only
//!   essential ones added back; `no-new-privileges`.
//! - Dedicated `ironclaw-jobs` docker network (not the default bridge).
//! - `/tmp` tmpfs; workspace bind only; auto-cleanup after execution.

pub mod config;
pub mod container;
pub mod detect;
pub mod error;

pub use config::{ResourceLimits, SandboxConfig, SandboxPolicy};
pub use container::{ContainerOutput, ContainerRunner, connect_docker};
pub use detect::{DockerDetection, DockerStatus, Platform, check_docker};
pub use error::{Result, SandboxError};

/// Default allowlist getter (re-export for convenience).
pub fn default_allowlist() -> Vec<String> {
    config::default_allowlist()
}

/// Default credential mappings getter (re-export for convenience).
pub fn default_credential_mappings() -> Vec<crate::secrets::CredentialMapping> {
    config::default_credential_mappings()
}
