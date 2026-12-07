//! Canonical workspace-root enforcement shared by filesystem-facing tools.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use parking_lot::RwLock;

use thiserror::Error;

/// The stable agent-facing error returned when a tool path leaves its workspace.
pub const WORKSPACE_DENIAL: &str = "Error: workspace boundary denied path";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceRootSource {
    Primary,
    ProjectConfig,
    Interactive,
}

impl WorkspaceRootSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::ProjectConfig => "project config",
            Self::Interactive => "session",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRoot {
    path: PathBuf,
    source: WorkspaceRootSource,
}

impl WorkspaceRoot {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn source(&self) -> WorkspaceRootSource {
        self.source
    }
}

#[derive(Debug, Error)]
pub enum WorkspaceError {
    #[error("{}", crate::secret_io::PROTECTED_PATH_DENIAL)]
    ProtectedPath,
    #[error("{WORKSPACE_DENIAL}: parent traversal is not allowed")]
    ParentTraversal,
    #[error("{WORKSPACE_DENIAL}: path is outside the configured workspace")]
    OutsideRoot,
    #[error("{WORKSPACE_DENIAL}: could not resolve path safely")]
    Unresolvable,
}

/// A canonical root with no implicit access to the process working directory.
#[derive(Debug, Clone)]
pub struct WorkspaceBoundary {
    root: PathBuf,
    #[cfg(any(unix, windows))]
    handles: std::collections::HashMap<PathBuf, Arc<std::fs::File>>,
    additional_roots: Vec<WorkspaceRoot>,
    runtime_root: Arc<tempfile::TempDir>,
    isolated_runtime: bool,
}

pub type SharedWorkspaceBoundary = Arc<RwLock<WorkspaceBoundary>>;

impl WorkspaceBoundary {
    pub fn new(root: impl AsRef<Path>) -> Result<Self, WorkspaceError> {
        let root = std::fs::canonicalize(root).map_err(|_| WorkspaceError::Unresolvable)?;
        if !root.is_dir() {
            return Err(WorkspaceError::Unresolvable);
        }
        let runtime_root = tempfile::Builder::new()
            .prefix("heddle-runtime-")
            .tempdir()
            .map_err(|_| WorkspaceError::Unresolvable)?;
        Ok(Self {
            #[cfg(any(unix, windows))]
            handles: [(root.clone(), open_root(&root)?)].into_iter().collect(),
            root,
            additional_roots: Vec::new(),
            runtime_root: Arc::new(runtime_root),
            isolated_runtime: false,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn roots(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.root.as_path())
            .chain(self.additional_roots.iter().map(WorkspaceRoot::path))
    }

    pub fn roots_with_sources(&self) -> impl Iterator<Item = WorkspaceRoot> + '_ {
        std::iter::once(WorkspaceRoot {
            path: self.root.clone(),
            source: WorkspaceRootSource::Primary,
        })
        .chain(self.additional_roots.iter().cloned())
    }

    /// Heddle-owned mutable runtime state for the lifetime of this boundary.
    /// It is deliberately not a workspace root and is therefore unavailable to
    /// filesystem-facing agent tools.
    pub(crate) fn runtime_root(&self) -> &Path {
        self.runtime_root.path()
    }

    /// Route build outputs outside the source tree for an isolated eval case.
    pub fn set_isolated_runtime(&mut self, isolated: bool) {
        self.isolated_runtime = isolated;
    }

    pub(crate) fn isolated_runtime(&self) -> bool {
        self.isolated_runtime
    }

    pub fn add_project_root(&mut self, raw: impl AsRef<Path>) -> Result<PathBuf, WorkspaceError> {
        self.add_root(raw, WorkspaceRootSource::ProjectConfig)
    }

    pub fn add_interactive_root(
        &mut self,
        raw: impl AsRef<Path>,
    ) -> Result<PathBuf, WorkspaceError> {
        self.add_root(raw, WorkspaceRootSource::Interactive)
    }

    fn add_root(
        &mut self,
        raw: impl AsRef<Path>,
        source: WorkspaceRootSource,
    ) -> Result<PathBuf, WorkspaceError> {
        let raw = raw.as_ref();
        let candidate = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.root.join(raw)
        };
        let root = std::fs::canonicalize(candidate).map_err(|_| WorkspaceError::Unresolvable)?;
        if !root.is_dir() {
            return Err(WorkspaceError::Unresolvable);
        }
        if root != self.root && !self.additional_roots.iter().any(|entry| entry.path == root) {
            #[cfg(any(unix, windows))]
            self.handles.insert(root.clone(), open_root(&root)?);
            self.additional_roots.push(WorkspaceRoot {
                path: root.clone(),
                source,
            });
        }
        Ok(root)
    }

