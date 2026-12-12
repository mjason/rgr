//! Shared Tokio runtime + per-VM [`EventLoop`] with race-free task cancellation.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use tokio::runtime::{Builder, Runtime};
use tokio::sync::{mpsc, watch};

use crate::event::{HostEvent, TaskId};
use crate::watch::{FsWatchConfig, WatchError, start_fs_watcher};

static TOKIO_RT: OnceLock<Runtime> = OnceLock::new();

/// Access the process-wide shared multi-threaded Tokio runtime.
///
/// # Panics
/// Panics if the operating system fails to initialize the Tokio thread pool.
#[must_use]
pub fn shared_tokio() -> &'static Runtime {
    TOKIO_RT.get_or_init(|| {
        Builder::new_multi_thread()
            .enable_all()
            .thread_name("rgr-io")
            .build()
            .expect("failed to start shared Tokio runtime")
    })
}

/// Async cancellation token passed to every spawned host task.
#[derive(Clone, Debug)]
pub struct CancelSignal {
    rx: watch::Receiver<bool>,
}

impl CancelSignal {
    /// Returns `true` if cancellation has already been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    /// Resolves once cancellation is triggered (or the sender is dropped).
    pub async fn cancelled(&mut self) {
        if *self.rx.borrow() {
            return;
        }
        while self.rx.changed().await.is_ok() {
            if *self.rx.borrow() {
                return;
            }
        }
    }
}

/// Per-task handle used by spawned Tokio futures to push events safely.
///
/// Holds a [`Weak`] reference to [`EventLoop`] so running background tasks
/// never create a reference cycle that prevents `EventLoop` shutdown on VM drop.
#[derive(Clone, Debug)]
pub struct TaskHandle {
    task_id: TaskId,
    loop_ref: Weak<EventLoop>,
}

impl TaskHandle {
    #[must_use]
    pub const fn task_id(&self) -> TaskId {
        self.task_id
    }

    /// Push a non-terminal or terminal event to the VM's event queue.
    /// Returns `false` if the task was already cancelled or the VM closed.
    #[must_use]
    pub fn emit(&self, event: HostEvent) -> bool {
        let Some(el) = self.loop_ref.upgrade() else {
            return false;
        };
        if !el.is_active(self.task_id) {
            return false;
        }
        el.tx.send(event).is_ok()
    }

    /// Mark the task finished and emit its final event only if not already cancelled.
    pub fn finish_with(&self, event: HostEvent) {
        if let Some(el) = self.loop_ref.upgrade()
            && el.remove_task(self.task_id)
        {
            let _ = el.tx.send(event);
        }
    }

    /// Mark the task finished without emitting an extra event.
    pub fn finish(&self) {
        if let Some(el) = self.loop_ref.upgrade() {
            let _ = el.remove_task(self.task_id);
        }
    }
}

/// Per-VM event loop bridging background Tokio tasks to a single-threaded mruby VM.
pub struct EventLoop {
    next_id: AtomicU64,
    tx: mpsc::UnboundedSender<HostEvent>,
    rx: Mutex<mpsc::UnboundedReceiver<HostEvent>>,
    tasks: Mutex<HashMap<TaskId, watch::Sender<bool>>>,
}

impl fmt::Debug for EventLoop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventLoop")
            .field("active_tasks", &self.active_count())
            .finish_non_exhaustive()
    }
}

