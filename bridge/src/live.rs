//! Serialized engine operations; FSEvents callbacks only enqueue SDK events.
use super::*;
use crossbeam_channel::TryRecvError;
use everything_mac_sdk::{EventFlag, EventWatcher, FsEvent, current_event_id, event_history_id};
use search_cache::{EventScan, HandleFSEError, NodeIdentity, ScannedEvents, WalkData};
use std::{
    collections::{HashSet, VecDeque},
    fs,
    os::fd::AsRawFd,
    path::PathBuf,
    sync::{LazyLock, atomic::Ordering, mpsc},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tracing::{info, warn};

// A filesystem syscall can wait on a disconnected volume or an OS permission
// prompt. Keep at most one scan worker alive, and let cancellation release the
// serialized engine queue without waiting for that syscall to return.
static SCAN_ACTIVE: AtomicBool = AtomicBool::new(false);
struct ScanSlot;
impl Drop for ScanSlot {
    fn drop(&mut self) {
        SCAN_ACTIVE.store(false, std::sync::atomic::Ordering::Release);
    }
}
pub(super) fn cancellable_scan<T: Send + 'static>(
    token: CancellationToken,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<Option<T>, String> {
    use std::sync::{atomic::Ordering, mpsc};
    if token.is_cancelled().is_none() {
        return Ok(None);
    }
    SCAN_ACTIVE.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| "Previous scan is still waiting on macOS filesystem access. Retry once access resumes.")?;
    let slot = ScanSlot;
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("everything-mac-native-scan".into())
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(work))
                .map_err(|payload| format!("Index scan failed: {}", panic_message(&*payload)));
            drop(slot);
            let _ = sender.send(result);
        })
        .map_err(|e| e.to_string())?;
    loop {
        if token.is_cancelled().is_none() {
            return Ok(None);
        }
        match receiver.recv_timeout(std::time::Duration::from_millis(25)) {
            Ok(result) => {
                return if token.is_cancelled().is_some() {
                    result.map(Some)
                } else {
                    Ok(None)
                };
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("Index scan worker stopped".into());
            }
        }
    }
}

fn canonical_scope(path: PathBuf) -> PathBuf {
    let mut ancestor = path.as_path();
    let mut suffix = Vec::new();
    loop {
        if let Ok(mut resolved) = ancestor.canonicalize() {
            for component in suffix.into_iter().rev() {
                resolved.push(component);
            }
            return resolved;
        }
        let Some(name) = ancestor.file_name() else {
            return path;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            return path;
        };
        ancestor = parent;
    }
}

fn watch(state: &mut State) {
    state.event_root = state
        .root
        .canonicalize()
        .unwrap_or_else(|_| state.root.clone());
    // FSEvents replays the changes since the index's last event, numbered in the
    // volume's event history. If macOS has discarded that history since, as after
    // a disk repair, those changes cannot be replayed: rebuild the index instead.
    // An event newer than any on this Mac also means a different history.
    let history = event_history_id(&state.event_root);
    let saved = state.cache.event_history();
    if history.is_some() && saved.is_some() && history != saved {
        stop_for_rescan(state, "the volume's event history was replaced");
        return;
    }
    let (last, current) = (state.cache.last_event_id(), current_event_id());
    if last > current {
        stop_for_rescan(
            state,
            &format!("the index's last event {last} is newer than this Mac's {current}"),
        );
        return;
    }
    if history.is_some() && saved.is_none() {
        // Indexes saved before 0.1.77 record no history; keep this one from now.
        state.cache.set_event_history(history);
        state.dirty = true;
    }
    info!(
        "Watching {:?} from event {last}, including {:?}",
        state.root,
        state.cache.include_paths()
    );
    state.watcher = Some(EventWatcher::spawn(
        state.root.to_string_lossy().into_owned(),
        state.cache.last_event_id(),
        0.1,
        state.cache.ignore_paths(),
        state.cache.include_paths(),
    ));
}

/// How long a poll holds the engine for live updates: it waits this long for the
/// walks it starts, so that small changes still appear in the same poll, and
/// applies what walks found until then. Larger changes continue in the next
/// polls, which the app sends soon after, so searches run in between.
const POLL_TIME: Duration = Duration::from_millis(10);

/// A walk that reads nothing for this long waits on a folder that does not answer,
/// such as a cloud folder whose provider hangs. It is set aside, so that later
/// changes are applied, and its folders are walked again once it returns.
const WALK_STALL: Duration = Duration::from_secs(10);

/// Walks of changed folders that take at least this long are logged.
const SLOW_WALK: Duration = Duration::from_secs(1);

fn walk_stall() -> Duration {
    #[cfg(test)]
    if let Some(stall) = super::tests::walk_stall() {
        return stall;
    }
    WALK_STALL
}

/// Walks of the folders an event batch changed, running without the engine lock.
/// Later batches wait for them and for what they found to be applied, since they
/// may depend on the result. Dropping it cancels the walks.
pub(super) struct PendingWalk {
    result: mpsc::Receiver<Option<ScannedEvents>>,
    cancel: Arc<AtomicBool>,
    /// Set by the walk as it reads items, and cleared when a poll notices.
    active: Arc<AtomicBool>,
    /// When a poll last noticed the walk reading, or the walk started.
    last_active: Instant,
    /// Structural paths the walk reads, to walk again if it is set aside.
    paths: Vec<PathBuf>,
    /// Attribute-only targets, kept separate so retries never walk subtrees.
    attribute_retries: Vec<(PathBuf, fswalk::NodeFileType)>,
    started: Instant,
}

