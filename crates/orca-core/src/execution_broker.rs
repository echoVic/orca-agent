use std::io;
use std::path::PathBuf;
use std::process::{Child, Command};

use crate::capability::{
    CapabilityCeiling, CapabilityProcessClass, CapabilityReceipt, EffectiveCapability,
    EnforcementState, ExecutionProfile, SandboxDenialReceipt, SandboxDenialSource,
    SandboxEnforcementDecision, SandboxProbeEvidence,
};
use orca_platform::process::ProcessJob;

#[derive(Debug)]
pub enum LaunchError {
    EnforcementUnavailable {
        backend: String,
        evidence: Vec<SandboxProbeEvidence>,
    },
    EnforcementAdvisory,
    UntrustedProcessClass,
    CapabilityCeilingExceeded,
    NetworkTargetsUnsupported,
    /// The profile requests remote execution, but no remote sandbox backend is
    /// wired into this broker. Rejecting fail-closed prevents a "nominally
    /// remote, actually local" launch from silently running on the host.
    RemoteBackendUnavailable,
    Cwd(io::Error),
    Spawn(io::Error),
}

#[derive(Clone, Copy)]
enum ProcessLaunch<'a> {
    Managed,
    Named(&'a str),
    Detached,
    WithoutTerminal,
}

#[derive(Debug)]
pub struct BrokerLaunch {
    pub child: Child,
    pub process_job: ProcessJob,
    pub receipt: CapabilityReceipt,
}

/// Single process-launch choke point shared by runtime, MCP and integrations.
#[derive(Clone, Debug)]
pub struct ExecutionBroker {
    enforcement: EnforcementState,
    profile: ExecutionProfile,
    backend: String,
    enforcement_evidence: Vec<SandboxProbeEvidence>,
    ceiling: CapabilityCeiling,
}

impl ExecutionBroker {
    pub fn new(enforcement: EnforcementState) -> Self {
        Self::with_backend(enforcement, "runtime-broker")
    }

    pub fn with_backend(enforcement: EnforcementState, backend: impl Into<String>) -> Self {
        Self {
            enforcement,
            profile: ExecutionProfile::Workspace,
            backend: backend.into(),
            enforcement_evidence: Vec::new(),
            ceiling: CapabilityCeiling::from(crate::capability::CapabilitySet::all()),
        }
    }

    pub fn with_backend_and_ceiling(
        enforcement: EnforcementState,
        backend: impl Into<String>,
        ceiling: CapabilityCeiling,
    ) -> Self {
        Self {
            enforcement,
            profile: ExecutionProfile::Workspace,
            backend: backend.into(),
            enforcement_evidence: Vec::new(),
            ceiling,
        }
    }

    pub fn with_enforcement_decision(decision: SandboxEnforcementDecision) -> Self {
        Self {
            enforcement: decision.state,
            profile: ExecutionProfile::Workspace,
            backend: decision.backend,
            enforcement_evidence: decision.probes,
            ceiling: CapabilityCeiling::from(crate::capability::CapabilitySet::all()),
        }
    }

    pub fn with_enforcement_decision_and_ceiling(
        decision: SandboxEnforcementDecision,
        ceiling: CapabilityCeiling,
    ) -> Self {
        Self {
            enforcement: decision.state,
            profile: ExecutionProfile::Workspace,
            backend: decision.backend,
            enforcement_evidence: decision.probes,
            ceiling,
        }
    }

    pub fn enforcement(&self) -> EnforcementState {
        self.enforcement
    }

    pub fn with_profile(mut self, profile: ExecutionProfile) -> Self {
        self.profile = profile;
        self.ceiling.capabilities = self
            .ceiling
            .capabilities
            .intersect(&profile.capability_ceiling())
            .expect("execution profile capability intersection is valid");
        self
    }

    pub fn profile(&self) -> ExecutionProfile {
        self.profile
    }

    pub fn launch(
        &self,
        command: Command,
        capability: EffectiveCapability,
    ) -> Result<BrokerLaunch, LaunchError> {
        self.launch_inner(command, capability, false, ProcessLaunch::Managed)
    }

    /// Launch an ordinary workload without tying its process boundary to the
    /// lifetime of this broker's owner. The caller must retain a durable
    /// ownership record and provide an explicit stop path for the child.
    pub fn launch_detached(
        &self,
        command: Command,
        capability: EffectiveCapability,
    ) -> Result<BrokerLaunch, LaunchError> {
        self.launch_inner(command, capability, false, ProcessLaunch::Detached)
    }

