//! Public conformance tests for execution-environment identity and authority.

use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use plakous_model::{AttemptId, DigestAlgorithm, DigestDomain, RunId};
use plakous_tools::{
    EnvironmentVariableName, ExecutionBackendKind, ExecutionEnvironment,
    ExecutionEnvironmentConfig, ExecutionEnvironmentDescriptor, ExecutionEnvironmentError,
    ExecutionEnvironmentErrorKind, ExecutionEnvironmentLimits, ExecutionEnvironmentScope,
    FilesystemContainment, HostPathFormat, MAX_ENVIRONMENT_CLEANUP_DURATION,
    MAX_ENVIRONMENT_EXECUTION_DURATION, MAX_ENVIRONMENT_NAME_BYTES, MAX_ENVIRONMENT_OUTPUT_BYTES,
    NetworkContainment, ProcessContainment,
};

type TestError = Box<dyn std::error::Error>;

fn run_id(value: u8) -> Result<RunId, TestError> {
    Ok(RunId::from_str(&format!(
        "00000000-0000-0000-0000-{value:012x}"
    ))?)
}

fn attempt_id(value: u8) -> Result<AttemptId, TestError> {
    Ok(AttemptId::from_str(&format!(
        "00000000-0000-0000-0000-{value:012x}"
    ))?)
}

fn config() -> ExecutionEnvironmentConfig {
    ExecutionEnvironmentConfig::default()
}

fn host(
    root: &Path,
    cwd: &str,
    scope: ExecutionEnvironmentScope,
    config: ExecutionEnvironmentConfig,
) -> Result<ExecutionEnvironment, ExecutionEnvironmentError> {
    ExecutionEnvironment::host(scope, root, cwd, config)
}

#[test]
fn host_authority_allocations_are_distinct_and_paths_are_canonical() -> Result<(), TestError> {
    let workspace = tempfile::tempdir()?;
    fs::create_dir(workspace.path().join("src"))?;
    let scope = ExecutionEnvironmentScope::Run(run_id(1)?);
    let first = host(workspace.path(), "src", scope, config())?;
    let second = host(workspace.path(), "src/.", scope, config())?;

    assert_eq!(first.descriptor(), second.descriptor());
    assert_ne!(
        first.backend().authority_id(),
        second.backend().authority_id()
    );
    assert_eq!(first.root(), second.root());
    assert_eq!(first.cwd(), second.cwd());
    assert_eq!(first.config(), second.config());
    assert_eq!(first.root(), workspace.path().canonicalize()?);
    assert_eq!(first.cwd(), workspace.path().join("src").canonicalize()?);
    assert_eq!(first.relative_cwd(), Path::new("src"));
    assert_eq!(first.backend().kind(), ExecutionBackendKind::Runner);
    assert_eq!(first.backend().semantic_revision().get(), 15);
    assert_eq!(first.backend().authority_revision().get(), 1);
    assert_eq!(first.backend().operating_system(), std::env::consts::OS);
    assert_eq!(first.backend().path_format(), HostPathFormat::UnixUtf8);
    #[cfg(windows)]
    assert_eq!(first.backend().path_format(), HostPathFormat::WindowsUtf8);
    let containment = first.backend().containment();
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            containment.filesystem(),
            FilesystemContainment::LinuxDescriptorRelativeNoFollow
        );
        assert_eq!(
            containment.process(),
            ProcessContainment::InheritsHostAuthority
        );
        assert_eq!(
            containment.network(),
            NetworkContainment::InheritsHostAuthority
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        assert_eq!(
            containment.filesystem(),
            FilesystemContainment::HostPathPolicyOnly
        );
        assert_eq!(
            containment.process(),
            ProcessContainment::InheritsHostAuthority
        );
        assert_eq!(
            containment.network(),
            NetworkContainment::InheritsHostAuthority
        );
    }
    assert_eq!(
        first.descriptor().digest().algorithm(),
        DigestAlgorithm::Sha256
    );
    assert_eq!(
        first.descriptor().digest().domain(),
        DigestDomain::ExecutionEnvironment
    );
    assert_eq!(
        first.descriptor().digest().version(),
        plakous_tools::EXECUTION_ENVIRONMENT_DIGEST_VERSION
    );
    assert!(first.matches_descriptor(first.descriptor()));
    first.verify_descriptor(first.descriptor())?;
    Ok(())
}