impl PendingWalk {
    /// Whether the walk read nothing for `walk_stall()`.
    fn stalled(&mut self) -> bool {
        if self.active.swap(false, Ordering::Relaxed) {
            self.last_active = Instant::now();
        }
        self.last_active.elapsed() >= walk_stall()
    }
}

impl Drop for PendingWalk {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Threads for walking folders. A scan of `/` opens more folders than the kernel
/// keeps vnodes for, so each open recycles one under a shared lock: past about
/// six threads, walks spend more time waiting than they gain.
fn walk_threads() -> usize {
    std::thread::available_parallelism().map_or(4, |cores| cores.get().clamp(2, 6))
}

// Like full scans, walks must not occupy the search pool while a syscall blocks.
static WALK_POOL: LazyLock<rayon::ThreadPool> = LazyLock::new(|| {
    rayon::ThreadPoolBuilder::new()
        .num_threads(walk_threads())
        .thread_name(|i| format!("everything-mac-native-live-walk-{i}"))
        .build()
        .expect("create live walk pool")
});

pub(super) fn start_walk(scan: EventScan) -> PendingWalk {
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = cancel.clone();
    let active = Arc::new(AtomicBool::new(false));
    let reading = active.clone();
    let (sender, result) = mpsc::sync_channel(1);
    let paths = scan.paths().to_vec();
    let attribute_retries = scan.attribute_retries();
    #[cfg(test)]
    let gate = super::tests::walk_gate(&scan.all_paths());
    WALK_POOL.spawn(move || {
        let scanned = catch_unwind(AssertUnwindSafe(|| {
            // Walks check for cancellation at every item they read. Writing only
            // when a poll has cleared the flag keeps parallel walks from contending.
            scan.scan(|| {
                if !reading.load(Ordering::Relaxed) {
                    reading.store(true, Ordering::Relaxed);
                }
                stop.load(Ordering::Relaxed)
            })
        }))
        .ok()
        .flatten();
        #[cfg(test)]
        if let Some(gate) = gate {
            gate();
        }
        let _ = sender.send(scanned);
    });
    PendingWalk {
        result,
        cancel,
        active,
        last_active: Instant::now(),
        paths,
        attribute_retries,
        started: Instant::now(),
    }
}

/// Applies the pending walk until `deadline` if it finishes by `wait_until`.
/// Returns whether no walk is left pending or partly applied.
pub(super) fn finish_walk(
    state: &mut State,
    wait_until: Instant,
    deadline: Instant,
    changed: &mut bool,
) -> bool {
    if state.applying.is_none() {
        let Some(walk) = &mut state.walk else {
            return true;
        };
        let scanned = match walk
            .result
            .recv_timeout(wait_until.saturating_duration_since(Instant::now()))
        {
            Ok(scanned) => scanned,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !walk.stalled() {
                    return false;
                }
                set_aside(state);
                return true;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
        };
        let walk = state.walk.take().expect("matched above");
        let took = walk.started.elapsed();
        let count = walk.paths.len() + walk.attribute_retries.len();
        if took >= SLOW_WALK {
            info!("Walked {count} changed paths in {took:.1?}");
        }
        let Some(scanned) = scanned else {
            // Only a panic ends a walk early; what it covered needs a full rescan.
            state.retrying_stalled = false;
            warn!("Full rescan needed: a folder walk panicked");
            state.watcher = None;
            state.needs_rescan = true;
            *changed = true;
            return true;
        };
        if scanned.needs_rescan() {
            state.retrying_stalled = false;
            stop_for_rescan(state, "root attribute event could not be applied in place");
            *changed = true;
            return true;
        }
        state.applying = Some(scanned.into_changes());
    }
    let changes = state.applying.as_mut().expect("set above");
    let old_checkpoint = state.cache.last_event_id();
    *changed |= state.cache.apply_changes(changes, Some(deadline));
    state.events_dirty |= state.cache.last_event_id() != old_checkpoint;
    if !changes.is_done() {
        return false;
    }
    state.applying = None;
    if state.retrying_stalled {
        state.retrying_stalled = false;
        if state.stalled.is_empty() {
            state.stalled_from = None;
            state.events_dirty = true;
        }
    }
    // The walk may have read items that the app removed while it ran.
    let removed = std::mem::take(&mut state.removed_during_walk);
    if !removed.is_empty() {
        *changed |= remove_paths(state, removed);
    }
    true
}

/// Stops waiting for a walk that stopped reading. Its result is never applied: its
/// folders are walked again once it returns, after the changes applied meanwhile.
fn set_aside(state: &mut State) {
    let walk = state.walk.take().expect("a walk is pending");
    if state.stalled_from.is_none() {
        // Keep saved checkpoints behind the earliest unresolved batch until every
        // set-aside walk and its retry have finished applying.
        state.stalled_from = Some(state.cache.last_event_id());
    }
    state.retrying_stalled = false;
    warn!(
        "A folder walk read nothing for {:?}; set aside {} paths, such as {:?}",
        walk_stall(),
        walk.paths.len() + walk.attribute_retries.len(),
        walk.paths
            .first()
            .or_else(|| walk.attribute_retries.first().map(|(p, _)| p))
    );
    walk.cancel.store(true, Ordering::Relaxed);
    // Paths the app removed meanwhile are out of the index, and stay out.
    state.removed_during_walk.clear();
    state.stalled.push(walk);
}

/// Walks the folders of set-aside walks again once they have returned. Returns
/// whether a walk is still pending.
fn walk_again(state: &mut State, deadline: Instant, changed: &mut bool) -> bool {
    let mut paths = Vec::new();
    let mut attributes = Vec::new();
    state.stalled.retain(|walk| {
        let waiting = matches!(walk.result.try_recv(), Err(mpsc::TryRecvError::Empty));
        if !waiting {
            paths.extend(walk.paths.iter().cloned());
            attributes.extend(walk.attribute_retries.iter().cloned());
        }
        waiting
    });
    if paths.is_empty() && attributes.is_empty() {
        return false;
    }
    match state.cache.walk_again(paths, attributes) {
        Ok(scan) if scan.is_empty() => {
            if state.stalled.is_empty() {
                state.stalled_from = None;
                state.events_dirty = true;
            }
            false
        }
        Ok(scan) => {
            state.retrying_stalled = true;
            state.walk = Some(start_walk(scan));
            !finish_walk(state, deadline, deadline, changed)
        }
        Err(HandleFSEError::Rescan | HandleFSEError::Dropped) => {
            stop_for_rescan(state, "a set-aside root attribute event requires rescan");
            *changed = true;
            false
        }
    }
}

fn apply_scanned(state: &mut State, scanned: ScannedEvents, changed: &mut bool) {
    if scanned.needs_rescan() {
        stop_for_rescan(state, "root attribute event could not be applied in place");
        *changed = true;
        return;
    }
    let old_checkpoint = state.cache.last_event_id();
    *changed |= state.cache.apply_fs_events(scanned);
    state.events_dirty |= state.cache.last_event_id() != old_checkpoint;
}

/// Removes paths the app itself removed. Returns whether the index changed.
fn remove_paths(state: &mut State, paths: Vec<PathBuf>) -> bool {
    // Keep the FSEvents position: these events are replayed confirmations.
    let id = state.cache.last_event_id();
    let events = paths
        .into_iter()
        .map(|path| FsEvent {
            path,
            id,
            flag: EventFlag::ItemRemoved,
        })
        .collect();
    match state.cache.handle_fs_events(events) {
        Ok(changed) => changed,
        // Removal events never report dropped ones.
        Err(HandleFSEError::Rescan | HandleFSEError::Dropped) => {
            stop_for_rescan(state, "a path the app removed could not be applied");
            true
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn cn_scan_request_new() -> *mut Request {
    Box::into_raw(Box::new(Request(
        CancellationToken::new_scan(),
        Arc::default(),
    )))
}
/// Read progress without waiting for the serialized engine queue.
/// # Safety
/// The request must remain alive throughout this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_scan_count(request: *const Request) -> usize {
    unsafe { request.as_ref() }.map_or(0, |r| r.1.load(std::sync::atomic::Ordering::Relaxed))
}

// Sample existing walker counters, avoiding another atomic operation per file.
// Disconnecting the channel also stops the sampler if traversal panics.
pub(super) fn with_scan_progress<F: Fn() -> bool + Sync, T>(
    walk: &WalkData<'_, F>,
    progress: &AtomicUsize,
    work: impl FnOnce() -> T,
) -> T {
    use std::sync::{atomic::Ordering, mpsc};
    std::thread::scope(|scope| {
        let (done, receiver) = mpsc::channel::<()>();
        scope.spawn(move || {
            loop {
                progress.store(
                    walk.num_files.load(Ordering::Relaxed) + walk.num_dirs.load(Ordering::Relaxed),
                    Ordering::Relaxed,
                );
                if !matches!(
                    receiver.recv_timeout(std::time::Duration::from_millis(100)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
        });
        let result = work();
        drop(done);
        result
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn cn_cancel_scan() {
    let _ = CancellationToken::new_scan();
}

/// Whether no scan was started or cancelled since `request`'s.
/// # Safety
/// The request must remain alive throughout this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_scan_current(request: *const Request) -> bool {
    unsafe { request.as_ref() }.is_some_and(|r| r.0.is_cancelled().is_some())
}

/// # Safety
/// Valid serialized handle. The checkpoint filename must belong to the native app.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_watch(
    engine: *mut Engine,
    enabled: bool,
    checkpoint: *const c_char,
) -> Buffer {
    guarded(|| {
        let engine = unsafe { engine.as_ref() }.ok_or("No index loaded")?;
        let path = PathBuf::from(unsafe { text(checkpoint)? });
        if !path.is_absolute() {
            return Err("Native checkpoint must be absolute".into());
        }
        let mut state = engine
            .0
            .lock()
            .map_err(|_| "Engine faulted; reopen index")?;
        // A checkpoint elsewhere (such as a migrated filename) must be written
        // even though the loaded index itself is unchanged.
        if state.loaded_from.as_deref() != Some(path.as_path()) {
            state.dirty = true;
        }
        state.own_folders = own_folders(&path);
        state.checkpoint = Some(path);
        state.watcher = None;
        if enabled {
            watch(&mut state);
            // Indexes saved before scans skipped other volumes still contain them.
            state.prune_volumes = true;
        }
        drop(state);
        // Registering a live/native index also migrates snapshots whose dates
        // have not yet been collected. Snapshot-only tools never call cn_watch.
        metadata::start(&engine.0);
        Ok(json!({"status":"ok"}))
    })
}

/// # Safety
/// Valid serialized handle. Old row IDs are invalidated before returning changes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_poll(
    engine: *mut Engine,
    since_processed: u64,
    include_events: bool,
) -> Buffer {
    guarded(|| {
        let engine = unsafe { engine.as_ref() }.ok_or("No index loaded")?;
        let mut state = match engine.0.lock() {
            Ok(state) => state,
            Err(poisoned) => {
                // A panic while the engine was locked, such as in a search, may have
                // left the index inconsistent. Ask for a rescan, which builds a new
                // engine, instead of failing every call until the app is relaunched.
                engine.0.clear_poison();
                let mut state = poisoned.into_inner();
                stop_for_rescan(
                    &mut state,
                    "an earlier call panicked with the engine locked",
                );
                state
            }
        };
        // Metadata backfill never frees or reuses slab IDs, so the current results
        // and row generation stay valid; only structural changes invalidate them.
        let mut metadata_changed = std::mem::take(&mut state.metadata.changed);
        let mut changed = false;
        let mut watcher_stopped = false;
        let walking = contain(&mut state, |state| {
            apply_events(state, &mut changed, &mut watcher_stopped)
        })
        .unwrap_or_else(|| {
            changed = true;
            false
        });
        // Attribute-only events update sizes and dates in place, keeping row IDs.
        if state.cache.take_metadata_changed() {
            metadata_changed = true;
            state.dirty = true;
        }
        if changed {
            state.results.clear();
            state.generation = 0;
            state.dirty = true;
        }
        let mut reply = json!({"status":"ok", "changed":changed, "needs_rescan":state.needs_rescan,
            "metadata_changed":metadata_changed, "watcher_stopped":watcher_stopped, "walking":walking,
            "applying":state.applying.is_some(),
            "total":state.cache.get_total_files(), "processed_events":state.processed_events,
            "metadata_indexing":state.metadata.active()});
        // The event list is only for the visible Events tab, and only when it changed.
        if include_events && state.processed_events != since_processed {
            reply["events"] = state.events.iter().map(LoggedEvent::to_json).collect();
        }
        Ok(reply)
    })
}

/// How many of the newest events the Events tab lists.
const EVENT_LOG_LIMIT: usize = 500;

/// An event as the Events tab lists it, kept raw until the tab asks for the list.
pub(super) struct LoggedEvent {
    pub(super) id: u64,
    path: PathBuf,
    flag: EventFlag,
    /// When its batch was applied, in seconds since 1970.
    time: f64,
}

impl LoggedEvent {
    pub(super) fn to_json(&self) -> Value {
        // FSEvents paths are raw bytes; serializing a non-UTF-8 Path would panic.
        json!({"id":self.id, "path":self.path.to_string_lossy(), "flags":format!("{:?}", self.flag),
            "time":self.time})
    }
}

/// Puts a batch's events at the front of the log, newest first, keeping the
/// newest `EVENT_LOG_LIMIT`. Events that would fall off at once are not copied.
pub(super) fn log_events(log: &mut VecDeque<LoggedEvent>, events: &[FsEvent]) {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    for event in &events[events.len().saturating_sub(EVENT_LOG_LIMIT)..] {
        log.push_front(LoggedEvent {
            id: event.id,
            path: event.path.clone(),
            flag: event.flag,
            time,
        });
    }
    log.truncate(EVENT_LOG_LIMIT);
}

/// Applies queued filesystem events to the index. Returns whether a folder walk is
/// still running.
fn apply_events(state: &mut State, changed: &mut bool, watcher_stopped: &mut bool) -> bool {
    if std::mem::take(&mut state.prune_volumes) {
        *changed |= state.cache.remove_other_volumes();
    }
    let started = Instant::now();
    let deadline = started + POLL_TIME;
    // Walks started by earlier polls are not waited for.
    let mut walking = !finish_walk(state, started, deadline, changed);
    if !walking {
        walking = walk_again(state, deadline, changed);
    }
    for _ in 0..16 {
        if walking || state.needs_rescan || Instant::now() >= deadline {
            break;
        }
        let events = match state.watcher.as_ref().map(|w| w.try_recv()) {
            Some(Ok(events)) => events,
            Some(Err(TryRecvError::Disconnected)) => {
                // Earlier batches may already have changed the index; still
                // invalidate old row IDs below before reporting the failure.
                warn!("The FSEvents stream stopped");
                state.watcher = None;
                *watcher_stopped = true;
                break;
            }
            _ => break,
        };
        let events: Vec<_> = events
            .into_iter()
            .filter_map(|mut event| {
                if state.own_folders.iter().any(|folder| {
                    event.path == *folder || event.path.parent() == Some(folder.as_path())
                }) {
                    return None;
                }
                if state.event_root != state.root
                    && let Ok(suffix) = event.path.strip_prefix(&state.event_root)
                {
                    event.path = state.root.join(suffix);
                }
                Some(event)
            })
            .collect();
        state.processed_events += events.len() as u64;
        log_events(&mut state.events, &events);
        let history_done = events
            .iter()
            .any(|event| event.flag.contains(EventFlag::HistoryDone));
        match state.cache.plan_fs_events(events) {
            // Without paths to read, applying only records the event position.
            Ok(scan) if scan.is_empty() => {
                if let Some(scanned) = scan.scan(|| false) {
                    apply_scanned(state, scanned, changed);
                }
            }
            Ok(scan) => {
                state.walk = Some(start_walk(scan));
                walking = !finish_walk(state, deadline, deadline, changed);
            }
            Err(HandleFSEError::Rescan) => {
                stop_for_rescan(state, "an event requires it (logged just before)");
                *changed = true;
            }
            Err(HandleFSEError::Dropped) => {
                replay_dropped(state, changed);
                break;
            }
        }
        if history_done {
            state.replays = 0;
        }
    }
    walking
}

/// Replays in a row, before the history finishes replaying, after which events that
/// keep being dropped need a rescan.
const MAX_REPLAYS: u32 = 8;

/// macOS dropped events on their way to the app, as it does when thousands of
/// files change at once, but kept them in its event history. Watching again from
/// the last applied event replays them, including the rest of this batch, instead
/// of rescanning everything. A replay that applied nothing before events were
/// dropped again, or one burst that keeps dropping them, rescans.
fn replay_dropped(state: &mut State, changed: &mut bool) {
    let from = state.cache.last_event_id();
    if state.replay_from == Some(from) || state.replays >= MAX_REPLAYS {
        let reason = if state.replay_from == Some(from) {
            format!("events were dropped again before any after event {from} were applied")
        } else {
            format!("events were dropped {MAX_REPLAYS} times before the history replayed")
        };
        stop_for_rescan(state, &reason);
        *changed = true;
        return;
    }
    state.replay_from = Some(from);
    state.replays += 1;
    warn!(
        "Events were dropped; replaying from event {from} ({} of {MAX_REPLAYS})",
        state.replays
    );
    state.watcher = None;
    watch(state);
}

/// Runs a change to the index. A panic, such as a failure to grow the index's
/// memory, becomes a request for a full rescan instead of unwinding through the
/// engine lock, which would make every later call fail. Returns `None` after one.
pub(super) fn contain<T>(state: &mut State, change: impl FnOnce(&mut State) -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(|| change(&mut *state))) {
        Ok(value) => Some(value),
        Err(panic) => {
            let message = format!("a change to the index panicked: {}", panic_message(&*panic));
            stop_for_rescan(state, &message);
            None
        }
    }
}

/// Stops applying changes to an index that needs a full rescan, and reading sizes
/// and dates for it, since the rescan replaces it. The reason is logged, since the
/// app only learns that a rescan is needed.
fn stop_for_rescan(state: &mut State, reason: &str) {
    warn!("Full rescan needed: {reason}");
    state.watcher = None;
    state.walk = None;
    state.stalled.clear();
    state.applying = None;
    state.metadata.stop();
    state.needs_rescan = true;
}

/// The folder holding the checkpoint, as given and resolved. Events for it and the
/// files in it, such as the checkpoint and its temporary copy, are the app's own
/// writes. FSEvents reports resolved paths, so when the folder's path goes through
/// a symlink, only the resolved one keeps those saves from being indexed, which
/// would make the index unsaved again after every save.
fn own_folders(checkpoint: &Path) -> Vec<PathBuf> {
    let Some(folder) = checkpoint.parent() else {
        return vec![];
    };
    let mut folders = vec![folder.to_path_buf()];
    if let Ok(resolved) = folder.canonicalize()
        && resolved != folder
    {
        folders.push(resolved);
    }
    folders
}

/// # Safety
/// Valid serialized handle and a JSON array of absolute paths. Applies removals the
/// app made itself, such as moving files to the Trash, without waiting for FSEvents,
/// which later report them as no-ops. Old row IDs are invalidated on change.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_remove_paths(engine: *mut Engine, paths: *const c_char) -> Buffer {
    guarded(|| {
        let paths: Vec<PathBuf> =
            serde_json::from_str(&unsafe { text(paths)? }).map_err(|e| e.to_string())?;
        let engine = unsafe { engine.as_ref() }.ok_or("No index loaded")?;
        let mut state = engine
            .0
            .lock()
            .map_err(|_| "Engine faulted; reopen index")?;
        // A folder walk that is still running or being applied may have read
        // these paths already.
        if state.walk.is_some() || state.applying.is_some() {
            state.removed_during_walk.extend(paths.iter().cloned());
        }
        let changed = contain(&mut state, |state| remove_paths(state, paths)).unwrap_or(true);
        if changed {
            state.results.clear();
            state.generation = 0;
            state.dirty = true;
        }
        Ok(json!({"status":"ok", "changed":changed, "needs_rescan":state.needs_rescan}))
    })
}

/// # Safety
/// Valid UTF-8 root, JSON configuration arrays, request and writable output.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_scan(
    root: *const c_char,
    ignores: *const c_char,
    includes: *const c_char,
    patterns: *const c_char,
    request: *const Request,
    out: *mut *mut Engine,
) -> Buffer {
    guarded(|| {
        if out.is_null() {
            return Err("Missing engine output".into());
        }
        unsafe {
            *out = ptr::null_mut();
        }
        let root = PathBuf::from(unsafe { text(root)? });
        if !root.is_absolute() {
            return Err("Choose an absolute folder".into());
        }
        let ignores: Vec<PathBuf> =
            serde_json::from_str(&unsafe { text(ignores)? }).map_err(|e| e.to_string())?;
        let includes: Vec<PathBuf> =
            serde_json::from_str(&unsafe { text(includes)? }).map_err(|e| e.to_string())?;
        if ignores.iter().chain(&includes).any(|p| !p.is_absolute()) {
            return Err("Include and ignore paths must be absolute".into());
        }
        let patterns: Vec<String> =
            serde_json::from_str(&unsafe { text(patterns)? }).map_err(|e| e.to_string())?;
        fswalk::Exclusions::compile(&root, &patterns)?;
        let request = unsafe { request.as_ref() }.ok_or("Missing scan request")?;
        let token = request.0;
        let progress = request.1.clone();
        let start = Instant::now();
        let Some(scanned) = cancellable_scan(token, move || -> Result<_, String> {
            // Preflight may block too; every filesystem access belongs to this worker.
            if !root.is_dir() {
                return Err("Choose an existing folder".into());
            }
            let root = root.canonicalize().map_err(|e| e.to_string())?;
            let mut ignores: Vec<_> = ignores.into_iter().map(canonical_scope).collect();
            let includes: Vec<_> = includes.into_iter().map(canonical_scope).collect();
            if !ignores
                .iter()
                .any(|p| p == Path::new("/System/Volumes/Data"))
            {
                ignores.push("/System/Volumes/Data".into());
            }
            // Do not let blocked traversal occupy the search engine's Rayon pool.
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(walk_threads())
                .thread_name(|i| format!("everything-mac-native-walk-{i}"))
                .build()
                .map_err(|e| e.to_string())?;
            let exclusions = fswalk::Exclusions::compile(&root, &patterns)?;
            // Other volumes are left out unless an include path selects them.
            let volumes = search_cache::other_volumes(&root, &includes);
            let cache = pool.install(|| {
                let walk = WalkData::new(&root, &ignores, &includes, false, move || {
                    token.is_cancelled().is_none()
                })
                .with_exclusions(exclusions)
                .with_volumes(&volumes);
                with_scan_progress(&walk, &progress, || {
                    SearchCache::walk_fs_with_walk_data(&walk, &STOP)
                })
            });
            Ok(cache.map(|cache| (cache, root, ignores, includes)))
        })?
        else {
            return Ok(json!({"status":"cancelled"}));
        };
        let Some((cache, root, ignores, includes)) = scanned? else {
            return Ok(json!({"status":"cancelled"}));
        };
        let total = cache.get_total_files();
        let patterns = cache.exclusion_patterns().to_vec();
        unsafe {
            *out = Box::into_raw(Box::new(Engine(Arc::new(Mutex::new(State::new(
                cache,
                root.clone(),
            ))))));
        }
        Ok(
            json!({"status":"ok", "root":root, "total":total, "ignores":ignores, "includes":includes, "exclusion_patterns":patterns,
            "load_ms":start.elapsed().as_secs_f64()*1000.0}),
        )
    })
}

/// # Safety
/// Valid serialized engine; only its previously configured native checkpoint is written.
/// Periodic saves pass `include_events = false`: progress through FSEvents alone
/// is replayed on the next launch, so it is written only when quitting or switching.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_checkpoint(engine: *mut Engine, include_events: bool) -> Buffer {
    guarded(|| {
        let engine = unsafe { engine.as_ref() }.ok_or("No index loaded")?;
        let mut state = engine
            .0
            .lock()
            .map_err(|_| "Engine faulted; reopen index")?;
        let path = state
            .checkpoint
            .clone()
            .ok_or("No native checkpoint configured")?;
        if state.needs_rescan {
            return Err("Rescan required before saving index".into());
        }
        let unsaved = state.dirty || (include_events && state.events_dirty);
        if !unsaved && path.exists() {
            return Ok(json!({"status":"ok"}));
        }
        fs::create_dir_all(path.parent().ok_or("No checkpoint parent")?)
            .map_err(|e| e.to_string())?;
        // The folder may not have existed to be resolved when watching started.
        state.own_folders = own_folders(&path);
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))
            .map_err(|e| e.to_string())?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("Another instance is saving the native index".into());
        }
        let current_event_id = state.cache.last_event_id();
        let durable_event_id = state
            .stalled_from
            .map_or(current_event_id, |from| from.min(current_event_id));
        state
            .cache
            .flush_snapshot_to_file_at(&path, durable_event_id)
            .map_err(|e| format!("{e:#}"))?;
        state.dirty = false;
        // If clamped behind unresolved stalled work, keep events_dirty set so the
        // advanced cursor is saved once every stalled batch finishes applying.
        state.events_dirty = durable_event_id < current_event_id;
        Ok(json!({"status":"ok"}))
    })
}

