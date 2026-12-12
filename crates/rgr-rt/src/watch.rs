//! OS-native filesystem watcher (`inotify` on Linux, `FSEvents` on macOS,
//! `ReadDirectoryChangesW` on Windows) multiplexed through a single process-wide
//! `FsWatchHub` hosted on [`shared_tokio`](crate::shared_tokio).
//!
//! - **0 extra OS threads** when no watchers are active (lazily initialized on
//!   first watch and torn down automatically when the last [`FsWatcher`] drops).
//! - **At most 1 OS watcher thread** across the entire process regardless of how
//!   many `rgr-web` or mruby `Rgr::Loop.watch` subscriptions are active.
//! - All routing, path filtering, ancestor fallback, atomic-save handling,
//!   debouncing, and cancellation run as lightweight Tokio tasks (with blocking
//!   filesystem syscalls offloaded to Tokio's blocking pool).

use std::collections::{BTreeSet, HashMap};
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use notify::event::ModifyKind;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::loop_state::shared_tokio;

/// Default debounce window used to coalesce bursty OS filesystem events.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(120);

/// Maximum time a continuous stream of writes can delay flushing a debounced batch.
const MAX_DEBOUNCE_WAIT: Duration = Duration::from_millis(1_000);

/// Normalized filesystem change kind emitted by [`FsWatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FsEventKind {
    /// A file or directory was created.
    Create,
    /// File contents or metadata changed.
    Modify,
    /// A file or directory was removed.
    Remove,
    /// A file or directory was renamed/moved.
    Rename,
    /// Any other OS filesystem notification.
    Other,
}

impl FsEventKind {
    /// Stable lowercase string representation used across FFI boundaries (e.g. mruby).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Modify => "modify",
            Self::Remove => "remove",
            Self::Rename => "rename",
            Self::Other => "other",
        }
    }

    const fn priority(self) -> u8 {
        match self {
            Self::Remove => 4,
            Self::Rename => 3,
            Self::Create => 2,
            Self::Modify => 1,
            Self::Other => 0,
        }
    }
}

/// Errors returned when initializing or running an OS-native [`FsWatcher`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WatchError {
    /// Caller supplied an empty path.
    #[error("watch path cannot be empty")]
    EmptyPath,
    /// Resolving the process current working directory failed.
    #[error("failed to resolve current directory: {0}")]
    CurrentDir(#[source] std::io::Error),
    /// Neither the target path nor any of its parent directories exist.
    #[error("no existing ancestor directory found for '{}'", path.display())]
    NoExistingAncestor {
        /// Target path that could not be anchored to an existing ancestor.
        path: PathBuf,
    },
    /// Initializing the underlying OS watcher failed.
    #[error("failed to create OS file watcher: {0}")]
    Init(#[source] notify::Error),
    /// Attaching an OS watch descriptor to a specific path failed.
    #[error("failed to watch '{}': {source}", path.display())]
    Watch {
        /// Directory path passed to the OS watcher.
        path: PathBuf,
        /// Underlying `notify` error.
        #[source]
        source: notify::Error,
    },
    /// Asynchronous OS watcher error reported while watching (e.g. queue overflow).
    #[error("OS file watcher runtime error: {0}")]
    Runtime(String),
    /// Internal hub lock was poisoned by an earlier panic.
    #[error("file watch hub lock poisoned")]
    LockPoisoned,
}

/// Configuration for an OS-native [`FsWatcher`].
#[derive(Debug, Clone)]
pub struct FsWatchConfig {
    path: PathBuf,
    recursive: bool,
    debounce: Duration,
}

impl FsWatchConfig {
    /// Create a watch configuration for `path` with [`DEFAULT_DEBOUNCE`].
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            recursive: false,
            debounce: DEFAULT_DEBOUNCE,
        }
    }

    /// Enable or disable recursive directory watching.
    #[must_use]
    pub const fn recursive(mut self, recursive: bool) -> Self {
        self.recursive = recursive;
        self
    }

    /// Set the debounce window (`Duration::ZERO` disables debouncing).
    #[must_use]
    pub const fn debounce(mut self, debounce: Duration) -> Self {
        self.debounce = debounce;
        self
    }

    /// Target file or directory path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether recursive directory watching is enabled.
    #[must_use]
    pub const fn is_recursive(&self) -> bool {
        self.recursive
    }

    /// Configured debounce duration.
    #[must_use]
    pub const fn debounce_duration(&self) -> Duration {
        self.debounce
    }
}

