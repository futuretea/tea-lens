use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};
use url::Url;

use crate::error::AppError;
use crate::protocol::Language;

/// Maximum source file size read into L1/L3 analysis (4 MiB).
pub const MAX_SOURCE_FILE_BYTES: u64 = 4 * 1024 * 1024;

pub fn canonicalize_existing_path(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path).ok()
}

const WORKSPACE_MANIFEST_MARKERS: &[&str] = &[
    "Cargo.toml",
    "go.mod",
    "tsconfig.json",
    "package.json",
    "pyproject.toml",
    "pyrightconfig.json",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
    "Pipfile",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "compile_commands.json",
    "CMakeLists.txt",
    "meson.build",
    ".clangd",
    "compile_flags.txt",
];

/// Resolve the canonical workspace/worktree root for a target path or cwd.
pub fn resolve_workspace_root(start: &Path) -> Result<PathBuf, AppError> {
    let base = if start.is_file() {
        start.parent().unwrap_or(start)
    } else {
        start
    };
    let canonical = fs::canonicalize(base).map_err(|e| {
        AppError::not_found(
            format!("Cannot resolve path `{}`: {e}", start.display()),
            None,
        )
    })?;

    // Prefer nearest language/git worktree root marker, checking `.git` (file or dir for worktrees)
    // and workspace manifests.
    let mut best_manifest: Option<PathBuf> = None;
    for ancestor in canonical.ancestors() {
        if ancestor.join("go.work").is_file() {
            return Ok(ancestor.to_path_buf());
        }
        if ancestor.join(".git").exists() {
            return Ok(ancestor.to_path_buf());
        }
        if best_manifest.is_none()
            && WORKSPACE_MANIFEST_MARKERS
                .iter()
                .any(|marker| ancestor.join(marker).is_file())
        {
            best_manifest = Some(ancestor.to_path_buf());
        }
    }
    Ok(best_manifest.unwrap_or(canonical))
}

/// Detect the nearest language-specific project root inside or at `workspace_root` for a file.
pub fn resolve_language_root(workspace_root: &Path, file: &Path, lang: Language) -> PathBuf {
    let start = file.parent().unwrap_or(workspace_root);
    let markers: &[&str] = match lang.worker_group() {
        Language::Go => &["go.work", "go.mod"],
        Language::Rust => &["Cargo.toml"],
        Language::TypeScript | Language::JavaScript => {
            &["tsconfig.json", "jsconfig.json", "package.json"]
        }
        Language::Python => &[
            "pyproject.toml",
            "pyrightconfig.json",
            "setup.py",
            "setup.cfg",
            "requirements.txt",
            "Pipfile",
        ],
        Language::Java => &[
            "settings.gradle.kts",
            "settings.gradle",
            "pom.xml",
            "build.gradle.kts",
            "build.gradle",
        ],
        Language::C | Language::Cpp => &[
            "compile_commands.json",
            "CMakeLists.txt",
            "meson.build",
            ".clangd",
            "compile_flags.txt",
        ],
    };

    // For Go workspaces and Cargo workspaces, prefer the highest matching workspace root within `workspace_root`.
    let mut found: Option<PathBuf> = None;
    for ancestor in start.ancestors() {
        for marker in markers {
            if ancestor.join(marker).is_file() {
                if *marker == "go.work" {
                    return ancestor.to_path_buf();
                }
                if *marker == "Cargo.toml" && cargo_toml_is_workspace(&ancestor.join(marker)) {
                    return ancestor.to_path_buf();
                }
                if found.is_none() {
                    found = Some(ancestor.to_path_buf());
                }
            }
        }
        if ancestor == workspace_root {
            break;
        }
    }
    found.unwrap_or_else(|| workspace_root.to_path_buf())
}

fn cargo_toml_is_workspace(path: &Path) -> bool {
    read_regular_bounded(path, MAX_SOURCE_FILE_BYTES)
        .map(|s| s.lines().any(|l| l.trim() == "[workspace]"))
        .unwrap_or(false)
}

/// Resolve a file path strictly inside `workspace_root`, refusing symlinks (including any
/// symlinked ancestor directory inside the workspace) when `refuse_symlinks` is true.
pub fn resolve_in_workspace(
    workspace_root: &Path,
    raw_path: &Path,
    refuse_symlinks: bool,
) -> Result<PathBuf, AppError> {
    let canon_root = fs::canonicalize(workspace_root).map_err(|e| {
        AppError::not_found(
            format!(
                "Cannot canonicalize workspace `{}`: {e}",
                workspace_root.display()
            ),
            None,
        )
    })?;

    let candidate = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        canon_root.join(raw_path)
    };

    if refuse_symlinks {
        verify_no_workspace_symlinks(workspace_root, &canon_root, raw_path, &candidate)?;
    }

    let canon_target = fs::canonicalize(&candidate).map_err(|e| {
        AppError::not_found(
            format!("Path not found `{}`: {e}", candidate.display()),
            None,
        )
    })?;
    if !canon_target.starts_with(&canon_root) {
        return Err(AppError::refused(
            format!(
                "Path `{}` escapes workspace root `{}`",
                canon_target.display(),
                canon_root.display()
            ),
            None,
        ));
    }
    Ok(canon_target)
}

