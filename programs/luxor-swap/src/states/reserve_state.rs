use anchor_lang::prelude::*;

/// PDA seed of the reserve bookkeeping account.
pub const RESERVE_STATE_SEED: &str = "reserve_state";
/// PDA seed prefix of the transient split stake used to refill the reserve.
pub const REFILL_SPLIT_SEED: &str = "refill_split";

/// Smallest piece the Stake program lets us split off an active stake
/// (= minimum delegation, 1 SOL on mainnet and devnet).
pub const MIN_REFILL_CHUNK: u64 = 1_000_000_000;

/// Bookkeeping for refunds and the automatic refill of the SOL reserve.
///
/// - `orphan_principal`: SOL that users deposited and that stays staked after
///   they were refunded and exited. It belongs to nobody but the protocol and
///   is the source for refilling the reserve.
/// - `reserve_debt`: SOL the reserve has paid out as refunds and that has not
///   been refilled yet.
#[account]
#[derive(Default, Debug)]
pub struct ReserveState {
    pub bump: u8,
    pub orphan_principal: u64,
    pub reserve_debt: u64,
    /// Number of completed refills (also selects the next split account).
    pub refill_count: u64,
    pub total_refunded: u64,
    pub total_refilled: u64,
    /// Who paid the rent of the split account in step 1 (gets it back in step 3).
    pub refill_payer: Pubkey,
    /// Part of `orphan_principal` whose reward shares were handed to voters (blacklist). It stays
    /// in the buyback divisor when the stake is moved to the reserve, otherwise the voters' shares
    /// would be counted twice.
    pub divisor_exempt: u64,
    /// SOL of exit surpluses that still has to buy LXR back for the treasury (`exit_buyback`).
    pub exit_buyback_pending: u64,
    /// SOL spent on exit buybacks so far (statistics).
    pub total_exit_buyback: u64,
    /// Piece split off the stake for a refill that has not reached the reserve yet (between step 1
    /// and step 3). It already left `orphan_principal` but still backs the waiting tickets.
    pub refill_in_transit: u64,
}

impl ReserveState {
    pub const LEN: usize = 8 + 1 + 8 * 5 + 32 + 8 + 8 * 2 + 8;

    /// Piece to split off now. Besides the 1 SOL minimum on both sides it is capped so that
    /// the *delegated* stake keeps at least the minimum delegation (the Stake program checks
    /// the delegation, not the lamport balance) and the buyback divisor never reaches 0.
    pub fn refill_piece(&self, delegated_stake: u64, total_shares: u64) -> Option<u64> {
        let by_delegation = delegated_stake.checked_sub(MIN_REFILL_CHUNK)?;
        let by_shares = total_shares.checked_sub(MIN_REFILL_CHUNK)?;
        let piece = self.plan_refill()?.min(by_delegation).min(by_shares);
        (piece >= MIN_REFILL_CHUNK).then_some(piece)
    }

    /// Stake that backs the waiting tickets: the orphan principal plus a refill piece in transit.
    /// New tickets may only be queued up to this amount.
    pub fn queue_cover(&self) -> u64 {
        self.orphan_principal.saturating_add(self.refill_in_transit)
    }

    /// Size of the next refill piece, if a refill is due: both the debt and the
    /// orphan principal must reach the minimum piece size.
    pub fn plan_refill(&self) -> Option<u64> {
        // Something must be owed (paid-out refunds not yet refilled, or tickets in the queue) and the
        // orphan principal must reach the minimum piece size. A debt below the minimum piece still
        // triggers a refill of one minimum piece: the surplus simply grows the reserve.
        if self.reserve_debt == 0 || self.orphan_principal < MIN_REFILL_CHUNK {
            return None;
        }
        Some(self.reserve_debt.max(MIN_REFILL_CHUNK).min(self.orphan_principal))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(orphan: u64, debt: u64) -> ReserveState {
        ReserveState { orphan_principal: orphan, reserve_debt: debt, ..Default::default() }
    }

    #[test]
    fn piece_in_transit_keeps_backing_the_queue() {
        let mut r = st(5_000_000_000, 3_000_000_000);
        // step 1 moves 3 SOL out of the orphan principal; the cover for tickets stays the same
        r.orphan_principal -= 3_000_000_000;
        r.refill_in_transit = 3_000_000_000;
        assert_eq!(r.queue_cover(), 5_000_000_000);
        // step 3: the piece reached the reserve
        r.refill_in_transit = 0;
        assert_eq!(r.queue_cover(), 2_000_000_000);
    }

    #[test]
    fn refill_needs_a_debt_and_one_sol_of_orphan_stake() {
        assert_eq!(st(5_000_000_000, 999_999_999).plan_refill(), Some(1_000_000_000)); // small debt: one minimum piece
        assert_eq!(st(5_000_000_000, 1).plan_refill(), Some(1_000_000_000));
        assert_eq!(st(999_999_999, 5_000_000_000).plan_refill(), None); // orphan too small
        assert_eq!(st(5_000_000_000, 0).plan_refill(), None); // nothing owed
        assert_eq!(st(0, 0).plan_refill(), None);
    }

    #[test]
    fn piece_is_capped_by_delegation_and_divisor() {
        let s = st(9_500_000_000, 9_500_000_000);
        // 10 SOL delegated: at most 9 SOL may leave (1 SOL must stay delegated)
        assert_eq!(s.refill_piece(10_000_000_000, 50_000_000_000), Some(9_000_000_000));
        // the divisor must keep 1 SOL
        assert_eq!(s.refill_piece(50_000_000_000, 10_000_000_000), Some(9_000_000_000));
        // too little delegated stake left to split a 1 SOL piece
        assert_eq!(s.refill_piece(1_999_999_999, 50_000_000_000), None);
        assert_eq!(s.refill_piece(2_000_000_000, 50_000_000_000), Some(1_000_000_000));
        // nothing due stays nothing
        assert_eq!(st(0, 0).refill_piece(50_000_000_000, 50_000_000_000), None);
        // delegated stake of 0 (e.g. not delegated at all) cannot be split
        assert_eq!(s.refill_piece(0, 50_000_000_000), None);
    }

    #[test]
    fn refill_piece_is_min_of_debt_and_orphan() {
        assert_eq!(st(5_000_000_000, 2_500_000_000).plan_refill(), Some(2_500_000_000));
        assert_eq!(st(1_200_000_000, 4_000_000_000).plan_refill(), Some(1_200_000_000));
        assert_eq!(st(1_000_000_000, 1_000_000_000).plan_refill(), Some(1_000_000_000));
    }
}
