//! macOS developer runtime discovery. Inspect installations without running
//! host shims or granting permissions based solely on an ambient PATH entry.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::sandbox::DeveloperRuntime;

use super::sandbox_string;

pub(super) struct RuntimeGrant {
    pub name: &'static str,
    pub executable: PathBuf,
    pub root: Option<PathBuf>,
}

pub(super) struct RustToolchainRuntime {
    pub cargo_bin: String,
    pub cargo_home: String,
    pub rustup_home: String,
    pub name: String,
    pub toolchain_root: String,
}

pub(super) fn discover(
    workspace: &Path,
    categories: &[DeveloperRuntime],
) -> Result<Vec<RuntimeGrant>, String> {
    let home = std::env::var_os("HOME").and_then(|home| {
        let home = PathBuf::from(home);
        home.is_absolute()
            .then(|| home.canonicalize().ok())
            .flatten()
    });
    let mut directories = std::env::var_os("PATH")
        .map(|path| {
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    directories.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from));
    let mut grants = Vec::new();
    for category in DeveloperRuntime::DEFAULT {
        if !categories.contains(&category) {
            continue;
        }
        let commands: &[&str] = match category {
            DeveloperRuntime::Rust => &["cargo", "rustc", "rustfmt", "cargo-clippy"],
            DeveloperRuntime::Python => &["python", "python3", "pip", "pip3"],
            DeveloperRuntime::Node => &["node", "npm", "npx", "tsc", "bun"],
            DeveloperRuntime::Go => &["go"],
        };
        let python_bins = if category == DeveloperRuntime::Python {
            pyenv_bins(workspace, home.as_deref())?
        } else {
            Vec::new()
        };
        for &name in commands {
            let grant = python_bins
                .iter()
                .chain(&directories)
                .find_map(|directory| {
                    let executable = executable(&directory.join(name))?;
                    let root = installation_root(category, &executable, home.as_deref());
                    if root.is_none()
                        && !standalone_executable(category, &executable, home.as_deref())
                    {
                        return None;
                    }
                    Some(RuntimeGrant {
                        name,
                        executable,
                        root,
                    })
                });
            if let Some(grant) = grant {
                grants.push(grant);
            }
        }
    }
    Ok(grants)
}

fn executable(path: &Path) -> Option<PathBuf> {
    let canonical = path.canonicalize().ok()?;
    let metadata = canonical.metadata().ok()?;
    (metadata.is_file()
        && metadata.permissions().mode() & 0o111 != 0
        && !crate::secret_io::is_protected_path(path))
    .then_some(canonical)
}

fn version_root(executable: &Path, base: &Path) -> Option<PathBuf> {
    let relative = executable.strip_prefix(base).ok()?;
    let mut parts = relative.components();
    let version = parts.next()?;
    parts.next()?;
    Some(base.join(version))
}

fn installation_root(
    category: DeveloperRuntime,
    executable: &Path,
    home: Option<&Path>,
) -> Option<PathBuf> {
    for cellar in ["/opt/homebrew/Cellar", "/usr/local/Cellar"] {
        let cellar = Path::new(cellar);
        if let Ok(relative) = executable.strip_prefix(cellar) {
            let package = relative.components().next()?.as_os_str().to_str()?;
            let formula = package.split('@').next()?;
            let allowed = match category {
                DeveloperRuntime::Rust => formula == "rust",
                DeveloperRuntime::Python => formula == "python",
                DeveloperRuntime::Node => matches!(formula, "node" | "typescript" | "bun"),
                DeveloperRuntime::Go => formula == "go",
            };
            if allowed {
                return version_root(executable, &cellar.join(package));
            }
        }
    }
    match category {
        DeveloperRuntime::Python => {
            let framework = Path::new("/Library/Frameworks/Python.framework/Versions");
            version_root(executable, framework)
                .or_else(|| version_root(executable, &home?.join(".pyenv/versions")))
        }
        DeveloperRuntime::Node => home
            .and_then(|home| {
                version_root(executable, &home.join(".nvm/versions/node")).or_else(|| {
                    version_root(executable, &home.join(".local/share/fnm/node-versions"))
                })
            })
            .or_else(|| {
                let packages = Path::new("/usr/local/lib/node_modules");
                let name = executable
                    .strip_prefix(packages)
                    .ok()?
                    .components()
                    .next()?;
                matches!(name.as_os_str().to_str()?, "typescript" | "npm")
                    .then(|| packages.join(name))
            }),
        DeveloperRuntime::Go => {
            let root = Path::new("/usr/local/go");
            executable
                .starts_with(root.join("bin"))
                .then(|| root.to_owned())
        }
        DeveloperRuntime::Rust => None,
    }
}

