//! The model-visible strings this pack owns.
//!
//! A tool's description and its refusals travel with the tool (spec 02 §6.3):
//! they change together. Every parameter a description names is a property of
//! the tool's schema; the coding matrix test checks it.

/// `read`.
/// Condensed from pi 1.10.0's file tool descriptions (MIT); see the README License section.
pub const PLAKOUS_TOOL_READ_DESCRIPTION: &str = "Read one file. path is relative to the workspace root or absolute under it, or exactly a path a bash result named on its `full output:` line. Text returns up to limit lines (default and max 2000) starting at offset (1-indexed, default 1), at most 50 KiB a page; when more remains the text ends with the offset to continue from. A PNG, JPEG, GIF or WebP file returns the image. Other binary files are refused.";

/// `edit`.
pub const PLAKOUS_TOOL_EDIT_DESCRIPTION: &str = "Replace old_text with new_text in one file at path. old_text must match the file exactly, including whitespace, and occur once; replace_all replaces every occurrence instead. Nothing changes when it does not match. Use write to create a file. Returns changed_files=N, then A/M/D and each JSON-quoted changed path.";

/// `write`.
pub const PLAKOUS_TOOL_WRITE_DESCRIPTION: &str = "Create or overwrite the file at path with content, creating missing parent directories. Binary files are refused. Returns changed_files=N, then A/M/D and each JSON-quoted changed path.";

/// `write`, refusing to overwrite a binary file.
pub(crate) const PLAKOUS_TOOL_WRITE_BINARY: &str = "Write refused: {path} is binary. Delete it with bash, then write it again; no files were changed.";

/// `edit` and `write`, when the file is past the readable size limit.
pub(crate) const PLAKOUS_TOOL_WRITE_TOO_LARGE: &str = "File change refused: {path} exceeds the readable file-size limit. Use bash to remove or shrink it, then retry; no files were changed.";

/// `edit` and `write`, when the path is a directory.
pub(crate) const PLAKOUS_TOOL_WRITE_DIRECTORY: &str = "File change refused: {path} is a directory. Choose a file path, then retry; no files were changed.";

/// `edit` and `write`, when a parent component is a file.
pub(crate) const PLAKOUS_TOOL_WRITE_PARENT_NOT_DIRECTORY: &str = "File change refused: {path} has a parent component that is not a directory. Choose a path inside an existing directory, then retry; no files were changed.";

/// `edit` and `write`, when the file changed between preparing and committing
/// the change.
pub(crate) const PLAKOUS_TOOL_WORKSPACE_CONFLICT: &str = "File change refused: the file changed while this change was prepared; read it again and retry. No files were changed.";

/// `read`, when offset is past EOF.
pub(crate) const PLAKOUS_TOOL_READ_OFFSET_PAST_EOF: &str =
    "read offset is past the end of the file";

/// `read`, for a file with NUL bytes in its first 8 KiB that is no image.
pub(crate) const PLAKOUS_TOOL_READ_BINARY: &str =
    "file looks binary (it contains NUL bytes) and is not a PNG, JPEG, GIF or WebP image";

/// `edit`, when old_text matches more than once.
pub(crate) const PLAKOUS_TOOL_EDIT_AMBIGUOUS: &str =
    "old_text matched more than once; add surrounding lines to make it unique, or pass replace_all";

/// `edit`, when old_text is absent from the file.
pub(crate) const PLAKOUS_TOOL_EDIT_NOT_FOUND: &str =
    "old_text was not found in the file; read it again and copy the exact text";

/// `edit`, when the file is not UTF-8.
pub(crate) const PLAKOUS_TOOL_EDIT_NOT_UTF8: &str = "the file to edit is not valid UTF-8";

/// `edit`, when old_text is empty.
pub(crate) const PLAKOUS_TOOL_EDIT_EMPTY: &str =
    "edit requires a non-empty old_text; use write to create a file";

/// `edit`, when the edited file would pass the bound one change reads whole.
pub(crate) const PLAKOUS_TOOL_EDIT_RESULT_TOO_LARGE: &str =
    "the edited file would exceed the configured byte limit; edit a smaller part of it";

/// `read` and `edit`, when the file is past the bound one change reads whole.
pub(crate) const PLAKOUS_TOOL_EDIT_TARGET_TOO_LARGE: &str =
    "the file to edit exceeds the configured byte limit";