    pub fn launch_named(
        &self,
        command: Command,
        capability: EffectiveCapability,
        job_name: &str,
    ) -> Result<BrokerLaunch, LaunchError> {
        self.launch_inner(command, capability, false, ProcessLaunch::Named(job_name))
    }

    /// Authorize a platform-native launcher that cannot return a standard
    /// `std::process::Child` (for example Windows AppContainer/ConPTY). The
    /// adapter remains responsible for the kernel operation, while the broker
    /// owns the same class, target and enforcement checks as normal launches.
    pub fn authorize_platform(
        &self,
        capability: &EffectiveCapability,
    ) -> Result<CapabilityReceipt, LaunchError> {
        self.validate_capability(capability, false)?;
        Ok(capability.receipt(self.enforcement, self.backend.clone()))
    }

    /// Construct authority-bearing denial evidence for a backend refusal. The
    /// caller must use this only for an error returned by this broker/backend;
    /// child stdout/stderr is intentionally not accepted here.
    pub fn denial_receipt(
        &self,
        capability: &EffectiveCapability,
        operation: impl Into<String>,
        denied_path: Option<PathBuf>,
    ) -> SandboxDenialReceipt {
        SandboxDenialReceipt::new(
            capability.request_id.clone(),
            SandboxDenialSource::Backend,
            self.backend.clone(),
            denied_path,
            operation,
        )
    }

    #[allow(deprecated)]
    fn launch_inner(
        &self,
        mut command: Command,
        capability: EffectiveCapability,
        allow_user_trusted: bool,
        process_launch: ProcessLaunch<'_>,
    ) -> Result<BrokerLaunch, LaunchError> {
        self.validate_capability(&capability, allow_user_trusted)?;

        // The receipt's cwd is the launch boundary, not descriptive metadata.
        // Attach an open directory identity so a path replacement cannot
        // redirect the child between capability resolution and exec.
        crate::workspace_identity::attach_stable_cwd(&mut command, &capability.cwd)
            .map_err(LaunchError::Cwd)?;

        let (child, process_job) = match process_launch {
            ProcessLaunch::Named(name) => ProcessJob::spawn_named(&mut command, name),
            ProcessLaunch::Detached => ProcessJob::spawn_detached(&mut command),
            ProcessLaunch::Managed => ProcessJob::spawn(&mut command),
            ProcessLaunch::WithoutTerminal => ProcessJob::spawn_without_terminal(&mut command),
        }
        .map_err(LaunchError::Spawn)?;
        let receipt = capability.receipt(self.enforcement, self.backend.clone());
        Ok(BrokerLaunch {
            child,
            process_job,
            receipt,
        })
    }

    fn validate_capability(
        &self,
        capability: &EffectiveCapability,
        allow_user_trusted: bool,
    ) -> Result<(), LaunchError> {
        if capability.process_class == CapabilityProcessClass::UserTrustedIntegration
            && !allow_user_trusted
        {
            return Err(LaunchError::UntrustedProcessClass);
        }
        if !allow_user_trusted && !capability.network_targets.is_empty() {
            // The current platform adapters enforce network as an on/off
            // capability. A target list without a target-aware backend would
            // be an audit-only claim, so reject it instead of widening to all
            // network destinations.
            return Err(LaunchError::NetworkTargetsUnsupported);
        }
        capability
            .ensure_subset_of(&self.ceiling)
            .map_err(|_| LaunchError::CapabilityCeilingExceeded)?;
        if self.profile == ExecutionProfile::RemoteSandbox {
            // This broker has no remote launcher implementation. A backend
            // name is metadata only; never let it authorize the local spawn
            // path, which would run a "remote" workload on the host.
            return Err(LaunchError::RemoteBackendUnavailable);
        }
        if self.profile == ExecutionProfile::TrustedHost {
            return Ok(());
        }
        match self.enforcement {
            EnforcementState::Enforced => {}
            EnforcementState::Unavailable => {
                if capability.process_class != CapabilityProcessClass::UserTrustedIntegration {
                    return Err(LaunchError::EnforcementUnavailable {
                        backend: self.backend.clone(),
                        evidence: self.enforcement_evidence.clone(),
                    });
                }
            }
            EnforcementState::Advisory => {
                if capability.process_class != CapabilityProcessClass::UserTrustedIntegration {
                    return Err(LaunchError::EnforcementAdvisory);
                }
            }
        }
        Ok(())
    }

