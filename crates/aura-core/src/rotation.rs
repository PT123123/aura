use crate::sources::ImageCandidate;
use crate::state::PersistedState;
use rand::rngs::SmallRng;
use rand::seq::SliceRandom;
use rand::SeedableRng;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;

#[derive(Debug)]
pub struct RotationManager {
    pool: HashMap<String, ImageCandidate>,
    remaining: VecDeque<String>,
    shown_current_cycle: HashSet<String>,
    rng: SmallRng,
}

impl Default for RotationManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RotationManager {
    pub fn new() -> Self {
        Self {
            pool: HashMap::new(),
            remaining: VecDeque::new(),
            shown_current_cycle: HashSet::new(),
            rng: SmallRng::from_rng(&mut rand::rng()),
        }
    }

    pub fn rebuild_pool(&mut self, candidates: Vec<ImageCandidate>) {
        self.pool = candidates
            .into_iter()
            .map(|candidate| (candidate.id.clone(), candidate))
            .collect();

        self.remaining.retain(|id| self.pool.contains_key(id));
        self.shown_current_cycle
            .retain(|id| self.pool.contains_key(id));

        let existing_remaining: HashSet<&str> = self.remaining.iter().map(|s| s.as_str()).collect();
        // Keep local wallpapers ahead of remote ones: build the two groups
        // separately, shuffle each, then append locals before remotes so the
        // rotation prefers the user's own files.
        let mut new_local: Vec<String> = Vec::new();
        let mut new_remote: Vec<String> = Vec::new();
        for id in self
            .pool
            .keys()
            .filter(|id| {
                !existing_remaining.contains(id.as_str())
                    && !self.shown_current_cycle.contains(id.as_str())
            })
            .cloned()
        {
            if self.pool.get(&id).map(|c| c.is_local()).unwrap_or(false) {
                new_local.push(id);
            } else {
                new_remote.push(id);
            }
        }
        new_local.shuffle(&mut self.rng);
        new_remote.shuffle(&mut self.rng);
        self.remaining.extend(new_local);
        self.remaining.extend(new_remote);

        if self.remaining.is_empty() {
            self.refill_cycle();
        }
    }

    pub fn restore_state(&mut self, state: &PersistedState) {
        self.remaining = state
            .remaining_queue
            .iter()
            .filter(|id| self.pool.contains_key(id.as_str()))
            .cloned()
            .collect();
        self.shown_current_cycle = state
            .shown_ids
            .iter()
            .filter(|id| self.pool.contains_key(id.as_str()))
            .cloned()
            .collect();

        if self.remaining.is_empty() {
            self.refill_cycle();
        }
    }

    pub fn export_state(&self) -> PersistedState {
        PersistedState {
            remaining_queue: self.remaining.iter().cloned().collect(),
            shown_ids: self.shown_current_cycle.iter().cloned().collect(),
            last_image_id: None,
            favorites: Vec::new(),
            collection_prefs: Vec::new(),
            active_collections: Vec::new(),
            collection_sort_index: 0,
            blocked_cache_keys: Vec::new(),
            monitor_profiles: Vec::new(),
            monitor_order: Vec::new(),
            wallpaper_order: Vec::new(),
            wallpaper_usage: Vec::new(),
        }
    }

    pub fn next(&mut self) -> Option<ImageCandidate> {
        if self.remaining.is_empty() {
            self.refill_cycle();
        }
        let id = self.remaining.pop_front()?;
        self.shown_current_cycle.insert(id.clone());
        self.pool.get(&id).cloned()
    }

    /// Pop the first queued candidate matching `predicate`, keeping everything
    /// else in its place.
    ///
    /// The per-display collection preference scans past entries it does not
    /// want instead of consuming them: a display bound to one folder must not
    /// burn the shared queue for the other displays, and entries skipped here
    /// stay queued until a display without that binding reaches them.
    pub fn next_matching(
        &mut self,
        predicate: impl Fn(&ImageCandidate) -> bool,
    ) -> Option<ImageCandidate> {
        let position = self
            .remaining
            .iter()
            .position(|id| self.pool.get(id).is_some_and(&predicate))?;
        let id = self.remaining.remove(position)?;
        self.shown_current_cycle.insert(id.clone());
        self.pool.get(&id).cloned()
    }

