use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

pub use crate::daemon::diagnostics::{collect_file_diagnostics, list_dirty_git_files};
use crate::error::AppError;
use crate::lsp::client::LspClient;
use crate::protocol::Language;
use crate::workspace::{read_source_bounded, sha256_bytes, uri_from_path};

const BULK_CHANGE_RELOAD_THRESHOLD: usize = 50;
const RACY_MTIME_WINDOW: Duration = Duration::from_secs(2);

const MANIFEST_FILES: &[&str] = &[
    "go.mod",
    "go.work",
    "tsconfig.json",
    "jsconfig.json",
    "package.json",
    "Cargo.toml",
    "Cargo.lock",
    "pyproject.toml",
    "pyrightconfig.json",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
    "Pipfile",
    "uv.lock",
    "poetry.lock",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "settings.gradle",
    "settings.gradle.kts",
    "build.sbt",
    "build.sc",
    "Package.swift",
    "Package.resolved",
    "composer.json",
    "composer.lock",
    "phpstan.neon",
    "phpstan.neon.dist",
    "psalm.xml",
    "Gemfile",
    "Gemfile.lock",
    "Directory.Build.props",
    "global.json",
    "compile_commands.json",
    "compile_flags.txt",
    "CMakeLists.txt",
    "meson.build",
    ".clangd",
    ".luarc.json",
    ".luarc.jsonc",
];

#[derive(Debug, Clone)]
struct SyncedDoc {
    version: i32,
    size: u64,
    mtime_ns: i128,
    dev: u64,
    ino: u64,
    sha256: [u8; 32],
    synced_diag_seq: u64,
}

impl SyncedDoc {
    fn update_stat(&mut self, stat: &FileStatMeta) {
        self.size = stat.size;
        self.mtime_ns = stat.mtime_ns;
        self.dev = stat.dev;
        self.ino = stat.ino;
    }
}

struct FileStatMeta {
    size: u64,
    mtime_ns: i128,
    modified: Option<SystemTime>,
    dev: u64,
    ino: u64,
}

impl FileStatMeta {
    fn is_racy(&self, now_sys: SystemTime) -> bool {
        self.modified
            .and_then(|t| now_sys.duration_since(t).ok())
            .is_none_or(|age| age <= RACY_MTIME_WINDOW)
    }
}

struct PendingOpen {
    path: PathBuf,
    stat: FileStatMeta,
    hash: [u8; 32],
    content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    Synced { changed_paths: HashSet<PathBuf> },
    ReloadRequired { reason: String },
}

#[derive(Debug, Default)]
pub struct DiskSyncState {
    opened_docs: HashMap<PathBuf, SyncedDoc>,
    manifest_hashes: HashMap<PathBuf, [u8; 32]>,
    known_dirty_files: HashSet<PathBuf>,
    initialized_dirty_baseline: bool,
}

impl DiskSyncState {
    pub fn snapshot_manifests(&mut self, root: &Path) {
        self.manifest_hashes.clear();
        for name in MANIFEST_FILES {
            let p = root.join(name);
            if let Ok(bytes) = fs::read(&p) {
                self.manifest_hashes.insert(p, sha256_bytes(&bytes));
            }
        }
    }

    pub fn opened_count(&self) -> usize {
        self.opened_docs.len()
    }

    pub fn current_version(&self, abs_path: &Path) -> Option<i32> {
        self.opened_docs.get(abs_path).map(|d| d.version)
    }

    pub fn synced_diag_seq(&self, abs_path: &Path) -> u64 {
        self.opened_docs
            .get(abs_path)
            .map_or(0, |d| d.synced_diag_seq)
    }