/// Coalesced filesystem change notification delivered by [`FsWatcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FsWatchEvent {
    /// Normalized change kind for this debounced batch.
    pub kind: FsEventKind,
    /// Deduplicated, sorted paths affected in this batch.
    pub paths: Vec<PathBuf>,
}

/// Handle to an OS-native filesystem watch subscription backed by the shared
/// Tokio-managed `FsWatchHub`.
///
/// Dropping the handle (or calling [`Self::stop`]) cancels its debouncer task
/// and releases its subscription; once the last active subscription drops, the
/// underlying OS watcher is torn down automatically off the async worker thread.
#[derive(Debug)]
pub struct FsWatcher {
    hub: Arc<FsWatchHub>,
    sub_id: u64,
    stopped: AtomicBool,
    rx: mpsc::UnboundedReceiver<Result<FsWatchEvent, WatchError>>,
    shutdown_tx: watch::Sender<bool>,
}

impl Drop for FsWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

impl FsWatcher {
    /// Receive the next debounced [`FsWatchEvent`] or runtime [`WatchError`],
    /// or `None` once closed.
    pub async fn recv(&mut self) -> Option<Result<FsWatchEvent, WatchError>> {
        self.rx.recv().await
    }

    /// Stop watching immediately and release subscription resources.
    pub fn stop(&self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            let _ = self.shutdown_tx.send(true);
            self.hub.unsubscribe(self.sub_id);
        }
    }
}

/// Start an OS-native filesystem watch subscription on the shared Tokio-managed
/// `FsWatchHub`.
///
/// When `config.path()` is a single file or does not exist yet, this watches the
/// nearest existing parent directory non-recursively and automatically attaches
/// directly to the target (or its parent) as soon as it is created on disk.
///
/// # Errors
/// Returns [`WatchError`] if the path cannot be resolved or the OS watcher
/// fails to initialize.
pub fn start_fs_watcher(config: &FsWatchConfig) -> Result<FsWatcher, WatchError> {
    start_fs_watcher_on(Arc::clone(global_watch_hub()), config)
}