#[test]
fn symlinked_workspace_alias_has_one_canonical_path_under_distinct_authority()
-> Result<(), TestError> {
    use std::os::unix::fs::symlink;

    let parent = tempfile::tempdir()?;
    let workspace = parent.path().join("workspace");
    fs::create_dir(&workspace)?;
    let alias = parent.path().join("workspace-alias");
    symlink(&workspace, &alias)?;
    let scope = ExecutionEnvironmentScope::Run(run_id(2)?);

    let direct = host(&workspace, ".", scope, config())?;
    let through_alias = host(&alias, ".", scope, config())?;
    assert_eq!(direct.descriptor(), through_alias.descriptor());
    assert_ne!(
        direct.backend().authority_id(),
        through_alias.backend().authority_id()
    );
    assert_eq!(direct.root(), through_alias.root());
    assert_eq!(direct.cwd(), through_alias.cwd());
    Ok(())
}

#[test]
fn defaults_delegate_nothing_and_limits_are_bounded() {
    let config = ExecutionEnvironmentConfig::default();
    let limits = config.limits();
    assert!((1..=MAX_ENVIRONMENT_OUTPUT_BYTES).contains(&limits.max_stdout_bytes()));
    assert!((1..=MAX_ENVIRONMENT_OUTPUT_BYTES).contains(&limits.max_stderr_bytes()));
    assert!((1..=MAX_ENVIRONMENT_OUTPUT_BYTES).contains(&limits.max_artifact_bytes()));
    assert!(limits.execution_duration() <= MAX_ENVIRONMENT_EXECUTION_DURATION);
    assert!(limits.cleanup_duration() <= MAX_ENVIRONMENT_CLEANUP_DURATION);
}

#[test]
fn every_limit_field_independently_invalidates_identity() -> Result<(), TestError> {
    let workspace = tempfile::tempdir()?;
    let scope = ExecutionEnvironmentScope::Run(run_id(5)?);
    let baseline_limits = ExecutionEnvironmentLimits::new(
        100,
        100,
        150,
        1_000,
        Duration::from_secs(30),
        Duration::from_secs(5),
    )?;
    let baseline = host(
        workspace.path(),
        ".",
        scope,
        ExecutionEnvironmentConfig::new(baseline_limits),
    )?;
    let baseline_digest = baseline.descriptor().digest();
    let mutations = [
        ExecutionEnvironmentLimits::new(
            90,
            100,
            150,
            1_000,
            Duration::from_secs(30),
            Duration::from_secs(5),
        )?,
        ExecutionEnvironmentLimits::new(
            100,
            90,
            150,
            1_000,
            Duration::from_secs(30),
            Duration::from_secs(5),
        )?,
        ExecutionEnvironmentLimits::new(
            100,
            100,
            160,
            1_000,
            Duration::from_secs(30),
            Duration::from_secs(5),
        )?,
        ExecutionEnvironmentLimits::new(
            100,
            100,
            150,
            1_001,
            Duration::from_secs(30),
            Duration::from_secs(5),
        )?,
        ExecutionEnvironmentLimits::new(
            100,
            100,
            150,
            1_000,
            Duration::from_secs(31),
            Duration::from_secs(5),
        )?,
        ExecutionEnvironmentLimits::new(
            100,
            100,
            150,
            1_000,
            Duration::from_secs(30),
            Duration::from_secs(6),
        )?,
    ];

    for limits in mutations {
        let candidate = host(
            workspace.path(),
            ".",
            scope,
            ExecutionEnvironmentConfig::new(limits),
        )?;
        assert_ne!(candidate.descriptor().digest(), baseline_digest);
    }
    Ok(())
}

#[test]
fn path_and_scope_changes_invalidate_identity() -> Result<(), TestError> {
    let first_workspace = tempfile::tempdir()?;
    fs::create_dir(first_workspace.path().join("nested"))?;
    let second_workspace = tempfile::tempdir()?;
    let run = run_id(6)?;
    let baseline = host(
        first_workspace.path(),
        ".",
        ExecutionEnvironmentScope::Run(run),
        config(),
    )?;
    let baseline_digest = baseline.descriptor().digest();

    let candidates = [
        host(
            first_workspace.path(),
            "nested",
            ExecutionEnvironmentScope::Run(run),
            config(),
        )?,
        host(
            second_workspace.path(),
            ".",
            ExecutionEnvironmentScope::Run(run),
            config(),
        )?,
        host(
            first_workspace.path(),
            ".",
            ExecutionEnvironmentScope::Attempt {
                run_id: run,
                attempt_id: attempt_id(7)?,
            },
            config(),
        )?,
    ];
    for candidate in candidates {
        assert_ne!(candidate.descriptor().digest(), baseline_digest);
    }
    Ok(())
}