/// # Safety
/// Valid handle and UTF-8 JSON sort descriptor (or null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_sort(engine: *mut Engine, sort: *const c_char) -> Buffer {
    guarded(|| {
        let sort: Option<sort::SortStatePayload> =
            serde_json::from_str(&unsafe { text(sort)? }).map_err(|e| e.to_string())?;
        let engine = unsafe { engine.as_ref() }.ok_or("No index loaded")?;
        let mut state = engine
            .0
            .lock()
            .map_err(|_| "Engine faulted; reopen index")?;
        state.sort = sort;
        Ok(json!({"status":"ok"}))
    })
}

/// Small selections also keep their paths, so their files stay selected when a
/// folder re-scan replaces the nodes. Larger selections keep only identities.
const PATH_FALLBACK_LIMIT: usize = 4096;

/// The node a retained selection entry refers to now: the same node while it
/// exists unchanged, otherwise whatever node is at its remembered path.
fn resolve_selected(state: &State, entry: usize) -> Option<NodeIdentity> {
    let identity = state.selection[entry];
    if state.selection_instance == state.cache.instance()
        && state.cache.is_current(identity)
        && state.cache.is_in_scope(identity.index())
    {
        return Some(identity);
    }
    let path = state.selection_paths.get(entry)?;
    state
        .cache
        .node_identity(state.cache.node_index_for_path(path)?)
}

