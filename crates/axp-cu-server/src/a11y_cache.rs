//! Single-flight accessibility tree cache with bounded history and proactive invalidation.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axp_cu_core::{
    A11yEvent, A11yFilter, A11yReader, A11ySnapshot, CompactA11ySnapshot, CuResult,
    compact_a11y_snapshot, hash_a11y_snapshot,
};

const MAX_HISTORY: usize = 16;

/// Age after which a snapshot is read again even if nothing invalidated it.
///
/// Platforms do not report every change: a moved window, or text an
/// application updates by itself, may not produce an event.
const MAX_SNAPSHOT_AGE: Duration = Duration::from_secs(1);

/// Cached accessibility snapshot pair (raw and compact) with sequence number and content hash.
#[derive(Debug, Clone)]
pub struct CachedA11y {
    /// Monotonically increasing sequence number for distinct accessibility tree contents.
    pub seq: u64,
    /// 64-bit FNV-1a hash of the compact snapshot.
    pub hash: u64,
    /// Raw accessibility snapshot returned by the backend.
    pub raw: Arc<A11ySnapshot>,
    /// Filtered, compact accessibility snapshot with stable node IDs.
    pub compact: Arc<CompactA11ySnapshot>,
}

struct A11yCacheState {
    next_seq: u64,
    captured_gen: u64,
    history: VecDeque<CachedA11y>,
    last_refresh_completed: Option<std::time::Instant>,
}

impl A11yCacheState {
    /// Returns `true` if the latest snapshot covers `target_gen` and is recent enough to serve.
    fn is_fresh(&self, target_gen: u64, max_age: Duration) -> bool {
        self.captured_gen >= target_gen && !self.is_old(max_age)
    }

    fn is_old(&self, max_age: Duration) -> bool {
        self.last_refresh_completed
            .is_none_or(|at| at.elapsed() >= max_age)
    }
}

/// Single-flight accessibility snapshot cache with bounded history and proactive invalidation.
pub struct A11yCache<B> {
    backend: Arc<B>,
    refresh_lock: tokio::sync::Mutex<()>,
    state: RwLock<A11yCacheState>,
    invalidation_gen: AtomicU64,
    filter: A11yFilter,
    seq_tx: tokio::sync::watch::Sender<u64>,
    max_age: Duration,
}

impl<B> A11yCache<B> {
    /// Creates a new empty accessibility cache backed by `backend` with [`A11yFilter::default`].
    #[must_use]
    pub fn new(backend: Arc<B>) -> Self {
        Self::with_filter(backend, A11yFilter::default())
    }

    /// Creates a new empty accessibility cache backed by `backend` with a custom [`A11yFilter`].
    #[must_use]
    pub fn with_filter(backend: Arc<B>, filter: A11yFilter) -> Self {
        let (seq_tx, _) = tokio::sync::watch::channel(0);
        Self {
            backend,
            refresh_lock: tokio::sync::Mutex::new(()),
            state: RwLock::new(A11yCacheState {
                next_seq: 1,
                captured_gen: 0,
                history: VecDeque::with_capacity(MAX_HISTORY),
                last_refresh_completed: None,
            }),
            invalidation_gen: AtomicU64::new(1),
            filter,
            seq_tx,
            max_age: MAX_SNAPSHOT_AGE,
        }
    }

    /// Sets another age limit, for tests that must not depend on how fast the machine is.
    #[cfg(test)]
    pub(crate) fn with_max_age(mut self, max_age: Duration) -> Self {
        self.max_age = max_age;
        self
    }