#[test]
fn descriptor_serde_is_reconstruction_complete_and_live_verification_fails_closed()
-> Result<(), TestError> {
    let workspace = tempfile::tempdir()?;
    let environment = host(
        workspace.path(),
        ".",
        ExecutionEnvironmentScope::Run(run_id(8)?),
        config(),
    )?;
    let encoded = serde_json::to_value(environment.descriptor())?;
    let round_trip: ExecutionEnvironmentDescriptor = serde_json::from_value(encoded.clone())?;
    assert_eq!(environment.descriptor(), &round_trip);
    assert!(environment.matches_descriptor(&round_trip));
    environment.verify_descriptor(&round_trip)?;

    let mut changed_scope = encoded.clone();
    changed_scope["scope"] = serde_json::json!({ "Run": run_id(9)? });
    assert!(serde_json::from_value::<ExecutionEnvironmentDescriptor>(changed_scope).is_err());
    let other_scope = host(
        workspace.path(),
        ".",
        ExecutionEnvironmentScope::Run(run_id(9)?),
        config(),
    )?;
    assert!(!environment.matches_descriptor(other_scope.descriptor()));
    assert_eq!(
        environment
            .verify_descriptor(other_scope.descriptor())
            .err()
            .map(|error| error.kind()),
        Some(ExecutionEnvironmentErrorKind::IdentityMismatch)
    );

    let mut changed_backend = encoded.clone();
    changed_backend["backend"]["semantic_revision"] = serde_json::json!(u64::MAX);
    assert!(serde_json::from_value::<ExecutionEnvironmentDescriptor>(changed_backend).is_err());

    let digest = encoded["digest"]
        .as_str()
        .ok_or("digest text missing")?
        .to_owned();
    let [algorithm, domain, version, hex] = digest.split(':').collect::<Vec<_>>()[..] else {
        return Err("digest text is not four fields".into());
    };
    let flipped = if hex.ends_with('0') { "1" } else { "0" };
    for invalid_digest in [
        format!("{algorithm}:{domain}:{version}:{}{flipped}", &hex[..63]),
        format!("{algorithm}:approval:{version}:{hex}"),
        format!("{algorithm}:{domain}:{}:{hex}", u32::MAX),
        format!("unsupported:{domain}:{version}:{hex}"),
    ] {
        let mut invalid = encoded.clone();
        invalid["digest"] = serde_json::json!(invalid_digest);
        assert!(serde_json::from_value::<ExecutionEnvironmentDescriptor>(invalid).is_err());
    }
    let mut unknown = encoded;
    unknown["unexpected"] = serde_json::json!(true);
    assert!(serde_json::from_value::<ExecutionEnvironmentDescriptor>(unknown).is_err());
    Ok(())
}

#[test]
fn constructors_reject_invalid_environment_variable_names() {
    for invalid in ["", "Path", "path", "1PATH", "BAD-NAME", "NON_ASCII_界"] {
        assert_eq!(
            EnvironmentVariableName::new(invalid)
                .err()
                .map(|error| error.kind()),
            Some(ExecutionEnvironmentErrorKind::InvalidEnvironmentVariable)
        );
    }
    assert!(EnvironmentVariableName::new("_TOKEN").is_ok());
    assert_eq!(
        EnvironmentVariableName::new("X".repeat(MAX_ENVIRONMENT_NAME_BYTES + 1))
            .err()
            .map(|error| error.kind()),
        Some(ExecutionEnvironmentErrorKind::InvalidEnvironmentVariable)
    );
}

#[test]
fn constructors_reject_invalid_output_and_deadline_limits() {
    let invalid = [
        ExecutionEnvironmentLimits::new(0, 1, 1, 1, Duration::from_secs(1), Duration::from_secs(1)),
        ExecutionEnvironmentLimits::new(2, 2, 1, 1, Duration::from_secs(1), Duration::from_secs(1)),
        ExecutionEnvironmentLimits::new(
            1,
            1,
            2,
            MAX_ENVIRONMENT_OUTPUT_BYTES + 1,
            Duration::from_secs(1),
            Duration::from_secs(1),
        ),
        ExecutionEnvironmentLimits::new(1, 1, 2, 1, Duration::ZERO, Duration::from_secs(1)),
        ExecutionEnvironmentLimits::new(
            1,
            1,
            2,
            1,
            MAX_ENVIRONMENT_EXECUTION_DURATION + Duration::from_nanos(1),
            Duration::from_secs(1),
        ),
        ExecutionEnvironmentLimits::new(
            1,
            1,
            2,
            1,
            Duration::from_secs(1),
            MAX_ENVIRONMENT_CLEANUP_DURATION + Duration::from_nanos(1),
        ),
    ];
    assert!(invalid.iter().all(|result| {
        result.as_ref().err().map(ExecutionEnvironmentError::kind)
            == Some(ExecutionEnvironmentErrorKind::InvalidLimit)
    }));
}

