use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::error::{AppError, ExitStatus};
use crate::protocol::Language;
use crate::workspace::{
    lsp_pos_to_byte_offset_checked, path_from_uri, resolve_in_workspace, sha256_bytes,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct ParsedTextEdit {
    pub start_line0: u32,
    pub start_col16: u32,
    pub end_line0: u32,
    pub end_col16: u32,
    pub new_text: String,
}

#[derive(Debug, Clone)]
pub struct ParsedFileEdits {
    pub expected_version: Option<i64>,
    pub edits: Vec<ParsedTextEdit>,
}

#[derive(Debug)]
pub struct PreparedFileWrite {
    pub abs_path: PathBuf,
    pub original_bytes: Vec<u8>,
    pub updated_bytes: Vec<u8>,
    pub permissions: fs::Permissions,
}

pub fn parse_workspace_edit(
    workspace: &Path,
    edit_val: &Value,
) -> Result<BTreeMap<PathBuf, ParsedFileEdits>, AppError> {
    let mut map: BTreeMap<PathBuf, ParsedFileEdits> = BTreeMap::new();

    // Per LSP spec, prefer `documentChanges` when present and non-null.
    if let Some(doc_changes) = edit_val.get("documentChanges").and_then(Value::as_array) {
        for item in doc_changes {
            if let Some(kind) = item.get("kind").and_then(Value::as_str) {
                return Err(AppError::refused(
                    format!(
                        "LSP rename returned file resource operation (`{kind}`), which tea-lens refuses to apply automatically."
                    ),
                    None,
                ));
            }
            let uri = item
                .pointer("/textDocument/uri")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    AppError::refused(
                        "LSP rename returned an unrecognized `documentChanges` entry without `textDocument.uri`.",
                        None,
                    )
                })?;
            let raw_edits = item.get("edits").and_then(Value::as_array).ok_or_else(|| {
                AppError::refused(
                    "LSP rename returned a `documentChanges` entry without an `edits` array.",
                    None,
                )
            })?;
            let expected_version = item
                .pointer("/textDocument/version")
                .and_then(Value::as_i64);
            let abs = validate_edit_uri(workspace, uri)?;
            let parsed = parse_text_edits(raw_edits)?;
            if !parsed.is_empty() {
                let entry = map.entry(abs).or_insert_with(|| ParsedFileEdits {
                    expected_version,
                    edits: Vec::new(),
                });
                if entry.expected_version.is_none() {
                    entry.expected_version = expected_version;
                }
                entry.edits.extend(parsed);
            }
        }
        return Ok(map);
    }

    if let Some(changes) = edit_val.get("changes").and_then(Value::as_object) {
        for (uri, val) in changes {
            let Some(raw_edits) = val.as_array() else {
                continue;
            };
            let abs = validate_edit_uri(workspace, uri)?;
            let parsed = parse_text_edits(raw_edits)?;
            if !parsed.is_empty() {
                let entry = map.entry(abs).or_insert_with(|| ParsedFileEdits {
                    expected_version: None,
                    edits: Vec::new(),
                });
                entry.edits.extend(parsed);
            }
        }
    }

    Ok(map)
}

fn validate_edit_uri(workspace: &Path, uri: &str) -> Result<PathBuf, AppError> {
    let raw_path = path_from_uri(uri).ok_or_else(|| {
        AppError::refused(
            format!("LSP rename returned invalid file URI `{uri}`."),
            None,
        )
    })?;
    resolve_in_workspace(workspace, &raw_path, true)
}