    pub fn remove_interactive_root(
        &mut self,
        raw: impl AsRef<Path>,
    ) -> Result<Option<PathBuf>, WorkspaceError> {
        let raw = raw.as_ref();
        let candidate = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.root.join(raw)
        };
        let root = std::fs::canonicalize(candidate).map_err(|_| WorkspaceError::Unresolvable)?;
        let removed = self
            .additional_roots
            .iter()
            .any(|entry| entry.path == root && entry.source == WorkspaceRootSource::Interactive);
        self.additional_roots
            .retain(|entry| entry.path != root || entry.source != WorkspaceRootSource::Interactive);
        #[cfg(any(unix, windows))]
        if removed {
            self.handles.remove(&root);
        }
        Ok(removed.then_some(root))
    }

    /// Resolves a path without permitting lexical `..` components or symlink
    /// escapes. For a path that does not yet exist, its nearest existing parent
    /// is canonicalized before the missing suffix is appended.
    pub fn resolve(&self, raw: impl AsRef<Path>) -> Result<PathBuf, WorkspaceError> {
        let raw = raw.as_ref();
        if raw
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(WorkspaceError::ParentTraversal);
        }
        let candidate = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.root.join(raw)
        };
        let resolved = canonicalize_with_missing_suffix(&candidate)?;
        if crate::secret_io::is_protected_path(&candidate)
            || crate::secret_io::is_protected_path(&resolved)
        {
            return Err(WorkspaceError::ProtectedPath);
        }
        let runtime =
            std::fs::canonicalize(self.runtime_root()).map_err(|_| WorkspaceError::Unresolvable)?;
        if resolved.starts_with(runtime) {
            return Err(WorkspaceError::OutsideRoot);
        }
        if self.roots().any(|root| resolved.starts_with(root)) {
            Ok(resolved)
        } else {
            Err(WorkspaceError::OutsideRoot)
        }
    }
}

#[cfg(unix)]
fn open_root(path: &Path) -> Result<Arc<std::fs::File>, WorkspaceError> {
    use rustix::fs::{openat, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = std::fs::File::open("/").map_err(|_| WorkspaceError::Unresolvable)?;
    for part in path.components() {
        if let Component::Normal(name) = part {
            dir = openat(&dir, name, flags, Mode::empty())
                .map_err(|_| WorkspaceError::Unresolvable)?
                .into();
        }
    }
    Ok(Arc::new(dir))
}

#[cfg(windows)]
fn windows_open(
    path: &Path,
    directory: bool,
    writable: bool,
    create: bool,
) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(writable)
        .create_new(create)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let meta = file.metadata()?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || meta.is_dir() != directory {
        return Err(std::io::Error::other("unexpected workspace file type"));
    }
    Ok(file)
}

#[cfg(windows)]
fn open_root(path: &Path) -> Result<Arc<std::fs::File>, WorkspaceError> {
    windows_open(path, true, false, false)
        .map(Arc::new)
        .map_err(|_| WorkspaceError::Unresolvable)
}

pub(super) struct WorkspaceFile {
    pub path: PathBuf,
    pub file: std::fs::File,
    pub created: bool,
}

