use std::collections::VecDeque;

use rand::seq::SliceRandom;
use rand::Rng;

use crate::state::{RepeatMode, TrackMetadata};

/// Maximum number of recently played tracks retained in playback history.
pub const MAX_HISTORY_LEN: usize = 50;

/// Manages the playback queue, Fisher-Yates shuffle order, repeat modes,
/// and a bounded playback history.
#[derive(Debug, Clone)]
pub struct QueueManager {
    queue: Vec<TrackMetadata>,
    queue_index: usize,
    shuffle: bool,
    shuffle_order: Vec<usize>,
    shuffle_pos: usize,
    repeat: RepeatMode,
    history: VecDeque<TrackMetadata>,
}

impl Default for QueueManager {
    fn default() -> Self {
        Self::new(false, RepeatMode::Off)
    }
}

impl QueueManager {
    /// Creates a new `QueueManager` with the given initial shuffle and repeat settings.
    pub fn new(shuffle: bool, repeat: RepeatMode) -> Self {
        Self {
            queue: Vec::new(),
            queue_index: 0,
            shuffle,
            shuffle_order: Vec::new(),
            shuffle_pos: 0,
            repeat,
            history: VecDeque::with_capacity(MAX_HISTORY_LEN),
        }
    }

    /// Returns the currently selected track, if any.
    pub fn current(&self) -> Option<&TrackMetadata> {
        self.queue.get(self.queue_index)
    }

    /// Returns the full queue slice.
    pub fn queue(&self) -> &[TrackMetadata] {
        &self.queue
    }

    /// Returns the index of the current track within `queue()`.
    pub fn queue_index(&self) -> usize {
        self.queue_index
    }

    /// Returns whether shuffle mode is enabled.
    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    /// Returns the active repeat mode.
    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    /// Returns the bounded playback history (oldest first, newest at back).
    #[cfg(test)]
    pub fn history(&self) -> &VecDeque<TrackMetadata> {
        &self.history
    }

    /// Plays a track immediately, either replacing the queue or inserting it right after
    /// the current track.
    pub fn play_track(&mut self, track: TrackMetadata, replace_queue: bool) -> Option<&TrackMetadata> {
        self.record_current_to_history();

        if replace_queue || self.queue.is_empty() {
            self.queue.clear();
            self.queue.push(track);
            self.queue_index = 0;
        } else {
            let insert_at = (self.queue_index + 1).min(self.queue.len());
            self.queue.insert(insert_at, track);
            self.queue_index = insert_at;
        }

        if self.shuffle {
            self.rebuild_shuffle_order_keeping_current();
        }

        self.current()
    }

    /// Appends a track to the end of the queue without interrupting current playback.
    pub fn enqueue(&mut self, track: TrackMetadata) {
        let new_idx = self.queue.len();
        self.queue.push(track);

        if self.shuffle {
            if self.shuffle_order.is_empty() {
                self.shuffle_order.push(new_idx);
                self.shuffle_pos = 0;
            } else {
                let start = (self.shuffle_pos + 1).min(self.shuffle_order.len());
                let insert_pos = rand::thread_rng().gen_range(start..=self.shuffle_order.len());
                self.shuffle_order.insert(insert_pos, new_idx);
            }
        }
    }

    /// Appends "Up Next" / radio tracks to the queue, skipping tracks already present.
    pub fn append_up_next(&mut self, tracks: Vec<TrackMetadata>) {
        for track in tracks {
            if self.queue.iter().any(|existing| existing.video_id == track.video_id) {
                continue;
            }
            self.enqueue(track);
        }
    }

    /// Removes the track at `index` from the queue, returning it if present.
    ///
    /// Indices after the removed slot shift left, the shuffle order is repaired, and the current
    /// index is adjusted so it keeps pointing at the same logical track (or the queue end).
    pub fn remove_index(&mut self, index: usize) -> Option<TrackMetadata> {
        if index >= self.queue.len() {
            return None;
        }

        let removed = self.queue.remove(index);

        // Adjust the current index for the removed slot first so shuffle_pos lookup
        // matches the updated `self.queue_index`.
        if index < self.queue_index {
            self.queue_index -= 1;
        } else if index == self.queue_index && self.queue_index >= self.queue.len() {
            // Removed the current track and it was the last one: clamp to the new end.
            self.queue_index = self.queue.len().saturating_sub(1);
        }
        if self.queue.is_empty() {
            self.queue_index = 0;
        }

        // Rebuild the shuffle order against the new indices, preserving play order as much as
        // possible by mapping old indices -> new indices.
        if self.shuffle {
            let mut new_order: Vec<usize> = Vec::with_capacity(self.shuffle_order.len());
            for &old_idx in &self.shuffle_order {
                let mut new_idx = old_idx;
                if old_idx > index {
                    new_idx = old_idx - 1;
                } else if old_idx == index {
                    continue; // dropped from the shuffle order
                }
                new_order.push(new_idx);
            }
            self.shuffle_order = new_order;
            // Recompute shuffle_pos to point at the current track.
            self.shuffle_pos = if self.queue.is_empty() {
                0
            } else {
                self.shuffle_order
                    .iter()
                    .position(|&idx| idx == self.queue_index)
                    .unwrap_or(0)
            };
        }

        Some(removed)
    }

