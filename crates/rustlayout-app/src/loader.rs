// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustEDA contributors

//! Non-blocking background layout ingestion & RustEDA cross-probe focus file watcher.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use rustlayout_core::ResourceLimits;
use rustlayout_db::LayoutDb;

use crate::focus::{FocusPayload, read_focus_payload};
use crate::tools::CrossProbeFocus;

/// Target slot for an asynchronous layout load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadTarget {
    /// Primary layout displayed in the workbench.
    Primary,
    /// Reference layout used for real-time GPU Visual XOR Diff.
    Diff,
}

/// Progress or completion event emitted by the background loader thread.
#[derive(Debug)]
pub enum LoadEvent {
    /// Background thread started loading `path`.
    Started {
        /// Primary or Diff slot.
        target: LoadTarget,
        /// Path being loaded.
        path: PathBuf,
    },
    /// Completed parsing, Hilbert sorting, and BVH indexing (or instant `.rlay` mmap open).
    Finished {
        /// Primary or Diff slot.
        target: LoadTarget,
        /// Loaded file path.
        path: PathBuf,
        /// Ready-to-render spatial database.
        db: Arc<LayoutDb>,
        /// Total background wall time in milliseconds.
        elapsed_ms: f64,
    },
    /// Loading failed with a user-displayable error message.
    Failed {
        /// Primary or Diff slot.
        target: LoadTarget,
        /// Path that failed.
        path: PathBuf,
        /// Human-readable error message.
        error: String,
    },
    /// Completed writing a zero-copy `.rlay` cache in the background.
    CacheSaved {
        /// Output `.rlay` file path.
        path: PathBuf,
        /// Written file size in bytes.
        bytes: u64,
        /// Total background write wall time in milliseconds.
        elapsed_ms: f64,
    },
    /// Failed writing a `.rlay` cache file.
    CacheSaveFailed {
        /// Output `.rlay` file path.
        path: PathBuf,
        /// Human-readable error message.
        error: String,
    },
}

/// Callback invoked whenever a background event arrives so a sleeping `winit` event loop wakes up.
pub type WakeupCallback = Arc<dyn Fn() + Send + Sync>;

/// Spawns non-blocking background loader threads for GB-scale GDSII/OASIS/`.rlay` ingestion.
pub struct BackgroundLoader {
    tx: Sender<LoadEvent>,
    rx: Receiver<LoadEvent>,
    wakeup: Arc<Mutex<Option<WakeupCallback>>>,
    limits: ResourceLimits,
}

impl std::fmt::Debug for BackgroundLoader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundLoader")
            .field("limits", &self.limits)
            .finish()
    }
}

impl BackgroundLoader {
    /// Creates a new background loader with resource limits.
    #[must_use]
    pub fn new(limits: ResourceLimits) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            wakeup: Arc::new(Mutex::new(None)),
            limits,
        }
    }

    /// Registers a wakeup callback (e.g. `EventLoopProxy::send_event`) so `ControlFlow::Wait`
    /// wakes immediately when loading completes.
    pub fn set_wakeup(&self, cb: WakeupCallback) {
        if let Ok(mut guard) = self.wakeup.lock() {
            *guard = Some(cb);
        }
    }

    /// Starts loading `path` asynchronously without blocking the UI thread.
    pub fn load_async(&self, target: LoadTarget, path: PathBuf) {
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&self.wakeup);
        let limits = self.limits;

        let notify = move || {
            if let Ok(guard) = wakeup.lock() {
                if let Some(ref cb) = *guard {
                    cb();
                }
            }
        };

        let _ = tx.send(LoadEvent::Started {
            target,
            path: path.clone(),
        });
        notify();

        std::thread::Builder::new()
            .name(format!("rustlayout-loader-{target:?}"))
            .spawn(move || {
                let t0 = Instant::now();
                match rustlayout_edit::open_layout_db(&path, &limits) {
                    Ok(db) => {
                        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        let _ = tx.send(LoadEvent::Finished {
                            target,
                            path,
                            db: Arc::new(db),
                            elapsed_ms,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(LoadEvent::Failed {
                            target,
                            path,
                            error: e.to_string(),
                        });
                    }
                }
                notify();
            })
            .ok();
    }

    /// Saves `db` to a zero-copy `.rlay` cache file on a background thread.
    pub fn save_rlay_async(&self, db: Arc<LayoutDb>, path: PathBuf) {
        let tx = self.tx.clone();
        let wakeup = Arc::clone(&self.wakeup);

        let notify = move || {
            if let Ok(guard) = wakeup.lock() {
                if let Some(ref cb) = *guard {
                    cb();
                }
            }
        };

        std::thread::Builder::new()
            .name("rustlayout-save-rlay".to_owned())
            .spawn(move || {
                let t0 = Instant::now();
                match db.save_rlay(&path) {
                    Ok(bytes) => {
                        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        let _ = tx.send(LoadEvent::CacheSaved {
                            path,
                            bytes,
                            elapsed_ms,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(LoadEvent::CacheSaveFailed {
                            path,
                            error: e.to_string(),
                        });
                    }
                }
                notify();
            })
            .ok();
    }

    /// Drains all pending events from worker threads (non-blocking).
    pub fn poll_events(&self) -> Vec<LoadEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

/// Lightweight file-mtime watcher for `--watch-focus <json-path>` cross-probing from `RustEDA`,
/// `RustROAD` DRC/antenna reports, or `RustSTA` critical paths.
#[derive(Debug)]
pub struct FocusWatcher {
    path: PathBuf,
    last_stamp: Option<(SystemTime, u64)>,
    last_check: Instant,
}

impl FocusWatcher {
    /// Creates a focus watcher for `path`.
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            last_stamp: None,
            last_check: Instant::now()
                .checked_sub(std::time::Duration::from_secs(10))
                .unwrap_or_else(Instant::now),
        }
    }

    /// Returns the watched file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Checks whether the JSON focus file changed since the last poll (throttled to ~200 ms) and
    /// parses it as either a semantic `rusteda.focus.v1` message or a legacy
    /// `rustlayout.focus.v1` coordinate payload.
    ///
    /// A change is an `(mtime, length)` stamp change; a file that does not parse yet (e.g. caught
    /// mid-write by a non-atomic producer) is retried on the next poll.
    pub fn poll_payload(&mut self) -> Option<FocusPayload> {
        if self.last_check.elapsed().as_millis() < 200 {
            return None;
        }
        self.last_check = Instant::now();
        let meta = std::fs::metadata(&self.path).ok()?;
        let stamp = (meta.modified().ok()?, meta.len());
        if self.last_stamp == Some(stamp) {
            return None;
        }
        let payload = read_focus_payload(&self.path).ok()?;
        self.last_stamp = Some(stamp);
        Some(payload)
    }

    /// Legacy coordinate-only poll: like [`Self::poll_payload`] but drops semantic messages.
    pub fn poll(&mut self) -> Option<CrossProbeFocus> {
        match self.poll_payload()? {
            FocusPayload::Legacy(focus) => Some(focus),
            FocusPayload::Semantic(_) => None,
        }
    }
}
