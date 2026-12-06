use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::contract::TransferError;

const MAX_RELATIVE_PATH_BYTES: usize = 4096;
const MAX_COMPONENT_BYTES: usize = 255;

/// Windows illegal filename characters (path separators `/` and `\` are split beforehand).
const ILLEGAL_FILENAME_CHARS: &[char] = &['<', '>', ':', '"', '|', '?', '*'];

/// Windows reserved DOS device names (matched case-insensitively with or without extension).
const WINDOWS_RESERVED_DEVICES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Returns `true` if `component` (ignoring trailing spaces/dots and any `.ext` suffix)
/// matches a Windows reserved DOS device name such as `CON`, `NUL.txt`, or `COM1 .log`.
pub fn is_windows_reserved_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or("");
    let trimmed = stem.trim_end_matches(' ');
    if trimmed.is_empty() {
        return false;
    }
    WINDOWS_RESERVED_DEVICES
        .iter()
        .any(|reserved| trimmed.eq_ignore_ascii_case(reserved))
}

/// Validates and sanitizes an untrusted relative path received from a remote peer.
///
/// Rejects:
/// - Empty or whitespace-only paths, paths exceeding 4096 bytes
/// - NUL bytes and ASCII control characters (`0x00..=0x1F`, `0x7F`)
/// - Absolute paths (`/foo`, `\foo`), UNC paths (`\\server\share`), and Windows drive prefixes (`C:...`)
/// - Any parent-directory traversal component (`..`, including dot/space obfuscations like `.. `)
///
/// Sanitizes:
/// - Replaces cross-platform illegal filename characters (`< > : " | ? *`) with `_`
/// - Strips trailing spaces and trailing dots from each path component
/// - Prefixes Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`,
///   including with extensions) with `_`
pub fn sanitize_relative_path(raw: &str) -> Result<String, TransferError> {
    if raw.is_empty() || raw.len() > MAX_RELATIVE_PATH_BYTES {
        return Err(TransferError::PathTraversalBlocked(
            "empty or overlong relative path".to_string(),
        ));
    }

    if raw.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7F) {
        return Err(TransferError::PathTraversalBlocked(
            "path contains NUL or control characters".to_string(),
        ));
    }

    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(TransferError::PathTraversalBlocked(format!(
            "absolute or UNC path rejected: {raw}"
        )));
    }

    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(TransferError::PathTraversalBlocked(format!(
            "drive-prefixed path rejected: {raw}"
        )));
    }

    let mut clean_segments: Vec<String> = Vec::new();

    for raw_seg in raw.split(['/', '\\']) {
        if raw_seg.is_empty() || raw_seg == "." {
            continue;
        }

        // Explicitly reject `..` and dot/space obfuscations that collapse to `.` or `..` on Windows.
        if raw_seg == ".." {
            return Err(TransferError::PathTraversalBlocked(format!(
                "parent directory traversal rejected: {raw}"
            )));
        }

        let trimmed_raw = raw_seg.trim_end_matches([' ', '.']);
        if trimmed_raw.is_empty() || trimmed_raw == "." || trimmed_raw == ".." {
            return Err(TransferError::PathTraversalBlocked(format!(
                "invalid or traversal-like path component rejected: {raw_seg}"
            )));
        }

        // Replace illegal cross-platform filename characters.
        let mut sanitized = String::with_capacity(trimmed_raw.len() + 1);
        for ch in trimmed_raw.chars() {
            if ILLEGAL_FILENAME_CHARS.contains(&ch) {
                sanitized.push('_');
            } else {
                sanitized.push(ch);
            }
        }

        // Re-trim trailing spaces/dots in case replacement exposed none, and ensure non-empty.
        while sanitized.ends_with(' ') || sanitized.ends_with('.') {
            sanitized.pop();
        }
        if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
            return Err(TransferError::PathTraversalBlocked(format!(
                "component collapsed to unsafe name: {raw_seg}"
            )));
        }

        if is_windows_reserved_name(&sanitized) {
            sanitized.insert(0, '_');
        }

        if sanitized.len() > MAX_COMPONENT_BYTES {
            return Err(TransferError::PathTraversalBlocked(format!(
                "path component exceeds {MAX_COMPONENT_BYTES} bytes"
            )));
        }

        clean_segments.push(sanitized);
    }

    if clean_segments.is_empty() {
        return Err(TransferError::PathTraversalBlocked(format!(
            "path resolved to empty relative path: {raw}"
        )));
    }

    let joined = clean_segments.join("/");
    if joined.len() > MAX_RELATIVE_PATH_BYTES {
        return Err(TransferError::PathTraversalBlocked(
            "sanitized path exceeds maximum allowed length".to_string(),
        ));
    }

    Ok(joined)
}

/// Resolves `sanitized_rel` strictly within `root`, blocking path traversal and symlink escapes.
///
/// The target directory `root` must already exist on disk. Every existing path prefix component
/// (including the final target if it already exists) is inspected via `symlink_metadata`; any
/// symlink pointing outside `canonicalize(root)` or dangling is immediately rejected with
/// `TransferError::PathTraversalBlocked`.
pub fn resolve_safe_destination(
    root: &Path,
    sanitized_rel: &str,
) -> Result<PathBuf, TransferError> {
    let clean_rel = sanitize_relative_path(sanitized_rel)?;
    let canonical_root = std::fs::canonicalize(root)?;

    let mut current = canonical_root.clone();
    let mut existing_prefix = true;

    for seg in clean_rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(TransferError::PathTraversalBlocked(format!(
                "unsafe path segment in destination: {seg}"
            )));
        }

        let candidate = current.join(seg);
        if existing_prefix {
            match std::fs::symlink_metadata(&candidate) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        let resolved = std::fs::canonicalize(&candidate).map_err(|_| {
                            TransferError::PathTraversalBlocked(format!(
                                "dangling or unresolvable symlink rejected: {}",
                                candidate.display()
                            ))
                        })?;
                        if !resolved.starts_with(&canonical_root) {
                            return Err(TransferError::PathTraversalBlocked(format!(
                                "symlink escape outside root blocked: {} -> {}",
                                candidate.display(),
                                resolved.display()
                            )));
                        }
                        current = resolved;
                    } else {
                        let resolved = std::fs::canonicalize(&candidate)?;
                        if !resolved.starts_with(&canonical_root) {
                            return Err(TransferError::PathTraversalBlocked(format!(
                                "resolved path escaped root: {}",
                                resolved.display()
                            )));
                        }
                        current = resolved;
                    }
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    existing_prefix = false;
                    current = candidate;
                }
                Err(err) => return Err(TransferError::Io(err)),
            }
        } else {
            current = candidate;
        }
    }

    if !current.starts_with(&canonical_root) || current == canonical_root {
        return Err(TransferError::PathTraversalBlocked(format!(
            "destination outside root blocked: {}",
            current.display()
        )));
    }

    Ok(current)
}