/// # Safety
/// Valid serialized handle and JSON half-open ranges, plus complete cached paths
/// or null. Selections stay in Rust as fixed-size node identities, without paths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_select(
    engine: *mut Engine,
    generation: u64,
    ranges: *const c_char,
    cached: *const c_char,
) -> Buffer {
    guarded(|| {
        let ranges: Vec<[usize; 2]> =
            serde_json::from_str(&unsafe { text(ranges)? }).map_err(|e| e.to_string())?;
        let cached: Option<Vec<PathBuf>> =
            serde_json::from_str(&unsafe { text(cached)? }).map_err(|e| e.to_string())?;
        let engine = unsafe { engine.as_ref() }.ok_or("No index loaded")?;
        let mut state = engine
            .0
            .lock()
            .map_err(|_| "Engine faulted; reopen index")?;
        // An unsuccessful replacement must never leave the previous file actionable.
        state.selection.clear();
        state.selection_paths.clear();
        state.selection_positions.clear();
        state.selection_generation = None;
        state.selection_instance = state.cache.instance();
        let mut sample = Vec::new();
        if generation != state.generation {
            let Some(paths) = cached else {
                return Ok(json!({"status":"stale"}));
            };
            let mut seen = HashSet::new();
            for path in paths {
                if let Some(identity) = state
                    .cache
                    .node_index_for_path(&path)
                    .and_then(|id| state.cache.node_identity(id))
                    && seen.insert(identity)
                {
                    state.selection.push(identity);
                    if sample.len() < 128 {
                        sample.push(path.clone());
                    }
                    state.selection_paths.push(path);
                }
            }
            if state.selection.len() > PATH_FALLBACK_LIMIT {
                state.selection_paths.clear();
            }
        } else {
            if ranges
                .iter()
                .any(|[start, end]| start > end || *end > state.results.len())
            {
                return Err("Invalid selection range".into());
            }
            let mut positions: Vec<usize> = ranges
                .iter()
                .flat_map(|[start, end]| *start..*end)
                .collect();
            positions.sort_unstable();
            positions.dedup();
            let keep_paths = positions.len() <= PATH_FALLBACK_LIMIT;
            state.selection.reserve(positions.len());
            state.selection_positions.reserve(positions.len());
            for i in positions {
                let id = state.results[i];
                if !state.cache.is_in_scope(id) {
                    continue;
                }
                let Some(identity) = state.cache.node_identity(id) else {
                    continue;
                };
                if keep_paths || sample.len() < 128 {
                    let Some(path) = state.cache.node_path(id) else {
                        continue;
                    };
                    if sample.len() < 128 {
                        sample.push(path.clone());
                    }
                    if keep_paths {
                        state.selection_paths.push(path);
                    }
                }
                state.selection.push(identity);
                state.selection_positions.push(i);
            }
            state.selection_generation = Some(generation);
        }
        Ok(json!({"status":"ok","paths":sample,"selection_count":state.selection.len()}))
    })
}