fn standalone_executable(
    category: DeveloperRuntime,
    executable: &Path,
    home: Option<&Path>,
) -> bool {
    if executable.starts_with("/usr/bin") {
        return true; // Existing OS policy already grants these binaries.
    }
    match category {
        DeveloperRuntime::Python => executable.starts_with("/Library/Developer/CommandLineTools"),
        DeveloperRuntime::Node => {
            executable == Path::new("/usr/local/bin/node")
                || executable == Path::new("/usr/local/bin/bun")
                || home.is_some_and(|home| executable == home.join(".bun/bin/bun"))
        }
        _ => false,
    }
}

fn read_policy_file(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !crate::secret_io::is_protected_path(path) => {
            fs::read_to_string(path).map(Some).map_err(|error| {
                format!(
                    "Error: could not read runtime selection {}: {error}",
                    path.display()
                )
            })
        }
        Ok(_) => Err(format!(
            "Error: runtime selection must be a regular file: {}",
            path.display()
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "Error: could not inspect runtime selection {}: {error}",
            path.display()
        )),
    }
}

fn is_version(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn pyenv_bins(workspace: &Path, home: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    let Some(root) = home
        .map(|home| home.join(".pyenv"))
        .filter(|root| root.is_dir())
    else {
        return Ok(Vec::new());
    };
    let selection = match std::env::var("PYENV_VERSION") {
        Ok(version) => Some(version),
        Err(_) => match read_policy_file(&workspace.join(".python-version"))? {
            Some(version) => Some(version),
            None => read_policy_file(&root.join("version"))?,
        },
    };
    let mut directories = Vec::new();
    if let Some(versions) = selection {
        for name in versions
            .split(|ch: char| ch.is_whitespace() || ch == ':')
            .filter(|name| !name.is_empty())
        {
            if !is_version(name) {
                return Err("Error: invalid pyenv version name".into());
            }
            if name != "system" {
                directories.push(root.join("versions").join(name).join("bin"));
            }
        }
    }
    Ok(directories)
}

fn home_directory(variable: &str, default: &Path, home: &Path) -> Result<Option<PathBuf>, String> {
    let candidate = std::env::var_os(variable)
        .map(PathBuf::from)
        .unwrap_or_else(|| default.to_owned());
    if !candidate.is_absolute() {
        return Err(format!("Error: {variable} must be an absolute path"));
    }
    let path = match candidate.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Error: could not resolve {variable}: {error}")),
    };
    if !path.is_dir()
        || home.starts_with(&path)
        || crate::secret_io::is_protected_path(&candidate)
        || [
            "/",
            "/usr",
            "/usr/local",
            "/opt",
            "/opt/homebrew",
            "/Users",
            "/private",
            "/private/var",
            "/Library",
        ]
        .iter()
        .any(|broad| path == Path::new(broad))
    {
        return Err(format!(
            "Error: {variable} does not identify a dedicated runtime directory"
        ));
    }
    Ok(Some(path))
}