    /// Removes every track *after* the current one, keeping the current track playing.
    /// Returns the number of tracks cleared.
    pub fn clear_upcoming(&mut self) -> usize {
        let keep = self.queue_index + 1;
        let cleared = self.queue.len().saturating_sub(keep);
        if cleared == 0 {
            return 0;
        }
        self.queue.truncate(keep);

        if self.shuffle {
            self.shuffle_order.retain(|&idx| idx < keep);
            self.shuffle_pos = self
                .shuffle_order
                .iter()
                .position(|&idx| idx == self.queue_index)
                .unwrap_or(0);
        }

        cleared
    }

    /// Jumps to a specific index in the queue.
    pub fn play_index(&mut self, index: usize) -> Option<&TrackMetadata> {
        if index >= self.queue.len() {
            return None;
        }
        if index != self.queue_index {
            self.record_current_to_history();
        }
        self.queue_index = index;
        if self.shuffle {
            if let Some(pos) = self.shuffle_order.iter().position(|&idx| idx == index) {
                self.shuffle_pos = pos;
            } else {
                self.rebuild_shuffle_order_keeping_current();
            }
        }
        self.current()
    }

    /// Enables or disables shuffle mode.
    pub fn set_shuffle(&mut self, enabled: bool) {
        if self.shuffle == enabled {
            return;
        }
        self.shuffle = enabled;
        if enabled {
            self.rebuild_shuffle_order_keeping_current();
        } else {
            self.shuffle_order.clear();
            self.shuffle_pos = 0;
        }
    }

    /// Toggles shuffle mode and returns the new state.
    pub fn toggle_shuffle(&mut self) -> bool {
        self.set_shuffle(!self.shuffle);
        self.shuffle
    }

    /// Sets the repeat mode.
    pub fn set_repeat(&mut self, mode: RepeatMode) {
        self.repeat = mode;
    }

    /// Cycles `RepeatMode::Off -> All -> One -> Off` and returns the new mode.
    pub fn cycle_repeat(&mut self) -> RepeatMode {
        self.repeat = self.repeat.next();
        self.repeat
    }

    /// Peeks at the next track that would play on natural track completion
    /// (used for T-15s stream URL pre-fetching) without mutating queue state.
    pub fn peek_next(&self) -> Option<&TrackMetadata> {
        if self.queue.is_empty() {
            return None;
        }
        if self.repeat == RepeatMode::One {
            return self.current();
        }

        if self.shuffle {
            if self.shuffle_pos + 1 < self.shuffle_order.len() {
                let next_idx = self.shuffle_order[self.shuffle_pos + 1];
                return self.queue.get(next_idx);
            }
            if self.repeat == RepeatMode::All {
                let next_idx = self.shuffle_order.first().copied().unwrap_or(0);
                return self.queue.get(next_idx);
            }
            None
        } else if self.queue_index + 1 < self.queue.len() {
            self.queue.get(self.queue_index + 1)
        } else if self.repeat == RepeatMode::All {
            self.queue.first()
        } else {
            None
        }
    }

    /// Advances to the next track according to shuffle and repeat rules.
    ///
    /// When `manual_skip` is `false` and `RepeatMode::One` is active, the current
    /// track is returned again without advancing the queue index.
    pub fn advance_next(&mut self, manual_skip: bool) -> Option<&TrackMetadata> {
        if self.queue.is_empty() {
            return None;
        }

        if !manual_skip && self.repeat == RepeatMode::One {
            return self.current();
        }

        self.record_current_to_history();

        if self.shuffle {
            if self.shuffle_pos + 1 < self.shuffle_order.len() {
                self.shuffle_pos += 1;
                self.queue_index = self.shuffle_order[self.shuffle_pos];
                return self.current();
            }
            if self.repeat == RepeatMode::All {
                self.rebuild_full_shuffle_order();
                self.shuffle_pos = 0;
                if let Some(&idx) = self.shuffle_order.first() {
                    self.queue_index = idx;
                }
                return self.current();
            }
            None
        } else if self.queue_index + 1 < self.queue.len() {
            self.queue_index += 1;
            self.current()
        } else if self.repeat == RepeatMode::All {
            self.queue_index = 0;
            self.current()
        } else {
            None
        }
    }