#[test]
fn debug_redacts_paths() -> Result<(), TestError> {
    let workspace = tempfile::Builder::new()
        .prefix("SECRET_PATH_SENTINEL")
        .tempdir()?;
    let config = ExecutionEnvironmentConfig::default();
    let environment = host(
        workspace.path(),
        ".",
        ExecutionEnvironmentScope::Run(run_id(10)?),
        config,
    )?;
    assert!(!format!("{environment:?}").contains("SECRET_PATH_SENTINEL"));
    Ok(())
}

#[test]
fn workspace_rejects_traversal_missing_cwd_and_symlink_escape() -> Result<(), TestError> {
    let workspace = tempfile::tempdir()?;
    let scope = ExecutionEnvironmentScope::Run(run_id(11)?);
    for cwd in ["../outside", "/absolute", "missing"] {
        assert_eq!(
            host(workspace.path(), cwd, scope, config())
                .err()
                .map(|error| error.kind()),
            Some(ExecutionEnvironmentErrorKind::Workspace)
        );
    }
    {
        use std::os::unix::fs::symlink;

        let outside = tempfile::tempdir()?;
        symlink(outside.path(), workspace.path().join("escape"))?;
        assert_eq!(
            host(workspace.path(), "escape", scope, config())
                .err()
                .map(|error| error.kind()),
            Some(ExecutionEnvironmentErrorKind::Workspace)
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_canonical_paths_fail_closed() -> Result<(), TestError> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let parent = tempfile::tempdir()?;
    let root = parent.path().join(OsStr::from_bytes(b"workspace-\xff"));
    fs::create_dir(&root)?;
    assert_eq!(
        host(
            &root,
            ".",
            ExecutionEnvironmentScope::Run(run_id(12)?),
            config(),
        )
        .err()
        .map(|error| error.kind()),
        Some(ExecutionEnvironmentErrorKind::Workspace)
    );
    Ok(())
}

#[test]
fn public_environment_values_preserve_send_sync_contracts() {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<ExecutionEnvironment>();
    assert_send_sync::<ExecutionEnvironmentConfig>();
    assert_send_sync::<ExecutionEnvironmentDescriptor>();
    assert_send_sync::<ExecutionEnvironmentLimits>();
}

#[test]
fn host_process_prefix_is_reconstructive() -> Result<(), TestError> {
    use plakous_tools::{HostProcessOptions, WorkspacePolicy};
    let workspace = tempfile::tempdir()?;
    fs::create_dir(workspace.path().join("first-prefix"))?;
    fs::create_dir(workspace.path().join("second-prefix"))?;
    let make = |prefix: &str| {
        ExecutionEnvironment::host_with_policy_and_process_options(
            ExecutionEnvironmentScope::Run(run_id(99)?),
            WorkspacePolicy::host(workspace.path(), ".")?,
            ExecutionEnvironmentConfig::default(),
            HostProcessOptions::new(Some(prefix.into()))?,
        )
        .map_err(Into::<TestError>::into)
    };
    let first = make("first-prefix")?;
    let fresh = make("first-prefix")?;
    let changed = make("second-prefix")?;
    assert_eq!(first.descriptor().digest(), fresh.descriptor().digest());
    assert_ne!(first.descriptor().digest(), changed.descriptor().digest());
    assert!(!changed.matches_descriptor(first.descriptor()));
    let encoded = serde_json::to_string(first.descriptor())?;
    assert!(encoded.contains("first-prefix"));
    let decoded: ExecutionEnvironmentDescriptor = serde_json::from_str(&encoded)?;
    assert!(first.matches_descriptor(&decoded));
    let rebuilt = ExecutionEnvironment::host_with_policy(
        ExecutionEnvironmentScope::Run(run_id(99)?),
        WorkspacePolicy::host(workspace.path(), ".")?,
        decoded.config().clone(),
    )?;
    assert!(rebuilt.matches_descriptor(&decoded));
    for prefix in ["../escape", "/absolute", "one:two", "", "."] {
        assert!(HostProcessOptions::new(Some(prefix.into())).is_err());
    }
    let colon_root = workspace.path().join("colon:workspace");
    fs::create_dir_all(colon_root.join("prefix"))?;
    assert!(
        ExecutionEnvironment::host_with_policy_and_process_options(
            ExecutionEnvironmentScope::Run(run_id(99)?),
            WorkspacePolicy::host(&colon_root, ".")?,
            ExecutionEnvironmentConfig::default(),
            HostProcessOptions::new(Some("prefix".into()))?,
        )
        .is_err()
    );
    Ok(())
}
