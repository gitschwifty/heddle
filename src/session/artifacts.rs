//! Durable oversized tool output and bounded byte-range access.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use uuid::Uuid;

pub(crate) const INLINE_TOOL_OUTPUT_BYTES: usize = 24 * 1024;
pub(crate) const ARTIFACT_PREFIX: &str = "heddle-artifact://";
const SPILL_PREFIX: &str = "[tool output saved to ";

#[derive(Debug, Clone)]
pub struct ArtifactStore {
    directory: PathBuf,
}

impl ArtifactStore {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    pub fn for_transcript(path: &Path) -> Self {
        Self::new(path.with_extension("artifacts"))
    }

    fn directory(&self, create: bool) -> io::Result<PathBuf> {
        if crate::secret_io::is_protected_path(&self.directory) {
            return Err(io::Error::other("protected session artifact directory"));
        }
        if create {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(&self.directory)?;
        }
        let metadata = fs::symlink_metadata(&self.directory)?;
        if !metadata.is_dir() {
            return Err(io::Error::other("invalid session artifact directory"));
        }
        self.directory.canonicalize()
    }

    fn write(&self, id: Uuid, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
        let directory = self.directory(true)?;
        let mut temp = tempfile::NamedTempFile::new_in(&directory)?;
        write(temp.as_file_mut())?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(directory.join(format!("{id}.txt")))
            .map_err(|error| error.error)?;
        Ok(())
    }

    fn open(&self, id: Uuid) -> io::Result<File> {
        let path = self.directory(false)?.join(format!("{id}.txt"));
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(io::Error::other("session artifact must be a regular file"));
        }
        File::open(path)
    }

    /// Store the complete result after the existing secret redaction step.
    pub(crate) fn spill(&self, text: &str) -> io::Result<String> {
        let id = Uuid::new_v4();
        self.write(id, |file| file.write_all(text.as_bytes()))?;
        let reference = format!("{ARTIFACT_PREFIX}{id}");
        let failure = if text.trim_start().starts_with("Error:") {
            "Error: "
        } else {
            ""
        };
        let header = |end: usize| {
            format!(
            "{failure}{SPILL_PREFIX}{reference} | text/plain; charset=utf-8 | {} bytes | preview bytes 0..{end}]\nRead more with read_file using file_path={reference} and start_byte={end}.\n\n",
            text.len(),
        )
        };
        let budget = INLINE_TOOL_OUTPUT_BYTES.saturating_sub(header(text.len()).len());
        let end = text.floor_char_boundary(budget.min(text.len()));
        Ok(format!("{}{}", header(end), &text[..end]))
    }

    pub(crate) fn read_slice(
        &self,
        reference: &str,
        offset: u64,
        requested_bytes: Option<usize>,
    ) -> io::Result<String> {
        let id = artifact_id(reference).ok_or_else(|| io::Error::other("invalid artifact path"))?;
        let mut file = self.open(id)?;
        let total = file.metadata()?.len();
        if offset > total {
            return Err(io::Error::other(format!(
                "start_byte is past the end of the {total}-byte artifact"
            )));
        }
        let header = |end, progress: &str| {
            format!("[tool artifact {reference} | bytes {offset}..{end} of {total} | {progress}]\n")
        };
        let budget = INLINE_TOOL_OUTPUT_BYTES
            .saturating_sub(header(total, &format!("next start_byte={total}")).len());
        let len = requested_bytes
            .unwrap_or(budget)
            .min(budget)
            .min((total - offset).try_into().unwrap_or(usize::MAX));
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0; len];
        file.read_exact(&mut bytes)?;
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() && error.valid_up_to() != 0 =>
                std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(io::Error::other)?,
            Err(_) => return Err(io::Error::other("choose a UTF-8 boundary for start_byte and allow enough bytes for a full character")),
        };
        let end = offset + text.len() as u64;
        let progress = if end == total {
            "end of artifact".to_owned()
        } else {
            format!("next start_byte={end}")
        };
        Ok(format!("{}{text}", header(end, &progress)))
    }

    pub(crate) fn copy_reference(&self, result: &str, destination: &Self) -> io::Result<()> {
        let first_line = result.lines().next().unwrap_or_default();
        let first_line = first_line.strip_prefix("Error: ").unwrap_or(first_line);
        let Some(id) = first_line
            .strip_prefix(SPILL_PREFIX)
            .and_then(|line| line.split_once(" | "))
            .and_then(|(reference, _)| artifact_id(reference))
        else {
            return Ok(());
        };
        let mut file = self.open(id)?;
        destination.write(id, |output| io::copy(&mut file, output).map(|_| ()))
    }
}

