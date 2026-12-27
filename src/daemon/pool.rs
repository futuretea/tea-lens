use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use crate::daemon::sync::{DiskSyncState, SyncOutcome};
use crate::error::AppError;
use crate::lsp::backends::{
    DEFAULT_IDLE_TTL_SECS, DEFAULT_MAX_WORKERS, LensConfig, load_config, resolve_backend,
};
use crate::lsp::client::LspClient;
use crate::protocol::{Language, WorkerSummary};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkerKey {
    pub root: PathBuf,
    pub language: Language,
}

pub struct ManagedWorker {
    pub key: WorkerKey,
    pub backend_name: String,
    pub client: Arc<LspClient>,
    pub sync: DiskSyncState,
    pub last_used: Instant,
}

pub struct WorkerPool {
    state_dir: PathBuf,
    workers: Mutex<HashMap<WorkerKey, Arc<Mutex<ManagedWorker>>>>,
    /// Per-key single-flight locks so concurrent cold-starts for the same `(root, language)`
    /// serialize cleanly instead of spawning duplicate servers and killing an active worker.
    start_locks: Mutex<HashMap<WorkerKey, Arc<Mutex<()>>>>,
}

impl WorkerPool {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            workers: Mutex::new(HashMap::new()),
            start_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> LensConfig {
        load_config(&self.state_dir)
    }

    pub fn idle_ttl(&self) -> Duration {
        Duration::from_secs(self.config().idle_ttl_secs.unwrap_or(DEFAULT_IDLE_TTL_SECS))
    }

    pub fn max_workers(&self) -> usize {
        self.config()
            .max_workers
            .unwrap_or(DEFAULT_MAX_WORKERS)
            .max(1)
    }

    async fn lookup_live(&self, key: &WorkerKey) -> Option<Arc<Mutex<ManagedWorker>>> {
        // Clone Arc and immediately drop global map lock before awaiting worker mutex.
        let existing = { self.workers.lock().await.get(key).cloned() }?;
        let alive = {
            let mut guard = existing.lock().await;
            if guard.client.is_alive() {
                guard.last_used = Instant::now();
                true
            } else {
                false
            }
        };
        if alive {
            return Some(existing);
        }
        // Remove dead entry only if it is still the same worker instance.
        let mut map = self.workers.lock().await;
        if map.get(key).is_some_and(|w| Arc::ptr_eq(w, &existing)) {
            map.remove(key);
        }
        None
    }

