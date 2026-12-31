use std::path::Path;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use sha2::{Digest, Sha256};

use crate::commands::rename_apply::PreparedFileWrite;
use crate::error::AppError;
use crate::protocol::Language;
use crate::workspace::{relative_display, sha256_bytes, strip_windows_verbatim};

fn normalize_slash_path(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn normalize_glob_pattern(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    trimmed.strip_prefix("./").unwrap_or(&trimmed).to_string()
}

/// Compute a deterministic SHA-256 hash over a rename plan's exact target files and before/after bytes.
pub fn compute_plan_hash(
    workspace: &Path,
    old_name: &str,
    new_name: &str,
    writes: &[PreparedFileWrite],
) -> String {
    let mut entries: Vec<(String, [u8; 32], [u8; 32])> = writes
        .iter()
        .map(|w| {
            (
                relative_display(workspace, &w.abs_path),
                sha256_bytes(&w.original_bytes),
                sha256_bytes(&w.updated_bytes),
            )
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256::new();
    hasher.update(old_name.as_bytes());
    hasher.update([0u8]);
    hasher.update(new_name.as_bytes());
    hasher.update([0u8]);
    for (rel, orig_hash, upd_hash) in entries {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update(orig_hash);
        hasher.update([0u8]);
        hasher.update(upd_hash);
        hasher.update([0u8]);
    }
    hex::encode(hasher.finalize())
}

fn build_forbid_globset(forbid_globs: &[String]) -> Result<GlobSet, AppError> {
    let mut builder = GlobSetBuilder::new();
    for raw in forbid_globs {
        let pat = normalize_glob_pattern(raw);
        if pat.is_empty() {
            continue;
        }
        let glob = GlobBuilder::new(&pat)
            .literal_separator(false)
            .build()
            .map_err(|e| {
                AppError::usage(
                    format!("Invalid `--forbid-glob` pattern `{pat}`: {e}"),
                    None,
                )
            })?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|e| AppError::usage(format!("Failed compiling `--forbid-glob` set: {e}"), None))
}

/// Return sorted workspace-relative paths from `writes` that match any forbidden glob pattern.
/// Evaluates globs against workspace-root relative paths, optional subdirectory `cwd_root`-relative
/// paths, absolute canonical paths, and basenames to match monorepo and absolute protected-path rules.
pub fn find_forbidden_paths(
    workspace: &Path,
    cwd_root: Option<&Path>,
    writes: &[PreparedFileWrite],
    forbid_globs: &[String],
) -> Result<Vec<String>, AppError> {
    if forbid_globs.is_empty() {
        return Ok(Vec::new());
    }
    let set = build_forbid_globset(forbid_globs)?;
    let mut blocked = Vec::new();
    for w in writes {
        let rel = relative_display(workspace, &w.abs_path);
        let abs_stripped = strip_windows_verbatim(&w.abs_path);
        let abs_norm = normalize_slash_path(&abs_stripped);
        let cwd_rel_match = cwd_root.is_some_and(|cwd| {
            w.abs_path
                .strip_prefix(cwd)
                .ok()
                .map(normalize_slash_path)
                .is_some_and(|r| !r.is_empty() && set.is_match(&r))
        });
        let basename_match = Path::new(&rel)
            .file_name()
            .is_some_and(|name| set.is_match(name));
        if set.is_match(&rel) || cwd_rel_match || set.is_match(&abs_norm) || basename_match {
            blocked.push(rel);
        }
    }
    blocked.sort();
    blocked.dedup();
    Ok(blocked)
}

pub fn validate_new_identifier(lang: Language, name: &str) -> Result<(), AppError> {
    if name.is_empty() {
        return Err(AppError::usage("New symbol name cannot be empty.", None));
    }
    let body = if lang == Language::Ruby {
        name.strip_suffix('?')
            .or_else(|| name.strip_suffix('!'))
            .unwrap_or(name)
    } else {
        name
    };
    let Some(first) = body.chars().next() else {
        return Err(AppError::usage(
            format!("Invalid {} identifier `{name}`.", lang.as_str()),
            None,
        ));
    };
    let allow_dollar = matches!(
        lang,
        Language::TypeScript | Language::JavaScript | Language::Php
    );
    let valid_first = first.is_ascii_alphabetic() || first == '_' || (allow_dollar && first == '$');
    let valid_rest = body
        .chars()
        .skip(1)
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || (allow_dollar && c == '$'));
    if !valid_first || !valid_rest {
        return Err(AppError::usage(
            format!("Invalid {} identifier `{name}`.", lang.as_str()),
            None,
        ));
    }
    if reserved_keywords_for(lang)
        .split_whitespace()
        .any(|kw| kw == name)
    {
        return Err(AppError::usage(
            format!("`{name}` is a reserved {} keyword.", lang.as_str()),
            None,
        ));
    }
    Ok(())
}

const KEYWORD_TABLES: &[(Language, &str)] = &[
    (Language::Rust, RUST_KEYWORDS),
    (Language::Go, GO_KEYWORDS),
    (Language::TypeScript, TS_KEYWORDS),
    (Language::JavaScript, TS_KEYWORDS),
    (Language::Python, PYTHON_KEYWORDS),
    (Language::Java, JAVA_KEYWORDS),
    (Language::Kotlin, KOTLIN_KEYWORDS),
    (Language::Scala, SCALA_KEYWORDS),
    (Language::Swift, SWIFT_KEYWORDS),
    (Language::Php, PHP_KEYWORDS),
    (Language::Ruby, RUBY_KEYWORDS),
    (Language::CSharp, CSHARP_KEYWORDS),
    (Language::C, C_KEYWORDS),
    (Language::Cpp, CPP_KEYWORDS),
    (Language::Lua, LUA_KEYWORDS),
];

fn reserved_keywords_for(lang: Language) -> &'static str {
    KEYWORD_TABLES
        .iter()
        .find_map(|&(l, kw)| (l == lang).then_some(kw))
        .unwrap_or("")
}

const KOTLIN_KEYWORDS: &str = "as break class continue do else false for fun if in interface is null object package return super this throw true try typealias typeof val var when while";

const SCALA_KEYWORDS: &str = "abstract case catch class def do else enum export extends false final finally for given if implicit import lazy match new null object override package private protected return sealed super then this throw trait true try type val var while with yield";

const SWIFT_KEYWORDS: &str = "associatedtype break case catch class continue default defer deinit do else enum extension fallthrough false fileprivate for func guard if import in init inout internal is let nil operator private protocol public repeat rethrows return self Self static struct subscript super switch throw throws true try typealias var where while";

const PHP_KEYWORDS: &str = "abstract and array as break callable case catch class clone const continue declare default do echo else elseif empty enum extends false final finally fn for foreach function global goto if implements include include_once instanceof interface isset list match namespace new null or print private protected public readonly require require_once return static switch throw trait true try unset use var while xor yield";

const RUBY_KEYWORDS: &str = "BEGIN END alias and begin break case class def defined? do else elsif end ensure false for if in module next nil not or redo rescue retry return self super then true undef unless until when while yield";

const CSHARP_KEYWORDS: &str = "abstract as base bool break byte case catch char checked class const continue decimal default delegate do double else enum event explicit extern false finally fixed float for foreach goto if implicit in int interface internal is lock long namespace new null object operator out override params private protected public readonly ref return sbyte sealed short sizeof stackalloc static string struct switch this throw true try typeof uint ulong unchecked unsafe ushort using virtual void volatile while";

const LUA_KEYWORDS: &str = "and break do else elseif end false for function goto if in local nil not or repeat return then true until while";

const JAVA_KEYWORDS: &str = "abstract assert boolean break byte case catch char class const continue default do double else enum extends final finally float for goto if implements import instanceof int interface long native new package private protected public return short static strictfp super switch synchronized this throw throws transient try void volatile while true false null";

const C_KEYWORDS: &str = "auto break case char const continue default do double else enum extern float for goto if inline int long register restrict return short signed sizeof static struct switch typedef union unsigned void volatile while";

const CPP_KEYWORDS: &str = "alignas alignof auto bool break case catch char class concept const consteval constexpr constinit continue co_await co_return co_yield decltype default delete do double else enum explicit export extern false float for friend goto if inline int long mutable namespace new noexcept nullptr operator private protected public register requires return short signed sizeof static struct switch template this throw true try typedef typeid typename union unsigned using virtual void volatile while";

const PYTHON_KEYWORDS: &str = "False None True and as assert async await break class continue def del elif else except finally for from global if import in is lambda nonlocal not or pass raise return try while with yield";

const RUST_KEYWORDS: &str = "fn let mut pub struct enum trait impl match if else for while loop return break continue self Self super crate type const static mod use where async await move ref in as unsafe extern dyn true false";

const GO_KEYWORDS: &str = "func type struct interface map chan go defer return package import var const if else for range switch case default select break continue fallthrough goto";

const TS_KEYWORDS: &str = "function class interface type const let var return import export default if else for while switch case break continue new this super true false null undefined typeof void delete in instanceof async await yield try catch finally throw";

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn rejects_reserved_keywords_and_invalid_identifiers() {
        assert!(validate_new_identifier(Language::Rust, "valid_name").is_ok());
        assert!(validate_new_identifier(Language::Rust, "return").is_err());
        assert!(validate_new_identifier(Language::Go, "123bad").is_err());
        assert!(validate_new_identifier(Language::TypeScript, "$ok1").is_ok());
        assert!(validate_new_identifier(Language::Php, "$ok_var").is_ok());
        assert!(validate_new_identifier(Language::Rust, "$nope").is_err());
        assert!(validate_new_identifier(Language::Kotlin, "fun").is_err());
        assert!(validate_new_identifier(Language::Scala, "given").is_err());
        assert!(validate_new_identifier(Language::Swift, "guard").is_err());
        assert!(validate_new_identifier(Language::Php, "foreach").is_err());
        assert!(validate_new_identifier(Language::Ruby, "unless").is_err());
        assert!(validate_new_identifier(Language::Ruby, "defined?").is_err());
        assert!(validate_new_identifier(Language::Ruby, "valid?").is_ok());
        assert!(validate_new_identifier(Language::Ruby, "save!").is_ok());
        assert!(validate_new_identifier(Language::Ruby, "?").is_err());
        assert!(validate_new_identifier(Language::CSharp, "namespace").is_err());
        assert!(validate_new_identifier(Language::Lua, "elseif").is_err());
        assert!(validate_new_identifier(Language::Kotlin, "verifyToken").is_ok());
        assert!(validate_new_identifier(Language::Lua, "verify_token").is_ok());
    }

    #[test]
    fn plan_hash_is_deterministic_and_forbid_globs_matches_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let f1 = ws.join("src/a.ts");
        let f2 = ws.join(".env.local");
        fs::create_dir(ws.join("src")).unwrap();
        fs::write(&f1, "const old = 1;").unwrap();
        fs::write(&f2, "const old = 2;").unwrap();
        let p1 = fs::metadata(&f1).unwrap().permissions();
        let p2 = fs::metadata(&f2).unwrap().permissions();

        let writes_a = vec![
            PreparedFileWrite {
                abs_path: f1.clone(),
                original_bytes: b"const old = 1;".to_vec(),
                updated_bytes: b"const renamed = 1;".to_vec(),
                permissions: p1.clone(),
            },
            PreparedFileWrite {
                abs_path: f2.clone(),
                original_bytes: b"const old = 2;".to_vec(),
                updated_bytes: b"const renamed = 2;".to_vec(),
                permissions: p2.clone(),
            },
        ];
        let writes_b = vec![
            PreparedFileWrite {
                abs_path: f2.clone(),
                original_bytes: b"const old = 2;".to_vec(),
                updated_bytes: b"const renamed = 2;".to_vec(),
                permissions: p2,
            },
            PreparedFileWrite {
                abs_path: f1.clone(),
                original_bytes: b"const old = 1;".to_vec(),
                updated_bytes: b"const renamed = 1;".to_vec(),
                permissions: p1,
            },
        ];

        let h1 = compute_plan_hash(ws, "old", "renamed", &writes_a);
        let h2 = compute_plan_hash(ws, "old", "renamed", &writes_b);
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);

        let blocked = find_forbidden_paths(ws, None, &writes_a, &[".env*".into()]).unwrap();
        assert_eq!(blocked, vec![".env.local".to_string()]);
        assert!(find_forbidden_paths(ws, None, &writes_a, &["[unclosed".into()]).is_err());

        // Monorepo subdirectory cwd + absolute glob parity.
        let pkg_dir = ws.join("packages").join("app");
        let secret_dir = pkg_dir.join("secrets");
        fs::create_dir(ws.join("packages")).unwrap();
        fs::create_dir(&pkg_dir).unwrap();
        fs::create_dir(&secret_dir).unwrap();
        let secret_file = secret_dir.join("keys.ts");
        fs::write(&secret_file, "export const K = 1;").unwrap();
        let sp = fs::metadata(&secret_file).unwrap().permissions();
        let mono_writes = vec![PreparedFileWrite {
            abs_path: secret_file.clone(),
            original_bytes: b"export const K = 1;".to_vec(),
            updated_bytes: b"export const V = 1;".to_vec(),
            permissions: sp,
        }];
        let sub_blocked =
            find_forbidden_paths(ws, Some(&pkg_dir), &mono_writes, &["secrets/**".into()]).unwrap();
        assert_eq!(
            sub_blocked,
            vec!["packages/app/secrets/keys.ts".to_string()]
        );
        let abs_glob = format!("{}/**", secret_dir.to_string_lossy().replace('\\', "/"));
        let abs_blocked = find_forbidden_paths(ws, None, &mono_writes, &[abs_glob]).unwrap();
        assert_eq!(
            abs_blocked,
            vec!["packages/app/secrets/keys.ts".to_string()]
        );
    }
}
