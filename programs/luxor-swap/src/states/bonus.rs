use crate::constants::MIN_SWAPPED_FOR_BONUS;
use crate::error::ErrorCode;
use crate::PRECISION;
use anchor_lang::prelude::*;

/// PDA seed of the global bonus bookkeeping.
pub const BONUS_STATE_SEED: &str = "bonus_state";
/// PDA seed prefix of a wallet's bonus position.
pub const BONUS_POSITION_SEED: &str = "bonus_position";

/// Rewards of the stake that nobody holds shares for any more.
///
/// A sale with refund removes the seller's reward shares, but the SOL stays staked (`ReserveState::
/// orphan_principal`) and keeps its place in the buyback divisor. The LXR bought for that part is
/// booked here and shared among the positions with at least `MIN_SWAPPED_FOR_BONUS` swapped, in
/// proportion to their reward shares. The normal reward index is not affected.
#[account]
#[derive(Default, Debug)]
pub struct BonusState {
    pub bump: u8,
    /// Bonus LXR per unit of weight, scaled by `PRECISION`.
    pub index: u128,
    /// Sum of the weights of all bonus positions.
    pub total_weight: u64,
    pub total_distributed: u64,
}

impl BonusState {
    pub const LEN: usize = 8 + 1 + 16 + 8 * 2;

    /// Books the ownerless part of one buyback swap: `lxr_bought * orphan_shares / divisor`.
    /// Returns the LXR that were credited to the index. While nobody qualifies nothing is booked and
    /// nothing is saved up: a backlog would go to whoever joins first.
    pub fn fund(&mut self, lxr_bought: u64, orphan_shares: u64, divisor: u64) -> Result<u64> {
        if divisor == 0 {
            return Ok(0);
        }
        let amount = (lxr_bought as u128 * orphan_shares.min(divisor) as u128 / divisor as u128) as u64;
        if self.total_weight == 0 {
            return Ok(0);
        }
        let delta = (amount as u128).checked_mul(PRECISION).ok_or(ErrorCode::MathOverflow)? / self.total_weight as u128;
        self.index = self.index.checked_add(delta).ok_or(ErrorCode::MathOverflow)?;
        self.total_distributed = self.total_distributed.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
        Ok(amount)
    }
}

/// A wallet's part in the bonus. `weight` mirrors its reward shares while it is above the threshold;
/// every instruction that changes those shares updates it.
#[account]
#[derive(Default, Debug)]
pub struct BonusPosition {
    pub owner: Pubkey,
    pub bump: u8,
    pub weight: u64,
    pub index_checkpoint: u128,
    /// Bonus LXR earned and not yet moved into the user's rewards (done by `redeem` and a sale,
    /// where the same "you must still hold your LXR" rule applies as for normal rewards).
    pub accrued: u64,
}

impl BonusPosition {
    pub const LEN: usize = 8 + 32 + 1 + 8 + 16 + 8;

    /// Books what the current weight earned since the last call.
    pub fn settle(&mut self, state: &BonusState) -> Result<()> {
        let delta = state.index.checked_sub(self.index_checkpoint).ok_or(ErrorCode::MathOverflow)?;
        let gained = (self.weight as u128).checked_mul(delta).ok_or(ErrorCode::MathOverflow)? / PRECISION;
        self.accrued = self
            .accrued
            .checked_add(u64::try_from(gained).map_err(|_| error!(ErrorCode::MathOverflow))?)
            .ok_or(ErrorCode::MathOverflow)?;
        self.index_checkpoint = state.index;
        Ok(())
    }

    /// Settles with the old weight, then takes the new one.
    pub fn set_weight(&mut self, state: &mut BonusState, weight: u64) -> Result<()> {
        self.settle(state)?;
        state.total_weight = state
            .total_weight
            .checked_sub(self.weight)
            .and_then(|t| t.checked_add(weight))
            .ok_or(ErrorCode::MathOverflow)?;
        self.weight = weight;
        Ok(())
    }

