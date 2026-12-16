use anchor_lang::prelude::*;

pub const CONTRIBUTION_QUEUE_SEED: &str = "contribution_queue";
pub const CONTRIBUTION_QUEUE_VAULT_SEED: &str = "contribution_queue_vault";
pub const QUEUED_CONTRIBUTION_SEED: &str = "queued_contribution";
/// How many past arrivals (moves from the contribution queue into the treasury) are remembered.
pub const ARRIVAL_SLOTS: usize = 16;

/// One move of queued contributions into the treasury: the pool's state at that moment.
#[derive(AnchorSerialize, AnchorDeserialize, Clone, Copy, Default, Debug, PartialEq, InitSpace)]
pub struct Arrival {
    /// `ContributionQueue.out_total` after this move.
    pub out_after: u64,
    /// `TreasuryPool.decay_factor` right after the move.
    pub decay_factor: u128,
    /// `TreasuryPool.provider_reward_index` at the move.
    pub reward_index: u128,
    /// `TreasuryPool.epoch` at the move.
    pub pool_epoch: u64,
}

/// Waiting line for treasury contributions that do not fit into the full treasury (5 M LXR).
///
/// Contributions are first come, first served: a contribution's position is the running total of
/// everything queued up to and including it (`QueuedContribution.end`). It has arrived once
/// `out_total` reaches that position. LXR returned by sellers keep going first (exit waiting line).
/// A queued contribution earns nothing until it has arrived; from then on it earns like any other.
#[account]
#[derive(InitSpace)]
pub struct ContributionQueue {
    pub bump: u8,
    /// LXR ever put into the contribution queue.
    pub in_total: u64,
    /// LXR ever moved from the contribution queue into the treasury.
    pub out_total: u64,
    /// Next slot of `arrivals` to write.
    pub head: u32,
    /// Filled slots of `arrivals` (at most `ARRIVAL_SLOTS`).
    pub count: u32,
    pub arrivals: [Arrival; ARRIVAL_SLOTS],
}

impl ContributionQueue {
    pub const LEN: usize = 8 + Self::INIT_SPACE;

    pub fn record(&mut self, moved: u64, decay_factor: u128, reward_index: u128, pool_epoch: u64) {
        self.out_total = self.out_total.saturating_add(moved);
        self.arrivals[self.head as usize % ARRIVAL_SLOTS] = Arrival { out_after: self.out_total, decay_factor, reward_index, pool_epoch };
        self.head = (self.head + 1) % ARRIVAL_SLOTS as u32;
        self.count = (self.count + 1).min(ARRIVAL_SLOTS as u32);
    }
}

/// A contribution of one wallet that waits in the contribution queue (at most one per wallet at a time,
/// so it occupies the queue positions `end - amount` to `end` in one piece).
#[account]
#[derive(InitSpace)]
pub struct QueuedContribution {
    pub owner: Pubkey,
    pub bump: u8,
    /// LXR waiting (0 = nothing queued).
    pub amount: u64,
    /// Queue position: `ContributionQueue.in_total` right after this contribution joined.
    pub end: u64,
}

impl QueuedContribution {
    pub const LEN: usize = 8 + Self::INIT_SPACE;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_the_last_moves_in_a_ring() {
        let mut q = ContributionQueue { bump: 0, in_total: 0, out_total: 0, head: 0, count: 0, arrivals: [Arrival::default(); ARRIVAL_SLOTS] };
        for i in 0..(ARRIVAL_SLOTS as u64 + 5) {
            q.record(10, 1000 - i as u128, i as u128, 0);
        }
        assert_eq!(q.count as usize, ARRIVAL_SLOTS);
        assert_eq!(q.out_total, 10 * (ARRIVAL_SLOTS as u64 + 5));
        let newest = q.arrivals[(q.head as usize + ARRIVAL_SLOTS - 1) % ARRIVAL_SLOTS];
        assert_eq!(newest.out_after, q.out_total);
        let oldest = q.arrivals[q.head as usize % ARRIVAL_SLOTS];
        assert_eq!(oldest.out_after, 60); // moves 1-5 are forgotten
    }
}