    /// Put a candidate back at the end of the queue without consuming it.
    ///
    /// Used when the instant switch skips a wallpaper whose file is not on
    /// disk yet: it is retried later in the cycle, once the background
    /// prefetch has downloaded it.
    pub fn defer(&mut self, id: &str) {
        if !self.pool.contains_key(id) {
            return;
        }
        self.shown_current_cycle.remove(id);
        if !self.remaining.iter().any(|queued| queued == id) {
            self.remaining.push_back(id.to_string());
        }
    }

    /// The next queue entries the rotation will hand out, in order.
    pub fn upcoming(&self, limit: usize) -> Vec<ImageCandidate> {
        self.remaining
            .iter()
            .filter_map(|id| self.pool.get(id))
            .take(limit)
            .cloned()
            .collect()
    }

    pub fn pool_size(&self) -> usize {
        self.pool.len()
    }

    pub fn candidates(&self) -> Vec<ImageCandidate> {
        self.pool.values().cloned().collect()
    }

    /// Drop every pool entry whose resolved local path matches `target` (for
    /// example an image the user deleted from the picker). Returns true if
    /// anything was removed.
    pub fn remove_by_path(&mut self, target: &Path) -> bool {
        let target = target
            .canonicalize()
            .unwrap_or_else(|_| target.to_path_buf());

        let removed_ids: Vec<String> = self
            .pool
            .iter()
            .filter_map(|(id, candidate)| {
                match candidate.local_path() {
                    Ok(Some(path)) => {
                        let comparable = path.canonicalize().unwrap_or_else(|_| path);
                        if comparable == target {
                            Some(id.clone())
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            })
            .collect();

        let removed = !removed_ids.is_empty();
        for id in removed_ids {
            self.pool.remove(&id);
            self.remaining.retain(|other| other != &id);
            self.shown_current_cycle.retain(|other| other != &id);
        }
        if self.remaining.is_empty() {
            self.refill_cycle();
        }
        removed
    }

    fn refill_cycle(&mut self) {
        if self.pool.is_empty() {
            self.remaining.clear();
            return;
        }

        if self.shown_current_cycle.len() >= self.pool.len() {
            self.shown_current_cycle.clear();
        }

        // Build the cycle with local wallpapers first, then remote ones; each
        // group is shuffled so the order within a group stays random.
        let mut local_ids: Vec<String> = Vec::new();
        let mut remote_ids: Vec<String> = Vec::new();
        for id in self
            .pool
            .keys()
            .filter(|id| !self.shown_current_cycle.contains(id.as_str()))
            .cloned()
        {
            if self.pool.get(&id).map(|c| c.is_local()).unwrap_or(false) {
                local_ids.push(id);
            } else {
                remote_ids.push(id);
            }
        }
        local_ids.shuffle(&mut self.rng);
        remote_ids.shuffle(&mut self.rng);
        self.remaining = local_ids.into_iter().chain(remote_ids).collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{ImageCandidate, Origin};
    use std::path::PathBuf;

    fn candidate(id: &str) -> ImageCandidate {
        ImageCandidate::local(
            id.to_string(),
            Origin::Directory,
            PathBuf::from(format!("{id}.jpg")),
            None,
        )
    }

    #[test]
    fn no_repeat_before_cycle_reset() {
        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![candidate("a"), candidate("b"), candidate("c")]);
        let mut seen = HashSet::new();

        for _ in 0..3 {
            let next = rotation.next().unwrap();
            assert!(seen.insert(next.id));
        }
    }

    #[test]
    fn local_candidates_come_first_in_cycle() {
        let mut rotation = RotationManager::new();
        let local_a = candidate("a");
        let local_b = candidate("b");
        let remote = ImageCandidate::rss(
            "r".to_string(),
            "http://example.com/r.jpg".to_string(),
            PathBuf::from("cache"),
            None,
        );
        rotation.rebuild_pool(vec![remote.clone(), local_a.clone(), local_b.clone()]);

        // The cycle is locals-first: the first two picks must be the local
        // wallpapers (in either order); the remote one only shows up after.
        let first = rotation.next().unwrap();
        let second = rotation.next().unwrap();
        let third = rotation.next().unwrap();
        assert!(first.is_local() && second.is_local());
        assert!(!third.is_local());
    }

    #[test]
    fn remove_by_path_drops_matching_candidate() {
        use std::path::Path;

        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![candidate("a"), candidate("b"), candidate("c")]);
        assert_eq!(rotation.pool_size(), 3);

        assert!(rotation.remove_by_path(Path::new("b.jpg")));
        assert_eq!(rotation.pool_size(), 2);
        assert!(rotation.remove_by_path(Path::new("missing.jpg")) == false);
        assert_eq!(rotation.pool_size(), 2);
    }

    #[test]
    fn defer_keeps_candidate_queued_for_a_later_try() {
        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![candidate("a"), candidate("b")]);

        let first = rotation.next().unwrap();
        rotation.defer(&first.id);

        // The deferred candidate must show up again in the same cycle, and the
        // other queued candidate has to come first.
        let second = rotation.next().unwrap();
        assert_ne!(second.id, first.id);
        let third = rotation.next().unwrap();
        assert_eq!(third.id, first.id);
    }

    #[test]
    fn defer_ignores_unknown_candidates() {
        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![candidate("a")]);

        rotation.defer("missing");
        assert_eq!(rotation.upcoming(10).len(), 1);
    }