    /// Launch an explicitly user-owned integration. This path is intentionally
    /// advisory: it records the requested capability and keeps environment
    /// handling centralized, but never claims kernel sandbox enforcement.
    pub fn launch_user_trusted(
        &self,
        command: Command,
        request_id: impl Into<String>,
        cwd: impl Into<PathBuf>,
        capabilities: crate::capability::CapabilitySet,
    ) -> Result<BrokerLaunch, LaunchError> {
        self.launch_user_trusted_inner(
            command,
            request_id,
            cwd,
            capabilities,
            ProcessLaunch::Managed,
        )
    }

    /// Launch a user-owned helper without attaching it to the application's terminal.
    pub fn launch_user_trusted_without_terminal(
        &self,
        command: Command,
        request_id: impl Into<String>,
        cwd: impl Into<PathBuf>,
        capabilities: crate::capability::CapabilitySet,
    ) -> Result<BrokerLaunch, LaunchError> {
        self.launch_user_trusted_inner(
            command,
            request_id,
            cwd,
            capabilities,
            ProcessLaunch::WithoutTerminal,
        )
    }

    /// Launch an explicitly user-owned worker that must outlive this process.
    /// The detached process job has no kill-on-close policy; durable worker
    /// state and explicit stop/reap operations remain responsible for cleanup.
    pub fn launch_user_trusted_detached(
        &self,
        command: Command,
        request_id: impl Into<String>,
        cwd: impl Into<PathBuf>,
        capabilities: crate::capability::CapabilitySet,
    ) -> Result<BrokerLaunch, LaunchError> {
        self.launch_user_trusted_inner(
            command,
            request_id,
            cwd,
            capabilities,
            ProcessLaunch::Detached,
        )
    }

    pub fn launch_user_trusted_named(
        &self,
        command: Command,
        request_id: impl Into<String>,
        cwd: impl Into<PathBuf>,
        capabilities: crate::capability::CapabilitySet,
        job_name: &str,
    ) -> Result<BrokerLaunch, LaunchError> {
        self.launch_user_trusted_inner(
            command,
            request_id,
            cwd,
            capabilities,
            ProcessLaunch::Named(job_name),
        )
    }