/// Strip Windows verbatim path prefixes (`\\?\` / `\\?\UNC\`) for lexical path comparison.
pub fn strip_windows_verbatim(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

/// Lexically confine a (potentially deleted) file path inside `canonical_root` without `..` traversal.
pub fn lexical_in_workspace(canonical_root: &Path, raw: &Path) -> Option<PathBuf> {
    let norm_root = strip_windows_verbatim(canonical_root);
    let norm_raw = strip_windows_verbatim(raw);
    let mut out = if norm_raw.is_absolute() {
        PathBuf::new()
    } else {
        norm_root.clone()
    };
    for comp in norm_raw.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => return None,
            other => out.push(other.as_os_str()),
        }
    }
    let rel = out.strip_prefix(&norm_root).ok()?;
    Some(canonical_root.join(rel))
}

fn verify_no_workspace_symlinks(
    workspace_root: &Path,
    canon_root: &Path,
    raw_path: &Path,
    candidate: &Path,
) -> Result<(), AppError> {
    let rel_inside = candidate
        .strip_prefix(canon_root)
        .ok()
        .or_else(|| candidate.strip_prefix(workspace_root).ok())
        .or_else(|| {
            candidate.ancestors().find_map(|anc| {
                (fs::canonicalize(anc).ok().as_deref() == Some(canon_root))
                    .then(|| candidate.strip_prefix(anc).ok())
                    .flatten()
            })
        });

    let Some(rel) = rel_inside else {
        return refuse_if_symlink(candidate);
    };

    let mut cur = canon_root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::CurDir => continue,
            Component::Normal(seg) => {
                cur.push(seg);
                refuse_if_symlink(&cur)?;
            }
            Component::ParentDir => {
                return Err(AppError::refused(
                    format!("Refusing parent traversal in path `{}`", raw_path.display()),
                    None,
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn refuse_if_symlink(path: &Path) -> Result<(), AppError> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        AppError::not_found(format!("Path not found `{}`: {e}", path.display()), None)
    })?;
    if meta.file_type().is_symlink() {
        return Err(AppError::refused(
            format!(
                "Refusing to traverse or operate on symbolic link `{}`",
                path.display()
            ),
            None,
        ));
    }
    Ok(())
}

/// Format `path` relative to `workspace_root` using forward slashes when confined inside it.
/// Handles non-canonical LSP file URI paths (e.g. Windows `C:\...` vs canonical `\\?\C:\...`,
/// drive-letter casing, and OS symlink aliases such as macOS `/var` -> `/private/var`).
pub fn relative_display(workspace_root: &Path, path: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(workspace_root) {
        return normalize_path_slashes(rel);
    }
    if let Some(canon) = canonicalize_existing_path(path) {
        if let Ok(rel) = canon.strip_prefix(workspace_root) {
            return normalize_path_slashes(rel);
        }
        if let Some(canon_root) = canonicalize_existing_path(workspace_root)
            && let Ok(rel) = canon.strip_prefix(&canon_root)
        {
            return normalize_path_slashes(rel);
        }
    }
    let norm_root = strip_windows_verbatim(workspace_root);
    let norm_path = strip_windows_verbatim(path);
    if let Ok(rel) = norm_path.strip_prefix(&norm_root) {
        return normalize_path_slashes(rel);
    }
    normalize_path_slashes(path)
}

pub fn normalize_path_slashes(path: &Path) -> String {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::ParentDir => parts.push("..".into()),
            Component::RootDir => parts.push(String::new()),
            Component::Prefix(p) => parts.push(p.as_os_str().to_string_lossy().into_owned()),
        }
    }
    if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    }
}

pub fn detect_file_language(path: &Path) -> Option<Language> {
    let ext = path.extension()?.to_str()?;
    Language::from_extension(ext)
}

fn not_regular_err(path: &Path) -> AppError {
    AppError::usage(
        format!("Expected a regular file: `{}`", path.display()),
        None,
    )
}