impl EventLoop {
    #[must_use]
    pub fn new() -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            next_id: AtomicU64::new(1),
            tx,
            rx: Mutex::new(rx),
            tasks: Mutex::new(HashMap::new()),
        })
    }

    /// Number of currently active background tasks.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.tasks.lock().map_or(0, |m| m.len())
    }

    fn is_active(&self, task_id: TaskId) -> bool {
        self.tasks.lock().is_ok_and(|m| m.contains_key(&task_id))
    }

    fn remove_task(&self, task_id: TaskId) -> bool {
        self.tasks
            .lock()
            .is_ok_and(|mut m| m.remove(&task_id).is_some())
    }

    /// Spawn a cancellable background task on the shared Tokio runtime and
    /// immediately return its [`TaskId`].
    #[must_use]
    pub fn spawn_cancellable<F, Fut>(self: &Arc<Self>, make_future: F) -> TaskId
    where
        F: FnOnce(TaskHandle, CancelSignal) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let task_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        if let Ok(mut map) = self.tasks.lock() {
            map.insert(task_id, cancel_tx);
        }

        let handle = TaskHandle {
            task_id,
            loop_ref: Arc::downgrade(self),
        };
        let signal = CancelSignal { rx: cancel_rx };
        let fut = make_future(handle.clone(), signal);

        shared_tokio().spawn(async move {
            fut.await;
            // Ensure task entry is always cleaned up even if the future returned early.
            handle.finish();
        });

        task_id
    }

    /// Spawn a timer that fires [`HostEvent::Timer`] after `delay`.
    #[must_use]
    pub fn spawn_timer(self: &Arc<Self>, delay: Duration) -> TaskId {
        self.spawn_cancellable(move |handle, mut cancel| async move {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {}
                () = tokio::time::sleep(delay) => {
                    handle.finish_with(HostEvent::Timer {
                        task_id: handle.task_id(),
                    });
                }
            }
        })
    }

    /// Spawn an OS-native filesystem watcher (`inotify`/`FSEvents`/`ReadDirectoryChangesW`)
    /// delivering debounced [`HostEvent::FsWatch`] events until cancelled.
    ///
    /// # Errors
    /// Returns [`WatchError`] if the OS watcher fails to start for `config.path()`.
    pub fn spawn_fs_watch(self: &Arc<Self>, config: &FsWatchConfig) -> Result<TaskId, WatchError> {
        let mut watcher = start_fs_watcher(config)?;
        let task_id = self.spawn_cancellable(move |handle, mut cancel| async move {
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        watcher.stop();
                        break;
                    }
                    item = watcher.recv() => {
                        let Some(res) = item else {
                            break;
                        };
                        let ev = match res {
                            Ok(ev) => HostEvent::FsWatch {
                                task_id: handle.task_id(),
                                change_kind: ev.kind,
                                paths: ev.paths,
                            },
                            Err(err) => HostEvent::FsWatchError {
                                task_id: handle.task_id(),
                                message: err.to_string(),
                            },
                        };
                        if !handle.emit(ev) {
                            watcher.stop();
                            break;
                        }
                    }
                }
            }
        });
        Ok(task_id)
    }

    /// Cancel an active task by ID.
    ///
    /// Returns `true` if the task was still active and cancellation was signalled
    /// (also pushing [`HostEvent::Cancelled`] so awaiting Fibers wake immediately).
    #[must_use]
    pub fn cancel(&self, task_id: TaskId) -> bool {
        let sender = self.tasks.lock().ok().and_then(|mut m| m.remove(&task_id));
        if let Some(cancel_tx) = sender {
            let _ = cancel_tx.send(true);
            let _ = self.tx.send(HostEvent::Cancelled { task_id });
            true
        } else {
            false
        }
    }

    /// Block the calling (mruby) thread until the next [`HostEvent`] arrives,
    /// or return `None` if `timeout` elapses first.
    #[must_use]
    pub fn poll(&self, timeout: Option<Duration>) -> Option<HostEvent> {
        let mut rx = self.rx.lock().ok()?;
        // Fast path: return immediately if an event is already queued.
        if let Ok(ev) = rx.try_recv() {
            return Some(ev);
        }
        shared_tokio().block_on(async {
            match timeout {
                Some(dur) => tokio::time::timeout(dur, rx.recv()).await.ok().flatten(),
                None => rx.recv().await,
            }
        })
    }

    /// Cancel all active tasks owned by this [`EventLoop`] (e.g. on VM shutdown/reboot
    /// or sandbox hard cancellation), pushing [`HostEvent::Cancelled`] so blocked Fibers
    /// wake immediately and unwind cleanly.
    pub fn cancel_all(&self) {
        if let Ok(mut map) = self.tasks.lock() {
            for (task_id, cancel_tx) in map.drain() {
                let _ = cancel_tx.send(true);
                let _ = self.tx.send(HostEvent::Cancelled { task_id });
            }
        }
    }
}

impl Drop for EventLoop {
    fn drop(&mut self) {
        self.cancel_all();
    }
}
