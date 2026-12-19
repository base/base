//! A max-heap that orders only its best entries.

use std::collections::BinaryHeap;

use rayon::prelude::*;

/// A max-heap for consumers that pop a small prefix of a large set, as a build pops a few
/// thousand of the hundreds of thousands of dormant transactions a burst wakes.
///
/// Only the best entries are kept in a binary heap, [`TopHeap::HEAPED`] at first; the rest wait
/// unordered in a reserve of chunks, every one of them below the heaped ones. Once the heap
/// empties, the next best are selected from the reserve in linear time, in parallel across chunks
/// for a large reserve, and each refill selects twice as many as the last, so popping `k` of `n`
/// entries refills about `log(k)` times. Added chunks are kept as they are, so adding entries
/// never copies them. Entries must be distinct, so the order is total.
#[derive(Debug)]
pub struct TopHeap<K: Ord> {
    heap: BinaryHeap<K>,
    /// Entries below every heaped one, unordered.
    reserve: Vec<Vec<K>>,
    /// How many entries `reserve` holds.
    reserved: usize,
    /// The least entry selected into the heap at its last refill, while the reserve is not empty.
    /// An added entry above it is heaped; one below it waits in the reserve.
    floor: Option<K>,
    /// How many entries the next refill selects.
    refill: usize,
}

impl<K: Ord + Clone + Send + Sync> TopHeap<K> {
    /// The most entries the first refill heaps.
    pub const HEAPED: usize = 4_096;

    /// The smallest reserve selected from in parallel.
    pub const PARALLEL_RESERVE: usize = 1 << 16;

    /// An empty heap.
    pub const fn new() -> Self {
        Self::with_first_refill(Self::HEAPED)
    }

    /// An empty heap whose first refill heaps `count` entries.
    pub const fn with_first_refill(count: usize) -> Self {
        Self {
            heap: BinaryHeap::new(),
            reserve: Vec::new(),
            reserved: 0,
            floor: None,
            refill: if count == 0 { 1 } else { count },
        }
    }

    /// Whether the heap holds no entries.
    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    /// The greatest entry.
    pub fn peek(&self) -> Option<&K> {
        self.heap.peek()
    }

    /// Removes and returns the greatest entry.
    pub fn pop(&mut self) -> Option<K> {
        let greatest = self.heap.pop();
        if self.heap.is_empty() {
            self.refill();
        }
        greatest
    }

    /// Adds `entries`.
    pub fn extend(&mut self, entries: Vec<K>) {
        if entries.len() > Self::HEAPED {
            return self.extend_chunks(vec![entries]);
        }
        for entry in entries {
            if self.floor.as_ref().is_none_or(|floor| entry > *floor) {
                self.heap.push(entry);
            } else {
                match self.reserve.last_mut() {
                    Some(chunk) => chunk.push(entry),
                    None => self.reserve.push(vec![entry]),
                }
                self.reserved += 1;
            }
        }
        if self.heap.is_empty() {
            self.refill();
        }
    }

    /// Adds the entries of `chunks`, kept as they are; selection runs in parallel across chunks.
    pub fn extend_chunks(&mut self, chunks: Vec<Vec<K>>) {
        // Selecting afresh costs about as much as placing each entry.
        let heaped = std::mem::take(&mut self.heap).into_vec();
        for chunk in std::iter::once(heaped).chain(chunks).filter(|chunk| !chunk.is_empty()) {
            self.reserved += chunk.len();
            self.reserve.push(chunk);
        }
        self.floor = None;
        self.refill();
    }

    /// Removes every entry.
    pub fn clear(&mut self) {
        self.heap.clear();
        self.reserve.clear();
        self.reserved = 0;
        self.floor = None;
        self.refill = Self::HEAPED;
    }

    /// Moves the best reserved entries into the empty heap.
    fn refill(&mut self) {
        if !self.heap.is_empty() || self.reserved == 0 {
            return;
        }
        let count = self.refill;
        self.refill = self.refill.saturating_mul(2);
        if self.reserved <= count {
            let all = std::mem::take(&mut self.reserve).into_iter().flatten().collect::<Vec<_>>();
            self.heap = BinaryHeap::from(all);
            self.reserved = 0;
            self.floor = None;
            return;
        }
        let best = if self.reserved < Self::PARALLEL_RESERVE {
            let mut all =
                std::mem::take(&mut self.reserve).into_iter().flatten().collect::<Vec<_>>();
            let at = all.len() - count;
            all.select_nth_unstable(at);
            let best = all.split_off(at);
            self.reserve.push(all);
            best
        } else {
            self.take_best_parallel(count)
        };
        self.reserved -= best.len();
        self.floor = best.iter().min().cloned();
        self.heap = BinaryHeap::from(best);
    }

