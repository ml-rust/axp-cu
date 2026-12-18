//! Thread-safe single-slot model cache with zero-syscall raw-key fast path,
//! peak-memory eviction, generation-fenced `clear()`, and poison recovery.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use axp_cu_core::CuResult;

#[allow(dead_code)]
pub(crate) fn canonical_model_key(model_dir: impl AsRef<Path>) -> PathBuf {
    let model_dir = model_dir.as_ref();
    std::fs::canonicalize(model_dir).unwrap_or_else(|_| model_dir.to_path_buf())
}

struct CacheEntry<T> {
    raw_key: PathBuf,
    canonical_key: PathBuf,
    value: Arc<T>,
}

struct CacheState<T> {
    generation: u64,
    entry: Option<CacheEntry<T>>,
}

/// Process-wide single-slot cache for loaded neural model runtimes.
///
/// Strict lock ordering: `load_gate` -> `slot`. `clear()` acquires `slot` only,
/// never `load_gate`. Both locks recover from poison via
/// [`PoisonError::into_inner`].
#[allow(dead_code)]
pub(crate) struct SingleSlotCache<T> {
    load_gate: Mutex<()>,
    slot: RwLock<CacheState<T>>,
}

impl<T> SingleSlotCache<T> {
    #[allow(dead_code)]
    pub(crate) const fn new() -> Self {
        Self {
            load_gate: Mutex::new(()),
            slot: RwLock::new(CacheState {
                generation: 0,
                entry: None,
            }),
        }
    }

    /// Zero-syscall raw-key fast-path lookup.
    #[allow(dead_code)]
    pub(crate) fn get_fast_raw(&self, model_dir: impl AsRef<Path>) -> Option<Arc<T>> {
        let model_dir = model_dir.as_ref();
        let state = self.slot.read().unwrap_or_else(PoisonError::into_inner);
        let entry = state.entry.as_ref()?;
        if entry.raw_key == model_dir {
            Some(Arc::clone(&entry.value))
        } else {
            None
        }
    }

    /// Returns the cached entry matching `model_dir` or loads a replacement.
    #[allow(dead_code)]
    pub(crate) fn get_or_load<F>(&self, model_dir: impl AsRef<Path>, load: F) -> CuResult<Arc<T>>
    where
        F: FnOnce(&Path) -> CuResult<T>,
    {
        self.get_or_load_if(model_dir, |_| true, load)
    }

    /// Returns the cached entry matching `model_dir` and `predicate`, or loads
    /// a replacement after evicting the previous entry outside the write lock.
    /// `predicate` runs under `slot.read()` and must be cheap and non-reentrant.
    pub(crate) fn get_or_load_if<P, F>(
        &self,
        model_dir: impl AsRef<Path>,
        predicate: P,
        load: F,
    ) -> CuResult<Arc<T>>
    where
        P: Fn(&T) -> bool,
        F: FnOnce(&Path) -> CuResult<T>,
    {
        let model_dir = model_dir.as_ref();

        // Hot-hit path: zero syscalls, read lock only.
        {
            let state = self.slot.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entry.as_ref()
                && entry.raw_key == model_dir
                && predicate(&entry.value)
            {
                return Ok(Arc::clone(&entry.value));
            }
        }

        // Canonicalize outside any lock.
        let canonical_key = canonical_model_key(model_dir);

        // Re-check canonical key before taking load_gate.
        {
            let state = self.slot.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entry.as_ref()
                && entry.canonical_key == canonical_key
                && predicate(&entry.value)
            {
                return Ok(Arc::clone(&entry.value));
            }
        }

        // Serialize cold loads.
        let _gate = self
            .load_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        // Double-check under load_gate in case another thread just populated the slot.
        {
            let state = self.slot.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entry.as_ref()
                && entry.canonical_key == canonical_key
                && predicate(&entry.value)
            {
                return Ok(Arc::clone(&entry.value));
            }
        }

        // Evict the previous entry before invoking `load` so peak RAM/VRAM
        // never holds two full checkpoints simultaneously, and drop outside the lock.
        let (prev, gen_before) = {
            let mut state = self.slot.write().unwrap_or_else(PoisonError::into_inner);
            (state.entry.take(), state.generation)
        };
        drop(prev);

        // Run loader with `slot` unlocked (`load_gate` held).
        let loaded = Arc::new(load(model_dir)?);

        // Generation-fenced store: skip storing if `clear()` ran during `load`.
        let mut state = self.slot.write().unwrap_or_else(PoisonError::into_inner);
        if state.generation == gen_before {
            state.entry = Some(CacheEntry {
                raw_key: model_dir.to_path_buf(),
                canonical_key,
                value: Arc::clone(&loaded),
            });
        }
        Ok(loaded)
    }

