//! The file half of the coding core: `read`, `edit` and `write`.
//!
//! Each tool's `ToolDefinition` is its spec. The name, description, schema,
//! effect and output contract the model sees are the definition's own,
//! Direct or nested in a Code Mode cell, so no presentation restates them.

#![forbid(unsafe_code)]

mod edit;
mod mutation;
mod read;
mod text;

use plakous_tools::{
    EDIT_CAPABILITY_NAME, MenuBinding, MenuEntry, MenuShape, READ_CAPABILITY_NAME, ToolContext,
    ToolPack, ToolProjectionLoweringV2, ToolRegistration, ToolRuntimeError, WRITE_CAPABILITY_NAME,
    standard_registration, tool_name,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use edit::{EditTool, WriteTool};
use read::ReadFileTool;
#[doc(hidden)]
pub use read::skill_root::SkillFileIdentity;

fn relative_workspace_path(
    context: &ToolContext,
    path: impl AsRef<Path>,
) -> Result<PathBuf, ToolRuntimeError> {
    context.workspace().relative_input(path)
}

fn file_dispatch_concurrency(
    environment: &plakous_tools::ExecutionEnvironment,
    paths: Option<Vec<PathBuf>>,
) -> Option<plakous_model::ToolConcurrency> {
    use plakous_model::{ToolConcurrency, ToolResourceKey};

    if environment.is_remote() {
        return None;
    }
    let workspace = environment.workspace();
    let root = plakous_model::sha256_hex(&[&workspace
        .root()
        .as_os_str()
        .as_encoded_bytes()
        .to_ascii_lowercase()]);
    let keys = paths.and_then(|paths| {
        paths
            .iter()
            .map(|path| {
                let relative = workspace.relative_input(path).ok()?;
                ToolResourceKey::new(file_path_key(&root[..24], &relative)?).ok()
            })
            .collect::<Option<std::collections::BTreeSet<_>>>()
    });
    Some(match keys {
        Some(keys) if (1..=16).contains(&keys.len()) => {
            ToolConcurrency::ResourceExclusive(keys.into_iter().collect())
        }
        _ => plakous_tools::workspace_concurrency(&["workspace.filesystem"]).ok()?,
    })
}

fn file_path_key(root: &str, relative: &Path) -> Option<String> {
    use std::fmt::Write as _;
    use std::path::Component;

    let mut key = format!("workspace.filesystem/r-{root}");
    for part in relative.components() {
        let name = match part {
            Component::CurDir => continue,
            Component::Normal(name) => name.to_str().filter(|name| name.is_ascii())?,
            _ => return None,
        };
        key.push('/');
        for byte in name.bytes().map(|byte| byte.to_ascii_lowercase()) {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
                key.push(char::from(byte));
            } else {
                write!(key, ":{byte:02x}").ok()?;
            }
            if key.len() > 128 {
                return None;
            }
        }
    }
    Some(key)
}

#[cfg(test)]
#[test]
fn file_permits_normalize_case_and_escape_names_and_bound_the_key_set()
-> Result<(), Box<dyn std::error::Error>> {
    use plakous_model::{RunId, ToolConcurrency};
    use plakous_tools::{
        ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope,
    };

    let directory = tempfile::tempdir()?;
    let deep = directory.path().join("root".repeat(42));
    std::fs::create_dir(&deep)?;
    let environment = ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000041".parse::<RunId>()?),
        &deep,
        ".",
        ExecutionEnvironmentConfig::default(),
    )?;
    let permits = |paths| file_dispatch_concurrency(&environment, Some(paths));
    let single = |path: &str| permits(vec![PathBuf::from(path)]);
    let whole = Some(plakous_tools::workspace_concurrency(&[
        "workspace.filesystem",
    ])?);
    assert_eq!(single("Foo"), single("foo"));
    let parent = single("Some Dir+@~");
    let child = single("some dir+@~/File");
    let (
        Some(ToolConcurrency::ResourceExclusive(parent)),
        Some(ToolConcurrency::ResourceExclusive(child)),
    ) = (parent, child)
    else {
        return Err("expected file permits".into());
    };
    assert!(parent[0].as_str().ends_with("/some:20dir:2b:40:7e"));
    assert_eq!(child[0].as_str(), format!("{}/file", parent[0].as_str()));
    assert_ne!(single("a b"), single("a:20b"));
    assert_eq!(single("ä"), whole);
    assert_eq!(single(&"a".repeat(129)), whole);
    assert_eq!(
        permits(
            (0..17)
                .map(|n| PathBuf::from(format!("file-{n}")))
                .collect()
        ),
        whole
    );
    Ok(())
}

