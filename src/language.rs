use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Go,
    TypeScript,
    JavaScript,
    Rust,
    Python,
    Java,
    Kotlin,
    Scala,
    Swift,
    Php,
    Ruby,
    CSharp,
    C,
    Cpp,
    Lua,
}

const LANG_NAMES: &[(Language, &str)] = &[
    (Language::Go, "go"),
    (Language::TypeScript, "typescript"),
    (Language::JavaScript, "javascript"),
    (Language::Rust, "rust"),
    (Language::Python, "python"),
    (Language::Java, "java"),
    (Language::Kotlin, "kotlin"),
    (Language::Scala, "scala"),
    (Language::Swift, "swift"),
    (Language::Php, "php"),
    (Language::Ruby, "ruby"),
    (Language::CSharp, "csharp"),
    (Language::C, "c"),
    (Language::Cpp, "cpp"),
    (Language::Lua, "lua"),
];

const EXT_LANG_MAP: &[(&str, Language)] = &[
    ("go", Language::Go),
    ("ts", Language::TypeScript),
    ("tsx", Language::TypeScript),
    ("mts", Language::TypeScript),
    ("cts", Language::TypeScript),
    ("js", Language::JavaScript),
    ("jsx", Language::JavaScript),
    ("mjs", Language::JavaScript),
    ("cjs", Language::JavaScript),
    ("rs", Language::Rust),
    ("py", Language::Python),
    ("pyi", Language::Python),
    ("java", Language::Java),
    ("kt", Language::Kotlin),
    ("kts", Language::Kotlin),
    ("scala", Language::Scala),
    ("sc", Language::Scala),
    ("swift", Language::Swift),
    ("php", Language::Php),
    ("phtml", Language::Php),
    ("rb", Language::Ruby),
    ("rake", Language::Ruby),
    ("cs", Language::CSharp),
    ("c", Language::C),
    ("h", Language::Cpp),
    ("cc", Language::Cpp),
    ("cpp", Language::Cpp),
    ("cxx", Language::Cpp),
    ("c++", Language::Cpp),
    ("hpp", Language::Cpp),
    ("hh", Language::Cpp),
    ("hxx", Language::Cpp),
    ("h++", Language::Cpp),
    ("ipp", Language::Cpp),
    ("tpp", Language::Cpp),
    ("inl", Language::Cpp),
    ("lua", Language::Lua),
];

const WORKER_GROUP_EXTENSIONS: &[(Language, &[&str])] = &[
    (Language::Go, &["go"]),
    (
        Language::TypeScript,
        &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"],
    ),
    (Language::Rust, &["rs"]),
    (Language::Python, &["py", "pyi"]),
    (Language::Java, &["java"]),
    (Language::Kotlin, &["kt", "kts"]),
    (Language::Scala, &["scala", "sc"]),
    (Language::Swift, &["swift"]),
    (Language::Php, &["php", "phtml"]),
    (Language::Ruby, &["rb", "rake"]),
    (Language::CSharp, &["cs"]),
    (
        Language::Cpp,
        &[
            "c", "h", "cc", "cpp", "cxx", "c++", "hpp", "hh", "hxx", "h++", "ipp", "tpp", "inl",
        ],
    ),
    (Language::Lua, &["lua"]),
];

pub const WORKSPACE_MANIFEST_MARKERS: &[&str] = &[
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
    "build.sbt",
    "build.sc",
    "Package.swift",
    "composer.json",
    "phpstan.neon",
    "phpstan.neon.dist",
    "psalm.xml",
    "Gemfile",
    "Rakefile",
    ".ruby-version",
    "Directory.Build.props",
    "global.json",
    "compile_commands.json",
    "CMakeLists.txt",
    "meson.build",
    ".clangd",
    "compile_flags.txt",
    ".luarc.json",
    ".luarc.jsonc",
    ".luacheckrc",
    "stylua.toml",
    ".busted",
];

pub const WORKSPACE_MANIFEST_FILE_EXTS: &[&str] = &["csproj", "sln", "slnx", "gemspec", "rockspec"];
pub const WORKSPACE_MANIFEST_DIR_EXTS: &[&str] = &["xcodeproj", "xcworkspace"];