fn start_fs_watcher_on(
    hub: Arc<FsWatchHub>,
    config: &FsWatchConfig,
) -> Result<FsWatcher, WatchError> {
    let target = normalize_target_path(config.path())?;
    let (raw_sub_tx, raw_sub_rx) = mpsc::unbounded_channel();
    let sub_id = hub.subscribe(target, config.is_recursive(), raw_sub_tx)?;

    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let debouncer_hub = Arc::clone(&hub);
    shared_tokio().spawn(run_debouncer(
        debouncer_hub,
        sub_id,
        raw_sub_rx,
        out_tx,
        shutdown_rx,
        config.debounce_duration(),
    ));

    Ok(FsWatcher {
        hub,
        sub_id,
        stopped: AtomicBool::new(false),
        rx: out_rx,
        shutdown_tx,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveWatch {
    watched_path: PathBuf,
    mode: RecursiveMode,
}

#[derive(Debug, Default, Clone, Copy)]
struct PathWatchCounts {
    recursive: usize,
    non_recursive: usize,
}

impl PathWatchCounts {
    const fn effective_mode(self) -> Option<RecursiveMode> {
        if self.recursive > 0 {
            Some(RecursiveMode::Recursive)
        } else if self.non_recursive > 0 {
            Some(RecursiveMode::NonRecursive)
        } else {
            None
        }
    }

    const fn add(&mut self, mode: RecursiveMode) {
        match mode {
            RecursiveMode::Recursive => self.recursive += 1,
            RecursiveMode::NonRecursive => self.non_recursive += 1,
        }
    }

    const fn remove(&mut self, mode: RecursiveMode) {
        match mode {
            RecursiveMode::Recursive => self.recursive = self.recursive.saturating_sub(1),
            RecursiveMode::NonRecursive => {
                self.non_recursive = self.non_recursive.saturating_sub(1);
            }
        }
    }
}

enum SubMessage {
    Event(FsWatchEvent),
    Error(String),
}

struct SubEntry {
    target: PathBuf,
    recursive: bool,
    active_watch: ActiveWatch,
    event_tx: mpsc::UnboundedSender<SubMessage>,
}

struct HubState {
    next_id: u64,
    watcher: Option<RecommendedWatcher>,
    watched_paths: HashMap<PathBuf, PathWatchCounts>,
    subs: HashMap<u64, SubEntry>,
}

impl HubState {
    fn new() -> Self {
        Self {
            next_id: 1,
            watcher: None,
            watched_paths: HashMap::new(),
            subs: HashMap::new(),
        }
    }

    fn acquire_path(&mut self, watch: &ActiveWatch) -> Result<(), WatchError> {
        let Some(watcher) = self.watcher.as_mut() else {
            return Err(WatchError::Runtime(
                "OS file watcher is not initialized".to_owned(),
            ));
        };
        let entry = self
            .watched_paths
            .entry(watch.watched_path.clone())
            .or_default();
        let prev_mode = entry.effective_mode();
        entry.add(watch.mode);
        let next_mode = entry.effective_mode();

        if next_mode != prev_mode
            && let Some(mode) = next_mode
        {
            if prev_mode.is_some() {
                let _ = watcher.unwatch(&watch.watched_path);
            }
            if let Err(source) = watcher.watch(&watch.watched_path, mode) {
                entry.remove(watch.mode);
                if let Some(old_mode) = prev_mode {
                    // Restore the prior OS watch so existing subscribers stay intact.
                    let _ = watcher.watch(&watch.watched_path, old_mode);
                } else {
                    self.watched_paths.remove(&watch.watched_path);
                }
                return Err(WatchError::Watch {
                    path: watch.watched_path.clone(),
                    source,
                });
            }
        }
        Ok(())
    }

    fn release_path(&mut self, watch: &ActiveWatch) {
        let Some(entry) = self.watched_paths.get_mut(&watch.watched_path) else {
            return;
        };
        let prev_mode = entry.effective_mode();
        entry.remove(watch.mode);
        let next_mode = entry.effective_mode();
        if next_mode.is_none() {
            self.watched_paths.remove(&watch.watched_path);
        }

        if next_mode == prev_mode {
            return;
        }
        let Some(watcher) = self.watcher.as_mut() else {
            return;
        };

        let _ = watcher.unwatch(&watch.watched_path);
        if let Some(mode) = next_mode {
            let _ = watcher.watch(&watch.watched_path, mode);
        }

        // If another active recursive watch covers this path (or this path covered a
        // nested watch), re-assert affected watches so no OS descriptors are dropped.
        let affected: Vec<(PathBuf, RecursiveMode)> = self
            .watched_paths
            .iter()
            .filter_map(|(path, counts)| {
                let mode = counts.effective_mode()?;
                let covers_released =
                    mode == RecursiveMode::Recursive && watch.watched_path.starts_with(path);
                let nested_under_released = path.starts_with(&watch.watched_path);
                (covers_released || nested_under_released).then(|| (path.clone(), mode))
            })
            .collect();
        for (path, mode) in affected {
            let _ = watcher.watch(&path, mode);
        }
    }
}

struct FsWatchHub {
    state: Mutex<HubState>,
}

impl std::fmt::Debug for FsWatchHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsWatchHub").finish_non_exhaustive()
    }
}

static WATCH_HUB: OnceLock<Arc<FsWatchHub>> = OnceLock::new();

fn global_watch_hub() -> &'static Arc<FsWatchHub> {
    WATCH_HUB.get_or_init(|| Arc::new(FsWatchHub::new()))
}

