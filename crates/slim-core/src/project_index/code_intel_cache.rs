//! Project-wide epoch-validated LRU cache for read-only `code_intel` outcomes
//! (`definition`, `references`, `hover`, `symbols`, `diagnostics`).

use std::collections::HashMap;

use crate::tools::{CodeIntelPresentation, ToolResult};

const MAX_CODE_INTEL_CACHE_ENTRIES: usize = 512;

#[derive(Clone, Debug)]
pub(crate) struct CachedCodeIntelOutcome {
    pub(crate) result: ToolResult,
    pub(crate) presentation: Option<CodeIntelPresentation>,
}

#[derive(Debug)]
struct Entry {
    fs_epoch: u64,
    lsp_generation: u64,
    last_used: u64,
    outcome: CachedCodeIntelOutcome,
}

/// Shared LRU cache keyed by canonical `code_intel` query fingerprint and
/// validated in O(1) against [`super::ProjectIndexDaemon::fs_epoch`] and the
/// backend's [`crate::codeintel::CodeIntelligence::cache_generation`].
#[derive(Debug, Default)]
pub(crate) struct CodeIntelLru {
    entries: HashMap<String, Entry>,
    clock: u64,
    hits: u64,
    misses: u64,
}

impl CodeIntelLru {
    pub(crate) fn get(
        &mut self,
        key: &str,
        current_epoch: u64,
        current_lsp_generation: u64,
    ) -> Option<CachedCodeIntelOutcome> {
        let valid = self.entries.get(key).is_some_and(|entry| {
            entry.fs_epoch == current_epoch && entry.lsp_generation == current_lsp_generation
        });
        if !valid {
            self.entries.remove(key);
            self.misses = self.misses.saturating_add(1);
            return None;
        }
        self.clock = self.clock.saturating_add(1);
        let clock = self.clock;
        if let Some(entry) = self.entries.get_mut(key) {
            entry.last_used = clock;
            self.hits = self.hits.saturating_add(1);
            return Some(entry.outcome.clone());
        }
        None
    }

    pub(crate) fn insert(
        &mut self,
        key: String,
        fs_epoch: u64,
        lsp_generation: u64,
        outcome: CachedCodeIntelOutcome,
    ) {
        if self.entries.len() >= MAX_CODE_INTEL_CACHE_ENTRIES && !self.entries.contains_key(&key) {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.clock = self.clock.saturating_add(1);
        self.entries.insert(
            key,
            Entry {
                fs_epoch,
                lsp_generation,
                last_used: self.clock,
                outcome,
            },
        );
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(crate) fn stats(&self) -> (usize, u64, u64) {
        (self.entries.len(), self.hits, self.misses)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_generation_change_invalidates_cached_entry_at_same_fs_epoch() {
        let mut lru = CodeIntelLru::default();
        let outcome = CachedCodeIntelOutcome {
            result: ToolResult::ok("code_intel", "page 0"),
            presentation: None,
        };
        lru.insert("ref|a.rs|1:1".into(), 10, 1, outcome);
        assert!(lru.get("ref|a.rs|1:1", 10, 1).is_some());
        // Same fs_epoch (10), bumped lsp_generation (2 after server respawn):
        // must miss and evict so stale pagination revision tokens never loop.
        assert!(lru.get("ref|a.rs|1:1", 10, 2).is_none());
        assert_eq!(lru.stats().0, 0);
    }

    #[test]
    fn lru_enforces_capacity_and_isolates_distinct_scopes() {
        let mut lru = CodeIntelLru::default();
        let outcome = |msg: &str| CachedCodeIntelOutcome {
            result: ToolResult::ok("code_intel", msg),
            presentation: None,
        };
        lru.insert("1|def|a.rs|1:1".into(), 5, 1, outcome("scope-1"));
        lru.insert("2|def|a.rs|1:1".into(), 5, 1, outcome("scope-2"));
        assert_eq!(
            lru.get("1|def|a.rs|1:1", 5, 1).unwrap().result.output,
            "scope-1"
        );
        assert_eq!(
            lru.get("2|def|a.rs|1:1", 5, 1).unwrap().result.output,
            "scope-2"
        );
        for i in 0..(MAX_CODE_INTEL_CACHE_ENTRIES + 16) {
            lru.insert(format!("1|k|{i}"), 5, 1, outcome("v"));
        }
        assert_eq!(lru.stats().0, MAX_CODE_INTEL_CACHE_ENTRIES);
    }
}