    /// Evicts the cached entry and advances `generation` to fence in-flight loads.
    #[allow(dead_code)]
    pub(crate) fn clear(&self) {
        let prev = {
            let mut state = self.slot.write().unwrap_or_else(PoisonError::into_inner);
            state.generation = state.generation.wrapping_add(1);
            state.entry.take()
        };
        drop(prev);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    use super::*;

    #[test]
    fn canonical_model_key_normalizes_and_falls_back_without_panic() {
        let base = std::env::temp_dir().join("axp_cu_voice_cache_key_norm_test");
        let sub = base.join("sub");
        std::fs::create_dir_all(&sub).expect("create temp dir");

        let direct = base.to_string_lossy().into_owned();
        let dotdot = sub.join("..").to_string_lossy().into_owned();
        assert_eq!(canonical_model_key(&direct), canonical_model_key(&dotdot));

        let missing = "/nonexistent/axp_cu_voice_model_dir_missing";
        assert_eq!(canonical_model_key(missing), PathBuf::from(missing));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn raw_key_fast_hit_and_get_fast_raw() {
        let cache = SingleSlotCache::<usize>::new();
        let path = Path::new("/virtual/model_raw");
        assert!(cache.get_fast_raw(path).is_none());

        let loaded = cache.get_or_load(path, |_| Ok(42)).expect("load");
        let fast = cache.get_fast_raw(path).expect("raw fast hit");
        assert!(Arc::ptr_eq(&loaded, &fast));
        assert!(cache.get_fast_raw("/virtual/other").is_none());
    }

    #[test]
    fn single_slot_cache_reuses_canonical_key_evicts_on_switch_and_recovers_poison() {
        let base = std::env::temp_dir().join("axp_cu_voice_single_slot_cache_test");
        let dir_a = base.join("model_a");
        let dir_a_sub = dir_a.join("sub");
        let dir_b = base.join("model_b");
        std::fs::create_dir_all(&dir_a_sub).expect("create dir_a/sub");
        std::fs::create_dir_all(&dir_b).expect("create dir_b");

        let cache = SingleSlotCache::<usize>::new();
        let loads = AtomicUsize::new(0);

        let a1 = cache
            .get_or_load(&dir_a, |_| Ok(loads.fetch_add(1, Ordering::Relaxed) + 1))
            .expect("load model_a");
        assert_eq!(*a1, 1);
        assert_eq!(loads.load(Ordering::Relaxed), 1);

        let a1_via_dotdot = cache
            .get_or_load(dir_a_sub.join(".."), |_| {
                Ok(loads.fetch_add(1, Ordering::Relaxed) + 1)
            })
            .expect("hit cache via non-canonical path");
        assert!(Arc::ptr_eq(&a1, &a1_via_dotdot));
        assert_eq!(loads.load(Ordering::Relaxed), 1);

        let weak_a = Arc::downgrade(&a1);
        drop(a1);
        drop(a1_via_dotdot);

        let b1 = cache
            .get_or_load(&dir_b, |_| Ok(loads.fetch_add(1, Ordering::Relaxed) + 1))
            .expect("switch to model_b");
        assert_eq!(*b1, 2);
        assert_eq!(loads.load(Ordering::Relaxed), 2);
        assert!(
            weak_a.upgrade().is_none(),
            "switching models must free old entry"
        );

        let weak_b = Arc::downgrade(&b1);
        drop(b1);
        cache.clear();
        assert!(weak_b.upgrade().is_none(), "clear must free cached entry");

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cache.get_or_load(&dir_a, |_| -> CuResult<usize> {
                panic!("simulated loader panic");
            });
        }));

        let recovered = cache
            .get_or_load(&dir_a, |_| Ok(loads.fetch_add(1, Ordering::Relaxed) + 1))
            .expect("recover from poisoned cache mutex");
        assert_eq!(*recovered, 3);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn predicate_mismatch_reloads_and_evicts() {
        let cache = SingleSlotCache::<usize>::new();
        let path = Path::new("/virtual/model_pred");

        let v1 = cache
            .get_or_load_if(path, |&v| v == 1, |_| Ok(1))
            .expect("load v1");
        assert_eq!(*v1, 1);

        let v1_hit = cache
            .get_or_load_if(path, |&v| v == 1, |_| Ok(99))
            .expect("hit v1");
        assert!(Arc::ptr_eq(&v1, &v1_hit));

        let weak_v1 = Arc::downgrade(&v1);
        drop(v1);
        drop(v1_hit);

        let v2 = cache
            .get_or_load_if(path, |&v| v == 2, |_| Ok(2))
            .expect("reload v2 on predicate mismatch");
        assert_eq!(*v2, 2);
        assert!(weak_v1.upgrade().is_none(), "old entry must be evicted");
    }

    #[test]
    fn concurrent_clear_generation_fences_in_flight_load() {
        let cache = Arc::new(SingleSlotCache::<usize>::new());
        let path = PathBuf::from("/virtual/model_race");
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let cache_loader = Arc::clone(&cache);
        let path_loader = path.clone();
        let handle = std::thread::spawn(move || {
            cache_loader
                .get_or_load(&path_loader, |_| {
                    entered_tx.send(()).expect("signal entered");
                    release_rx.recv().expect("wait release");
                    Ok(123)
                })
                .expect("in-flight load succeeds")
        });

        entered_rx.recv().expect("wait for loader to enter");
        cache.clear();
        release_tx.send(()).expect("release loader");

        let loaded = handle.join().expect("loader thread joins");
        assert_eq!(*loaded, 123);
        assert!(
            cache.get_fast_raw(&path).is_none(),
            "stale in-flight load must not repopulate cleared cache"
        );
    }
}