    #[test]
    fn upcoming_follows_the_queue_order() {
        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![candidate("a"), candidate("b"), candidate("c")]);

        let peeked: Vec<String> = rotation.upcoming(2).into_iter().map(|c| c.id).collect();
        let taken: Vec<String> = (0..2).map(|_| rotation.next().unwrap().id).collect();
        assert_eq!(peeked, taken);
    }

    /// The per-display collection preference scans past entries it does not
    /// want: they must stay queued (in order) for displays without a binding,
    /// and a matching entry must not show up twice in one cycle.
    #[test]
    fn next_matching_skips_non_matching_entries_without_consuming_them() {
        let mut rotation = RotationManager::new();
        rotation.rebuild_pool(vec![candidate("a"), candidate("b"), candidate("c")]);
        // rebuild_pool shuffles, so pin the queue for a deterministic order.
        rotation.restore_state(&PersistedState {
            remaining_queue: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            shown_ids: Vec::new(),
            last_image_id: None,
            favorites: Vec::new(),
            collection_prefs: Vec::new(),
            active_collections: Vec::new(),
            collection_sort_index: 0,
            blocked_cache_keys: Vec::new(),
            monitor_profiles: Vec::new(),
            monitor_order: Vec::new(),
            wallpaper_order: Vec::new(),
            wallpaper_usage: Vec::new(),
        });

        let picked = rotation
            .next_matching(|candidate| candidate.id == "b")
            .expect("b matches");
        assert_eq!(picked.id, "b");
        assert_eq!(rotation.upcoming(10).len(), 2, "b left the queue");

        // Nothing else matches, and the queue still holds a and c untouched.
        assert!(rotation.next_matching(|candidate| candidate.id == "z").is_none());
        let order: Vec<String> = rotation.upcoming(10).into_iter().map(|c| c.id).collect();
        assert_eq!(order, vec!["a".to_string(), "c".to_string()]);

        // A consumed entry is marked shown, so it cannot be matched again
        // before the cycle resets.
        assert!(rotation.next_matching(|candidate| candidate.id == "b").is_none());
    }
}
