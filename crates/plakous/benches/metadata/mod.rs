use plakous::model::{Digest, DigestDomain};
use serde_json::{Value, json};
use std::process::Command;

pub(super) fn perf_host_id() -> String {
    let value = std::env::var("PLAKOUS_PERF_HOST_ID")
        .expect("PLAKOUS_PERF_HOST_ID must identify the benchmark host");
    assert!(
        is_stable_host_id(&value),
        "PLAKOUS_PERF_HOST_ID must be a stable, non-placeholder host identifier"
    );
    value
}

fn is_stable_host_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    (3..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        && !matches!(
            value.to_ascii_lowercase().as_str(),
            "localhost" | "unknown" | "host" | "stable-host-id" | "<stable-host-id>"
        )
}

pub(super) fn command_output(program: &str, arguments: &[&str]) -> Option<String> {
    Command::new(program)
        .args(arguments)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub(super) fn git_output(arguments: &[&str]) -> Option<String> {
    Command::new("git")
        .arg("-C")
        .arg(workspace_root())
        .args(arguments)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub(super) fn git_stdout_digest(arguments: &[&str]) -> Option<Digest> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace_root())
        .args(arguments)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| command_bytes_digest(&output.stdout))?
}

pub(super) fn worktree_content_closure_metadata() -> Value {
    let root = workspace_root();
    let output = Command::new("git")
        .arg("-C")
        .arg(&root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .output();
    let Ok(output) = output else {
        return Value::Null;
    };
    if !output.status.success() {
        return Value::Null;
    }
    let mut framed = Vec::new();
    let mut file_count = 0_usize;
    let mut content_bytes = 0_u64;
    let mut missing_files = 0_usize;
    for raw_path in output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let Ok(path) = std::str::from_utf8(raw_path) else {
            return Value::Null;
        };
        let Ok(path_len) = u64::try_from(raw_path.len()) else {
            return Value::Null;
        };
        framed.extend_from_slice(&path_len.to_be_bytes());
        framed.extend_from_slice(raw_path);
        match std::fs::read(root.join(path)) {
            Ok(bytes) => {
                let Ok(byte_len) = u64::try_from(bytes.len()) else {
                    return Value::Null;
                };
                framed.push(b'F');
                framed.extend_from_slice(&byte_len.to_be_bytes());
                framed.extend_from_slice(&bytes);
                content_bytes = content_bytes.saturating_add(byte_len);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                framed.push(b'M');
                missing_files = missing_files.saturating_add(1);
            }
            Err(_) => return Value::Null,
        }
        file_count = file_count.saturating_add(1);
    }
    json!({
        "identity": Digest::sha256(
            DigestDomain::Blob,
            1,
            &[b"plakous/non-ignored-worktree-content-closure-v1", &framed],
        ).ok(),
        "file_count": file_count,
        "content_bytes": content_bytes,
        "missing_tracked_files": missing_files,
        "rule": "ordered git ls-files cached plus non-ignored untracked paths, framed with each current regular-file content or a missing marker; file modes are covered separately by commit/diff provenance",
    })
}

fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub(super) fn command_bytes_digest(bytes: impl AsRef<[u8]>) -> Option<Digest> {
    Digest::sha256(
        DigestDomain::Blob,
        1,
        &[b"plakous/perf-command-stdout-v1", bytes.as_ref()],
    )
    .ok()
}

pub(super) fn cpu_metadata() -> Value {
    let Some(output) = command_output("lscpu", &[]) else {
        return Value::Null;
    };
    let fields = [
        "Architecture",
        "Vendor ID",
        "Model name",
        "CPU(s)",
        "Thread(s) per core",
        "Core(s) per socket",
        "Socket(s)",
        "NUMA node(s)",
        "CPU max MHz",
        "CPU min MHz",
    ];
    Value::Object(
        fields
            .into_iter()
            .filter_map(|field| {
                output.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    (name.trim() == field)
                        .then(|| (field.to_owned(), Value::String(value.trim().to_owned())))
                })
            })
            .collect(),
    )
}

pub(super) fn target_metadata() -> Value {
    json!({
        "triple": target_triple(),
        "arch": std::env::consts::ARCH,
        "os": std::env::consts::OS,
        "family": std::env::consts::FAMILY,
        "environment": target_environment(),
        "pointer_width": if cfg!(target_pointer_width = "64") { 64 } else if cfg!(target_pointer_width = "32") { 32 } else { 16 },
        "endian": if cfg!(target_endian = "little") { "little" } else { "big" },
    })
}