const LANG_ROOT_MARKERS: &[(Language, &[&str])] = &[
    (Language::Go, &["go.work", "go.mod"]),
    (Language::Rust, &["Cargo.toml"]),
    (
        Language::TypeScript,
        &["tsconfig.json", "jsconfig.json", "package.json"],
    ),
    (
        Language::Python,
        &[
            "pyproject.toml",
            "pyrightconfig.json",
            "setup.py",
            "setup.cfg",
            "requirements.txt",
            "Pipfile",
        ],
    ),
    (
        Language::Java,
        &[
            "settings.gradle.kts",
            "settings.gradle",
            "pom.xml",
            "build.gradle.kts",
            "build.gradle",
        ],
    ),
    (
        Language::Kotlin,
        &[
            "settings.gradle.kts",
            "settings.gradle",
            "build.gradle.kts",
            "build.gradle",
            "pom.xml",
        ],
    ),
    (
        Language::Scala,
        &[
            "build.sbt",
            "build.sc",
            "settings.gradle.kts",
            "settings.gradle",
            "pom.xml",
            "build.gradle.kts",
            "build.gradle",
        ],
    ),
    (Language::Swift, &["Package.swift"]),
    (
        Language::Php,
        &[
            "composer.json",
            "phpstan.neon",
            "phpstan.neon.dist",
            "psalm.xml",
        ],
    ),
    (Language::Ruby, &["Gemfile", "Rakefile", ".ruby-version"]),
    (Language::CSharp, &["Directory.Build.props", "global.json"]),
    (
        Language::Cpp,
        &[
            "compile_commands.json",
            "CMakeLists.txt",
            "meson.build",
            ".clangd",
            "compile_flags.txt",
        ],
    ),
    (
        Language::Lua,
        &[
            ".luarc.json",
            ".luarc.jsonc",
            ".luacheckrc",
            "stylua.toml",
            ".busted",
        ],
    ),
];

impl Language {
    pub const ALL_WORKER_GROUPS: &[Self] = &[
        Self::Go,
        Self::TypeScript,
        Self::Rust,
        Self::Python,
        Self::Java,
        Self::Kotlin,
        Self::Scala,
        Self::Swift,
        Self::Php,
        Self::Ruby,
        Self::CSharp,
        Self::Cpp,
        Self::Lua,
    ];

    pub fn as_str(self) -> &'static str {
        LANG_NAMES
            .iter()
            .find_map(|&(lang, name)| (lang == self).then_some(name))
            .unwrap_or("unknown")
    }

    /// Canonical worker language group (TS/JS share one TS server; C/C++ share one `clangd`).
    pub const fn worker_group(self) -> Self {
        match self {
            Self::JavaScript => Self::TypeScript,
            Self::C => Self::Cpp,
            other => other,
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        let lower = ext.to_ascii_lowercase();
        EXT_LANG_MAP
            .iter()
            .find_map(|&(e, lang)| (e == lower).then_some(lang))
    }

    pub fn lsp_language_id(self, ext: &str) -> &'static str {
        match self {
            Self::TypeScript if ext.eq_ignore_ascii_case("tsx") => "typescriptreact",
            Self::JavaScript if ext.eq_ignore_ascii_case("jsx") => "javascriptreact",
            other => other.as_str(),
        }
    }

    pub fn file_extensions(self) -> &'static [&'static str] {
        let group = self.worker_group();
        WORKER_GROUP_EXTENSIONS
            .iter()
            .find_map(|&(lang, exts)| (lang == group).then_some(exts))
            .unwrap_or(&[])
    }

    pub fn root_markers(self) -> &'static [&'static str] {
        let group = self.worker_group();
        LANG_ROOT_MARKERS
            .iter()
            .find_map(|&(lang, markers)| (lang == group).then_some(markers))
            .unwrap_or(&[])
    }
}

const TEST_DIR_PREFIXES: &[&str] = &["tests/", "test/", "spec/"];
const TEST_DIR_SEGMENTS: &[&str] = &["/tests/", "/test/", "/spec/", "/__tests__/"];
const JVM_IT_SUFFIXES: &[&str] = &["IT.java", "IT.kt", "IT.scala"];