/// # Safety
/// Valid serialized handle. Returns compact ranges, or paths for an explicit action.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_selected(engine: *mut Engine, generation: u64, paths: bool) -> Buffer {
    guarded(|| {
        let engine = unsafe { engine.as_ref() }.ok_or("No index loaded")?;
        let mut state = engine
            .0
            .lock()
            .map_err(|_| "Engine faulted; reopen index")?;
        if generation != state.generation {
            return Ok(json!({"status":"stale"}));
        }
        // Remap only after a new search or filesystem update. Repeated actions on
        // unchanged rows read only the selected positions, even in a broad query.
        if state.selection_generation != Some(generation) {
            // Mark surviving nodes in a bitset, then keep the result rows that hold
            // them. Identities need no paths; reused slots have new generations.
            let alive: Vec<SlabIndex> = (0..state.selection.len())
                .filter_map(|entry| {
                    resolve_selected(&state, entry).map(|identity| identity.index())
                })
                .collect();
            let words = alive.iter().map(|id| id.get() / 64 + 1).max().unwrap_or(0);
            let mut selected = vec![0u64; words];
            for id in &alive {
                selected[id.get() / 64] |= 1 << (id.get() % 64);
            }
            let is_selected = |id: &SlabIndex| {
                selected
                    .get(id.get() / 64)
                    .is_some_and(|word| word & (1 << (id.get() % 64)) != 0)
            };
            let mut selection = Vec::with_capacity(alive.len());
            let mut positions = Vec::with_capacity(alive.len());
            let matches = state.results.iter().enumerate().filter_map(|(row, id)| {
                if is_selected(id) && state.cache.is_in_scope(*id) {
                    state
                        .cache
                        .node_identity(*id)
                        .map(|identity| (row, identity))
                } else {
                    None
                }
            });
            // Each result ID occurs once. Stop as soon as every live selection is found.
            for (row, identity) in matches.take(alive.len()) {
                selection.push(identity);
                positions.push(row);
            }
            let selection_paths = if positions.len() <= PATH_FALLBACK_LIMIT {
                positions
                    .iter()
                    .map(|&i| state.cache.node_path(state.results[i]))
                    .collect::<Option<Vec<_>>>()
                    .unwrap_or_default()
            } else {
                vec![]
            };
            state.selection = selection;
            state.selection_positions = positions;
            state.selection_paths = selection_paths;
            state.selection_instance = state.cache.instance();
            state.selection_generation = Some(generation);
        }
        let mut ranges: Vec<[usize; 2]> = Vec::new();
        let mut selected_paths = Vec::new();
        for &i in &state.selection_positions {
            if (paths || selected_paths.len() < 128)
                && let Some(path) = state.cache.node_path(state.results[i])
            {
                selected_paths.push(path);
            }
            if let Some(last) = ranges.last_mut()
                && last[1] == i
            {
                last[1] = i + 1;
            } else {
                ranges.push([i, i + 1]);
            }
        }
        Ok(json!({"status":"ok","ranges":ranges,"paths":selected_paths,
            "selection_count":state.selection_positions.len()}))
    })
}