    /// Synchronize target disk files (+ dirty git files when under delta threshold) with the live LSP client.
    pub async fn sync_files(
        &mut self,
        client: &LspClient,
        root: &Path,
        lang: Language,
        explicit_files: &[PathBuf],
    ) -> Result<SyncOutcome, AppError> {
        if let Some(reason) = self.check_manifest_changes(root) {
            return Ok(SyncOutcome::ReloadRequired { reason });
        }
        let explicit_set: HashSet<PathBuf> = explicit_files.iter().cloned().collect();
        let targets = match self.collect_sync_targets(root, lang, explicit_files).await {
            Ok(t) => t,
            Err(reason) => return Ok(SyncOutcome::ReloadRequired { reason }),
        };

        let mut watch_events = self.reconcile_deleted_docs(client).await;
        let mut changed_paths = HashSet::new();
        let pending_opens = self
            .reconcile_modified_docs(
                client,
                targets,
                &explicit_set,
                &mut watch_events,
                &mut changed_paths,
            )
            .await?;

        self.open_pending_docs(
            client,
            lang,
            pending_opens,
            &mut watch_events,
            &mut changed_paths,
        )
        .await?;

        if !watch_events.is_empty() {
            let _ = client
                .send_notification(
                    "workspace/didChangeWatchedFiles",
                    json!({ "changes": watch_events }),
                )
                .await;
        }
        Ok(SyncOutcome::Synced { changed_paths })
    }

    fn check_manifest_changes(&self, root: &Path) -> Option<String> {
        for name in MANIFEST_FILES {
            let p = root.join(name);
            let current_hash = fs::read(&p).ok().map(|b| sha256_bytes(&b));
            let prev_hash = self.manifest_hashes.get(&p).copied();
            if current_hash != prev_hash {
                return Some(format!("Manifest `{name}` changed on disk"));
            }
        }
        None
    }

    async fn collect_sync_targets(
        &mut self,
        root: &Path,
        lang: Language,
        explicit_files: &[PathBuf],
    ) -> Result<Vec<PathBuf>, String> {
        let mut targets: Vec<PathBuf> = explicit_files.to_vec();
        let Some(dirty) = list_dirty_git_files(root, Some(lang)).await else {
            return Ok(targets);
        };
        let dirty_set: HashSet<PathBuf> = dirty.iter().cloned().collect();
        if !self.initialized_dirty_baseline {
            self.known_dirty_files = dirty_set;
            self.initialized_dirty_baseline = true;
        } else {
            let delta = dirty_set
                .symmetric_difference(&self.known_dirty_files)
                .count();
            if delta > BULK_CHANGE_RELOAD_THRESHOLD {
                return Err(format!(
                    "{delta} newly changed files exceed bulk-change threshold ({BULK_CHANGE_RELOAD_THRESHOLD})"
                ));
            }
            self.known_dirty_files = dirty_set;
        }
        if dirty.len() <= BULK_CHANGE_RELOAD_THRESHOLD {
            for f in dirty {
                if !targets.contains(&f) {
                    targets.push(f);
                }
            }
        }
        Ok(targets)
    }

    async fn reconcile_deleted_docs(&mut self, client: &LspClient) -> Vec<Value> {
        let deleted: Vec<PathBuf> = self
            .opened_docs
            .keys()
            .filter(|p| !p.is_file())
            .cloned()
            .collect();
        let mut watch_events = Vec::new();
        for path in deleted {
            self.opened_docs.remove(&path);
            if let Ok(uri) = uri_from_path(&path) {
                let _ = client
                    .send_notification(
                        "textDocument/didClose",
                        json!({ "textDocument": { "uri": uri } }),
                    )
                    .await;
                watch_events.push(json!({ "uri": uri, "type": 3 }));
            }
        }
        watch_events
    }

    async fn reconcile_modified_docs(
        &mut self,
        client: &LspClient,
        targets: Vec<PathBuf>,
        explicit_set: &HashSet<PathBuf>,
        watch_events: &mut Vec<Value>,
        changed_paths: &mut HashSet<PathBuf>,
    ) -> Result<Vec<PendingOpen>, AppError> {
        let mut pending_opens = Vec::new();
        let now_sys = SystemTime::now();

        for path in targets {
            let Some(stat) = stat_regular_file(&path) else {
                continue;
            };
            if self.can_skip_unchanged(&path, &stat, explicit_set, now_sys) {
                continue;
            }
            let content = read_source_bounded(&path)?;
            let hash = sha256_bytes(content.as_bytes());
            if let Some(existing) = self.opened_docs.get_mut(&path) {
                if existing.sha256 == hash {
                    existing.update_stat(&stat);
                    continue;
                }
                send_doc_change(client, &path, existing, &stat, hash, &content, watch_events)
                    .await?;
                changed_paths.insert(path);
            } else {
                pending_opens.push(PendingOpen {
                    path,
                    stat,
                    hash,
                    content,
                });
            }
        }
        Ok(pending_opens)
    }