    /// Moves back to the previous track in the queue (or wraps when `RepeatMode::All`).
    pub fn previous(&mut self) -> Option<&TrackMetadata> {
        if self.queue.is_empty() {
            return None;
        }

        if self.shuffle {
            if self.shuffle_pos > 0 {
                self.shuffle_pos -= 1;
                self.queue_index = self.shuffle_order[self.shuffle_pos];
                return self.current();
            }
            if self.repeat == RepeatMode::All && !self.shuffle_order.is_empty() {
                self.shuffle_pos = self.shuffle_order.len() - 1;
                self.queue_index = self.shuffle_order[self.shuffle_pos];
                return self.current();
            }
            self.current()
        } else if self.queue_index > 0 {
            self.queue_index -= 1;
            self.current()
        } else if self.repeat == RepeatMode::All {
            self.queue_index = self.queue.len() - 1;
            self.current()
        } else {
            self.current()
        }
    }

    fn record_current_to_history(&mut self) {
        if let Some(track) = self.queue.get(self.queue_index).cloned() {
            if self.history.len() >= MAX_HISTORY_LEN {
                self.history.pop_front();
            }
            self.history.push_back(track);
        }
    }

    fn rebuild_shuffle_order_keeping_current(&mut self) {
        let len = self.queue.len();
        if len == 0 {
            self.shuffle_order.clear();
            self.shuffle_pos = 0;
            return;
        }

        let current = self.queue_index.min(len - 1);
        let mut rest: Vec<usize> = (0..len).filter(|&i| i != current).collect();
        rest.shuffle(&mut rand::thread_rng());

        self.shuffle_order.clear();
        self.shuffle_order.push(current);
        self.shuffle_order.extend(rest);
        self.shuffle_pos = 0;
    }

