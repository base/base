//! Sampling of the pool's validity classification at the moment the builder relies on it.

/// Picks the classified candidates a build evaluates anyway, to catch a wrong classification.
///
/// The builder takes a candidate the pool classified as satisfying its conditions without
/// evaluating them, so a classification that should have been cleared would include a transaction
/// whose conditions fail. One in every [`Self::INTERVAL`] classified candidates is evaluated on
/// the block's state to detect that. The first pick moves with the block number, so every
/// position in a build is sampled over time, including in builds with few candidates.
#[derive(Debug)]
pub struct ClassificationSampler {
    /// Classified candidates left before the next one picked.
    until_next: u64,
}

impl ClassificationSampler {
    /// One classified candidate is picked in every this many.
    pub const INTERVAL: u64 = 64;

    /// A sampler for the build of block `block_number`.
    pub const fn new(block_number: u64) -> Self {
        Self { until_next: block_number % Self::INTERVAL }
    }

    /// Counts one classified candidate and returns whether to evaluate it.
    pub const fn pick(&mut self) -> bool {
        if self.until_next == 0 {
            self.until_next = Self::INTERVAL - 1;
            return true;
        }
        self.until_next -= 1;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_one_candidate_in_every_interval() {
        for block_number in [0, 1, 63, 64, 1_000_003] {
            let mut sampler = ClassificationSampler::new(block_number);
            let picks: Vec<_> = (0..640).map(|_| sampler.pick()).collect();
            for window in picks.windows(64) {
                assert_eq!(window.iter().filter(|picked| **picked).count(), 1, "{block_number}");
            }
        }
    }

    /// A build with a single classified candidate still gets it checked once in 64 blocks.
    #[test]
    fn the_first_candidate_is_picked_in_one_block_of_every_interval() {
        let picked = (500..564).filter(|block| ClassificationSampler::new(*block).pick()).count();
        assert_eq!(picked, 1);
    }
}