impl WorkspaceBoundary {
    /// Open relative to the original root handle. No checked pathname is reopened.
    #[cfg(unix)]
    pub(super) fn open_file(
        &self,
        raw: &str,
        writable: bool,
        create: bool,
    ) -> anyhow::Result<WorkspaceFile> {
        use rustix::fs::{mkdirat, openat, Mode, OFlags};
        use rustix::io::Errno;
        let path = self.resolve(raw)?;
        let (root, handle) = self
            .handles
            .iter()
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
            .ok_or(WorkspaceError::OutsideRoot)?;
        let mut dir = handle.try_clone()?;
        let mut components = path.strip_prefix(root)?.components().peekable();
        while let Some(Component::Normal(name)) = components.next() {
            let common = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            if components.peek().is_none() {
                let flags = common
                    | if writable {
                        OFlags::RDWR
                    } else {
                        OFlags::RDONLY
                    };
                let (fd, created) = match openat(&dir, name, flags, Mode::empty()) {
                    Ok(fd) => (fd, false),
                    Err(Errno::NOENT) if create => (
                        openat(
                            &dir,
                            name,
                            flags | OFlags::CREATE | OFlags::EXCL,
                            Mode::from_bits_truncate(0o666),
                        )?,
                        true,
                    ),
                    Err(error) => return Err(error.into()),
                };
                let file = std::fs::File::from(fd);
                anyhow::ensure!(
                    file.metadata()?.is_file(),
                    "expected a regular workspace file"
                );
                return Ok(WorkspaceFile {
                    path,
                    file,
                    created,
                });
            }
            let flags = common | OFlags::DIRECTORY | OFlags::RDONLY;
            dir = match openat(&dir, name, flags, Mode::empty()) {
                Ok(fd) => fd,
                Err(Errno::NOENT) if create => {
                    match mkdirat(&dir, name, Mode::from_bits_truncate(0o777)) {
                        Ok(()) | Err(Errno::EXIST) => {}
                        Err(error) => return Err(error.into()),
                    }
                    openat(&dir, name, flags, Mode::empty())?
                }
                Err(error) => return Err(error.into()),
            }
            .into();
        }
        anyhow::bail!("expected a file beneath a workspace root")
    }

    #[cfg(windows)]
    pub(super) fn open_file(
        &self,
        raw: &str,
        writable: bool,
        create: bool,
    ) -> anyhow::Result<WorkspaceFile> {
        let path = self.resolve(raw)?;
        let (root, _) = self
            .handles
            .iter()
            .filter(|(r, _)| path.starts_with(r))
            .max_by_key(|(r, _)| r.components().count())
            .ok_or(WorkspaceError::OutsideRoot)?;
        // Hold non-delete-sharing directory handles until the leaf is open.
        let mut pins = Vec::new();
        for dir in path
            .parent()
            .ok_or(WorkspaceError::Unresolvable)?
            .ancestors()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            match windows_open(dir, true, false, false) {
                Ok(handle) => pins.push(handle),
                Err(e)
                    if create
                        && dir.starts_with(root)
                        && e.kind() == std::io::ErrorKind::NotFound =>
                {
                    std::fs::create_dir(dir)?;
                    pins.push(windows_open(dir, true, false, false)?);
                }
                Err(e) => return Err(e.into()),
            }
        }
        let (file, created) = match windows_open(&path, false, writable, false) {
            Ok(file) => (file, false),
            Err(e) if create && e.kind() == std::io::ErrorKind::NotFound => {
                (windows_open(&path, false, true, true)?, true)
            }
            Err(e) => return Err(e.into()),
        };
        Ok(WorkspaceFile {
            path,
            file,
            created,
        })
    }
}