    fn can_skip_unchanged(
        &self,
        path: &Path,
        stat: &FileStatMeta,
        explicit_set: &HashSet<PathBuf>,
        now_sys: SystemTime,
    ) -> bool {
        let Some(existing) = self.opened_docs.get(path) else {
            return false;
        };
        if explicit_set.contains(path) || stat.is_racy(now_sys) {
            return false;
        }
        existing.size == stat.size
            && existing.mtime_ns == stat.mtime_ns
            && existing.dev == stat.dev
            && existing.ino == stat.ino
    }

    async fn open_pending_docs(
        &mut self,
        client: &LspClient,
        lang: Language,
        pending_opens: Vec<PendingOpen>,
        watch_events: &mut Vec<Value>,
        changed_paths: &mut HashSet<PathBuf>,
    ) -> Result<(), AppError> {
        if pending_opens.is_empty() {
            return Ok(());
        }
        if client.capabilities.supports_tsserver_reload && !self.opened_docs.is_empty() {
            let _ = client
                .request(
                    "workspace/executeCommand",
                    json!({
                        "command": "typescript.tsserverRequest",
                        "arguments": ["reloadProjects", {}, { "executionTarget": 0, "expectsResult": true, "isAsync": false, "lowPriority": false }]
                    }),
                    Duration::from_secs(3),
                )
                .await;
        }
        for open in pending_opens {
            let seq_before = client.current_diag_seq();
            let uri = uri_from_path(&open.path)?;
            let ext = open.path.extension().and_then(|s| s.to_str()).unwrap_or("");
            client
                .send_notification(
                    "textDocument/didOpen",
                    json!({
                        "textDocument": {
                            "uri": uri,
                            "languageId": lang.lsp_language_id(ext),
                            "version": 1,
                            "text": open.content,
                        }
                    }),
                )
                .await?;
            self.opened_docs.insert(
                open.path.clone(),
                SyncedDoc {
                    version: 1,
                    size: open.stat.size,
                    mtime_ns: open.stat.mtime_ns,
                    dev: open.stat.dev,
                    ino: open.stat.ino,
                    sha256: open.hash,
                    synced_diag_seq: seq_before,
                },
            );
            watch_events.push(json!({ "uri": uri, "type": 1 }));
            changed_paths.insert(open.path);
        }
        Ok(())
    }
}

fn stat_regular_file(path: &Path) -> Option<FileStatMeta> {
    if !path.is_file() {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok();
    let mtime_ns = modified
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    let (dev, ino) = file_dev_ino(&meta);
    Some(FileStatMeta {
        size: meta.len(),
        mtime_ns,
        modified,
        dev,
        ino,
    })
}

async fn send_doc_change(
    client: &LspClient,
    path: &Path,
    existing: &mut SyncedDoc,
    stat: &FileStatMeta,
    hash: [u8; 32],
    content: &str,
    watch_events: &mut Vec<Value>,
) -> Result<(), AppError> {
    let seq_before = client.current_diag_seq();
    existing.version += 1;
    existing.update_stat(stat);
    existing.sha256 = hash;
    existing.synced_diag_seq = seq_before;
    let uri = uri_from_path(path)?;
    client
        .send_notification(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": existing.version },
                "contentChanges": [{ "text": content }],
            }),
        )
        .await?;
    client
        .send_notification(
            "textDocument/didSave",
            json!({ "textDocument": { "uri": uri }, "text": content }),
        )
        .await?;
    watch_events.push(json!({ "uri": uri, "type": 2 }));
    Ok(())
}

fn file_dev_ino(meta: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        (0, 0)
    }
}