    fn launch_user_trusted_inner(
        &self,
        command: Command,
        request_id: impl Into<String>,
        cwd: impl Into<PathBuf>,
        capabilities: crate::capability::CapabilitySet,
        process_launch: ProcessLaunch<'_>,
    ) -> Result<BrokerLaunch, LaunchError> {
        // User-owned integrations may originate from hook/configuration
        // contexts that still carry a relative cwd. Resolve it once at the
        // broker boundary; the subsequent stable-cwd attachment binds the
        // launch to the opened directory object.
        let cwd = cwd.into().canonicalize().map_err(LaunchError::Cwd)?;
        let request = crate::capability::CapabilityRequest::new(
            request_id,
            CapabilityProcessClass::UserTrustedIntegration,
            capabilities.clone(),
            cwd,
        );
        let effective = EffectiveCapability::resolve_user_trusted(
            request,
            capabilities,
            crate::approval_types::ApprovalMode::FullAuto,
        )
        .map_err(|_| LaunchError::EnforcementAdvisory)?;
        self.launch_inner(command, effective, true, process_launch)
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::{BrokerLaunch, ExecutionBroker, LaunchError};
    use crate::approval_types::ApprovalMode;
    use crate::capability::{
        CapabilityCeiling, CapabilityProcessClass, CapabilityRequest, CapabilitySet,
        EffectiveCapability, EnforcementState, ExecutionProfile, SandboxDenialSource,
        SandboxEnforcementDecision, SandboxProbeEvidence, SandboxProbeStatus,
    };

    fn read_only_capability(id: &str) -> EffectiveCapability {
        EffectiveCapability::resolve(
            CapabilityRequest::new(
                id,
                CapabilityProcessClass::SandboxedTool,
                CapabilitySet::read_only(),
                std::env::current_dir().expect("current directory"),
            ),
            CapabilitySet::read_only(),
            ApprovalMode::Plan,
        )
        .expect("resolve capability")
    }

    #[test]
    fn unavailable_backend_rejects_non_dangerous_launch() {
        let broker = ExecutionBroker::new(EnforcementState::Unavailable);
        let error = broker
            .launch(Command::new("true"), read_only_capability("broker-1"))
            .expect_err("unavailable backend must reject launch");
        assert!(matches!(error, LaunchError::EnforcementUnavailable { .. }));
    }

    #[test]
    fn unavailable_backend_error_preserves_injected_probe_evidence() {
        let evidence = SandboxProbeEvidence {
            backend: "seatbelt".to_string(),
            executable: Some("/usr/bin/sandbox-exec".into()),
            status: SandboxProbeStatus::ProbeDenied,
            exit_code: None,
            signal: Some(6),
            stderr: None,
            io_error: None,
        };
        let broker = ExecutionBroker::with_enforcement_decision(SandboxEnforcementDecision::new(
            EnforcementState::Unavailable,
            "seatbelt",
            vec![evidence.clone()],
        ));

        let error = broker
            .launch(
                Command::new("true"),
                read_only_capability("broker-evidence"),
            )
            .expect_err("unavailable backend must reject launch");
        let LaunchError::EnforcementUnavailable {
            backend,
            evidence: actual,
        } = error
        else {
            panic!("unexpected launch error: {error:?}");
        };
        assert_eq!(backend, "seatbelt");
        assert_eq!(actual, vec![evidence]);
    }

    #[test]
    fn trusted_host_is_explicit_and_independent_from_full_auto() {
        let unavailable = ExecutionBroker::new(EnforcementState::Unavailable);
        assert_eq!(unavailable.profile(), ExecutionProfile::Workspace);
        assert!(matches!(
            unavailable.launch(
                Command::new("true"),
                read_only_capability("workspace-unavailable")
            ),
            Err(LaunchError::EnforcementUnavailable { .. })
        ));

        let trusted = ExecutionBroker::new(EnforcementState::Unavailable)
            .with_profile(ExecutionProfile::TrustedHost);
        let mut launched = trusted
            .launch(
                Command::new("true"),
                read_only_capability("explicit-trusted-host"),
            )
            .expect("explicit trusted host profile");
        assert!(launched.child.wait().unwrap().success());
    }

    #[test]
    fn remote_sandbox_without_backend_refuses_local_launch() {
        // No remote backend is wired, so a RemoteSandbox profile must fail
        // closed instead of silently spawning the workload on the host.
        let broker = ExecutionBroker::new(EnforcementState::Enforced)
            .with_profile(ExecutionProfile::RemoteSandbox);
        let error = broker
            .launch(
                Command::new("true"),
                read_only_capability("remote-no-backend"),
            )
            .expect_err("remote sandbox without backend must reject");
        assert!(matches!(error, LaunchError::RemoteBackendUnavailable));

        // authorize_platform shares the same choke point and must also refuse.
        let platform_error = broker
            .authorize_platform(&read_only_capability("remote-no-backend-platform"))
            .expect_err("remote sandbox platform authorization must reject");
        assert!(matches!(
            platform_error,
            LaunchError::RemoteBackendUnavailable
        ));
    }

    #[test]
    fn enforced_launch_returns_receipt() {
        let broker = ExecutionBroker::new(EnforcementState::Enforced);
        let launched = broker
            .launch(Command::new("true"), read_only_capability("broker-2"))
            .expect("launch through broker");
        assert_eq!(launched.receipt.enforcement, EnforcementState::Enforced);
        assert_eq!(launched.receipt.request_id, "broker-2");
    }

    #[test]
    fn ordinary_launch_rejects_a_deserialized_trusted_capability() {
        let capability = EffectiveCapability::resolve_user_trusted(
            CapabilityRequest::new(
                "broker-trusted",
                CapabilityProcessClass::UserTrustedIntegration,
                CapabilitySet::all(),
                std::env::current_dir().expect("current directory"),
            ),
            CapabilitySet::all(),
            ApprovalMode::FullAuto,
        )
        .expect("resolve trusted capability");
        let encoded = serde_json::to_string(&capability).expect("serialize capability");
        let forged: EffectiveCapability =
            serde_json::from_str(&encoded).expect("deserialize capability");
        let broker = ExecutionBroker::new(EnforcementState::Enforced);

        let error = broker
            .launch(Command::new("true"), forged)
            .expect_err("ordinary launch must not accept trusted class");
        assert!(matches!(error, LaunchError::UntrustedProcessClass));
    }

    #[test]
    fn explicit_user_trusted_launcher_accepts_the_trusted_class() {
        let cwd = tempfile::tempdir().expect("cwd");
        let broker = ExecutionBroker::new(EnforcementState::Advisory);
        let launched = broker
            .launch_user_trusted(
                Command::new("true"),
                "broker-explicit-trusted",
                cwd.path().to_path_buf(),
                CapabilitySet::read_only(),
            )
            .expect("explicit trusted launcher");
        assert_eq!(
            launched.receipt.process_class,
            CapabilityProcessClass::UserTrustedIntegration
        );
        let mut child = launched.child;
        let _process_job = launched.process_job;
        assert!(child.wait().expect("wait child").success());
    }

    #[test]
    fn user_trusted_launcher_normalizes_relative_cwd_at_the_boundary() {
        let broker = ExecutionBroker::new(EnforcementState::Advisory);
        let launched = broker
            .launch_user_trusted(
                Command::new("true"),
                "broker-relative-cwd",
                ".",
                CapabilitySet::read_only(),
            )
            .expect("relative cwd should resolve before capability validation");
        let BrokerLaunch {
            mut child,
            process_job,
            receipt,
        } = launched;
        let _process_job = process_job;
        assert!(child.wait().expect("wait child").success());
        assert!(receipt.cwd.is_absolute());
    }

    #[test]
    fn target_scoped_network_is_rejected_until_backend_supports_it() {
        let mut request = CapabilityRequest::new(
            "broker-targets",
            CapabilityProcessClass::SandboxedTool,
            CapabilitySet::all(),
            std::env::current_dir().expect("current directory"),
        );
        request
            .network_targets
            .insert("api.example.com".to_string());
        let capability =
            EffectiveCapability::resolve(request, CapabilitySet::all(), ApprovalMode::FullAuto)
                .expect("resolve capability");
        let error = ExecutionBroker::new(EnforcementState::Enforced)
            .launch(Command::new("true"), capability)
            .expect_err("target-scoped network needs a target-aware adapter");
        assert!(matches!(error, LaunchError::NetworkTargetsUnsupported));
    }

    #[test]
    fn broker_rejects_a_capability_outside_its_root_ceiling() {
        let cwd = std::env::current_dir().expect("current directory");
        let mut request = CapabilityRequest::new(
            "broker-ceiling",
            CapabilityProcessClass::SandboxedTool,
            CapabilitySet::workspace_write(),
            &cwd,
        );
        request.write_roots = vec![cwd.join("src")];
        let capability = EffectiveCapability::resolve(
            request,
            CapabilitySet::workspace_write(),
            ApprovalMode::AutoEdit,
        )
        .expect("resolve capability");
        let broker = ExecutionBroker::with_backend_and_ceiling(
            EnforcementState::Enforced,
            "test",
            CapabilityCeiling {
                capabilities: CapabilitySet::workspace_write(),
                read_roots: None,
                write_roots: Some(vec![cwd.join("other")]),
                metadata_roots: None,
                denied_roots: Vec::new(),
                network_targets: None,
            },
        );
        let error = broker
            .launch(Command::new("true"), capability)
            .expect_err("root outside ceiling must be rejected");
        assert!(matches!(error, LaunchError::CapabilityCeilingExceeded));
    }

    #[test]
    fn backend_denial_receipt_is_bound_to_broker_backend() {
        let capability = read_only_capability("broker-denial");
        let receipt = ExecutionBroker::with_backend(EnforcementState::Enforced, "landlock+seccomp")
            .denial_receipt(
                &capability,
                "write",
                Some(capability.cwd.join(".git/index.lock")),
            );
        assert_eq!(receipt.source, SandboxDenialSource::Backend);
        assert_eq!(receipt.backend, "landlock+seccomp");
        assert_eq!(receipt.request_id, "broker-denial");
    }

    #[test]
    fn launch_uses_receipt_cwd_instead_of_caller_cwd() {
        let cwd = tempfile::tempdir().expect("cwd");
        let mut command = Command::new("true");
        command.current_dir("/path/that/does/not/exist");
        let broker = ExecutionBroker::new(EnforcementState::Enforced);
        let launched = broker
            .launch(
                command,
                EffectiveCapability::resolve(
                    CapabilityRequest::new(
                        "broker-cwd",
                        CapabilityProcessClass::SandboxedTool,
                        CapabilitySet::read_only(),
                        cwd.path().to_path_buf(),
                    ),
                    CapabilitySet::read_only(),
                    ApprovalMode::Plan,
                )
                .expect("resolve capability"),
            )
            .expect("broker must override caller cwd");
        let mut child = launched.child;
        let _process_job = launched.process_job;
        assert!(child.wait().expect("wait child").success());
    }
}