    fn rebuild_full_shuffle_order(&mut self) {
        let len = self.queue.len();
        self.shuffle_order = (0..len).collect();
        self.shuffle_order.shuffle(&mut rand::thread_rng());
        self.shuffle_pos = 0;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use super::*;

    fn make_track(id: &str) -> TrackMetadata {
        TrackMetadata {
            video_id: id.to_string(),
            title: format!("Title {id}"),
            artist: format!("Artist {id}"),
            album: None,
            duration: Duration::from_secs(180),
            thumbnail_url: String::new(),
        }
    }

    #[test]
    fn repeat_off_stops_at_end() {
        let mut q = QueueManager::new(false, RepeatMode::Off);
        q.play_track(make_track("1"), true);
        q.enqueue(make_track("2"));

        assert_eq!(q.current().unwrap().video_id, "1");
        assert_eq!(q.peek_next().unwrap().video_id, "2");
        assert_eq!(q.advance_next(false).unwrap().video_id, "2");
        assert!(q.peek_next().is_none());
        assert!(q.advance_next(false).is_none());
    }

    #[test]
    fn repeat_all_wraps_forward_and_backward() {
        let mut q = QueueManager::new(false, RepeatMode::All);
        q.play_track(make_track("1"), true);
        q.enqueue(make_track("2"));
        q.enqueue(make_track("3"));

        assert_eq!(q.advance_next(false).unwrap().video_id, "2");
        assert_eq!(q.advance_next(false).unwrap().video_id, "3");
        assert_eq!(q.peek_next().unwrap().video_id, "1");
        assert_eq!(q.advance_next(false).unwrap().video_id, "1");
        assert_eq!(q.previous().unwrap().video_id, "3");
    }

    #[test]
    fn repeat_one_loops_on_natural_end_but_skips_on_manual() {
        let mut q = QueueManager::new(false, RepeatMode::One);
        q.play_track(make_track("1"), true);
        q.enqueue(make_track("2"));

        assert_eq!(q.peek_next().unwrap().video_id, "1");
        assert_eq!(q.advance_next(false).unwrap().video_id, "1");
        assert_eq!(q.advance_next(true).unwrap().video_id, "2");
    }

    #[test]
    fn shuffle_visits_all_tracks_once_without_repeating_current() {
        let mut q = QueueManager::new(false, RepeatMode::Off);
        q.play_track(make_track("0"), true);
        for i in 1..10 {
            q.enqueue(make_track(&i.to_string()));
        }

        q.set_shuffle(true);
        assert_eq!(q.current().unwrap().video_id, "0");

        let mut seen = HashSet::new();
        seen.insert(q.current().unwrap().video_id.clone());

        while let Some(next) = q.advance_next(false) {
            assert!(seen.insert(next.video_id.clone()), "duplicate track in shuffle pass");
        }
        assert_eq!(seen.len(), 10);
    }

    #[test]
    fn history_is_capped_at_50_items() {
        let mut q = QueueManager::new(false, RepeatMode::Off);
        q.play_track(make_track("0"), true);

        for i in 1..=65 {
            q.play_track(make_track(&i.to_string()), false);
        }

        assert_eq!(q.history().len(), MAX_HISTORY_LEN);
        // Tracks 0..=64 were recorded; the oldest 15 (0..=14) should have been evicted.
        assert_eq!(q.history().front().unwrap().video_id, "15");
        assert_eq!(q.history().back().unwrap().video_id, "64");
    }

    #[test]
    fn remove_index_shifts_later_tracks_and_keeps_current() {
        let mut q = QueueManager::new(false, RepeatMode::Off);
        q.play_track(make_track("0"), true);
        q.enqueue(make_track("1"));
        q.enqueue(make_track("2"));
        q.enqueue(make_track("3"));

        // Remove index 1 ("1"); current (index 0, "0") is unaffected.
        let removed = q.remove_index(1);
        assert_eq!(removed.unwrap().video_id, "1");
        assert_eq!(q.queue().len(), 3);
        assert_eq!(q.current().unwrap().video_id, "0");
        assert_eq!(q.queue()[0].video_id, "0");
        assert_eq!(q.queue()[1].video_id, "2");
        assert_eq!(q.queue()[2].video_id, "3");
        assert_eq!(q.queue_index, 0);
    }

    #[test]
    fn remove_index_before_current_decrements_index() {
        let mut q = QueueManager::new(false, RepeatMode::Off);
        q.play_track(make_track("0"), true);
        q.enqueue(make_track("1"));
        q.enqueue(make_track("2"));
        // Move current to index 2 ("2").
        q.play_index(2);
        assert_eq!(q.current().unwrap().video_id, "2");

        // Remove index 0 ("0"); current should shift from index 2 to index 1 (still "2").
        q.remove_index(0);
        assert_eq!(q.queue_index, 1);
        assert_eq!(q.current().unwrap().video_id, "2");
    }

    #[test]
    fn remove_index_out_of_bounds_returns_none() {
        let mut q = QueueManager::new(false, RepeatMode::Off);
        q.play_track(make_track("0"), true);
        assert!(q.remove_index(5).is_none());
        assert_eq!(q.queue().len(), 1);
    }

    #[test]
    fn clear_upcoming_keeps_current_and_drops_rest() {
        let mut q = QueueManager::new(false, RepeatMode::Off);
        q.play_track(make_track("0"), true);
        q.enqueue(make_track("1"));
        q.enqueue(make_track("2"));
        q.enqueue(make_track("3"));
        q.play_index(1); // current = "1"

        let cleared = q.clear_upcoming();
        assert_eq!(cleared, 2);
        assert_eq!(q.queue().len(), 2);
        assert_eq!(q.current().unwrap().video_id, "1");
        assert_eq!(q.queue_index, 1);
        assert_eq!(q.queue()[0].video_id, "0");
        assert_eq!(q.queue()[1].video_id, "1");
        assert!(q.peek_next().is_none());
    }

    #[test]
    fn clear_upcoming_noop_when_current_is_last() {
        let mut q = QueueManager::new(false, RepeatMode::Off);
        q.play_track(make_track("0"), true);
        q.enqueue(make_track("1"));
        q.play_index(1);
        assert_eq!(q.clear_upcoming(), 0);
        assert_eq!(q.queue().len(), 2);
    }

    #[test]
    fn remove_index_under_shuffle_keeps_order_consistent() {
        let mut q = QueueManager::new(true, RepeatMode::Off);
        q.play_track(make_track("0"), true);
        for i in 1..5 {
            q.enqueue(make_track(&i.to_string()));
        }
        q.set_shuffle(true);

        let before = q.queue().len();
        // Remove whatever is at index 1; queue must shrink by one and current must remain valid.
        q.remove_index(1);
        assert_eq!(q.queue().len(), before - 1);
        assert!(q.current().is_some());
        // Advancing through the whole queue must visit each remaining track exactly once.
        let mut seen = std::collections::HashSet::new();
        seen.insert(q.current().unwrap().video_id.clone());
        while let Some(next) = q.advance_next(false) {
            assert!(seen.insert(next.video_id.clone()), "duplicate in shuffled pass");
        }
        assert_eq!(seen.len(), before - 1);
    }
}
