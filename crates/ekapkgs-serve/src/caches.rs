//! In-memory caches shared through `AppState`: computed deltas and narinfos.

use std::sync::Arc;

/// Cache for computed delta NARs, keyed by (base_hash, target_hash).
///
/// Populated during negotiate when the server finds a suitable delta candidate,
/// consumed by the delta HTTP endpoint and StreamNars handler.
///
/// Uses a `HashMap` for O(1) lookups by key and a secondary `HashMap`
/// index by target hash for `get_for_target`. A `VecDeque` of keys
/// maintains insertion order for LRU eviction.
///
/// Capped at 64 MiB total. When the cap is exceeded, the oldest entries
/// are evicted until usage drops below the limit.
pub struct DeltaCache {
    inner: std::sync::Mutex<DeltaCacheInner>,
}

struct DeltaCacheInner {
    /// Primary lookup: (base_hash, target_hash) -> delta bytes.
    /// `Arc<[u8]>` avoids full copies on cache reads.
    map: std::collections::HashMap<(String, String), Arc<[u8]>>,
    /// Secondary index: target_hash -> (base_hash, target_hash) for
    /// `get_for_target` O(1) lookups.
    by_target: std::collections::HashMap<String, (String, String)>,
    /// Insertion order (oldest first) for LRU eviction.
    order: std::collections::VecDeque<(String, String)>,
    total_bytes: usize,
}

/// Maximum total bytes stored in the delta cache.
pub const DELTA_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Maximum size of a single delta entry (16 MiB). Deltas larger than this
/// are not worth caching — they consume disproportionate memory for
/// marginal transfer savings.
const DELTA_ENTRY_MAX_BYTES: usize = 16 * 1024 * 1024;

impl DeltaCache {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(DeltaCacheInner {
                map: std::collections::HashMap::new(),
                by_target: std::collections::HashMap::new(),
                order: std::collections::VecDeque::new(),
                total_bytes: 0,
            }),
        }
    }

    pub fn insert(&self, base_hash: String, target_hash: String, delta: Vec<u8>) {
        let delta_len = delta.len();

        // Reject oversized entries that would waste cache space.
        if delta_len > DELTA_ENTRY_MAX_BYTES {
            return;
        }

        let delta: Arc<[u8]> = delta.into();
        let mut inner = self.inner.lock().expect("delta cache lock");

        // Remove existing entry for this key if present.
        let key = (base_hash, target_hash);
        if let Some(old) = inner.map.remove(&key) {
            inner.total_bytes -= old.len();
            inner.by_target.remove(&key.1);
            // O(n) scan of deque — only runs when replacing an existing key,
            // which is rare compared to fresh inserts.
            inner.order.retain(|k| k != &key);
        }

        // Evict oldest entries until we have room.
        while inner.total_bytes + delta_len > DELTA_CACHE_MAX_BYTES {
            let Some(evict_key) = inner.order.pop_front() else {
                break;
            };
            if let Some(evicted) = inner.map.remove(&evict_key) {
                inner.total_bytes -= evicted.len();
                inner.by_target.remove(&evict_key.1);
            }
        }

        inner.total_bytes += delta_len;
        inner.by_target.insert(key.1.clone(), key.clone());
        inner.order.push_back(key.clone());
        inner.map.insert(key, delta);
    }

    /// `(entries, bytes of delta data)` currently cached.
    pub fn usage(&self) -> (u64, u64) {
        let inner = self.inner.lock().expect("delta cache lock");
        (inner.map.len() as u64, inner.total_bytes as u64)
    }

    pub fn get(&self, base_hash: &str, target_hash: &str) -> Option<Arc<[u8]>> {
        let inner = self.inner.lock().expect("delta cache lock");
        let key = (base_hash.to_owned(), target_hash.to_owned());
        inner.map.get(&key).map(Arc::clone)
    }

    /// Find any cached delta targeting the given hash.
    pub fn get_for_target(&self, target_hash: &str) -> Option<Arc<[u8]>> {
        let inner = self.inner.lock().expect("delta cache lock");
        let key = inner.by_target.get(target_hash)?;
        inner.map.get(key).map(Arc::clone)
    }
}

impl Default for DeltaCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Cache for signed narinfo text, keyed by store path hash.
///
/// After the first request for a given hash, the fully signed narinfo
/// text is stored here so subsequent requests skip re-serialization
/// and re-signing. Bounded by entry count.
pub struct NarInfoCache {
    inner: std::sync::Mutex<NarInfoCacheInner>,
}

struct NarInfoCacheInner {
    map: std::collections::HashMap<String, Arc<str>>,
    order: std::collections::VecDeque<String>,
    capacity: usize,
}

pub const NARINFO_CACHE_CAPACITY: usize = 8192;

impl NarInfoCache {
    pub fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(NarInfoCacheInner {
                map: std::collections::HashMap::with_capacity(NARINFO_CACHE_CAPACITY),
                order: std::collections::VecDeque::with_capacity(NARINFO_CACHE_CAPACITY),
                capacity: NARINFO_CACHE_CAPACITY,
            }),
        }
    }

    /// `(entries, approximate bytes of keys and text)` currently cached.
    pub fn usage(&self) -> (u64, u64) {
        let Ok(inner) = self.inner.lock() else {
            return (0, 0);
        };
        // Keys appear in both the map and the LRU order.
        let bytes: usize = inner.map.iter().map(|(k, v)| 2 * k.len() + v.len()).sum();
        (inner.map.len() as u64, bytes as u64)
    }

    pub fn get(&self, hash: &str) -> Option<Arc<str>> {
        let inner = self.inner.lock().ok()?;
        inner.map.get(hash).map(Arc::clone)
    }

    pub fn insert(&self, hash: String, text: Arc<str>) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.map.contains_key(&hash) {
            return;
        }
        if inner.map.len() >= inner.capacity {
            if let Some(evicted) = inner.order.pop_front() {
                inner.map.remove(&evicted);
            }
        }
        inner.order.push_back(hash.clone());
        inner.map.insert(hash, text);
    }
}

impl Default for NarInfoCache {
    fn default() -> Self {
        Self::new()
    }
}
