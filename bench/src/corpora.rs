//! Deterministic benchmark corpora shared across Artemis crates.
//!
//! Each milestone extends this module with representative workloads:
//! - Milestone 1: [`dataloader`] key distributions (unique, duplicated, Zipf, nested levels)
//! - Milestone 2+: SDL schemas, executable queries, and federation entity batches

/// Minimal deterministic `SplitMix64` PRNG so benchmark corpora are reproducible
/// without pulling in external RNG crates.
#[derive(Debug, Clone)]
pub struct DeterministicRng {
    state: u64,
}

impl DeterministicRng {
    /// Create a new PRNG with a fixed seed.
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Generate the next `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Generate a uniform `f64` in `[0.0, 1.0)`.
    #[allow(clippy::cast_precision_loss)]
    pub fn next_f64(&mut self) -> f64 {
        // Use the top 53 bits for an exact IEEE-754 mantissa.
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }
}

/// Key distributions for benchmarking `artemis-dataloader`.
pub mod dataloader {
    use super::DeterministicRng;

    /// Generate `count` distinct sequential keys `0..count`.
    pub fn unique_keys(count: usize) -> Vec<u64> {
        (0..count as u64).collect()
    }

    /// Generate `count` keys drawn uniformly from `0..unique_cardinality`.
    ///
    /// Useful for measuring deduplication and cache-hit paths under controlled
    /// duplication ratios.
    pub fn duplicated_keys(count: usize, unique_cardinality: usize, seed: u64) -> Vec<u64> {
        let cardinality = unique_cardinality.max(1) as u64;
        let mut rng = DeterministicRng::new(seed);
        (0..count).map(|_| rng.next_u64() % cardinality).collect()
    }

    /// Generate `count` keys following a discrete Zipf-like power-law distribution
    /// over `0..unique_cardinality` with skew `exponent` (e.g. `1.1`).
    ///
    /// Models realistic GraphQL fan-out where a small set of popular entities
    /// accounts for a large fraction of `load()` calls.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    pub fn zipf_keys(
        count: usize,
        unique_cardinality: usize,
        exponent: f64,
        seed: u64,
    ) -> Vec<u64> {
        let n = unique_cardinality.max(1);
        let mut cdf = Vec::with_capacity(n);
        let mut sum = 0.0_f64;
        for rank in 1..=n {
            sum += 1.0 / (rank as f64).powf(exponent);
            cdf.push(sum);
        }
        for entry in &mut cdf {
            *entry /= sum;
        }

        let mut rng = DeterministicRng::new(seed);
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let u = rng.next_f64();
            let idx = cdf.partition_point(|&p| p < u).min(n - 1);
            out.push(idx as u64);
        }
        out
    }
}