pub(super) fn rustup_toolchain(workspace: &Path) -> Result<Option<RustToolchainRuntime>, String> {
    let Some(home) = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
    else {
        return Ok(None);
    };
    let (Some(cargo_home), Some(rustup_home)) = (
        home_directory("CARGO_HOME", &home.join(".cargo"), &home)?,
        home_directory("RUSTUP_HOME", &home.join(".rustup"), &home)?,
    ) else {
        return Ok(None);
    };

    let settings = read_policy_file(&rustup_home.join("settings.toml"))?
        .map(|raw| raw.parse::<toml::Value>())
        .transpose()
        .map_err(|_| "Error: invalid Rustup settings.toml".to_string())?;
    let directory_override = settings
        .as_ref()
        .and_then(|settings| settings.get("overrides"))
        .and_then(toml::Value::as_table)
        .and_then(|overrides| {
            overrides
                .iter()
                .filter(|(path, _)| workspace.starts_with(path.as_str()))
                .max_by_key(|(path, _)| Path::new(path.as_str()).components().count())
        })
        .and_then(|(_, name)| name.as_str());
    let selected = if let Ok(name) = std::env::var("RUSTUP_TOOLCHAIN") {
        Some(name)
    } else if let Some(name) = directory_override {
        Some(name.to_owned())
    } else if let Some(raw) = read_policy_file(&workspace.join("rust-toolchain.toml"))? {
        let config = raw
            .parse::<toml::Value>()
            .map_err(|_| "Error: invalid rust-toolchain.toml".to_string())?;
        config
            .get("toolchain")
            .and_then(|value| value.get("channel"))
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    } else if let Some(name) = read_policy_file(&workspace.join("rust-toolchain"))? {
        Some(name.trim().to_owned())
    } else {
        settings
            .as_ref()
            .and_then(|settings| settings.get("default_toolchain"))
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    };
    let Some(selected) = selected else {
        return Ok(None);
    };
    if !is_version(&selected) {
        return Err("Error: invalid Rust toolchain name".into());
    }

    let toolchains = rustup_home.join("toolchains");
    let target = settings
        .as_ref()
        .and_then(|settings| settings.get("default_host_triple"))
        .and_then(toml::Value::as_str)
        .filter(|triple| is_version(triple))
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{}-apple-darwin", std::env::consts::ARCH));
    let Some(toolchain) = [selected.clone(), format!("{selected}-{target}")]
        .iter()
        .map(|name| toolchains.join(name))
        .find(|path| {
            path.symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir())
                && executable(&path.join("bin/cargo")).is_some_and(|exe| exe.starts_with(path))
        })
    else {
        tracing::debug!(toolchain = %selected, "selected Rustup toolchain is not installed in its runtime directory");
        return Ok(None);
    };
    let name = toolchain
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "Error: installed Rustup toolchain has an invalid name".to_string())?
        .to_owned();
    Ok(Some(RustToolchainRuntime {
        cargo_bin: sandbox_string(&toolchain.join("bin"))?,
        cargo_home: sandbox_string(&cargo_home)?,
        rustup_home: sandbox_string(&rustup_home)?,
        name,
        toolchain_root: sandbox_string(&toolchain)?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots_require_the_selected_category_and_a_recognized_installation() {
        let home = Path::new("/Users/test");
        let node = home.join(".nvm/versions/node/v24.13.0/lib/node_modules/npm/bin/npx-cli.js");
        assert_eq!(
            installation_root(DeveloperRuntime::Node, &node, Some(home)),
            Some(home.join(".nvm/versions/node/v24.13.0"))
        );
        assert_eq!(
            installation_root(DeveloperRuntime::Python, &node, Some(home)),
            None
        );
        let python = Path::new("/Library/Frameworks/Python.framework/Versions/3.13/bin/python3");
        assert_eq!(
            installation_root(DeveloperRuntime::Python, python, None),
            Some(PathBuf::from(
                "/Library/Frameworks/Python.framework/Versions/3.13"
            ))
        );
        let arbitrary = home.join("private/bin/python3");
        assert_eq!(
            installation_root(DeveloperRuntime::Python, &arbitrary, Some(home)),
            None
        );
        assert!(!standalone_executable(
            DeveloperRuntime::Python,
            &arbitrary,
            Some(home)
        ));
    }
}
