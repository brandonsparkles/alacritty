use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use log::{debug, error, warn};
use notify::event::{ModifyKind, RenameMode};
use notify::{
    Config, Error as NotifyError, Event as NotifyEvent, EventKind, RecommendedWatcher,
    RecursiveMode, Watcher,
};
use winit::event_loop::EventLoopProxy;

use alacritty_terminal::thread;

use crate::event::{Event, EventType};

const DEBOUNCE_DELAY: Duration = Duration::from_millis(10);

/// The fallback for `RecommendedWatcher` polling.
const FALLBACK_POLLING_TIMEOUT: Duration = Duration::from_secs(1);

/// Config file update monitor.
pub struct ConfigMonitor {
    thread: JoinHandle<()>,
    shutdown_tx: Sender<Result<NotifyEvent, NotifyError>>,
    watched_hash: Option<u64>,
    watch_failed: Arc<AtomicBool>,
}

impl ConfigMonitor {
    /// Resolve both the link name and its current target on every reload.
    fn watch_paths(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
        // Exclude char devices like `/dev/null`, sockets, and so on, by checking that file type is
        // a regular file.
        paths.retain(|path| {
            // Call `metadata` to resolve symbolic links.
            path.metadata().is_ok_and(|metadata| metadata.file_type().is_file())
        });

        // Canonicalize paths, keeping the base paths for symlinks.
        for i in 0..paths.len() {
            if let Ok(canonical_path) = paths[i].canonicalize() {
                match paths[i].symlink_metadata() {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        // Use one directory spelling for all watches, without following
                        // the final link. FSEvents can merge aliases of the same directory.
                        let link = &paths[i];
                        if let (Some(parent), Some(name)) = (link.parent(), link.file_name()) {
                            if let Ok(parent) = parent.join(".").canonicalize() {
                                paths[i] = parent.join(name);
                            }
                        }
                        paths.push(canonical_path);
                    },
                    _ => paths[i] = canonical_path,
                }
            }
        }