/// Resolve an explicit action from retained selection identities, not result rows.
/// `limit` bounds the paths returned (0 for all), such as for a Quick Look preview.
/// # Safety
/// Engine must be live and calls serialized. Reused slab slots must never target
/// a different path after filesystem events invalidate the displayed generation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_selection_paths(engine: *mut Engine, limit: usize) -> Buffer {
    guarded(|| {
        let engine = unsafe { engine.as_ref() }.ok_or("No index loaded")?;
        let state = engine
            .0
            .lock()
            .map_err(|_| "Engine faulted; reopen index")?;
        let count = match limit {
            0 => state.selection.len(),
            limit => limit.min(state.selection.len()),
        };
        let paths = (0..count)
            .map(|entry| {
                resolve_selected(&state, entry)
                    .and_then(|identity| state.cache.node_path(identity.index()))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or(SELECTION_MOVED)?;
        Ok(json!({"status":"ok", "paths":paths}))
    })
}

const SELECTION_MOVED: &str =
    "One or more selected files moved or disappeared. Select the remaining files again.";

/// Paths of the selected items that no selected folder holds, for moving to the
/// Trash, which moves a folder with everything in it. When `limit > 0` and more
/// than `limit` top-level items are selected, returns only `selection_count` so
/// callers can ask for confirmation before materializing all paths.
/// # Safety
/// Engine must be live and calls serialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_selection_top_paths(engine: *mut Engine, limit: usize) -> Buffer {
    guarded(|| {
        let engine = unsafe { engine.as_ref() }.ok_or("No index loaded")?;
        let state = engine
            .0
            .lock()
            .map_err(|_| "Engine faulted; reopen index")?;
        let selected = (0..state.selection.len())
            .map(|entry| resolve_selected(&state, entry).map(|identity| identity.index()))
            .collect::<Option<Vec<_>>>()
            .ok_or(SELECTION_MOVED)?;
        let set: HashSet<SlabIndex> = selected.iter().copied().collect();
        let top: Vec<SlabIndex> = selected
            .into_iter()
            .filter(|&index| {
                let mut node = index;
                while let Some(parent) = state.cache.node_parent(node) {
                    if set.contains(&parent) {
                        return false;
                    }
                    node = parent;
                }
                true
            })
            .collect();
        if limit > 0 && top.len() > limit {
            return Ok(json!({"status":"ok", "selection_count":top.len()}));
        }
        let paths = top
            .into_iter()
            .map(|index| state.cache.node_path(index))
            .collect::<Option<Vec<_>>>()
            .ok_or(SELECTION_MOVED)?;
        Ok(json!({"status":"ok", "paths":paths, "selection_count":paths.len()}))
    })
}