/// Heuristic test-file classifier across all supported languages.
pub fn is_test_file(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    let orig_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    if TEST_DIR_PREFIXES.iter().any(|p| lower.starts_with(p))
        || TEST_DIR_SEGMENTS.iter().any(|s| lower.contains(s))
        || JVM_IT_SUFFIXES.iter().any(|s| orig_name.ends_with(s))
    {
        return true;
    }
    const TEST_SUFFIXES: &[&str] = &[
        "_test.go",
        ".test.ts",
        ".test.tsx",
        ".spec.ts",
        ".spec.tsx",
        ".test.js",
        ".test.jsx",
        ".spec.js",
        ".spec.jsx",
        "_test.rs",
        "_tests.rs",
        "_test.py",
        "_tests.py",
        "test.java",
        "tests.java",
        "test.kt",
        "tests.kt",
        "spec.kt",
        "test.scala",
        "tests.scala",
        "spec.scala",
        "suite.scala",
        "test.swift",
        "tests.swift",
        "spec.swift",
        "test.php",
        "tests.php",
        "_test.rb",
        "_spec.rb",
        "test.cs",
        "tests.cs",
        "_test.c",
        "_test.cc",
        "_test.cpp",
        "_test.cxx",
        "_unittest.cc",
        "_unittest.cpp",
        "_test.lua",
        "_spec.lua",
    ];
    if file_name == "tests.rs" || TEST_SUFFIXES.iter().any(|s| lower.ends_with(s)) {
        return true;
    }
    let ext = file_name.rsplit_once('.').map(|(_, e)| e);
    let snake_prefixed = file_name.starts_with("test_")
        && matches!(ext, Some("py" | "c" | "cc" | "cpp" | "cxx" | "rb" | "lua"));
    let pascal_prefixed =
        orig_name.starts_with("Test") && matches!(ext, Some("java" | "kt" | "scala"));
    snake_prefixed || pascal_prefixed
}

/// Directory names always skipped by L1 tree-sitter crawls, completeness scans, and bare-symbol lookup.
pub fn is_ignored_crawl_dir(name: &str) -> bool {
    matches!(
        name,
        "node_modules"
            | "target"
            | "vendor"
            | "dist"
            | ".git"
            | ".venv"
            | "venv"
            | "__pycache__"
            | ".mypy_cache"
            | ".pytest_cache"
            | ".ruff_cache"
            | ".tox"
            | "site-packages"
            | ".gradle"
            | ".mvn"
            | ".kotlin"
            | ".metals"
            | ".bloop"
            | ".bsp"
            | ".build"
            | ".swiftpm"
            | "DerivedData"
            | "Pods"
            | ".bundle"
            | "cmake-build-debug"
            | "cmake-build-release"
            | ".cache"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_test_files_across_languages() {
        for test_path in [
            "pkg/foo_test.go",
            "src/app.spec.tsx",
            "tests/integration.rs",
            "pkg/test_auth.py",
            "pkg/auth_test.py",
            "src/test/java/com/acme/AuthTest.java",
            "src/main/java/AuthServiceTest.java",
            "src/main/java/AuthServiceIT.java",
            "src/auth_test.cpp",
            "src/test_auth.c",
            "src/AuthServiceTest.kt",
            "src/AuthSpec.kt",
            "src/AuthServiceIT.kt",
            "src/TestAuth.kt",
            "src/AuthSuite.scala",
            "src/AuthSpec.scala",
            "Tests/AppTests/Auth.swift",
            "Sources/AuthTests.swift",
            "src/AuthTest.php",
            "spec/auth_spec.rb",
            "lib/auth_test.rb",
            "src/AuthTests.cs",
            "lua/auth_spec.lua",
            "lua/test_auth.lua",
        ] {
            assert!(is_test_file(test_path), "expected test file: {test_path}");
        }
        for prod_path in [
            "src/provider.ts",
            "pkg/auth.py",
            "src/main/java/com/acme/AuthService.java",
            "src/main/java/com/acme/Audit.java",
            "src/main/java/com/acme/Commit.java",
            "src/Audit.kt",
            "src/Commit.scala",
            "Sources/App/AuthService.swift",
            "src/AuthService.php",
            "lib/auth_service.rb",
            "src/AuthService.cs",
            "lua/auth.lua",
            "src/auth.cpp",
        ] {
            assert!(!is_test_file(prod_path), "expected prod file: {prod_path}");
        }
    }
}