        paths
    }

    fn needs_reload(event: &NotifyEvent, paths: &[PathBuf]) -> bool {
        // Inotify and FSEvents can report lost changes without naming a path.
        if event.need_rescan() {
            return true;
        }

        match event.kind {
            // Some editors move the old file out of the way before saving.
            EventKind::Modify(ModifyKind::Name(RenameMode::From | RenameMode::Both)) => false,
            EventKind::Any | EventKind::Create(_) | EventKind::Modify(_) | EventKind::Other => {
                event.paths.iter().any(|path| paths.contains(path))
            },
            _ => false,
        }
    }

    // A moved directory takes its nonrecursive watch with it. The replacement
    // may not exist yet, so its creation cannot wake the old watcher.
    fn track_displaced(event: &NotifyEvent, parents: &[PathBuf], displaced: &mut HashSet<PathBuf>) {
        if matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)) | EventKind::Remove(_)) {
            displaced.extend(event.paths.iter().filter(|p| parents.contains(p)).cloned());
        }
    }

    // Replace the watch on each displaced directory whose files are back. The old watch still
    // follows the moved directory, and this monitor keeps running if the reload fails.
    fn rearm(
        watcher: &mut impl Watcher,
        displaced: &mut HashSet<PathBuf>,
        paths: &[PathBuf],
    ) -> bool {
        let restored: Vec<PathBuf> = displaced
            .iter()
            .filter(|parent| {
                paths.iter().any(|p| p.parent() == Some(parent.as_path()) && p.is_file())
            })
            .cloned()
            .collect();

        for parent in &restored {
            displaced.remove(parent);
            // A deleted directory's watch is already gone, so failing to remove it is expected.
            let _ = watcher.unwatch(parent);
            if let Err(err) = watcher.watch(parent, RecursiveMode::NonRecursive) {
                debug!("Unable to watch config directory {parent:?}: {err}");
                // It vanished again after the check above, so keep polling for it.
                if !parent.is_dir() {
                    displaced.insert(parent.clone());
                }
            }
        }

        !restored.is_empty()
    }

    pub fn new(paths: Vec<PathBuf>, event_proxy: EventLoopProxy<Event>) -> Option<Self> {
        let primary = paths.first()?.clone();
        let paths = Self::watch_paths(paths);
        if paths.is_empty() {
            return None;
        }

        let watched_hash = Self::hash_paths(&primary, &paths);

        // The Duration argument is a debouncing period.
        let (tx, rx) = mpsc::channel();
        let mut watcher = match RecommendedWatcher::new(
            tx.clone(),
            Config::default().with_poll_interval(FALLBACK_POLLING_TIMEOUT),
        ) {
            Ok(watcher) => watcher,
            Err(err) => {
                error!("Unable to watch config file: {err}");
                return None;
            },
        };

        let watch_failed = Arc::new(AtomicBool::new(false));
        let failed = watch_failed.clone();
        let join_handle = thread::spawn_named("config watcher", move || {
            // Get all unique parent directories.
            let mut parents = paths
                .iter()
                .map(|path| {
                    let mut path = path.clone();
                    path.pop();
                    path
                })
                .collect::<Vec<PathBuf>>();
            parents.sort_unstable();
            parents.dedup();

            // Watch all configuration file directories.
            for parent in &parents {
                if let Err(err) = watcher.watch(parent, RecursiveMode::NonRecursive) {
                    failed.store(true, Ordering::Relaxed);
                    debug!("Unable to watch config directory {parent:?}: {err}");
                }
            }

            // The current debouncing time.
            let mut debouncing_deadline: Option<Instant> = None;

            let mut reload_pending = false;
            let mut displaced = HashSet::new();

            loop {
                // We use `recv_timeout` to debounce the events coming from the watcher and reduce
                // the amount of config reloads.
                let event = match debouncing_deadline.as_ref() {
                    Some(debouncing_deadline) => rx.recv_timeout(
                        debouncing_deadline.saturating_duration_since(Instant::now()),
                    ),
                    None => {
                        let event = if displaced.is_empty() {
                            rx.recv().map_err(Into::into)
                        } else {
                            rx.recv_timeout(FALLBACK_POLLING_TIMEOUT)
                        };
                        // Set the debouncing deadline after receiving the event.
                        debouncing_deadline = Some(Instant::now() + DEBOUNCE_DELAY);
                        event
                    },
                };

                match event {
                    Ok(Ok(event)) => {
                        if event.kind == EventKind::Other && event.info() == Some("shutdown") {
                            break;
                        }
                        Self::track_displaced(&event, &parents, &mut displaced);
                        reload_pending = reload_pending || Self::needs_reload(&event, &paths);
                    },
                    Err(RecvTimeoutError::Timeout) => {
                        // Go back to polling the events.
                        debouncing_deadline = None;

                        if Self::rearm(&mut watcher, &mut displaced, &paths) {
                            failed.store(true, Ordering::Relaxed);
                            reload_pending = true;
                        }
                        if std::mem::take(&mut reload_pending) {
                            // Always reload the primary configuration file.
                            let event = Event::new(EventType::ConfigReload(primary.clone()), None);
                            let _ = event_proxy.send_event(event);
                        }
                    },
                    Ok(Err(err)) => {
                        failed.store(true, Ordering::Relaxed);
                        debug!("Config watcher errors: {err:?}");
                    },
                    Err(err) => {
                        debug!("Config watcher channel dropped unexpectedly: {err}");
                        break;
                    },
                };
            }
        });

        Some(Self { watched_hash, watch_failed, thread: join_handle, shutdown_tx: tx })
    }

    /// Synchronously shut down the monitor.
    pub fn shutdown(self) {
        // Request shutdown.
        let mut event = NotifyEvent::new(EventKind::Other);
        event = event.set_info("shutdown");
        let _ = self.shutdown_tx.send(Ok(event));

        // Wait for thread to terminate.
        if let Err(err) = self.thread.join() {
            warn!("config monitor shutdown failed: {err:?}");
        }
    }

    /// Check if the config monitor needs to be restarted.
    ///
    /// This checks the supplied list of files against the monitored files to determine if a
    /// restart is necessary.
    pub fn needs_restart(&self, files: &[PathBuf]) -> bool {
        if self.watch_failed.load(Ordering::Relaxed) {
            return true;
        }
        let Some(primary) = files.first() else { return true };
        let paths = Self::watch_paths(files.to_vec());
        Self::hash_paths(primary, &paths).is_none_or(|hash| Some(hash) != self.watched_hash)
    }

    /// Generate the hash for a list of paths.
    fn hash_paths(primary: &Path, files: &[PathBuf]) -> Option<u64> {
        // Use file count limit to avoid allocations.
        const MAX_PATHS: usize = 1024;
        if files.len() > MAX_PATHS {
            return None;
        }

        // Sort files to avoid restart on order change.
        let mut sorted_files = [None; MAX_PATHS];
        for (i, file) in files.iter().enumerate() {
            sorted_files[i] = Some(file);
        }
        sorted_files.sort_unstable();

        // Calculate hash for the paths, regardless of order.
        let mut hasher = DefaultHasher::new();
        // Only the first path is passed to ConfigReload. Import order is irrelevant.
        primary.hash(&mut hasher);
        Hash::hash_slice(&sorted_files, &mut hasher);
        // Replacing a directory invalidates its watch even when all names stay the same.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let mut previous = None;
            for file in sorted_files.iter().flatten() {
                let parent = file.parent()?;
                if previous != Some(parent) {
                    let metadata = parent.metadata().ok()?;
                    (metadata.dev(), metadata.ino()).hash(&mut hasher);
                    previous = Some(parent);
                }
            }
        }
        Some(hasher.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(paths: &[PathBuf]) -> ConfigMonitor {
        ConfigMonitor {
            watched_hash: ConfigMonitor::hash_paths(
                &paths[0],
                &ConfigMonitor::watch_paths(paths.to_vec()),
            ),
            watch_failed: Arc::new(AtomicBool::new(false)),
            shutdown_tx: mpsc::channel().0,
            thread: std::thread::spawn(|| ()),
        }
    }

    #[test]
    fn pathless_rescan_reloads_config() {
        let paths = [PathBuf::from("alacritty.toml")];
        let other = NotifyEvent::new(EventKind::Other);
        assert!(!ConfigMonitor::needs_reload(&other, &paths));

        let rescan = other.set_flag(notify::event::Flag::Rescan);
        assert!(ConfigMonitor::needs_reload(&rescan, &paths));
    }

    #[test]
    fn regular_events_match_only_watched_paths() {
        let paths = [PathBuf::from("alacritty.toml"), PathBuf::from("import.toml")];
        let event = NotifyEvent::new(EventKind::Any).add_path(PathBuf::from("unrelated"));
        assert!(!ConfigMonitor::needs_reload(&event, &paths));
        assert!(ConfigMonitor::needs_reload(&event.add_path(paths[1].clone()), &paths));
    }

    #[test]
    fn ignore_move_away_unless_events_were_lost() {
        let paths = [PathBuf::from("alacritty.toml")];
        let event = NotifyEvent::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
            .add_path(paths[0].clone());
        assert!(!ConfigMonitor::needs_reload(&event, &paths));
        let rescan = event.set_flag(notify::event::Flag::Rescan);
        assert!(ConfigMonitor::needs_reload(&rescan, &paths));
    }

    #[test]
    fn restart_only_for_changed_watches_or_primary() {
        let dir = tempfile::tempdir().unwrap();
        let [main, a, b] = ["main", "a", "b"].map(|name| dir.path().join(name));
        for file in [&main, &a, &b] {
            std::fs::write(file, "").unwrap();
        }
        let paths = [main.clone(), a.clone(), b.clone()];
        let watcher = monitor(&paths);
        assert!(watcher.needs_restart(&[]));
        assert!(!watcher.needs_restart(&paths));
        assert!(!watcher.needs_restart(&[main.clone(), b.clone(), a.clone()]));
        assert!(watcher.needs_restart(&[a.clone(), main.clone(), b]));
        assert!(watcher.needs_restart(&[main.clone(), a.clone()]));
        assert!(monitor(&[main]).needs_restart(&paths));
        assert!(watcher.needs_restart(&vec![a; 1025]));
        watcher.watch_failed.store(true, Ordering::Relaxed);
        assert!(watcher.needs_restart(&paths));
    }

    #[cfg(unix)]
    #[test]
    fn restart_when_import_directory_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let imports = dir.path().join("imports");
        let paths = [dir.path().join("main"), imports.join("a")];
        std::fs::create_dir(&imports).unwrap();
        for path in &paths {
            std::fs::write(path, "").unwrap();
        }
        let watcher = monitor(&paths);
        let parent = imports.canonicalize().unwrap();
        let watched = ConfigMonitor::watch_paths(paths.to_vec());
        let mut displaced = HashSet::new();
        let moved = EventKind::Modify(ModifyKind::Name(RenameMode::From));
        let saved = NotifyEvent::new(moved).add_path(parent.join("a"));
        ConfigMonitor::track_displaced(&saved, std::slice::from_ref(&parent), &mut displaced);
        assert!(displaced.is_empty());

        // Exercise the actual MOVE_SELF translation on Linux. Other platforms
        // replay the same notification to test delayed recreation.
        let (tx, rx) = mpsc::channel();
        let mut watch = RecommendedWatcher::new(tx, Config::default()).unwrap();
        watch.watch(&parent, RecursiveMode::NonRecursive).unwrap();
        std::fs::rename(&imports, dir.path().join("previous")).unwrap();
        #[cfg(target_os = "linux")]
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        #[cfg(not(target_os = "linux"))]
        let event = NotifyEvent::new(moved).add_path(parent.clone());
        ConfigMonitor::track_displaced(&event, &[parent], &mut displaced);
        assert!(!ConfigMonitor::rearm(&mut watch, &mut displaced, &watched));
        std::fs::create_dir(&imports).unwrap();
        assert!(!ConfigMonitor::rearm(&mut watch, &mut displaced, &watched));
        std::fs::write(&paths[1], "").unwrap();
        assert!(ConfigMonitor::rearm(&mut watch, &mut displaced, &watched));
        assert!(!ConfigMonitor::rearm(&mut watch, &mut displaced, &watched));
        assert!(watcher.needs_restart(&paths));

        // A save made after a failed reload must still reach the same watcher.
        while rx.try_recv().is_ok() {}
        std::fs::write(&paths[1], "saved").unwrap();
        loop {
            let event = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
            if ConfigMonitor::needs_reload(&event, &watched) {
                break;
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn restart_when_symlink_target_changes() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let alias = dir.path().join("alias");
        symlink(dir.path(), &alias).unwrap();
        let paths = [dir.path().join("main"), alias.join("import")];
        std::fs::write(&paths[0], "").unwrap();
        let [a, b] = ["a", "b"].map(|name| dir.path().join(name));
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        symlink(&a, &paths[1]).unwrap();
        let watched = ConfigMonitor::watch_paths(paths.to_vec());
        let parent = dir.path().canonicalize().unwrap();
        assert_eq!(watched, [parent.join("main"), parent.join("import"), parent.join("a")]);
        let watcher = monitor(&paths);
        assert!(!watcher.needs_restart(&paths));
        let replacement = dir.path().join("replacement");
        symlink(b, &replacement).unwrap();
        std::fs::rename(replacement, &paths[1]).unwrap();
        assert!(watcher.needs_restart(&paths));
    }
}