fn read_regular_bounded(path: &Path, max_bytes: u64) -> Result<String, AppError> {
    let meta = fs::metadata(path)
        .map_err(|e| AppError::not_found(format!("Cannot stat `{}`: {e}", path.display()), None))?;
    if !meta.is_file() {
        return Err(not_regular_err(path));
    }
    if meta.len() > max_bytes {
        return Err(AppError::refused(
            format!(
                "File `{}` exceeds {max_bytes} byte cap ({} bytes)",
                path.display(),
                meta.len()
            ),
            None,
        ));
    }
    let file = fs::File::open(path).map_err(|e| {
        AppError::backend(format!("Failed to open `{}`: {e}", path.display()), None)
    })?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(not_regular_err(path));
    }
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| {
            AppError::backend(format!("Failed to read `{}`: {e}", path.display()), None)
        })?;
    if (buf.len() as u64) > max_bytes {
        return Err(AppError::refused(
            format!(
                "File `{}` exceeded {max_bytes} byte cap while reading",
                path.display()
            ),
            None,
        ));
    }
    String::from_utf8(buf)
        .map_err(|e| AppError::backend(format!("Invalid UTF-8 `{}`: {e}", path.display()), None))
}

pub fn read_source_bounded(path: &Path) -> Result<String, AppError> {
    read_regular_bounded(path, MAX_SOURCE_FILE_BYTES)
}

/// Confine `raw_path` strictly inside `workspace_root` and read up to `max_bytes` from a regular
/// UTF-8 file using `Read::take` (blocking workspace escapes, FIFOs/devices, and TOCTOU growth).
pub fn read_confined_bounded(
    workspace_root: &Path,
    raw_path: &Path,
    max_bytes: u64,
) -> Result<String, AppError> {
    let confined = resolve_in_workspace(workspace_root, raw_path, false)?;
    read_regular_bounded(&confined, max_bytes)
}

/// Confine `raw_path` strictly inside `workspace_root` and read up to `MAX_SOURCE_FILE_BYTES`.
pub fn read_confined_source(workspace_root: &Path, raw_path: &Path) -> Result<String, AppError> {
    read_confined_bounded(workspace_root, raw_path, MAX_SOURCE_FILE_BYTES)
}

pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(sha256_bytes(bytes))
}

/// Convert a UTF-8 byte offset within a single line to a 0-indexed LSP UTF-16 code-unit column.
pub fn utf8_byte_to_utf16_col(line: &str, byte_offset: usize) -> u32 {
    let clamped = byte_offset.min(line.len());
    let mut end = clamped;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].encode_utf16().count() as u32
}

/// Convert a 0-indexed LSP UTF-16 code-unit column within a line to a UTF-8 byte offset.
pub fn utf16_col_to_utf8_byte(line: &str, utf16_col: u32) -> usize {
    let mut units: u32 = 0;
    for (byte_idx, ch) in line.char_indices() {
        if units >= utf16_col {
            return byte_idx;
        }
        units += ch.len_utf16() as u32;
    }
    line.len()
}

/// Convert a 0-indexed `(line, utf16_col)` LSP Position to an absolute UTF-8 byte offset in `content`.
/// Strictly validates bounds and surrogate-pair alignment so out-of-range LSP edits can never silently
/// clamp to EOF/EOL and corrupt files.
pub fn lsp_pos_to_byte_offset_checked(
    content: &str,
    line0: u32,
    utf16_col: u32,
) -> Result<usize, AppError> {
    if content.is_empty() {
        return if line0 == 0 && utf16_col == 0 {
            Ok(0)
        } else {
            Err(AppError::backend(
                format!("LSP position ({line0}:{utf16_col}) is out of bounds for empty file."),
                None,
            ))
        };
    }

    let mut offset: usize = 0;
    let mut line_count: u32 = 0;
    for (current_line, segment) in (0_u32..).zip(content.split_inclusive('\n')) {
        line_count = current_line + 1;
        if current_line == line0 {
            let line_no_nl = segment.strip_suffix('\n').unwrap_or(segment);
            let line_no_cr = line_no_nl.strip_suffix('\r').unwrap_or(line_no_nl);
            let col_byte = utf16_col_to_utf8_byte_checked(line_no_cr, utf16_col, line0)?;
            return Ok(offset + col_byte);
        }
        offset += segment.len();
    }

    // Valid LSP EOF position on trailing newline: `(line_count, 0)`.
    if content.ends_with('\n') && line0 == line_count && utf16_col == 0 {
        return Ok(content.len());
    }

    Err(AppError::backend(
        format!("LSP position ({line0}:{utf16_col}) exceeds file line count ({line_count})."),
        None,
    ))
}