    /// Return an existing live worker or lazily spawn one for `(root, language)`.
    /// Returns `Ok(None)` when no L3 backend binary is installed (allowing clean L1/textual fallback).
    pub async fn get_or_start(
        &self,
        root: &Path,
        language: Language,
    ) -> Result<Option<Arc<Mutex<ManagedWorker>>>, AppError> {
        let group = language.worker_group();
        let key = WorkerKey {
            root: root.to_path_buf(),
            language: group,
        };

        if let Some(live) = self.lookup_live(&key).await {
            return Ok(Some(live));
        }

        // Single-flight startup lock for this specific `(root, language)`.
        let key_lock = {
            let mut locks = self.start_locks.lock().await;
            Arc::clone(
                locks
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let _start_guard = key_lock.lock().await;

        // Re-check after acquiring per-key startup lock in case a sibling caller just started it.
        if let Some(live) = self.lookup_live(&key).await {
            return Ok(Some(live));
        }

        let cfg = self.config();
        let Some(backend) = resolve_backend(root, group, &cfg) else {
            return Ok(None);
        };

        self.evict_if_full().await;

        let client =
            LspClient::spawn_and_initialize(&backend, root, Duration::from_secs(20)).await?;
        let mut sync = DiskSyncState::default();
        sync.snapshot_manifests(root);

        let worker = Arc::new(Mutex::new(ManagedWorker {
            key: key.clone(),
            backend_name: backend.name,
            client,
            sync,
            last_used: Instant::now(),
        }));

        self.workers.lock().await.insert(key, Arc::clone(&worker));
        Ok(Some(worker))
    }

    /// Synchronize disk files with the worker; if a manifest/bulk change triggers reload,
    /// transparently restart the worker once and sync the fresh worker.
    /// Returns `(worker, changed_paths)`.
    pub async fn sync_worker(
        &self,
        root: &Path,
        language: Language,
        files: &[PathBuf],
    ) -> Result<Option<(Arc<Mutex<ManagedWorker>>, HashSet<PathBuf>)>, AppError> {
        let Some(worker) = self.get_or_start(root, language).await? else {
            return Ok(None);
        };

        let outcome = {
            let mut guard = worker.lock().await;
            guard.last_used = Instant::now();
            let client = Arc::clone(&guard.client);
            guard
                .sync
                .sync_files(&client, root, language, files)
                .await?
        };

        match outcome {
            SyncOutcome::Synced { changed_paths } => Ok(Some((worker, changed_paths))),
            SyncOutcome::ReloadRequired { .. } => {
                self.reload(Some(root), Some(language)).await?;
                let Some(fresh) = self.get_or_start(root, language).await? else {
                    return Ok(None);
                };
                let changed = {
                    let mut guard = fresh.lock().await;
                    guard.last_used = Instant::now();
                    let client = Arc::clone(&guard.client);
                    match guard
                        .sync
                        .sync_files(&client, root, language, files)
                        .await?
                    {
                        SyncOutcome::Synced { changed_paths } => changed_paths,
                        SyncOutcome::ReloadRequired { .. } => HashSet::new(),
                    }
                };
                Ok(Some((fresh, changed)))
            }
        }
    }

    /// Reload matching workers. Supports monorepo workspace roots via `k.root.starts_with(w)`.
    pub async fn reload(
        &self,
        workspace: Option<&Path>,
        language: Option<Language>,
    ) -> Result<usize, AppError> {
        let target_group = language.map(Language::worker_group);
        let removed: Vec<Arc<Mutex<ManagedWorker>>> = {
            let mut map = self.workers.lock().await;
            let keys: Vec<WorkerKey> = map
                .keys()
                .filter(|k| {
                    workspace.is_none_or(|w| k.root.starts_with(w))
                        && target_group.is_none_or(|g| k.language == g)
                })
                .cloned()
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        let count = removed.len();
        for w in removed {
            w.lock().await.client.shutdown_graceful().await;
        }
        Ok(count)
    }

    pub async fn stop_all(&self) {
        let all: Vec<Arc<Mutex<ManagedWorker>>> = {
            let mut map = self.workers.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for w in all {
            w.lock().await.client.shutdown_graceful().await;
        }
    }

    pub async fn reap_idle(&self) -> usize {
        let ttl = self.idle_ttl();
        let now = Instant::now();
        let mut stale = Vec::new();
        {
            let mut map = self.workers.lock().await;
            let mut remove_keys = Vec::new();
            for (k, w) in map.iter() {
                if let Ok(guard) = w.try_lock() {
                    let in_flight = Arc::strong_count(&guard.client) > 1;
                    if !guard.client.is_alive()
                        || (!in_flight && now.duration_since(guard.last_used) >= ttl)
                    {
                        remove_keys.push(k.clone());
                    }
                }
            }
            for k in remove_keys {
                if let Some(w) = map.remove(&k) {
                    stale.push(w);
                }
            }
        }
        let n = stale.len();
        for w in stale {
            w.lock().await.client.shutdown_graceful().await;
        }
        n
    }

    pub async fn list_summaries(&self) -> Vec<WorkerSummary> {
        let snapshot: Vec<Arc<Mutex<ManagedWorker>>> =
            { self.workers.lock().await.values().cloned().collect() };
        let mut out = Vec::with_capacity(snapshot.len());
        let now = Instant::now();
        for w in snapshot {
            let guard = w.lock().await;
            let state = if !guard.client.is_alive() {
                "exited"
            } else if guard.client.is_indexing().await {
                "warming"
            } else {
                "ready"
            };
            out.push(WorkerSummary {
                workspace: guard.key.root.display().to_string(),
                language: guard.key.language.as_str().into(),
                backend: guard.backend_name.clone(),
                state: state.into(),
                opened_docs: guard.sync.opened_count(),
                idle_secs: now.duration_since(guard.last_used).as_secs(),
                pid: guard.client.pid(),
            });
        }
        out.sort_by(|a, b| {
            a.workspace
                .cmp(&b.workspace)
                .then_with(|| a.language.cmp(&b.language))
        });
        out
    }

    async fn evict_if_full(&self) {
        let limit = self.max_workers();
        let evicted = {
            let mut map = self.workers.lock().await;
            if map.len() < limit {
                return;
            }
            let mut oldest: Option<(WorkerKey, Instant)> = None;
            for (k, w) in map.iter() {
                if let Ok(guard) = w.try_lock() {
                    // Never evict a worker that currently has in-flight LSP requests holding its client Arc.
                    if Arc::strong_count(&guard.client) > 1 {
                        continue;
                    }
                    let t = guard.last_used;
                    if oldest.as_ref().is_none_or(|(_, ot)| t < *ot) {
                        oldest = Some((k.clone(), t));
                    }
                }
            }
            oldest.and_then(|(k, _)| map.remove(&k))
        };
        if let Some(w) = evicted {
            w.lock().await.client.shutdown_graceful().await;
        }
    }
}