fn parse_text_edits(raw_edits: &[Value]) -> Result<Vec<ParsedTextEdit>, AppError> {
    let mut out = Vec::with_capacity(raw_edits.len());
    for raw in raw_edits {
        let start_line0 = raw
            .pointer("/range/start/line")
            .and_then(Value::as_u64)
            .ok_or_else(|| AppError::backend("Malformed TextEdit missing range.start.line", None))?
            as u32;
        let start_col16 = raw
            .pointer("/range/start/character")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                AppError::backend("Malformed TextEdit missing range.start.character", None)
            })? as u32;
        let end_line0 = raw
            .pointer("/range/end/line")
            .and_then(Value::as_u64)
            .ok_or_else(|| AppError::backend("Malformed TextEdit missing range.end.line", None))?
            as u32;
        let end_col16 = raw
            .pointer("/range/end/character")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                AppError::backend("Malformed TextEdit missing range.end.character", None)
            })? as u32;
        let new_text = raw
            .get("newText")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::backend("Malformed TextEdit missing newText", None))?
            .to_string();

        if (end_line0, end_col16) < (start_line0, start_col16) {
            return Err(AppError::backend(
                "Malformed TextEdit with end < start",
                None,
            ));
        }

        out.push(ParsedTextEdit {
            start_line0,
            start_col16,
            end_line0,
            end_col16,
            new_text,
        });
    }
    Ok(out)
}

pub fn apply_edits_in_memory(
    original: &str,
    edits: &[ParsedTextEdit],
    rel_display: &str,
) -> Result<String, AppError> {
    let mut byte_edits: Vec<(usize, usize, &str)> = Vec::with_capacity(edits.len());
    for edit in edits {
        let start = lsp_pos_to_byte_offset_checked(original, edit.start_line0, edit.start_col16)
            .map_err(|e| {
                AppError::backend(
                    format!("Invalid edit start in `{rel_display}`: {}", e.message),
                    None,
                )
            })?;
        let end = lsp_pos_to_byte_offset_checked(original, edit.end_line0, edit.end_col16)
            .map_err(|e| {
                AppError::backend(
                    format!("Invalid edit end in `{rel_display}`: {}", e.message),
                    None,
                )
            })?;
        if start > end
            || end > original.len()
            || !original.is_char_boundary(start)
            || !original.is_char_boundary(end)
        {
            return Err(AppError::backend(
                format!("Invalid UTF-16 edit range in `{rel_display}`."),
                None,
            ));
        }
        byte_edits.push((start, end, edit.new_text.as_str()));
    }

    // Sort ascending to verify non-overlap, then apply in reverse order.
    byte_edits.sort_by_key(|(start, end, _)| (*start, *end));
    for pair in byte_edits.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(AppError::backend(
                format!("LSP returned overlapping TextEdits in `{rel_display}`."),
                None,
            ));
        }
    }

    let mut result = original.to_string();
    for (start, end, replacement) in byte_edits.into_iter().rev() {
        result.replace_range(start..end, replacement);
    }
    Ok(result)
}

pub fn commit_writes_atomically(
    workspace: &Path,
    writes: &[PreparedFileWrite],
) -> Result<(), AppError> {
    let mut applied: Vec<&PreparedFileWrite> = Vec::with_capacity(writes.len());

    for item in writes {
        // Re-verify confinement and symlink status (including all ancestor dirs) before touching disk.
        if let Err(err) = resolve_in_workspace(workspace, &item.abs_path, true) {
            let rollback_err = rollback_files(&applied);
            return Err(combine_rollback_error(err, rollback_err));
        }

        // Pre-commit staleness guard: refuse and roll back if another process modified the file concurrently.
        let disk_bytes = match fs::read(&item.abs_path) {
            Ok(b) => b,
            Err(e) => {
                let err = AppError::backend(
                    format!(
                        "Failed re-reading `{}` before commit: {e}",
                        item.abs_path.display()
                    ),
                    None,
                );
                let rollback_err = rollback_files(&applied);
                return Err(combine_rollback_error(err, rollback_err));
            }
        };
        if sha256_bytes(&disk_bytes) != sha256_bytes(&item.original_bytes) {
            let err = AppError::refused(
                format!(
                    "File `{}` changed on disk during rename; aborting to prevent clobbering concurrent edits.",
                    item.abs_path.display()
                ),
                Some("Re-run `tea-lens rename` to compute fresh edits.".into()),
            );
            let rollback_err = rollback_files(&applied);
            return Err(combine_rollback_error(err, rollback_err));
        }

        if let Err(err) = write_file_atomic(&item.abs_path, &item.updated_bytes, &item.permissions)
        {
            let rollback_err = rollback_files(&applied);
            return Err(combine_rollback_error(err, rollback_err));
        }
        applied.push(item);
    }

    Ok(())
}