fn drop_watcher_nonblocking(watcher: Option<RecommendedWatcher>) {
    if let Some(w) = watcher {
        shared_tokio().spawn_blocking(move || drop(w));
    }
}

impl FsWatchHub {
    fn new() -> Self {
        Self {
            state: Mutex::new(HubState::new()),
        }
    }

    fn subscribe(
        self: &Arc<Self>,
        target: PathBuf,
        recursive: bool,
        event_tx: mpsc::UnboundedSender<SubMessage>,
    ) -> Result<u64, WatchError> {
        let desired = compute_desired_watch(&target, recursive)?;

        let mut guard = self.state.lock().map_err(|_| WatchError::LockPoisoned)?;

        let mut spawn_rx: Option<mpsc::UnboundedReceiver<Result<Event, notify::Error>>> = None;
        let created_watcher = if guard.watcher.is_none() {
            let (raw_tx, raw_rx) = mpsc::unbounded_channel();
            let watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
                let _ = raw_tx.send(res);
            })
            .map_err(WatchError::Init)?;
            guard.watcher = Some(watcher);
            spawn_rx = Some(raw_rx);
            true
        } else {
            false
        };

        if let Err(err) = guard.acquire_path(&desired) {
            let dropped_watcher = if created_watcher && guard.subs.is_empty() {
                guard.watcher.take()
            } else {
                None
            };
            drop(guard);
            drop_watcher_nonblocking(dropped_watcher);
            return Err(err);
        }

        let sub_id = guard.next_id;
        guard.next_id += 1;
        guard.subs.insert(
            sub_id,
            SubEntry {
                target,
                recursive,
                active_watch: desired,
                event_tx,
            },
        );
        drop(guard);

        if let Some(raw_rx) = spawn_rx {
            let hub = Arc::clone(self);
            shared_tokio().spawn(async move {
                hub.dispatch_raw_loop(raw_rx).await;
            });
        }

        Ok(sub_id)
    }

    fn unsubscribe(&self, sub_id: u64) {
        let dropped_watcher = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let Some(sub) = guard.subs.remove(&sub_id) else {
                return;
            };
            guard.release_path(&sub.active_watch);
            if guard.subs.is_empty() {
                guard.watched_paths.clear();
                guard.watcher.take()
            } else {
                None
            }
        };
        drop_watcher_nonblocking(dropped_watcher);
    }

    async fn dispatch_raw_loop(
        self: Arc<Self>,
        mut raw_rx: mpsc::UnboundedReceiver<Result<Event, notify::Error>>,
    ) {
        while let Some(res) = raw_rx.recv().await {
            match res {
                Ok(ev) => {
                    let Some(kind) = classify_event_kind(ev.kind) else {
                        continue;
                    };
                    let hub = Arc::clone(&self);
                    let paths = ev.paths;
                    // Offload blocking `is_dir` / recursive `watch` reconciliation to the blocking pool.
                    let _ = tokio::task::spawn_blocking(move || {
                        hub.route_event(kind, &paths);
                    })
                    .await;
                }
                Err(err) => {
                    self.route_error(&err);
                }
            }
        }
    }

    fn route_error(&self, err: &notify::Error) {
        let msg = err.to_string();
        let dropped_watcher = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let mut dead_ids = Vec::new();
            for (&sub_id, sub) in &guard.subs {
                let matches = err.paths.is_empty()
                    || err
                        .paths
                        .iter()
                        .any(|p| p == &sub.target || p.starts_with(&sub.target));
                if matches && sub.event_tx.send(SubMessage::Error(msg.clone())).is_err() {
                    dead_ids.push(sub_id);
                }
            }
            for dead_id in dead_ids {
                if let Some(sub) = guard.subs.remove(&dead_id) {
                    guard.release_path(&sub.active_watch);
                }
            }
            if guard.subs.is_empty() {
                guard.watched_paths.clear();
                guard.watcher.take()
            } else {
                None
            }
        };
        drop_watcher_nonblocking(dropped_watcher);
    }

    fn route_event(&self, kind: FsEventKind, paths: &[PathBuf]) {
        let dropped_watcher = {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let sub_ids: Vec<u64> = guard.subs.keys().copied().collect();
            let mut dead_ids = Vec::new();

            for sub_id in sub_ids {
                let Some((target, recursive, current_watch)) = guard
                    .subs
                    .get(&sub_id)
                    .map(|s| (s.target.clone(), s.recursive, s.active_watch.clone()))
                else {
                    continue;
                };

                let mut newly_attached_target = false;
                if let Ok(desired) = compute_desired_watch(&target, recursive)
                    && desired != current_watch
                    && guard.acquire_path(&desired).is_ok()
                {
                    guard.release_path(&current_watch);
                    if desired.watched_path != current_watch.watched_path && target.exists() {
                        newly_attached_target = true;
                    }
                    if let Some(sub) = guard.subs.get_mut(&sub_id) {
                        sub.active_watch = desired;
                    }
                }

                let mut matched = filter_matching_paths(paths, &target, recursive);
                if newly_attached_target && matched.is_empty() {
                    matched.push(target);
                }
                if matched.is_empty() {
                    continue;
                }

                if let Some(sub) = guard.subs.get(&sub_id)
                    && sub
                        .event_tx
                        .send(SubMessage::Event(FsWatchEvent {
                            kind,
                            paths: matched,
                        }))
                        .is_err()
                {
                    dead_ids.push(sub_id);
                }
            }

            for dead_id in dead_ids {
                if let Some(sub) = guard.subs.remove(&dead_id) {
                    guard.release_path(&sub.active_watch);
                }
            }

            if guard.subs.is_empty() {
                guard.watched_paths.clear();
                guard.watcher.take()
            } else {
                None
            }
        };
        drop_watcher_nonblocking(dropped_watcher);
    }

    #[cfg(test)]
    fn has_os_watcher(&self) -> bool {
        self.state.lock().is_ok_and(|guard| guard.watcher.is_some())
    }

    #[cfg(test)]
    fn subscription_count(&self) -> usize {
        self.state.lock().map_or(0, |guard| guard.subs.len())
    }
}