impl WorkspaceFile {
    pub fn replace(
        &mut self,
        before: Option<&[u8]>,
        after: &[u8],
        options: &super::types::ExecOptions,
    ) -> anyhow::Result<()> {
        use std::io::{Seek, Write};
        if let Some(bytes) = before {
            crate::file_history::backup::save_snapshot(&self.path, None, bytes)?;
        }
        self.file.rewind()?;
        self.file.write_all(after)?;
        self.file.set_len(after.len() as u64)?;
        super::mutation::report_write(options.file_mutations.as_ref(), &self.path, before, after);
        Ok(())
    }
}

fn canonicalize_with_missing_suffix(path: &Path) -> Result<PathBuf, WorkspaceError> {
    let mut existing = path;
    let mut suffix = Vec::new();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let name = existing.file_name().ok_or(WorkspaceError::Unresolvable)?;
                suffix.push(name.to_os_string());
                existing = existing.parent().ok_or(WorkspaceError::Unresolvable)?;
            }
            Err(_) => return Err(WorkspaceError::Unresolvable),
        }
    }
    // A dangling symlink is an existing entry, not a missing suffix. Its
    // canonicalization must fail rather than allowing a later write to follow it.
    let mut canonical =
        std::fs::canonicalize(existing).map_err(|_| WorkspaceError::Unresolvable)?;
    for component in suffix.iter().rev() {
        canonical.push(component);
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rejects_parent_traversal_and_symlink_escapes() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        let boundary = WorkspaceBoundary::new(root.path()).unwrap();

        assert!(matches!(
            boundary.resolve("../secret"),
            Err(WorkspaceError::ParentTraversal)
        ));
        assert!(matches!(
            boundary.resolve(root.path().join("escape/secret")),
            Err(WorkspaceError::OutsideRoot)
        ));
        assert!(matches!(
            boundary.resolve(boundary.runtime_root()),
            Err(WorkspaceError::OutsideRoot)
        ));
    }

    #[test]
    fn keeps_project_roots_visible_and_session_roots_removable() {
        let primary = tempdir().unwrap();
        let project_root = tempdir().unwrap();
        let session_root = tempdir().unwrap();
        let mut boundary = WorkspaceBoundary::new(primary.path()).unwrap();

        boundary.add_project_root(project_root.path()).unwrap();
        boundary.add_interactive_root(session_root.path()).unwrap();

        let roots = boundary.roots_with_sources().collect::<Vec<_>>();
        assert_eq!(roots[0].source(), WorkspaceRootSource::Primary);
        assert_eq!(roots[1].source(), WorkspaceRootSource::ProjectConfig);
        assert_eq!(roots[2].source(), WorkspaceRootSource::Interactive);
        assert!(boundary
            .remove_interactive_root(project_root.path())
            .unwrap()
            .is_none());
        assert_eq!(
            boundary
                .remove_interactive_root(session_root.path())
                .unwrap(),
            Some(std::fs::canonicalize(session_root.path()).unwrap())
        );
    }

    #[test]
    fn runtime_remains_private_even_when_an_additional_root_contains_it() {
        let primary = tempdir().unwrap();
        let mut boundary = WorkspaceBoundary::new(primary.path()).unwrap();
        let runtime = boundary.runtime_root().to_path_buf();
        boundary
            .add_interactive_root(runtime.parent().unwrap())
            .unwrap();
        assert!(matches!(
            boundary.resolve(&runtime),
            Err(WorkspaceError::OutsideRoot)
        ));
        let clone = boundary.clone();
        drop(boundary);
        assert!(runtime.exists());
        drop(clone);
        assert!(!runtime.exists());
    }
}

#[cfg(all(test, unix))]
mod handle_tests {
    use super::*;
    #[test]
    fn opened_handle_keeps_the_selected_inode_after_path_replacement() {
        use std::io::Read;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("selected");
        std::fs::write(&path, "original").unwrap();
        let boundary = WorkspaceBoundary::new(root.path()).unwrap();
        let mut selected = boundary.open_file("selected", false, false).unwrap();
        std::fs::rename(&path, root.path().join("moved")).unwrap();
        std::fs::write(path, "replacement").unwrap();
        let mut text = String::new();
        selected.file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "original");
    }
}
