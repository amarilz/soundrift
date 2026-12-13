use std::ops::Range;

use rand::Rng;

/// Timeline coordinates in nanoseconds.
pub type Tick = u64;
pub const SECOND: Tick = 1_000_000_000;

#[derive(Debug)]
pub struct Timeline {
    ends: Vec<Tick>,
    total: Tick,
}

impl Timeline {
    pub fn new(durations: impl IntoIterator<Item = Tick>) -> Option<Self> {
        let mut ends = Vec::new();
        let mut total: Tick = 0;
        for duration in durations {
            if duration == 0 {
                return None;
            }
            total = total.checked_add(duration)?;
            ends.push(total);
        }
        (!ends.is_empty()).then_some(Self { ends, total })
    }

    pub fn total(&self) -> Tick {
        self.total
    }

    pub fn entry(&self, index: usize) -> Range<Tick> {
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        start..self.ends[index]
    }

    pub fn resolve(&self, global: Tick) -> Option<(usize, Tick)> {
        if global >= self.total {
            return None;
        }
        let index = self.ends.partition_point(|&end| end <= global);
        Some((index, global - self.entry(index).start))
    }

    pub fn global(&self, index: usize, local: Tick) -> Option<Tick> {
        self.ends.get(index)?;
        let entry = self.entry(index);
        (local < entry.end - entry.start).then(|| entry.start + local)
    }

    pub fn shift(&self, global: Tick, offset: i64) -> Tick {
        (i128::from(global) + i128::from(offset)).rem_euclid(i128::from(self.total)) as Tick
    }

    pub fn next(&self, index: usize) -> usize {
        (index + 1) % self.ends.len()
    }
}

#[derive(Clone, Debug)]
pub struct History {
    total: Tick,
    intervals: Vec<Range<Tick>>,
}

impl History {
    pub fn new(total: Tick) -> Self {
        Self {
            total,
            intervals: Vec::new(),
        }
    }

    pub fn intervals(&self) -> &[Range<Tick>] {
        &self.intervals
    }

    pub fn clear(&mut self) {
        self.intervals.clear();
    }

    pub fn add(&mut self, start: Tick, end: Tick) {
        let end = end.min(self.total);
        if start >= end {
            return;
        }
        let first = self
            .intervals
            .partition_point(|interval| interval.end < start);
        let last = self
            .intervals
            .partition_point(|interval| interval.start <= end);
        if first == last {
            self.intervals.insert(first, start..end);
        } else {
            let start = start.min(self.intervals[first].start);
            let end = end.max(self.intervals[last - 1].end);
            self.intervals[first] = start..end;
            self.intervals.drain(first + 1..last);
        }
    }

    pub fn unique(&self) -> Tick {
        self.intervals
            .iter()
            .map(|interval| interval.end - interval.start)
            .sum()
    }

    pub fn available(&self) -> impl Iterator<Item = Range<Tick>> + '_ {
        let starts = std::iter::once(0).chain(self.intervals.iter().map(|interval| interval.end));
        let ends = self
            .intervals
            .iter()
            .map(|interval| interval.start)
            .chain(std::iter::once(self.total));
        starts
            .zip(ends)
            .filter_map(|(start, end)| (start < end).then_some(start..end))
    }

    pub fn random(&self, rng: &mut impl Rng) -> Option<Tick> {
        let available = self.total - self.unique();
        (available > 0)
            .then(|| rng.gen_range(0..available))
            .and_then(|offset| self.at_available_offset(offset))
    }

    fn at_available_offset(&self, mut offset: Tick) -> Option<Tick> {
        for gap in self.available() {
            let length = gap.end - gap.start;
            if offset < length {
                return Some(gap.start + offset);
            }
            offset -= length;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rand::{SeedableRng, rngs::StdRng};

    #[test]
    fn boundaries_and_circular_seeks() {
        let timeline = Timeline::new([2, 4, 9]).unwrap();
        assert_eq!(timeline.total(), 15);
        assert_eq!(timeline.entry(0), 0..2);
        assert_eq!(timeline.entry(1), 2..6);
        assert_eq!(timeline.entry(2), 6..15);
        assert_eq!(timeline.resolve(0), Some((0, 0)));
        assert_eq!(timeline.resolve(2), Some((1, 0)));
        assert_eq!(timeline.resolve(14), Some((2, 8)));
        assert_eq!(timeline.resolve(15), None);
        assert_eq!(timeline.global(1, 4), None);
        assert_eq!(timeline.shift(0, 10), 10);
        assert_eq!(timeline.shift(2, -10), 7);
        assert_eq!(timeline.shift(14, 10), 9);
        let short = Timeline::new([3]).unwrap();
        assert_eq!(short.shift(0, -10), 2);
        assert_eq!(short.next(0), 0);
        assert!(Timeline::new([]).is_none());
        assert!(Timeline::new([0]).is_none());
        assert!(Timeline::new([u64::MAX, 1]).is_none());
    }

    #[test]
    fn available_offsets_weight_each_interval_by_its_length() {
        let mut history = History::new(12);
        history.add(9, 15);
        history.add(4, 6);
        history.add(1, 4);
        history.add(3, 5);
        history.add(8, 8);
        assert_eq!(history.intervals(), &[1..6, 9..12]);
        assert_eq!(history.available().collect::<Vec<_>>(), [0..1, 6..9]);
        let offsets: Vec<_> = (0..5)
            .map(|offset| history.at_available_offset(offset))
            .collect();
        assert_eq!(offsets, [Some(0), Some(6), Some(7), Some(8), None]);
        history.add(0, 8);
        assert_eq!(history.at_available_offset(0), Some(8));
        history.add(8, 9);
        assert!(history.random(&mut StdRng::seed_from_u64(0)).is_none());
        history.clear();
        assert_eq!(history.available().next(), Some(0..12));
    }

    proptest! {
        #[test]
        fn normalization_preserves_the_union(input in proptest::collection::vec((0u64..80, 0u64..80), 0..80)) {
            let mut history = History::new(64);
            for &(start, end) in &input {
                history.add(start, end);
            }
            let expected: Vec<_> = (0..64).filter(|point| input.iter().any(|&(a, b)| a <= *point && *point < b)).collect();
            let actual: Vec<_> = history.intervals().iter().cloned().flatten().collect();
            prop_assert_eq!(&expected, &actual);
            prop_assert!(history.intervals().windows(2).all(|pair| pair[0].end < pair[1].start));
            prop_assert!(history.intervals().iter().all(|i| i.start < i.end && i.end <= 64));
            let original = history.intervals().to_vec();
            for interval in &original {
                history.add(interval.start, interval.end);
            }
            prop_assert_eq!(history.intervals(), &original);
            let available: Vec<_> = history.available().flatten().collect();
            prop_assert_eq!(history.unique() as usize + available.len(), 64);
            for seed in 0..8 {
                let position = history.random(&mut StdRng::seed_from_u64(seed));
                prop_assert_eq!(position.is_none(), available.is_empty());
                if let Some(position) = position {
                    prop_assert!(available.contains(&position));
                }
            }
        }

        #[test]
        fn timeline_round_trip(lengths in proptest::collection::vec(1u64..500, 1..20), offset in any::<u64>()) {
            let timeline = Timeline::new(lengths).unwrap();
            let global = offset % timeline.total();
            let (index, local) = timeline.resolve(global).unwrap();
            prop_assert_eq!(timeline.global(index, local), Some(global));
        }
    }
}