/// # Safety
/// Distinct valid serialized handles; move only stable paths across a rescan.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_transfer_selection(from: *mut Engine, to: *mut Engine) -> Buffer {
    guarded(|| {
        if from == to {
            return Err("Selection transfer requires different engines".into());
        }
        if let Some(old) = unsafe { from.as_ref() } {
            let new = unsafe { to.as_ref() }.ok_or("No destination engine")?;
            let mut new = new.0.lock().map_err(|_| "New engine faulted")?;
            // A panic while the old engine was locked, such as in a search during the
            // rescan, may have left its index inconsistent. The rescan replaces it, so
            // keep the rescan and select nothing rather than discarding it.
            let (paths, checkpoint, own_folders) = match old.0.lock() {
                Ok(mut old) => {
                    let paths: Vec<PathBuf> = (0..old.selection.len())
                        .filter_map(|entry| {
                            resolve_selected(&old, entry)
                                .and_then(|identity| old.cache.node_path(identity.index()))
                        })
                        .collect();
                    old.selection.clear();
                    old.selection_paths.clear();
                    old.selection_positions.clear();
                    old.selection_generation = None;
                    (paths, old.checkpoint.clone(), old.own_folders.clone())
                }
                Err(_) => (Vec::new(), None, Vec::new()),
            };
            // Carry native checkpoint configuration into the replacement handle
            // atomically so quitting before `cn_watch` runs still saves the rescan.
            if new.checkpoint.is_none()
                && let Some(checkpoint) = checkpoint
            {
                new.checkpoint = Some(checkpoint);
                new.own_folders = own_folders;
            }
            new.selection.clear();
            new.selection_paths.clear();
            // Only files found in the new index stay selected.
            for path in paths {
                if let Some(identity) = new
                    .cache
                    .node_index_for_path(&path)
                    .and_then(|id| new.cache.node_identity(id))
                {
                    new.selection.push(identity);
                    new.selection_paths.push(path);
                }
            }
            if new.selection.len() > PATH_FALLBACK_LIMIT {
                new.selection_paths.clear();
            }
            new.selection_instance = new.cache.instance();
            new.selection_positions.clear();
            new.selection_generation = None;
        }
        Ok(json!({"status":"ok"}))
    })
}

/// Validate patterns without starting a scan or touching the filesystem.
/// # Safety
/// Patterns must be a NUL-terminated UTF-8 JSON string array.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cn_validate_exclusions(patterns: *const c_char) -> Buffer {
    guarded(|| {
        let patterns: Vec<String> =
            serde_json::from_str(&unsafe { text(patterns)? }).map_err(|e| e.to_string())?;
        fswalk::Exclusions::compile(Path::new("/"), &patterns)?;
        Ok(json!({"status":"ok"}))
    })
}
