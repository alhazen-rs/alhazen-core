//! Start-sorted cues can end in any order. A long sign over thousands of short
//! lines must not force every redraw to walk back through those lines.

use std::time::Duration;

use super::SubtitleCue;

const BLOCK: usize = 32;

/// A binary tree of maximum end times. Leaves cover consecutive blocks of cues.
/// Node 1 is the root; node 0 is unused. Queries need no stack or allocation.
#[derive(Debug, Default)]
pub(super) struct CueIndex(Vec<Duration>);

impl CueIndex {
    pub fn build(cues: &[SubtitleCue]) -> Self {
        if cues.is_empty() {
            return Self::default();
        }
        let leaves = cues.len().div_ceil(BLOCK).next_power_of_two();
        let mut tree = vec![Duration::ZERO; leaves * 2];
        for (slot, block) in tree[leaves..].iter_mut().zip(cues.chunks(BLOCK)) {
            *slot = block.iter().map(|cue| cue.end).max().unwrap_or_default();
        }
        for i in (1..leaves).rev() {
            tree[i] = tree[2 * i].max(tree[2 * i + 1]);
        }
        Self(tree)
    }

    /// Update just the path from the new tail to the root, growing geometrically.
    pub fn appended(&mut self, cues: &[SubtitleCue]) {
        let Some(last) = cues.last() else { return };
        let mut node = self.0.len() / 2 + (cues.len() - 1) / BLOCK;
        if node >= self.0.len() {
            *self = Self::build(cues);
            return;
        }
        while node != 0 && self.0[node] < last.end {
            self.0[node] = last.end;
            node /= 2;
        }
    }

    fn blocks(&self, position: Duration) -> impl Iterator<Item = usize> {
        let leaves = self.0.len() / 2;
        let mut node = usize::from(leaves != 0);
        std::iter::from_fn(move || {
            while node != 0 {
                let live = self.0[node] > position;
                if live && node < leaves {
                    node *= 2;
                    continue;
                }
                let visited = node;
                // Skip this entire subtree. Ascend past right children, then cross
                // from the first left child to its right sibling.
                while node % 2 == 1 {
                    node /= 2;
                }
                if node != 0 {
                    node += 1;
                }
                if live {
                    return Some(visited - leaves);
                }
            }
            None
        })
    }

    pub fn active_indices<'a>(&'a self, cues: &'a [SubtitleCue], position: Duration) -> impl Iterator<Item = usize> + 'a {
        self.blocks(position)
            .flat_map(move |block| {
                let start = block * BLOCK;
                start..(start + BLOCK).min(cues.len())
            })
            .take_while(move |&i| cues[i].start <= position)
            .filter(move |&i| position < cues[i].end)
    }

    pub fn active_at<'a>(&'a self, cues: &'a [SubtitleCue], position: Duration) -> impl Iterator<Item = &'a SubtitleCue> {
        self.active_indices(cues, position).map(|i| &cues[i])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle::SubtitleTrack;

    fn cue(start: u64, end: u64) -> SubtitleCue {
        SubtitleCue { start: Duration::from_millis(start), end: Duration::from_millis(end), text: String::new() }
    }

    #[test]
    fn a_long_overlay_does_not_keep_expired_blocks_in_the_search() {
        let mut cues = vec![cue(0, 100_000)];
        cues.extend((1..65_536).map(|i| cue(i, i + 1)));
        let index = CueIndex::build(&cues);
        let t = Duration::from_millis(65_535);
        assert_eq!(index.blocks(t).collect::<Vec<_>>(), [0, 65_535 / BLOCK]);
        assert_eq!(index.active_at(&cues, t).count(), 2);
        assert_eq!(index.active_at(&cues, Duration::from_secs(100)).count(), 0);
    }

    #[test]
    fn growth_insertions_and_reverse_seeks_match_a_linear_scan() {
        let mut track = SubtitleTrack::empty(None);
        for i in 0..1050 {
            track.push_cue(cue(i, i + 1 + (i * 23 % 65)));
        }
        for i in [1024, 31, 0, 64, 97, 34] {
            track.push_cue(cue(i, 1536));
        }
        for ms in (0..=1536).rev() {
            let t = Duration::from_millis(ms);
            let expected = track.cues().iter().filter(|c| c.start <= t && t < c.end);
            assert!(track.active_at(t).eq(expected), "at {ms} ms");
        }
        track.clear();
        assert_eq!(track.active_at(Duration::ZERO).count(), 0);
        track.push_cue(cue(0, 1));
        assert_eq!(track.active_at(Duration::ZERO).count(), 1);
    }
}