/// The file half of the coding core: `read` (text pages and images), `edit`
/// and `write`, under one workspace-path rule.
///
/// The default pack reads only the workspace (and issued job output files).
/// [`FilesToolPack::with_skill_roots`] adds read-only skill roots.
#[derive(Clone, Default)]
pub struct FilesToolPack {
    skill_roots: Arc<[PathBuf]>,
    skill_runner: Option<plakous_tools::internal::runner::RunnerServices>,
    read_only: bool,
}

impl std::fmt::Debug for FilesToolPack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilesToolPack")
            .field("skill_roots", &self.skill_roots)
            .field("remote_skills", &self.skill_runner.is_some())
            .field("read_only", &self.read_only)
            .finish()
    }
}

impl FilesToolPack {
    /// A host without a local filesystem keeps no local skill root: its
    /// skill files are read only through
    /// [`FilesToolPack::with_runner_skill_roots`].
    #[must_use]
    #[cfg(not(unix))]
    pub fn with_skill_roots(_roots: impl IntoIterator<Item = PathBuf>) -> Self {
        Self::default()
    }

    /// A pack whose read also admits regular files under these user skill
    /// roots outside the workspace (spec 04 §2.1). Each root is canonicalized now; a root that does not
    /// exist as a directory now is dropped and stays unreadable for this pack.
    /// Reads under a root are read-only, follow no link out of their root and
    /// keep the workspace read's bounds and refusals.
    #[must_use]
    #[cfg(unix)]
    pub fn with_skill_roots(roots: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut canonical = Vec::new();
        for root in roots {
            if let Ok(path) = std::fs::canonicalize(&root)
                && path.is_dir()
                && !canonical.contains(&path)
            {
                canonical.push(path);
            }
        }
        Self {
            skill_roots: canonical.into(),
            skill_runner: None,
            read_only: false,
        }
    }

    /// Uses canonical user skill roots discovered on this runner. These paths
    /// are never resolved or read on the host; the runner rechecks its own root
    /// containment for every read.
    #[must_use]
    pub fn with_runner_skill_roots(
        roots: impl IntoIterator<Item = PathBuf>,
        runner: plakous_tools::internal::runner::RunnerServices,
    ) -> Self {
        Self {
            skill_roots: roots.into_iter().collect(),
            skill_runner: Some(runner),
            read_only: false,
        }
    }

    /// The pack presenting only `read`: `edit` and `write` stay registered
    /// but are not on the menu of a read-only node.
    #[must_use]
    pub const fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// The runner extension's bounded, read-only user-skill file operation.
    ///
    /// # Errors
    /// Refuses paths outside `root`, escaping links and non-regular files.
    #[doc(hidden)]
    pub fn read_skill_slice(
        root: &Path,
        path: &Path,
        offset: u64,
    ) -> Result<(Vec<u8>, bool, SkillFileIdentity), ToolRuntimeError> {
        read::skill_root::read_slice(root, path, offset)
    }
}

impl ToolPack for FilesToolPack {
    fn id(&self) -> &'static str {
        "plakous.files.v4"
    }

    fn registrations(&self) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
        Ok(vec![
            standard_registration(
                "read",
                ReadFileTool::new(Arc::clone(&self.skill_roots), self.skill_runner.clone()),
            )?,
            standard_registration("edit", EditTool::new())?,
            standard_registration("write", WriteTool::new())?,
        ])
    }

    fn menu(&self) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
        [
            (READ_CAPABILITY_NAME, ToolProjectionLoweringV2::Read),
            (
                EDIT_CAPABILITY_NAME,
                ToolProjectionLoweringV2::CanonicalPassthrough,
            ),
            (
                WRITE_CAPABILITY_NAME,
                ToolProjectionLoweringV2::CanonicalPassthrough,
            ),
        ]
        .into_iter()
        .filter(|(name, _)| !self.read_only || *name == READ_CAPABILITY_NAME)
        .map(|(name, lowering)| {
            let canonical = tool_name(name, "canonical coding capability name is invalid")?;
            Ok(MenuEntry::new(
                name,
                vec![MenuBinding::by_effect(canonical)],
                MenuShape::Canonical,
                lowering,
            ))
        })
        .collect()
    }
}