    /// Subscribes to sequence number updates whenever a new accessibility snapshot is published.
    #[must_use]
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.seq_tx.subscribe()
    }

    fn fresh_snapshot(&self, target_gen: u64) -> Option<CachedA11y> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state
            .is_fresh(target_gen, self.max_age)
            .then(|| state.history.back().cloned())
            .flatten()
    }

    /// Synchronously returns the latest cached snapshot if it is fresh for the current generation.
    #[must_use]
    pub fn try_get_fresh(&self) -> Option<CachedA11y> {
        let target_gen = self.invalidation_gen.load(Ordering::Acquire);
        self.fresh_snapshot(target_gen)
    }

    /// Looks up a previously captured snapshot by sequence number in bounded history.
    #[must_use]
    pub fn snapshot_by_seq(&self, seq: u64) -> Option<CachedA11y> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state
            .history
            .iter()
            .rfind(|entry| entry.seq == seq)
            .cloned()
    }

    /// Returns the sequence number of the latest cached snapshot, or `0` if empty.
    #[must_use]
    pub fn latest_seq(&self) -> u64 {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state.history.back().map_or(0, |entry| entry.seq)
    }

    /// Returns the sequence number of the latest cached snapshot if it is still
    /// fresh for the current invalidation generation.
    #[must_use]
    pub fn latest_fresh_seq(&self) -> Option<u64> {
        let target_gen = self.invalidation_gen.load(Ordering::Acquire);
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state
            .is_fresh(target_gen, self.max_age)
            .then(|| state.history.back().map(|entry| entry.seq))
            .flatten()
    }

    /// Returns `true` if nothing invalidated the latest snapshot but it is too old to serve.
    #[must_use]
    pub fn is_only_old(&self) -> bool {
        let target_gen = self.invalidation_gen.load(Ordering::Acquire);
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state.captured_gen >= target_gen && state.is_old(self.max_age)
    }

    /// Returns `true` if a refresh is currently in progress.
    #[cfg(test)]
    fn is_refreshing(&self) -> bool {
        self.refresh_lock.try_lock().is_err()
    }

    /// Returns the timestamp when the most recent refresh completed, if any.
    #[must_use]
    pub fn last_refresh_completed(&self) -> Option<std::time::Instant> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state.last_refresh_completed
    }
}

impl<B: A11yReader + Send + Sync + 'static> A11yCache<B> {
    /// Returns the current cached snapshot or refreshes once if empty, dirty, or too old.
    ///
    /// Concurrent callers share a single-flight lock so at most one backend
    /// `read_a11y()` executes for a dirty generation.
    pub async fn get_or_refresh(&self) -> CuResult<CachedA11y> {
        if let Some(entry) = self.try_get_fresh() {
            return Ok(entry);
        }
        self.refresh_inner().await
    }

    /// Marks the cache dirty without spawning a background prefetch.
    pub fn invalidate(&self) {
        self.invalidation_gen.fetch_add(1, Ordering::AcqRel);
    }

    /// Marks the cache dirty and spawns a background prefetch when running on a
    /// multi-threaded Tokio runtime.
    pub fn invalidate_and_prefetch(self: &Arc<Self>) {
        self.invalidate();
        if let Ok(handle) = tokio::runtime::Handle::try_current()
            && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            let this = Arc::clone(self);
            handle.spawn(async move {
                let _ = this.get_or_refresh().await;
            });
        }
    }

    async fn refresh_inner(&self) -> CuResult<CachedA11y> {
        let _guard = self.refresh_lock.lock().await;
        // Snapshot generation before capturing: concurrent readers wait until
        // captured_gen advances, and mid-capture invalidations bump invalidation_gen
        // past capture_gen so they are never lost.
        let capture_gen = self.invalidation_gen.load(Ordering::Acquire);
        if let Some(entry) = self.fresh_snapshot(capture_gen) {
            return Ok(entry);
        }

        let raw = self.backend.read_a11y().await?;
        let compact = compact_a11y_snapshot(&raw, self.filter);
        let hash = hash_a11y_snapshot(&compact);

        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.captured_gen = state.captured_gen.max(capture_gen);
        state.last_refresh_completed = Some(std::time::Instant::now());
        if let Some(prev) = state
            .history
            .back()
            .filter(|p| p.hash == hash && p.compact.content_eq(&compact) && *p.raw == raw)
        {
            return Ok(prev.clone());
        }

        let seq = state.next_seq;
        state.next_seq = state.next_seq.saturating_add(1);
        let entry = CachedA11y {
            seq,
            hash,
            raw: Arc::new(raw),
            compact: Arc::new(compact),
        };
        if state.history.len() >= MAX_HISTORY {
            state.history.pop_front();
        }
        state.history.push_back(entry.clone());
        drop(state);
        let _ = self.seq_tx.send(seq);
        Ok(entry)
    }
}

/// Quiet period that coalesces a burst of accessibility events into one refresh.
const PUSH_DEBOUNCE: Duration = Duration::from_millis(120);
/// Minimum gap between a completed refresh and the next push-driven refresh.
const PUSH_COOLDOWN: Duration = Duration::from_millis(450);
/// Upper bound for the cooldown while refreshes keep finding an unchanged tree.
const PUSH_COOLDOWN_MAX: Duration = Duration::from_millis(900);