fn artifact_id(reference: &str) -> Option<Uuid> {
    let name = reference.strip_prefix(ARTIFACT_PREFIX)?;
    let id = Uuid::parse_str(name).ok()?;
    (id.hyphenated().to_string() == name).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview_reference(preview: &str) -> &str {
        preview
            .split_whitespace()
            .find(|word| word.starts_with(ARTIFACT_PREFIX))
            .unwrap()
    }

    #[test]
    fn spill_and_byte_ranges_preserve_every_redacted_utf8_byte() {
        let root = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(root.path().join("artifacts"));
        let credential = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890";
        let result = crate::secret_io::redact(format!(
            "{} {credential} tail",
            "界".repeat(INLINE_TOOL_OUTPUT_BYTES)
        ));
        let preview = store.spill(&result).unwrap();
        assert!(preview.len() <= INLINE_TOOL_OUTPUT_BYTES);
        let reference = preview_reference(&preview);
        assert!(store.read_slice(reference, 1, Some(10)).is_err());
        assert!(store.read_slice(reference, 0, Some(2)).is_err());
        let mut read = String::new();
        while read.len() < result.len() {
            let slice = store
                .read_slice(reference, read.len() as u64, None)
                .unwrap();
            assert!(slice.len() <= INLINE_TOOL_OUTPUT_BYTES);
            let (_, bytes) = slice.split_once('\n').unwrap();
            assert!(!bytes.is_empty());
            read.push_str(bytes);
        }
        assert_eq!(read, result);
        assert!(!read.contains(credential));
        assert!(read.contains("[REDACTED: credential] tail"));
        assert!(store
            .read_slice("heddle-artifact://../credentials.json", 0, None)
            .is_err());
        let other = ArtifactStore::new(root.path().join("other-session"));
        assert!(other.read_slice(reference, 0, None).is_err());
    }

    #[test]
    fn fork_copies_only_artifacts_referenced_by_selected_messages() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.jsonl");
        let store = ArtifactStore::for_transcript(&source);
        let first = store.spill(&"first output\n".repeat(3000)).unwrap();
        let second = store.spill(&"second output\n".repeat(3000)).unwrap();
        let meta = serde_json::json!({
            "type":"session_meta", "id":"original", "cwd":".",
            "model":"mock", "created":"2026-12-01", "heddle_version":"0.1"
        });
        let tool = |id, content: &str| serde_json::json!({"role":"tool", "tool_call_id":id, "content":content});
        fs::write(
            &source,
            format!(
                "{meta}\n{}\n{}\n",
                tool("first", &first),
                tool("second", &second)
            ),
        )
        .unwrap();
        let fork = crate::session::fork::fork_session(
            &source,
            crate::session::fork::ForkOptions {
                up_to_message: Some(1),
            },
        )
        .unwrap();
        let fork_store = ArtifactStore::for_transcript(&fork.session_file);
        let found = fork_store
            .read_slice(preview_reference(&first), 0, Some(5))
            .unwrap();
        assert!(found.ends_with("first"));
        assert!(fork_store
            .read_slice(preview_reference(&second), 0, None)
            .is_err());
    }
}
