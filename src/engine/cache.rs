use crate::engine::lookup::{split_identifier, ParsedLookupResponse};
use crate::engine::parser::ParsedCoachResponse;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;

pub const COACH_CACHE_CAPACITY: usize = 64;
pub const LOOKUP_CACHE_CAPACITY: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CoachCacheKey {
    pub backend: String,
    pub model: String,
    pub prompt_version: &'static str,
    pub masked_draft: String,
}

impl CoachCacheKey {
    pub fn new(
        backend: &str,
        model: &str,
        prompt_version: &'static str,
        masked_draft: &str,
    ) -> Self {
        Self {
            backend: backend.to_string(),
            model: model.to_string(),
            prompt_version,
            masked_draft: masked_draft.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LookupCacheKey {
    pub backend: String,
    pub model: String,
    pub prompt_version: &'static str,
    pub normalized_selection: String,
    pub context_fingerprint: String,
}

impl LookupCacheKey {
    pub fn new(
        backend: &str,
        model: &str,
        prompt_version: &'static str,
        selection: &str,
        context_before: &str,
        context_after: &str,
    ) -> Self {
        Self {
            backend: backend.to_string(),
            model: model.to_string(),
            prompt_version,
            normalized_selection: normalize_selection_for_cache(selection),
            context_fingerprint: compute_context_fingerprint(context_before, context_after),
        }
    }
}

/// Normalizes a Selection Lookup target for cache keying:
/// trims and collapses internal whitespace runs, and lowercases non-identifier
/// English prose so sentence-initial capitalization hits the same entry while
/// compound identifiers (`getUserById`, `HTTPResponseParser`) stay case-accurate.
pub fn normalize_selection_for_cache(selection: &str) -> String {
    let collapsed = collapse_whitespace(selection);
    if split_identifier(&collapsed).is_some() {
        collapsed
    } else {
        collapsed.to_lowercase()
    }
}

/// Computes a deterministic SHA-256 hex fingerprint over normalized surrounding
/// context (`context_before` + US separator + `context_after`) so polysemous
/// words remain sense-accurate across different terminal paragraphs.
pub fn compute_context_fingerprint(context_before: &str, context_after: &str) -> String {
    let norm_before = collapse_whitespace(context_before).to_lowercase();
    let norm_after = collapse_whitespace(context_after).to_lowercase();

    let mut hasher = Sha256::new();
    hasher.update(norm_before.as_bytes());
    hasher.update([0x1f]);
    hasher.update(norm_after.as_bytes());
    let digest = hasher.finalize();

    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_ws = false;
    for ch in input.trim().chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

#[derive(Debug)]
struct LruNode<K, V> {
    key: K,
    value: V,
    prev: Option<usize>,
    next: Option<usize>,
}

/// Exact O(1) strictly in-memory LRU cache with zero unsafe code and zero disk persistence.
#[derive(Debug)]
pub struct LruCache<K, V> {
    capacity: usize,
    map: HashMap<K, usize>,
    nodes: Vec<Option<LruNode<K, V>>>,
    free_slots: Vec<usize>,
    head: Option<usize>, // Most-recently used (MRU)
    tail: Option<usize>, // Least-recently used (LRU)
}

impl<K, V> LruCache<K, V>
where
    K: Eq + Hash + Clone,
    V: Clone,
{
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            map: HashMap::with_capacity(capacity),
            nodes: Vec::with_capacity(capacity),
            free_slots: Vec::new(),
            head: None,
            tail: None,
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.nodes.clear();
        self.free_slots.clear();
        self.head = None;
        self.tail = None;
    }

    pub fn get(&mut self, key: &K) -> Option<V> {
        let &idx = self.map.get(key)?;
        self.move_to_front(idx);
        self.nodes[idx].as_ref().map(|n| n.value.clone())
    }

    pub fn insert(&mut self, key: K, value: V) {
        if self.capacity == 0 {
            return;
        }

        if let Some(&idx) = self.map.get(&key) {
            if let Some(node) = self.nodes[idx].as_mut() {
                node.value = value;
            }
            self.move_to_front(idx);
            return;
        }

        if self.map.len() >= self.capacity {
            self.evict_lru();
        }

        let new_node = LruNode {
            key: key.clone(),
            value,
            prev: None,
            next: self.head,
        };

        let idx = if let Some(slot) = self.free_slots.pop() {
            self.nodes[slot] = Some(new_node);
            slot
        } else {
            self.nodes.push(Some(new_node));
            self.nodes.len() - 1
        };

        if let Some(old_head) = self.head {
            if let Some(head_node) = self.nodes[old_head].as_mut() {
                head_node.prev = Some(idx);
            }
        } else {
            self.tail = Some(idx);
        }
        self.head = Some(idx);
        self.map.insert(key, idx);
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        let (prev, next) = match self.nodes[idx].as_ref() {
            Some(n) => (n.prev, n.next),
            None => return,
        };

        if let Some(p) = prev {
            if let Some(pn) = self.nodes[p].as_mut() {
                pn.next = next;
            }
        }
        if let Some(n) = next {
            if let Some(nn) = self.nodes[n].as_mut() {
                nn.prev = prev;
            }
        } else {
            self.tail = prev;
        }

        let old_head = self.head;
        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = None;
            node.next = old_head;
        }
        if let Some(h) = old_head {
            if let Some(hn) = self.nodes[h].as_mut() {
                hn.prev = Some(idx);
            }
        }
        self.head = Some(idx);
    }

    fn evict_lru(&mut self) {
        let Some(tail_idx) = self.tail else {
            return;
        };
        let Some(removed) = self.nodes[tail_idx].take() else {
            return;
        };
        self.map.remove(&removed.key);
        self.tail = removed.prev;
        if let Some(new_tail) = self.tail {
            if let Some(tn) = self.nodes[new_tail].as_mut() {
                tn.next = None;
            }
        } else {
            self.head = None;
        }
        self.free_slots.push(tail_idx);
    }
}

/// Strictly in-memory zero-quota caches owned by a `CoachEngine` instance.
/// Dropped automatically on daemon exit or backend/model swap, and cleared on config hot-reload.
pub struct EngineCaches {
    coach: Mutex<LruCache<CoachCacheKey, ParsedCoachResponse>>,
    lookup: Mutex<LruCache<LookupCacheKey, ParsedLookupResponse>>,
}

impl Default for EngineCaches {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineCaches {
    pub fn new() -> Self {
        Self {
            coach: Mutex::new(LruCache::new(COACH_CACHE_CAPACITY)),
            lookup: Mutex::new(LruCache::new(LOOKUP_CACHE_CAPACITY)),
        }
    }

    pub fn get_coach(&self, key: &CoachCacheKey) -> Option<ParsedCoachResponse> {
        self.coach.lock().expect("coach cache lock poisoned").get(key)
    }

    pub fn put_coach(&self, key: CoachCacheKey, value: ParsedCoachResponse) {
        self.coach
            .lock()
            .expect("coach cache lock poisoned")
            .insert(key, value);
    }

    pub fn get_lookup(&self, key: &LookupCacheKey) -> Option<ParsedLookupResponse> {
        self.lookup
            .lock()
            .expect("lookup cache lock poisoned")
            .get(key)
    }

    pub fn put_lookup(&self, key: LookupCacheKey, value: ParsedLookupResponse) {
        self.lookup
            .lock()
            .expect("lookup cache lock poisoned")
            .insert(key, value);
    }

    pub fn clear_all(&self) {
        self.coach.lock().expect("coach cache lock poisoned").clear();
        self.lookup
            .lock()
            .expect("lookup cache lock poisoned")
            .clear();
    }
}