fn utf16_col_to_utf8_byte_checked(
    line: &str,
    utf16_col: u32,
    line0: u32,
) -> Result<usize, AppError> {
    let mut units: u32 = 0;
    for (byte_idx, ch) in line.char_indices() {
        if units == utf16_col {
            return Ok(byte_idx);
        }
        if units > utf16_col {
            return Err(AppError::backend(
                format!(
                    "LSP UTF-16 column {utf16_col} on line {} splits a surrogate pair.",
                    line0 + 1
                ),
                None,
            ));
        }
        units += ch.len_utf16() as u32;
    }
    if units == utf16_col {
        Ok(line.len())
    } else {
        Err(AppError::backend(
            format!(
                "LSP UTF-16 column {utf16_col} exceeds line {} length ({units} UTF-16 units).",
                line0 + 1
            ),
            None,
        ))
    }
}

/// Convert a 0-indexed `(line, utf16_col)` LSP Position to an absolute UTF-8 byte offset in `content`.
pub fn lsp_pos_to_byte_offset(content: &str, line0: u32, utf16_col: u32) -> usize {
    lsp_pos_to_byte_offset_checked(content, line0, utf16_col).unwrap_or(content.len())
}

pub fn line_text_1based(content: &str, line1: u32) -> Option<&str> {
    if line1 == 0 {
        return None;
    }
    content.lines().nth((line1 - 1) as usize)
}

pub fn uri_from_path(path: &Path) -> Result<String, AppError> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        fs::canonicalize(path).map_err(|e| {
            AppError::not_found(
                format!("Cannot canonicalize `{}`: {e}", path.display()),
                None,
            )
        })?
    };
    Url::from_file_path(&abs)
        .map(|u| u.to_string())
        .map_err(|_| {
            AppError::usage(
                format!("Invalid file path for URI: `{}`", abs.display()),
                None,
            )
        })
}

pub fn path_from_uri(uri: &str) -> Option<PathBuf> {
    Url::parse(uri).ok()?.to_file_path().ok()
}

pub use crate::protocol::{is_ignored_crawl_dir, is_test_file};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_roundtrip_handles_ascii_cjk_and_surrogate_emoji() {
        // "a" (1 utf8, 1 utf16) + "中" (3 utf8, 1 utf16) + "🚀" (4 utf8, 2 utf16) + "foo"
        let line = "a中🚀foo";
        let foo_byte = line.find("foo").unwrap();
        assert_eq!(foo_byte, 8);
        let col16 = utf8_byte_to_utf16_col(line, foo_byte);
        assert_eq!(col16, 4); // 1 + 1 + 2
        assert_eq!(utf16_col_to_utf8_byte(line, col16), foo_byte);

        let doc = "first\na中🚀foo\nlast\n";
        let abs_off = lsp_pos_to_byte_offset(doc, 1, 4);
        assert_eq!(&doc[abs_off..abs_off + 3], "foo");
    }

    #[test]
    fn classifies_test_files_across_languages() {
        assert!(is_test_file("pkg/foo_test.go"));
        assert!(is_test_file("src/app.spec.tsx"));
        assert!(is_test_file("tests/integration.rs"));
        assert!(is_test_file("pkg/test_auth.py"));
        assert!(is_test_file("pkg/auth_test.py"));
        assert!(is_test_file("src/test/java/com/acme/AuthTest.java"));
        assert!(is_test_file("src/main/java/AuthServiceTest.java"));
        assert!(is_test_file("src/main/java/AuthServiceIT.java"));
        assert!(is_test_file("src/auth_test.cpp"));
        assert!(is_test_file("src/test_auth.c"));
        assert!(!is_test_file("src/provider.ts"));
        assert!(!is_test_file("pkg/auth.py"));
        assert!(!is_test_file("src/main/java/com/acme/AuthService.java"));
        assert!(!is_test_file("src/main/java/com/acme/Audit.java"));
        assert!(!is_test_file("src/main/java/com/acme/Commit.java"));
        assert!(!is_test_file("src/auth.cpp"));
    }

    #[test]
    fn strips_windows_verbatim_prefixes_and_confines_lexically() {
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\C:\repo\src\lib.rs")),
            PathBuf::from(r"C:\repo\src\lib.rs")
        );
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\UNC\server\share\a.rs")),
            PathBuf::from(r"\\server\share\a.rs")
        );
        let root = Path::new("/tmp/ws-root");
        assert_eq!(
            lexical_in_workspace(root, Path::new("src/deleted.rs")),
            Some(PathBuf::from("/tmp/ws-root/src/deleted.rs"))
        );
        assert_eq!(lexical_in_workspace(root, Path::new("../escape.rs")), None);
        assert_eq!(
            lexical_in_workspace(root, Path::new("/tmp/other/a.rs")),
            None
        );
    }
}
