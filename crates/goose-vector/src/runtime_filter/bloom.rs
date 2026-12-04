// Copyright 2026 GooseDB Developers
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Probabilistic membership tests and their optional complete list of pruning keys.

use std::sync::Arc;

use goose_ir::hash::hash_u64;

// Each block has 64 bits. Four expected keys per block targets 16 bits per key;
// sparse_key_bytes uses the 512-byte minimum for tiny lists. Budgeted lists may use up to 8 KiB.
const TARGET_KEYS_PER_BLOCK: usize = 4;
const MIN_BLOCKS: usize = 64;
const MAX_METADATA_KEY_BYTES: usize = 8 * 1024;
// Select the block with low hash bits and its three probes with disjoint high six-bit slices.
const PROBE_SHIFTS: [u32; 3] = [46, 52, 58];

// Each block has 64 bits. Four expected keys per block targets 16 bits per key;
// the 512-byte minimum also bounds the tiny exact list used for metadata pruning.
const TARGET_KEYS_PER_BLOCK: usize = 4;
const MIN_BLOCKS: usize = 64;
const MAX_METADATA_KEY_BYTES: usize = 8 * 1024;
// Reuse three disjoint six-bit slices from the hash to probe one register.
const PROBE_SHIFTS: [u32; 3] = [12, 18, 24];

#[inline]
fn probe_mask(hash: u64) -> u64 {
    let bit = |shift| 1u64 << ((hash >> shift) & u64::from(u64::BITS - 1));
    let [first, second, third] = PROBE_SHIFTS;
    bit(first) | bit(second) | bit(third)
}

/// Cache-friendly 64-bit register-blocked Bloom filter (3 probes per 64-bit word).
#[derive(Debug, Clone, PartialEq)]
pub struct BloomFilter {
    blocks: Vec<u64>,
    shared_blocks: Option<Arc<Vec<u64>>>,
    mask: usize,
    // Complete integer key set, when small enough to prune gaps in file metadata.
    sparse_keys: Vec<i64>,
}

impl BloomFilter {
    fn block_count(expected_keys: usize) -> usize {
        (expected_keys / TARGET_KEYS_PER_BLOCK)
            .max(MIN_BLOCKS)
            .next_power_of_two()
    }

    /// Returns the allocation size in bytes for a Bloom filter sized to `expected_keys`.
    #[inline]
    pub fn estimated_bytes(expected_keys: usize) -> usize {
        let num_blocks = Self::block_count(expected_keys);
        num_blocks.saturating_mul(std::mem::size_of::<u64>())
    }

    /// Size limit for tiny literal lists and convenience builders without a metadata budget.
    pub fn sparse_key_bytes(rows: usize) -> usize {
        let bytes = rows.saturating_mul(size_of::<i64>());
        if bytes <= Self::estimated_bytes(0) {
            bytes
        } else {
            0
        }
    }

    /// Keep metadata pruning keys within 8 KiB and the joint Bloom allocation
    /// within four times the standalone Bloom size.
    pub fn metadata_key_bytes(rows: usize, distinct: usize) -> usize {
        let bytes = rows.saturating_mul(size_of::<i64>());
        let bloom = Self::estimated_bytes(distinct);
        if bytes <= MAX_METADATA_KEY_BYTES
            && bytes.saturating_add(bloom)
                <= bloom.saturating_mul(super::EXACT_FILTER_BUDGET_MULTIPLIER)
        {
            bytes
        } else {
            0
        }
    }

    pub fn with_expected_keys(expected_keys: usize) -> Self {
        let num_blocks = Self::block_count(expected_keys);
        Self {
            blocks: vec![0u64; num_blocks],
            shared_blocks: None,
            mask: num_blocks - 1,
            sparse_keys: Vec::new(),
        }
    }

    /// Shared blocks received from an exchange, without retaining a second copy.
    pub fn from_blocks(words: Arc<Vec<u64>>) -> Self {
        assert!(words.len().is_power_of_two());
        Self {
            mask: words.len() - 1,
            blocks: Vec::new(),
            shared_blocks: Some(words),
            sparse_keys: Vec::new(),
        }
    }

    pub fn insert_block_hash(blocks: &mut [u64], hash: u64) {
        let i = (hash as usize) & (blocks.len() - 1);
        blocks[i] |= probe_mask(hash);
    }

    #[inline]
    pub fn insert_hash(&mut self, h: u64) {
        if let Some(blocks) = self.shared_blocks.take() {
            self.blocks = Arc::unwrap_or_clone(blocks);
        }
        Self::insert_block_hash(&mut self.blocks, h);
    }

    #[inline]
    pub fn might_contain_hash(&self, h: u64) -> bool {
        let idx = (h as usize) & self.mask;
        let m = probe_mask(h);
        (self.blocks()[idx] & m) == m
    }

    pub(super) fn from_integer_keys(
        keys: impl Iterator<Item = i64>,
        distinct: usize,
        sparse_bytes: usize,
    ) -> Self {
        let mut filter = BloomFilter::with_expected_keys(distinct);
        let retain = keys.size_hint().1.is_some_and(|n| {
            let bytes = BloomFilter::metadata_key_bytes(n, distinct);
            bytes != 0 && bytes <= sparse_bytes
        });
        if retain {
            filter
                .sparse_keys
                .reserve_exact(keys.size_hint().1.unwrap());
        }
        for key in keys {
            filter.insert_hash(hash_u64(key as u64));
            if retain {
                filter.sparse_keys.push(key);
            }
        }
        filter.sparse_keys.sort_unstable();
        filter.sparse_keys.dedup();
        filter
    }

    pub(super) fn sorted_keys(&self) -> &[i64] {
        &self.sparse_keys
    }

    pub(super) fn allocated_bytes(&self) -> usize {
        self.blocks().capacity() * size_of::<u64>() + self.sparse_keys.capacity() * size_of::<i64>()
    }

    fn blocks(&self) -> &Vec<u64> {
        self.shared_blocks.as_deref().unwrap_or(&self.blocks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_filters_keep_the_block_selector_independent_of_the_probes() {
        // With 262144 blocks, low-bit probes overlap the 18-bit block selector.
        // Insert even integer keys and probe the disjoint odd half of the same domain.
        const KEYS: u64 = 1_000_000;
        let mut filter = BloomFilter::with_expected_keys(KEYS as usize);
        for key in 0..KEYS {
            filter.insert_hash(hash_u64(2 * key));
        }
        let mut false_positives = 0;
        for key in 0..KEYS {
            assert!(filter.might_contain_hash(hash_u64(2 * key)));
            false_positives += usize::from(filter.might_contain_hash(hash_u64(2 * key + 1)));
        }
        // A three-probe blocked filter at this load admits about one percent.
        assert!(
            false_positives < KEYS as usize * 15 / 1000,
            "{false_positives}"
        );
    }
}
