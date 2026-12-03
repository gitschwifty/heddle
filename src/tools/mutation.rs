//! Content-free change metadata for a completed file tool call.

use std::path::Path;

use crate::session::artifacts::INLINE_TOOL_OUTPUT_BYTES;
use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationOperation {
    Created,
    Edited,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationPreview {
    ChangedRange {
        first_line: usize,
        before_lines: usize,
        after_lines: usize,
        line_delta: i128,
    },
    Binary,
    Oversized,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMutation {
    pub path: String,
    pub operation: MutationOperation,
    pub byte_delta: i128,
    pub preview: MutationPreview,
}

impl FileMutation {
    pub(crate) fn between(
        path: &Path,
        before: Option<&[u8]>,
        after: Option<&[u8]>,
    ) -> Option<Self> {
        if before == after || crate::secret_io::is_protected_path(path) {
            return None;
        }
        let operation = match (before, after) {
            (None, Some(_)) => MutationOperation::Created,
            (Some(_), None) => MutationOperation::Deleted,
            (Some(_), Some(_)) => MutationOperation::Edited,
            (None, None) => return None,
        };
        let before = before.unwrap_or_default();
        let after = after.unwrap_or_default();
        let path = crate::secret_io::redact(path.to_string_lossy().into_owned())
            .escape_debug()
            .to_string();
        Some(Self {
            path,
            operation,
            byte_delta: after.len() as i128 - before.len() as i128,
            preview: preview(before, after),
        })
    }
}

fn preview(before: &[u8], after: &[u8]) -> MutationPreview {
    // Use the session's existing inline budget to bound preview computation.
    if before.len().max(after.len()) > INLINE_TOOL_OUTPUT_BYTES {
        return MutationPreview::Oversized;
    }
    let (Ok(before_text), Ok(after_text)) =
        (std::str::from_utf8(before), std::str::from_utf8(after))
    else {
        return MutationPreview::Binary;
    };
    if before.contains(&0) || after.contains(&0) {
        return MutationPreview::Binary;
    }
    // Keep line endings so a newline-only edit is reflected in the range.
    let before = before_text.split_inclusive('\n');
    let after = after_text.split_inclusive('\n');
    let old_lines = before.clone().count();
    let new_lines = after.clone().count();
    let prefix = before
        .clone()
        .zip(after.clone())
        .take_while(|(old, new)| old == new)
        .count();
    let suffix = before
        .rev()
        .zip(after.rev())
        .take(old_lines.min(new_lines) - prefix)
        .take_while(|(old, new)| old == new)
        .count();
    MutationPreview::ChangedRange {
        first_line: prefix + 1,
        before_lines: old_lines - prefix - suffix,
        after_lines: new_lines - prefix - suffix,
        line_delta: new_lines as i128 - old_lines as i128,
    }
}

pub(crate) fn report_write(
    observer: Option<&UnboundedSender<FileMutation>>,
    path: &Path,
    before: Option<&[u8]>,
    after: &[u8],
) {
    if let Some(observer) = observer {
        if let Some(change) = FileMutation::between(path, before, Some(after)) {
            if observer.send(change).is_err() {
                crate::debug::debug("tools", "file mutation observer closed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_free_preview_handles_insertions_and_missing_final_newlines() {
        let path = Path::new("notes.md");
        let change = FileMutation::between(path, Some(b"a\nc"), Some(b"a\nb\nc")).unwrap();
        assert_eq!(change.operation, MutationOperation::Edited);
        assert_eq!(change.byte_delta, 2);
        assert_eq!(
            change.preview,
            MutationPreview::ChangedRange {
                first_line: 2,
                before_lines: 0,
                after_lines: 1,
                line_delta: 1,
            }
        );
        let change = FileMutation::between(path, Some(b"a"), Some(b"a\n")).unwrap();
        assert_eq!(
            change.preview,
            MutationPreview::ChangedRange {
                first_line: 1,
                before_lines: 1,
                after_lines: 1,
                line_delta: 0,
            }
        );
    }

    #[test]
    fn no_op_and_protected_path_produce_no_metadata() {
        let path = Path::new("notes.md");
        assert!(FileMutation::between(path, Some(b"same"), Some(b"same")).is_none());
        assert!(FileMutation::between(Path::new("config/.env"), None, Some(b"secret")).is_none());
        assert!(FileMutation::between(path, None, Some(b"")).is_some());
    }

    #[test]
    fn binary_and_oversized_previews_keep_exact_byte_deltas() {
        let path = Path::new("data");
        let binary = FileMutation::between(path, Some(b"\xff\0"), Some(b"abc")).unwrap();
        assert_eq!(binary.byte_delta, 1);
        assert_eq!(binary.preview, MutationPreview::Binary);

        let large = vec![b'a'; INLINE_TOOL_OUTPUT_BYTES + 1];
        let oversized = FileMutation::between(path, None, Some(&large)).unwrap();
        assert_eq!(oversized.byte_delta, large.len() as i128);
        assert_eq!(oversized.preview, MutationPreview::Oversized);
    }
}