    /// Identifies a freshly created position.
    pub fn init(&mut self, owner: Pubkey, bump: u8) {
        self.owner = owner;
        self.bump = bump;
    }
}

/// Weight a position has right now: its reward shares, if enough SOL swapped for LXR is still in it.
pub fn bonus_weight(total_staked_sol: u64, base_lxr_holdings: u64, effective_shares: u64, blacklisted_sol: u64) -> u64 {
    if total_staked_sol >= MIN_SWAPPED_FOR_BONUS && base_lxr_holdings > 0 && blacklisted_sol == 0 {
        effective_shares
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const LXR: u64 = 1_000_000_000;

    fn pos() -> BonusPosition {
        BonusPosition::default()
    }

    #[test]
    fn only_the_ownerless_part_is_shared_by_weight() {
        let (mut s, mut a, mut b) = (BonusState::default(), pos(), pos());
        a.set_weight(&mut s, 30 * LXR).unwrap();
        b.set_weight(&mut s, 10 * LXR).unwrap();
        // 1000 LXR bought, 20 of 100 shares have no owner -> 200 LXR bonus, split 3:1
        assert_eq!(s.fund(1000 * LXR, 20 * LXR, 100 * LXR).unwrap(), 200 * LXR);
        a.settle(&s).unwrap();
        b.settle(&s).unwrap();
        assert_eq!((a.accrued, b.accrued), (150 * LXR, 50 * LXR));
    }

    #[test]
    fn nothing_is_saved_up_while_nobody_is_eligible() {
        let (mut s, mut a) = (BonusState::default(), pos());
        assert_eq!(s.fund(1000, 50, 100).unwrap(), 0);
        a.set_weight(&mut s, LXR).unwrap();
        assert_eq!(a.accrued, 0, "joining alone pays nothing");
        assert_eq!(s.fund(1000, 50, 100).unwrap(), 500, "only this swap's part");
        a.settle(&s).unwrap();
        assert_eq!(a.accrued, 500);
    }

    #[test]
    fn nothing_retroactive_and_nothing_after_leaving() {
        let (mut s, mut a, mut b) = (BonusState::default(), pos(), pos());
        a.set_weight(&mut s, LXR).unwrap();
        s.fund(100 * LXR, 1, 1).unwrap();
        b.set_weight(&mut s, LXR).unwrap();
        assert_eq!(b.accrued, 0);
        a.set_weight(&mut s, 0).unwrap();
        s.fund(40 * LXR, 1, 1).unwrap();
        a.settle(&s).unwrap();
        b.settle(&s).unwrap();
        assert_eq!((a.accrued, b.accrued, s.total_weight), (100 * LXR, 40 * LXR, LXR));
    }

    #[test]
    fn never_hands_out_more_than_the_ownerless_part() {
        let mut s = BonusState::default();
        let mut p: Vec<BonusPosition> = (0..7).map(|_| pos()).collect();
        for (i, x) in p.iter_mut().enumerate() {
            x.set_weight(&mut s, 3 + i as u64 * 1_000_003).unwrap();
        }
        s.fund(999_999_999_999, 333, 1000).unwrap();
        let paid: u64 = p.iter_mut().map(|x| { x.settle(&s).unwrap(); x.accrued }).sum();
        assert!(paid <= 999_999_999_999 * 333 / 1000);
        assert_eq!(s.fund(100, 500, 100).unwrap(), 100, "orphan share is capped at the whole divisor");
    }

    #[test]
    fn weight_needs_the_threshold_and_an_active_position() {
        let t = MIN_SWAPPED_FOR_BONUS;
        assert_eq!(bonus_weight(t, 1, 7, 0), 7);
        assert_eq!(bonus_weight(t - 1, 1, 7, 0), 0);
        assert_eq!(bonus_weight(t, 0, 7, 0), 0);
        assert_eq!(bonus_weight(t, 1, 7, 1), 0);
    }
}