fn rollback_files(applied: &[&PreparedFileWrite]) -> Option<String> {
    let mut failures = Vec::new();
    for item in applied.iter().rev() {
        if let Err(e) = write_file_atomic(&item.abs_path, &item.original_bytes, &item.permissions) {
            failures.push(format!("{}: {}", item.abs_path.display(), e.message));
        }
    }
    if failures.is_empty() {
        None
    } else {
        Some(failures.join("; "))
    }
}

fn combine_rollback_error(primary: AppError, rollback_err: Option<String>) -> AppError {
    let exit = if rollback_err.is_some() {
        ExitStatus::CheckOrBackend
    } else {
        primary.exit
    };
    let category = if rollback_err.is_some() {
        "rollback_failed".to_string()
    } else {
        primary.category.clone()
    };
    let message = match rollback_err {
        None => format!(
            "Atomic rename failed (all previous files rolled back cleanly): {}",
            primary.message
        ),
        Some(rb) => format!(
            "Atomic rename failed ({}) AND rollback encountered errors: {rb}",
            primary.message
        ),
    };
    AppError {
        exit,
        category,
        message,
        retryable: false,
        hint: primary.hint,
        candidates: None,
    }
}

fn write_file_atomic(
    target: &Path,
    bytes: &[u8],
    permissions: &fs::Permissions,
) -> Result<(), AppError> {
    let parent = target.parent().ok_or_else(|| {
        AppError::backend(
            format!("No parent directory for `{}`", target.display()),
            None,
        )
    })?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".tea-lens-tmp-{}-{seq}", std::process::id()));

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o600);
    }
    let mut file = open_opts.open(&tmp_path).map_err(|e| {
        AppError::backend(
            format!("Failed creating temp file `{}`: {e}", tmp_path.display()),
            None,
        )
    })?;

    if let Err(e) = file
        .write_all(bytes)
        .and_then(|_| file.sync_all())
        .and_then(|_| file.set_permissions(permissions.clone()))
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(AppError::backend(
            format!("Failed writing temp file for `{}`: {e}", target.display()),
            None,
        ));
    }
    drop(file);

    // Final non-symlink check immediately before atomic replace.
    if let Ok(meta) = fs::symlink_metadata(target)
        && meta.file_type().is_symlink()
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(AppError::refused(
            format!("Refusing to overwrite symbolic link `{}`", target.display()),
            None,
        ));
    }

    if let Err(e) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(AppError::backend(
            format!("Failed replacing `{}` atomically: {e}", target.display()),
            None,
        ));
    }
    Ok(())
}

pub fn validate_new_identifier(lang: Language, name: &str) -> Result<(), AppError> {
    if name.is_empty() {
        return Err(AppError::usage("New symbol name cannot be empty.", None));
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    let allow_dollar = matches!(lang, Language::TypeScript | Language::JavaScript);
    let valid_first = first.is_ascii_alphabetic() || first == '_' || (allow_dollar && first == '$');
    let valid_rest =
        chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || (allow_dollar && c == '$'));
    if !valid_first || !valid_rest {
        return Err(AppError::usage(
            format!("Invalid {} identifier `{name}`.", lang.as_str()),
            None,
        ));
    }
    if reserved_keywords_for(lang).contains(&name) {
        return Err(AppError::usage(
            format!("`{name}` is a reserved {} keyword.", lang.as_str()),
            None,
        ));
    }
    Ok(())
}

fn reserved_keywords_for(lang: Language) -> &'static [&'static str] {
    match lang {
        Language::Rust => RUST_KEYWORDS,
        Language::Go => GO_KEYWORDS,
        Language::TypeScript | Language::JavaScript => TS_KEYWORDS,
    }
}