    /// Removes and returns the best `count` reserved entries, fewer than the reserve holds. Each
    /// chunk's best `count` hold the overall best, which bound the least of those.
    fn take_best_parallel(&mut self, count: usize) -> Vec<K> {
        let mut candidates: Vec<K> = self
            .reserve
            .par_iter_mut()
            .flat_map_iter(|chunk| {
                let at = chunk.len().saturating_sub(count);
                if at > 0 {
                    chunk.select_nth_unstable(at);
                }
                chunk[at..].to_vec()
            })
            .collect();
        let at = candidates.len() - count;
        candidates.select_nth_unstable(at);
        let least = candidates.swap_remove(at);
        // The overall best lie in the chunks' best, which the selection left at each chunk's end.
        let best = self
            .reserve
            .par_iter_mut()
            .flat_map_iter(|chunk| {
                let start = chunk.len().saturating_sub(count);
                let tail = &mut chunk[start..];
                let mut kept = 0;
                for index in 0..tail.len() {
                    if tail[index] < least {
                        tail.swap(kept, index);
                        kept += 1;
                    }
                }
                chunk.split_off(start + kept)
            })
            .collect();
        self.reserve.retain(|chunk| !chunk.is_empty());
        best
    }
}

impl<K: Ord + Clone + Send + Sync> Default for TopHeap<K> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic sequence of distinct values in scrambled order.
    fn scrambled(count: u64, seed: u64) -> Vec<u64> {
        (0..count).map(|value| value.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ seed).collect()
    }

    #[test]
    fn pops_in_descending_order_across_refills_and_interleaved_adds() {
        let mut heap = TopHeap::new();
        let mut reference = BinaryHeap::new();
        let mut added = scrambled(20_000, 7).into_iter();
        // A large batch, then small batches between pops, some above and some below the floor.
        let batch: Vec<_> = added.by_ref().take(10_000).collect();
        reference.extend(batch.iter().copied());
        heap.extend(batch);
        let mut step = 0;
        while !reference.is_empty() || added.len() > 0 {
            step += 1;
            if step % 3 == 0 {
                let batch: Vec<_> = added.by_ref().take(5).collect();
                reference.extend(batch.iter().copied());
                heap.extend(batch);
            }
            assert_eq!(heap.peek(), reference.peek());
            assert_eq!(heap.pop(), reference.pop());
        }
        assert!(heap.is_empty());
        assert_eq!(heap.pop(), None);
    }

    #[test]
    fn a_large_batch_into_a_partly_popped_heap_keeps_the_order() {
        let mut heap = TopHeap::new();
        let mut reference = BinaryHeap::new();
        let first = scrambled(9_000, 1);
        reference.extend(first.iter().copied());
        heap.extend(first);
        for _ in 0..100 {
            assert_eq!(heap.pop(), reference.pop());
        }
        let second = scrambled(9_000, 2);
        reference.extend(second.iter().copied());
        heap.extend(second);
        while let Some(expected) = reference.pop() {
            assert_eq!(heap.pop(), Some(expected));
        }
        assert!(heap.is_empty());
    }

    #[test]
    fn a_reserve_selected_in_parallel_pops_in_descending_order() {
        let mut heap = TopHeap::new();
        let mut reference = BinaryHeap::new();
        let values = scrambled(3 * TopHeap::<u64>::PARALLEL_RESERVE as u64, 11);
        reference.extend(values.iter().copied());
        heap.extend(values);
        // Enough pops to refill several times, from a reserve selected in parallel each time.
        for _ in 0..(TopHeap::<u64>::HEAPED * 20) {
            assert_eq!(heap.pop(), reference.pop());
        }
        heap.extend(scrambled(10, 12));
        reference.extend(scrambled(10, 12));
        while let Some(expected) = reference.pop() {
            assert_eq!(heap.pop(), Some(expected));
        }
        assert!(heap.is_empty());
    }

    #[test]
    fn chunks_added_whole_pop_in_descending_order() {
        let mut heap = TopHeap::new();
        let mut reference = BinaryHeap::new();
        let chunks: Vec<Vec<u64>> = (0..12)
            .map(|seed| scrambled(TopHeap::<u64>::PARALLEL_RESERVE as u64 / 4 + seed, seed))
            .collect();
        reference.extend(chunks.iter().flatten().copied());
        heap.extend_chunks(chunks);
        for step in 0..(TopHeap::<u64>::HEAPED * 12) {
            if step % 1000 == 0 {
                let added = scrambled(3, 100 + step as u64);
                reference.extend(added.iter().copied());
                heap.extend(added);
            }
            assert_eq!(heap.pop(), reference.pop());
        }
        while let Some(expected) = reference.pop() {
            assert_eq!(heap.pop(), Some(expected));
        }
        assert!(heap.is_empty());
    }

    #[test]
    fn clearing_empties_heap_and_reserve() {
        let mut heap = TopHeap::new();
        heap.extend(scrambled(10_000, 3));
        heap.clear();
        assert!(heap.is_empty());
        heap.extend(vec![1, 3, 2]);
        assert_eq!(
            (heap.pop(), heap.pop(), heap.pop(), heap.pop()),
            (Some(3), Some(2), Some(1), None)
        );
    }
}
