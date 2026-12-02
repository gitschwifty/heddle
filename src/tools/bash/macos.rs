//! macOS Seatbelt command construction for the workspace Bash tool.

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use crate::sandbox::DeveloperRuntime;

use tokio::process::Command;

use super::{
    runtimes, sandbox_profile, sandbox_string, scrub_sensitive_environment, SandboxProfile,
};

pub(super) fn confined_bash_command(
    roots: &[PathBuf],
    runtime_root: &Path,
    isolated_runtime: bool,
    additional_deny_paths: &[PathBuf],
    profile: SandboxProfile,
    categories: &[DeveloperRuntime],
    command: &str,
) -> Result<(Command, tempfile::TempDir), String> {
    // Seatbelt checks physical paths. Also deny existing targets of protected
    // symlink names, even when the target itself has an innocuous filename.
    let mut deny_paths = additional_deny_paths.to_vec();
    for root in roots {
        for entry in walkdir::WalkDir::new(root).follow_links(false) {
            let entry = entry.map_err(|_| {
                "Error: could not inspect workspace protected paths safely".to_string()
            })?;
            if entry.file_type().is_symlink() && crate::secret_io::is_protected_path(entry.path()) {
                if let Ok(target) = entry.path().canonicalize() {
                    deny_paths.push(target);
                }
            }
        }
    }
    let additional_deny_paths = deny_paths.as_slice();
    let root = roots
        .first()
        .ok_or_else(|| "Error: workspace boundary denied empty workspace".to_string())?;
    let root = sandbox_string(root)?;
    let additional = roots
        .iter()
        .skip(1)
        .map(|root| sandbox_string(root))
        .collect::<Result<Vec<_>, _>>()?;
    let runtime_root = sandbox_string(runtime_root)?;
    let additional_deny_paths = additional_deny_paths
        .iter()
        .map(|path| sandbox_string(path))
        .collect::<Result<Vec<_>, _>>()?;
    let runtime_tmp = Path::new(&runtime_root).join("tmp");
    let cargo_target_dir = Path::new(&runtime_root).join("cargo-target");
    std::fs::create_dir_all(&runtime_tmp)
        .map_err(|error| format!("Error: could not create runtime temp directory: {error}"))?;
    let workspace = Path::new(&root);
    let toolchain = if categories.contains(&DeveloperRuntime::Rust) {
        runtimes::rustup_toolchain(workspace)?
    } else {
        None
    };
    let grants = runtimes::discover(workspace, categories)?;
    let invocation = tempfile::Builder::new()
        .prefix("invocation-")
        .tempdir_in(&runtime_root)
        .map_err(|error| format!("Error: could not create confined runtime invocation: {error}"))?;
    let runtime_bin = invocation.path().join("bin");
    std::fs::create_dir(&runtime_bin)
        .map_err(|error| format!("Error: could not create curated runtime bin: {error}"))?;
    let mut runtime_rules = String::new();
    for grant in grants {
        symlink(&grant.executable, runtime_bin.join(grant.name)).map_err(|error| {
            format!(
                "Error: could not link runtime command {}: {error}",
                grant.name
            )
        })?;
        let executable = sandbox_string(&grant.executable)?;
        runtime_rules.push_str(&format!(
            "(allow file-read* file-map-executable (literal \"{executable}\"))\n(allow file-read-metadata file-test-existence (path-ancestors \"{executable}\"))\n"
        ));
        if let Some(path) = grant.root {
            let root = sandbox_string(&path)?;
            runtime_rules.push_str(&format!(
                "(allow file-read* file-map-executable (literal \"{root}\") (subpath \"{root}\"))\n(allow file-read-metadata file-test-existence (path-ancestors \"{root}\"))\n"
            ));
        }
    }
    let profile_text = sandbox_profile(
        &root,
        &additional,
        &runtime_root,
        &additional_deny_paths,
        profile,
        toolchain.as_ref(),
        &runtime_rules,
    );
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.args(["-p", &profile_text, "/bin/bash", "-c", command])
        .current_dir(&root);
    match profile {
        SandboxProfile::Strict => {
            cmd.env_clear().env("HOME", &root);
        }
        SandboxProfile::Developer => {
            cmd.env(
                "HOME",
                std::env::var_os("HOME").unwrap_or_else(|| root.clone().into()),
            );
            scrub_sensitive_environment(&mut cmd);
        }
    }
    // Runtime discovery never extends the child's write policy or inherits PATH.
    let path_entries = toolchain
        .iter()
        .map(|rust| Path::new(&rust.cargo_bin))
        .chain([
            runtime_bin.as_path(),
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ]);
    let path = std::env::join_paths(path_entries)
        .map_err(|error| format!("Error: invalid curated runtime PATH: {error}"))?;
    cmd.env("PATH", path).env("TMPDIR", &runtime_tmp);
    for var in [
        "BASH_ENV",
        "ENV",
        "PYTHONHOME",
        "PYTHONPATH",
        "NODE_PATH",
        "RUSTUP_TOOLCHAIN",
        "RUSTUP_HOME",
        "CARGO_HOME",
    ] {
        cmd.env_remove(var);
    }
    if categories.contains(&DeveloperRuntime::Rust) && isolated_runtime {
        cmd.env("CARGO_TARGET_DIR", cargo_target_dir);
    } else {
        // Interactive Cargo uses the repository's normal target directory.
        cmd.env_remove("CARGO_TARGET_DIR");
    }
    if categories.contains(&DeveloperRuntime::Rust) {
        // Keep Cargo's mutable lockfiles in a Heddle-created directory for this
        // invocation. Only selected host package inputs are linked into it.
        let cargo_home = invocation.path().join("cargo-home");
        std::fs::create_dir(&cargo_home)
            .map_err(|error| format!("Error: could not create Cargo home: {error}"))?;
        if let Some(toolchain) = toolchain {
            for entry in ["registry", "git", "config.toml"] {
                let source = Path::new(&toolchain.cargo_home).join(entry);
                match std::fs::metadata(&source) {
                    Ok(_) => symlink(&source, cargo_home.join(entry)).map_err(|error| {
                        format!("Error: could not link Cargo input {entry}: {error}")
                    })?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!(
                            "Error: could not inspect Cargo input {entry}: {error}"
                        ))
                    }
                }
            }
            cmd.env("RUSTUP_HOME", toolchain.rustup_home)
                .env("RUSTUP_TOOLCHAIN", toolchain.name);
        }
        cmd.env("CARGO_HOME", cargo_home);
    }
    if categories.contains(&DeveloperRuntime::Python) {
        cmd.env("PIP_CACHE_DIR", Path::new(&runtime_root).join("pip-cache"));
        if isolated_runtime {
            cmd.env(
                "PYTHONPYCACHEPREFIX",
                Path::new(&runtime_root).join("python-cache"),
            );
        }
    }
    if categories.contains(&DeveloperRuntime::Node) {
        cmd.env(
            "npm_config_cache",
            Path::new(&runtime_root).join("npm-cache"),
        );
    }
    if categories.contains(&DeveloperRuntime::Go) {
        cmd.env(
            "GOTELEMETRY",
            std::env::var_os("GOTELEMETRY").unwrap_or_else(|| "off".into()),
        )
        .env("GOCACHE", Path::new(&runtime_root).join("go-cache"))
        .env("GOMODCACHE", Path::new(&runtime_root).join("go-mod-cache"))
        .env("GOTMPDIR", runtime_tmp);
    }
    Ok((cmd, invocation))
}