const RUST_KEYWORDS: &[&str] = &[
    "fn", "let", "mut", "pub", "struct", "enum", "trait", "impl", "match", "if", "else", "for",
    "while", "loop", "return", "break", "continue", "self", "Self", "super", "crate", "type",
    "const", "static", "mod", "use", "where", "async", "await", "move", "ref", "in", "as",
    "unsafe", "extern", "dyn", "true", "false",
];

const GO_KEYWORDS: &[&str] = &[
    "func",
    "type",
    "struct",
    "interface",
    "map",
    "chan",
    "go",
    "defer",
    "return",
    "package",
    "import",
    "var",
    "const",
    "if",
    "else",
    "for",
    "range",
    "switch",
    "case",
    "default",
    "select",
    "break",
    "continue",
    "fallthrough",
    "goto",
];

const TS_KEYWORDS: &[&str] = &[
    "function",
    "class",
    "interface",
    "type",
    "const",
    "let",
    "var",
    "return",
    "import",
    "export",
    "default",
    "if",
    "else",
    "for",
    "while",
    "switch",
    "case",
    "break",
    "continue",
    "new",
    "this",
    "super",
    "true",
    "false",
    "null",
    "undefined",
    "typeof",
    "void",
    "delete",
    "in",
    "instanceof",
    "async",
    "await",
    "yield",
    "try",
    "catch",
    "finally",
    "throw",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_multiple_utf16_edits_in_reverse_order() {
        let src = "let s = \"中🚀\"; foo(); foo();\n";
        let first_byte = src.find("foo").unwrap();
        let second_byte = src.rfind("foo").unwrap();
        let col1 = crate::workspace::utf8_byte_to_utf16_col(src, first_byte);
        let col2 = crate::workspace::utf8_byte_to_utf16_col(src, second_byte);

        let edits = vec![
            ParsedTextEdit {
                start_line0: 0,
                start_col16: col1,
                end_line0: 0,
                end_col16: col1 + 3,
                new_text: "bar_baz".into(),
            },
            ParsedTextEdit {
                start_line0: 0,
                start_col16: col2,
                end_line0: 0,
                end_col16: col2 + 3,
                new_text: "bar_baz".into(),
            },
        ];

        let updated = apply_edits_in_memory(src, &edits, "test.rs").unwrap();
        assert_eq!(updated, "let s = \"中🚀\"; bar_baz(); bar_baz();\n");
    }

    #[test]
    fn rejects_out_of_bounds_and_surrogate_splitting_edits() {
        let src = "let s = \"🚀\";\n";
        // Line 50 past EOF must fail instead of silently appending to EOF!
        let oob_line = vec![ParsedTextEdit {
            start_line0: 50,
            start_col16: 0,
            end_line0: 50,
            end_col16: 3,
            new_text: "oops".into(),
        }];
        assert!(apply_edits_in_memory(src, &oob_line, "test.rs").is_err());

        // Column past EOL must fail instead of clamping to EOL!
        let oob_col = vec![ParsedTextEdit {
            start_line0: 0,
            start_col16: 99,
            end_line0: 0,
            end_col16: 102,
            new_text: "oops".into(),
        }];
        assert!(apply_edits_in_memory(src, &oob_col, "test.rs").is_err());

        // Mid-surrogate column inside 🚀 (starts at col 9, length 2 UTF-16 units -> col 10 splits it).
        let split_surrogate = vec![ParsedTextEdit {
            start_line0: 0,
            start_col16: 10,
            end_line0: 0,
            end_col16: 11,
            new_text: "x".into(),
        }];
        assert!(apply_edits_in_memory(src, &split_surrogate, "test.rs").is_err());
    }

    #[test]
    fn rejects_reserved_keywords_and_invalid_identifiers() {
        assert!(validate_new_identifier(Language::Rust, "valid_name").is_ok());
        assert!(validate_new_identifier(Language::Rust, "return").is_err());
        assert!(validate_new_identifier(Language::Go, "123bad").is_err());
        assert!(validate_new_identifier(Language::TypeScript, "$ok1").is_ok());
        assert!(validate_new_identifier(Language::Rust, "$nope").is_err());
    }
}