fn target_triple() -> &'static str {
    if cfg!(all(
        target_arch = "x86_64",
        target_os = "linux",
        target_env = "gnu"
    )) {
        "x86_64-unknown-linux-gnu"
    } else if cfg!(all(
        target_arch = "x86_64",
        target_os = "linux",
        target_env = "musl"
    )) {
        "x86_64-unknown-linux-musl"
    } else if cfg!(all(
        target_arch = "aarch64",
        target_os = "linux",
        target_env = "gnu"
    )) {
        "aarch64-unknown-linux-gnu"
    } else if cfg!(all(
        target_arch = "aarch64",
        target_os = "linux",
        target_env = "musl"
    )) {
        "aarch64-unknown-linux-musl"
    } else if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
        "aarch64-apple-darwin"
    } else if cfg!(all(
        target_arch = "x86_64",
        target_os = "windows",
        target_env = "msvc"
    )) {
        "x86_64-pc-windows-msvc"
    } else {
        "unmapped-see-target-axes"
    }
}

fn target_environment() -> &'static str {
    if cfg!(target_env = "gnu") {
        "gnu"
    } else if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "msvc") {
        "msvc"
    } else {
        "none-or-unmapped"
    }
}

/// Reports the linker configuration the workspace actually ships.
///
/// Evidence is read from `.cargo/config.toml` at run time rather than assumed:
/// the repository declares no linker or `rustflags` section, so this records
/// `"none"` instead of a linker the build never used.
fn workspace_target_config() -> String {
    let config = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join(".cargo")
        .join("config.toml");
    let Ok(text) = std::fs::read_to_string(&config) else {
        return "unreadable".to_owned();
    };
    let declared = text
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("rustflags") || line.starts_with("linker"))
        .collect::<Vec<_>>();
    if declared.is_empty() {
        "none".to_owned()
    } else {
        declared.join("; ")
    }
}

pub(super) fn codegen_metadata() -> Value {
    json!({
        "profile": "bench",
        "profile_inheritance": "Cargo bench defaults inherited from release; workspace overrides release codegen-units and lto",
        "workspace_declared_not_effective": {
            "opt_level": 3,
            "debug": false,
            "debug_assertions": cfg!(debug_assertions),
            "overflow_checks": false,
            "lto": "thin",
            "codegen_units": 1,
            "incremental": false,
            "panic": if cfg!(panic = "abort") { "abort" } else { "unwind" },
        },
        "rustflags": {
            "workspace_target_config": workspace_target_config(),
            "RUSTFLAGS_at_execution": std::env::var("RUSTFLAGS").ok(),
            "CARGO_ENCODED_RUSTFLAGS_at_execution": std::env::var("CARGO_ENCODED_RUSTFLAGS").ok(),
            "additional_flags_id": std::env::var("PLAKOUS_PERF_RUSTFLAGS_ID").ok(),
            "effective_command_claimed": false,
        },
    })
}

pub(super) fn enabled_features() -> Vec<&'static str> {
    [
        ("anthropic", cfg!(feature = "anthropic")),
        ("auth", cfg!(feature = "auth")),
        ("codemode", cfg!(feature = "codemode")),
        ("coding-tools", cfg!(feature = "coding-tools")),
        ("external-agents", cfg!(feature = "external-agents")),
        ("gateway", cfg!(feature = "gateway")),
        ("gateway-client", cfg!(feature = "gateway-client")),
        ("image-decode", cfg!(feature = "image-decode")),
        ("mcp", cfg!(feature = "mcp")),
        ("openai-compat", cfg!(feature = "openai-compat")),
        ("runner-protocol", cfg!(feature = "runner-protocol")),
        ("sessions-wasm-sql", cfg!(feature = "sessions-wasm-sql")),
        ("store", cfg!(feature = "store")),
        ("test-support", cfg!(feature = "test-support")),
        ("wasm-runtime", cfg!(feature = "wasm-runtime")),
        ("web-fetch", cfg!(feature = "web-fetch")),
        ("full", cfg!(feature = "full")),
        (
            "codex",
            plakous::subscriptions::NativeProvider::Codex.is_compiled(),
        ),
        (
            "grok",
            plakous::subscriptions::NativeProvider::Xai.is_compiled(),
        ),
        (
            "claude",
            plakous::subscriptions::NativeProvider::Claude.is_compiled(),
        ),
        ("openai", cfg!(feature = "openai")),
        ("openrouter", cfg!(feature = "openrouter")),
        ("sessions-sqlite", cfg!(feature = "sessions-sqlite")),
        ("xai", cfg!(feature = "xai")),
    ]
    .into_iter()
    .filter_map(|(name, enabled)| enabled.then_some(name))
    .collect()
}