async fn run_debouncer(
    hub: Arc<FsWatchHub>,
    sub_id: u64,
    mut raw_rx: mpsc::UnboundedReceiver<SubMessage>,
    out_tx: mpsc::UnboundedSender<Result<FsWatchEvent, WatchError>>,
    mut shutdown_rx: watch::Receiver<bool>,
    debounce: Duration,
) {
    let mut pending_paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut pending_kind: Option<FsEventKind> = None;
    let mut flush_at: Option<Instant> = None;
    let mut first_event_at: Option<Instant> = None;

    loop {
        let sleep_fut = async {
            match flush_at {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            () = sleep_fut, if flush_at.is_some() => {
                if !flush_pending(&out_tx, &mut pending_paths, &mut pending_kind) {
                    break;
                }
                flush_at = None;
                first_event_at = None;
            }
            maybe_msg = raw_rx.recv() => {
                let Some(msg) = maybe_msg else {
                    break;
                };
                match msg {
                    SubMessage::Error(err_msg) => {
                        if out_tx.send(Err(WatchError::Runtime(err_msg))).is_err() {
                            break;
                        }
                    }
                    SubMessage::Event(ev) => {
                        for p in ev.paths {
                            pending_paths.insert(p);
                        }
                        pending_kind = Some(merge_kind(pending_kind, ev.kind));

                        if debounce.is_zero() {
                            if !flush_pending(&out_tx, &mut pending_paths, &mut pending_kind) {
                                break;
                            }
                        } else {
                            let now = Instant::now();
                            let start = *first_event_at.get_or_insert(now);
                            let max_deadline = start + MAX_DEBOUNCE_WAIT;
                            flush_at = Some((now + debounce).min(max_deadline));
                        }
                    }
                }
            }
        }
    }

    hub.unsubscribe(sub_id);
}

fn compute_desired_watch(target: &Path, recursive: bool) -> Result<ActiveWatch, WatchError> {
    if target.is_dir() {
        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        return Ok(ActiveWatch {
            watched_path: target.to_path_buf(),
            mode,
        });
    }

    // For a single file or a not-yet-created path, watch the nearest existing directory
    // non-recursively so atomic renames and future directory creation both work cleanly.
    let mut cursor = target.parent();
    while let Some(dir) = cursor {
        if dir.is_dir() {
            return Ok(ActiveWatch {
                watched_path: dir.to_path_buf(),
                mode: RecursiveMode::NonRecursive,
            });
        }
        cursor = dir.parent();
    }

    Err(WatchError::NoExistingAncestor {
        path: target.to_path_buf(),
    })
}

fn normalize_target_path(raw: &Path) -> Result<PathBuf, WatchError> {
    if raw.as_os_str().is_empty() {
        return Err(WatchError::EmptyPath);
    }
    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        env::current_dir()
            .map_err(WatchError::CurrentDir)?
            .join(raw)
    };
    let lexical = lexical_normalize(&abs);

    // Canonicalize the deepest existing prefix so OS event paths (which may resolve
    // symlinks like /var -> /private/var) always share the same prefix.
    if let Ok(canon) = fs::canonicalize(&lexical) {
        return Ok(canon);
    }

    let mut suffix_parts = Vec::new();
    let mut cursor = lexical.as_path();
    while !cursor.exists() {
        if let Some(name) = cursor.file_name() {
            suffix_parts.push(name.to_os_string());
        }
        let Some(parent) = cursor.parent() else {
            break;
        };
        cursor = parent;
    }

    let mut resolved = fs::canonicalize(cursor).unwrap_or_else(|_| cursor.to_path_buf());
    for part in suffix_parts.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

const fn classify_event_kind(kind: EventKind) -> Option<FsEventKind> {
    match kind {
        EventKind::Access(_) => None,
        EventKind::Create(_) => Some(FsEventKind::Create),
        EventKind::Modify(ModifyKind::Name(_)) => Some(FsEventKind::Rename),
        EventKind::Modify(_) => Some(FsEventKind::Modify),
        EventKind::Remove(_) => Some(FsEventKind::Remove),
        EventKind::Any | EventKind::Other => Some(FsEventKind::Other),
    }
}

const fn merge_kind(prev: Option<FsEventKind>, next: FsEventKind) -> FsEventKind {
    match prev {
        Some(p) if p.priority() >= next.priority() => p,
        _ => next,
    }
}

fn filter_matching_paths(paths: &[PathBuf], target: &Path, recursive: bool) -> Vec<PathBuf> {
    let mut matched = Vec::new();
    for path in paths {
        let is_match = if path == target {
            true
        } else if path.starts_with(target) {
            recursive || path.parent() == Some(target)
        } else {
            false
        };
        if is_match {
            matched.push(path.clone());
        }
    }
    matched
}

fn flush_pending(
    out_tx: &mpsc::UnboundedSender<Result<FsWatchEvent, WatchError>>,
    pending_paths: &mut BTreeSet<PathBuf>,
    pending_kind: &mut Option<FsEventKind>,
) -> bool {
    if pending_paths.is_empty() {
        *pending_kind = None;
        return true;
    }
    let paths: Vec<PathBuf> = std::mem::take(pending_paths).into_iter().collect();
    let kind = pending_kind.take().unwrap_or(FsEventKind::Modify);
    out_tx.send(Ok(FsWatchEvent { kind, paths })).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn shared_hub_multiplexes_subscriptions_and_tears_down_deterministically() {
        let base = unique_temp_dir("rgr_rt_hub_test");
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        fs::create_dir_all(&dir_a).expect("create dir a");
        fs::create_dir_all(&dir_b).expect("create dir b");

        let hub = Arc::new(FsWatchHub::new());
        assert!(!hub.has_os_watcher());
        assert_eq!(hub.subscription_count(), 0);

        let mut wa = start_fs_watcher_on(
            Arc::clone(&hub),
            &FsWatchConfig::new(&dir_a)
                .recursive(false)
                .debounce(Duration::from_millis(30)),
        )
        .expect("start watcher A");
        let mut wb = start_fs_watcher_on(
            Arc::clone(&hub),
            &FsWatchConfig::new(&dir_b)
                .recursive(false)
                .debounce(Duration::from_millis(30)),
        )
        .expect("start watcher B");

        assert!(hub.has_os_watcher());
        assert_eq!(hub.subscription_count(), 2);

        fs::write(dir_a.join("only_a.txt"), "hello a").expect("write a");
        fs::write(dir_b.join("only_b.txt"), "hello b").expect("write b");

        shared_tokio().block_on(async {
            let ev_a = tokio::time::timeout(Duration::from_secs(2), wa.recv())
                .await
                .expect("timeout A")
                .expect("stream A")
                .expect("event A");
            let ev_b = tokio::time::timeout(Duration::from_secs(2), wb.recv())
                .await
                .expect("timeout B")
                .expect("stream B")
                .expect("event B");

            let canon_first = fs::canonicalize(&dir_a).unwrap_or_else(|_| dir_a.clone());
            let canon_second = fs::canonicalize(&dir_b).unwrap_or_else(|_| dir_b.clone());
            assert!(
                ev_a.paths.iter().any(|p| p.ends_with("only_a.txt"))
                    && ev_a
                        .paths
                        .iter()
                        .all(|p| p.starts_with(&canon_first) || p.starts_with(&dir_a)),
                "watcher A should only see dir A: {ev_a:?}"
            );
            assert!(
                ev_b.paths.iter().any(|p| p.ends_with("only_b.txt"))
                    && ev_b
                        .paths
                        .iter()
                        .all(|p| p.starts_with(&canon_second) || p.starts_with(&dir_b)),
                "watcher B should only see dir B: {ev_b:?}"
            );
        });

        wa.stop();
        assert!(hub.has_os_watcher());
        assert_eq!(hub.subscription_count(), 1);
        wb.stop();
        assert_eq!(hub.subscription_count(), 0);
        assert!(
            !hub.has_os_watcher(),
            "OS watcher must tear down deterministically when last subscription stops"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn single_file_target_detects_creation_when_ancestors_do_not_exist_yet() {
        let base = unique_temp_dir("rgr_rt_single_file_test");
        let target_file = base.join("nested").join("deep").join("config.toml");

        let hub = Arc::new(FsWatchHub::new());
        let mut watcher = start_fs_watcher_on(
            Arc::clone(&hub),
            &FsWatchConfig::new(&target_file).debounce(Duration::from_millis(30)),
        )
        .expect("start single-file watcher");

        fs::create_dir_all(target_file.parent().expect("parent")).expect("mkdir -p");
        fs::write(&target_file, "key = 1\n").expect("write target file");

        shared_tokio().block_on(async {
            let ev = tokio::time::timeout(Duration::from_secs(2), watcher.recv())
                .await
                .expect("timeout waiting for nested file creation")
                .expect("stream open")
                .expect("watch event");
            assert!(
                ev.paths.iter().any(|p| p.ends_with("config.toml")),
                "expected config.toml event, got: {ev:?}"
            );
        });

        watcher.stop();
        assert!(!hub.has_os_watcher());
        let _ = fs::remove_dir_all(&base);
    }
}