/// Refreshes `cache` whenever the OS reports accessibility changes on `events`.
///
/// Events that arrive during a refresh or its cooldown are deferred, never dropped:
/// the last event of a burst may be the only signal that a window opened or closed.
/// Reading the tree can itself emit events on some platforms, so the cooldown doubles
/// while push-driven refreshes find nothing new and resets once the tree changes.
pub(crate) async fn refresh_on_push_events<B: A11yReader + Send + Sync + 'static>(
    mut events: tokio::sync::mpsc::Receiver<A11yEvent>,
    cache: Arc<A11yCache<B>>,
) {
    let mut cooldown = PUSH_COOLDOWN;
    while events.recv().await.is_some() {
        loop {
            tokio::select! {
                biased;
                recv = events.recv() => {
                    if recv.is_none() {
                        return;
                    }
                }
                () = tokio::time::sleep(PUSH_DEBOUNCE) => break,
            }
        }

        if let Some(last) = cache.last_refresh_completed() {
            tokio::time::sleep(cooldown.saturating_sub(last.elapsed())).await;
        }
        // The refresh below covers everything reported so far.
        while events.try_recv().is_ok() {}

        let seq_before = cache.latest_seq();
        // Invalidating also covers a refresh already in flight: it captured an older
        // generation, so `get_or_refresh` waits for it and then reads the tree again.
        cache.invalidate();
        let _ = cache.get_or_refresh().await;
        cooldown = if cache.latest_seq() == seq_before {
            (cooldown * 2).min(PUSH_COOLDOWN_MAX)
        } else {
            PUSH_COOLDOWN
        };
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axp_cu_core::{
        A11yEvent, A11yEventKind, A11yNode, A11yReader, A11ySnapshot, BoxFuture, CuResult,
    };
    use tokio::sync::Notify;

    use super::{A11yCache, MAX_HISTORY, refresh_on_push_events};

    struct MockA11y {
        snapshot: Mutex<A11ySnapshot>,
        reads: AtomicUsize,
        delay: Duration,
    }

    impl MockA11y {
        fn new(snapshot: A11ySnapshot) -> Self {
            Self {
                snapshot: Mutex::new(snapshot),
                reads: AtomicUsize::new(0),
                delay: Duration::ZERO,
            }
        }

        fn with_delay(snapshot: A11ySnapshot, delay: Duration) -> Self {
            Self {
                snapshot: Mutex::new(snapshot),
                reads: AtomicUsize::new(0),
                delay,
            }
        }

        fn set_snapshot(&self, snapshot: A11ySnapshot) {
            *self.snapshot.lock().expect("mock snapshot lock") = snapshot;
        }

        fn read_count(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    impl A11yReader for MockA11y {
        fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
            Box::pin(async move {
                self.reads.fetch_add(1, Ordering::SeqCst);
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                Ok(self.snapshot.lock().expect("mock snapshot lock").clone())
            })
        }
    }

    fn snap_with_button(label: &str) -> A11ySnapshot {
        A11ySnapshot {
            nodes: vec![A11yNode {
                role: "push-button".to_string(),
                name: label.to_string(),
                text: String::new(),
                x: 10,
                y: 20,
                w: 80,
                h: 30,
                editable: false,
                focused: false,
            }],
            truncated: false,
        }
    }

    #[tokio::test]
    async fn change_without_an_event_is_visible_once_the_snapshot_is_old() {
        let backend = Arc::new(MockA11y::new(snap_with_button("Working")));
        let cache = A11yCache::new(Arc::clone(&backend));
        let first = cache.get_or_refresh().await.expect("initial read");

        backend.set_snapshot(snap_with_button("Finished"));
        tokio::time::sleep(Duration::from_millis(1100)).await;

        assert!(cache.is_only_old());
        assert!(cache.try_get_fresh().is_none(), "old snapshot served");
        let second = cache.get_or_refresh().await.expect("read after a pause");
        assert_eq!(second.raw.nodes[0].name, "Finished");
        assert!(second.seq > first.seq);
    }

    #[tokio::test]
    async fn warm_sync_fast_path_returns_fresh_without_backend_call() {
        let backend = Arc::new(MockA11y::new(snap_with_button("Save")));
        let cache = A11yCache::new(Arc::clone(&backend)).with_max_age(Duration::MAX);

        assert!(cache.try_get_fresh().is_none());
        assert_eq!(cache.latest_seq(), 0);

        let first = cache.get_or_refresh().await.expect("initial read");
        assert_eq!(first.seq, 1);
        assert_eq!(backend.read_count(), 1);

        let warm = cache.try_get_fresh().expect("warm cache hit");
        assert_eq!(warm.seq, 1);
        assert_eq!(warm.compact.nodes.len(), 1);
        assert_eq!(backend.read_count(), 1);
    }

    #[tokio::test]
    async fn single_flight_coalesces_eight_parallel_calls_into_one_read() {
        let backend = Arc::new(MockA11y::with_delay(
            snap_with_button("Run"),
            Duration::from_millis(30),
        ));
        let cache = Arc::new(A11yCache::new(Arc::clone(&backend)).with_max_age(Duration::MAX));

        let mut tasks = Vec::new();
        for _ in 0..8 {
            let c = Arc::clone(&cache);
            tasks.push(tokio::spawn(async move {
                c.get_or_refresh().await.expect("coalesced read")
            }));
        }

        for task in tasks {
            let entry = task.await.expect("task join");
            assert_eq!(entry.seq, 1);
        }
        assert_eq!(backend.read_count(), 1);
    }

    #[tokio::test]
    async fn seq_stays_stable_when_unchanged_and_bumps_when_changed() {
        let backend = Arc::new(MockA11y::new(snap_with_button("Open")));
        let cache = Arc::new(A11yCache::new(Arc::clone(&backend)).with_max_age(Duration::MAX));

        let first = cache.get_or_refresh().await.expect("first read");
        assert_eq!(first.seq, 1);

        // Invalidate without changing content: backend is re-read, seq stays 1.
        cache.invalidate_and_prefetch();
        for _ in 0..50 {
            if backend.read_count() >= 2 && cache.try_get_fresh().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let same = cache.get_or_refresh().await.expect("unchanged read");
        assert_eq!(same.seq, 1);
        assert!(backend.read_count() >= 2);

        // Mutate content and invalidate: seq bumps to 2.
        backend.set_snapshot(snap_with_button("Close"));
        let reads_before = backend.read_count();
        cache.invalidate_and_prefetch();
        for _ in 0..50 {
            if backend.read_count() > reads_before
                && cache.try_get_fresh().is_some_and(|e| e.seq == 2)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let changed = cache.get_or_refresh().await.expect("changed read");
        assert_eq!(changed.seq, 2);
        assert_eq!(changed.compact.nodes[0].name, "Close");
    }

    struct GatedA11y {
        reads: AtomicUsize,
        first_entered: Arc<Notify>,
        release_first: Arc<Notify>,
    }

    impl A11yReader for GatedA11y {
        fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
            Box::pin(async move {
                let n = self.reads.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    self.first_entered.notify_one();
                    self.release_first.notified().await;
                    Ok(snap_with_button("Stale"))
                } else {
                    Ok(snap_with_button("Fresh"))
                }
            })
        }
    }

    #[tokio::test]
    async fn mid_capture_invalidation_is_not_lost() {
        let first_entered = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let backend = Arc::new(GatedA11y {
            reads: AtomicUsize::new(0),
            first_entered: Arc::clone(&first_entered),
            release_first: Arc::clone(&release_first),
        });
        let cache = Arc::new(A11yCache::new(Arc::clone(&backend)).with_max_age(Duration::MAX));

        let c1 = Arc::clone(&cache);
        let first_task = tokio::spawn(async move { c1.get_or_refresh().await });

        // Wait until first capture is in-flight, then invalidate mid-capture.
        first_entered.notified().await;
        cache.invalidate_and_prefetch();
        release_first.notify_one();

        let first = first_task
            .await
            .expect("first task join")
            .expect("first capture");
        assert_eq!(first.compact.nodes[0].name, "Stale");

        // Wait for the post-invalidation refresh to settle and verify Fresh wins.
        for _ in 0..50 {
            if cache
                .try_get_fresh()
                .is_some_and(|e| e.compact.nodes[0].name == "Fresh")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let latest = cache
            .get_or_refresh()
            .await
            .expect("post-invalidation read");
        assert_eq!(latest.seq, 2);
        assert_eq!(latest.compact.nodes[0].name, "Fresh");
    }

    #[tokio::test]
    async fn bounded_history_evicts_oldest_entries_beyond_max_history() {
        let backend = Arc::new(MockA11y::new(snap_with_button("Btn-0")));
        let cache = Arc::new(A11yCache::new(Arc::clone(&backend)).with_max_age(Duration::MAX));

        let total = MAX_HISTORY + 4;
        for i in 1..=total {
            backend.set_snapshot(snap_with_button(&format!("Btn-{i}")));
            cache.invalidation_gen.fetch_add(1, Ordering::AcqRel);
            let entry = cache.get_or_refresh().await.expect("capture");
            assert_eq!(entry.seq, i as u64);
        }

        // Oldest 4 entries were evicted.
        for evicted in 1..=4u64 {
            assert!(cache.snapshot_by_seq(evicted).is_none());
        }
        // Latest MAX_HISTORY entries remain accessible.
        for kept in 5..=(total as u64) {
            let entry = cache
                .snapshot_by_seq(kept)
                .expect("recent snapshot retained");
            assert_eq!(entry.seq, kept);
            assert_eq!(entry.compact.nodes[0].name, format!("Btn-{kept}"));
        }
    }

    #[tokio::test]
    async fn last_refresh_completed_tracks_initial_none_and_post_refresh_some() {
        let backend = Arc::new(MockA11y::new(snap_with_button("Btn-0")));
        let cache = A11yCache::new(backend);

        assert!(cache.last_refresh_completed().is_none());
        assert!(!cache.is_refreshing());

        let _ = cache.get_or_refresh().await.expect("initial refresh");
        assert!(cache.last_refresh_completed().is_some());
        assert!(!cache.is_refreshing());
    }

    fn window_event() -> A11yEvent {
        A11yEvent {
            kind: A11yEventKind::WindowActivated,
            timestamp_ms: 0,
            app_name: None,
            detail: None,
        }
    }

    async fn wait_for_seq(cache: &A11yCache<MockA11y>, seq: u64) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while cache.latest_seq() != seq {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("push event must refresh the cache");
    }

    #[tokio::test]
    async fn push_event_during_cooldown_is_deferred_not_dropped() {
        let backend = Arc::new(MockA11y::new(snap_with_button("Before")));
        let cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let task = tokio::spawn(refresh_on_push_events(rx, Arc::clone(&cache)));

        cache.get_or_refresh().await.expect("initial read");
        // A window opens right after that refresh and nothing else happens afterwards.
        backend.set_snapshot(snap_with_button("After"));
        tx.send(window_event()).await.expect("send event");

        wait_for_seq(&cache, 2).await;
        let entry = cache.get_or_refresh().await.expect("cached read");
        assert_eq!(entry.raw.nodes[0].name, "After");

        drop(tx);
        task.await.expect("refresh task ends with its event source");
    }

    #[tokio::test]
    async fn push_event_during_refresh_is_deferred_not_dropped() {
        let backend = Arc::new(MockA11y::with_delay(
            snap_with_button("Before"),
            Duration::from_millis(300),
        ));
        let cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let _task = tokio::spawn(refresh_on_push_events(rx, Arc::clone(&cache)));

        let reader = Arc::clone(&cache);
        let in_flight = tokio::spawn(async move { reader.get_or_refresh().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        tx.send(window_event()).await.expect("send event");

        in_flight.await.expect("join").expect("in-flight read");
        backend.set_snapshot(snap_with_button("After"));
        wait_for_seq(&cache, 2).await;
    }

    #[tokio::test]
    async fn self_triggered_push_events_back_off() {
        let backend = Arc::new(MockA11y::new(snap_with_button("Same")));
        let cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let _task = tokio::spawn(refresh_on_push_events(rx, Arc::clone(&cache)));

        // Emulate a backend whose every read emits another event.
        let mut seen = 0;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        tx.send(window_event()).await.expect("send event");
        while std::time::Instant::now() < deadline {
            if backend.read_count() > seen {
                seen = backend.read_count();
                tx.send(window_event()).await.expect("send event");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(backend.read_count() <= 4, "{} reads", backend.read_count());
    }
}
