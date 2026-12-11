use crate::constants::*;
use anchor_lang::prelude::*;

pub const BUYBACK_PLAN_SEED: &str = "buyback_plan";

/// What a buyback cycle decided in step 1 (kept until step 3).
#[account]
#[derive(Default, Debug)]
pub struct BuybackPlan {
    pub bump: u8,
    pub active: bool,
    /// Lamports split off the main stake (the rewards that leave the stake).
    pub withdraw: u64,
    /// Part of `withdraw` that is paid out in SOL to the treasury contributors.
    pub provider_part: u64,
    /// Rewards that stay staked and join the fee principal.
    pub fee_new: u64,
}

impl BuybackPlan {
    pub const LEN: usize = 8 + 1 + 1 + 8 * 3;
}

/// Result of the split decision for `avail` lamports of unspent rewards.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Split {
    pub withdraw: u64,
    pub provider_part: u64,
    pub fee_new: u64,
    pub buy: u64,
}

/// Divides the rewards.
/// - `user_shares`: divisor of the LXR reward index (users' stake in the main stake)
/// - `fee_principal`: stake that belongs to the fee
/// - `providers_exist`: at least one contributor still has an effective claim
///
/// The share of the rewards earned by the fee principal (`R_fee`) goes to the contributors in SOL
/// (or stays staked when there are none). From the users' share 20 % stay staked (new fee
/// principal), the rest buys LXR for the stakers. Invariant: `fee_new + provider_part + buy == avail`.
pub fn plan_buyback(avail: u64, user_shares: u64, fee_principal: u64, providers_exist: bool) -> Option<Split> {
    let denom = user_shares as u128 + fee_principal as u128;
    let r_fee = if denom == 0 { 0 } else { (avail as u128 * fee_principal as u128 / denom) as u64 };
    let r_user = avail - r_fee;
    let fee20 = (r_user as u128 * FEE_TREASURY_RATE as u128 / RATE_DENOMINATOR as u128) as u64;
    let (provider_part, fee_new) = if providers_exist { (r_fee, fee20) } else { (0, fee20 + r_fee) };
    let withdraw = avail - fee_new;
    let buy = withdraw - provider_part;
    // the Stake program refuses smaller pieces; the swap needs something to buy with
    if withdraw < MIN_STAKE_SPLIT || buy == 0 {
        return None;
    }
    Some(Split { withdraw, provider_part, fee_new, buy })
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOL: u64 = 1_000_000_000;

    #[test]
    fn no_fee_principal_yet_is_the_plain_80_20_split() {
        let s = plan_buyback(2 * SOL, 500 * SOL, 0, true).unwrap();
        assert_eq!(s.fee_new, 400_000_000); // 20 % stays staked
        assert_eq!(s.provider_part, 0);
        assert_eq!(s.buy, 1_600_000_000);
        assert_eq!(s.withdraw, 1_600_000_000);
        assert_eq!(s.fee_new + s.provider_part + s.buy, 2 * SOL);
    }

    #[test]
    fn fee_principal_earns_its_share_for_the_contributors() {
        // fee principal is 10 % of the stake: it earns 10 % of 2 SOL = 0.2 SOL
        let s = plan_buyback(2 * SOL, 900 * SOL, 100 * SOL, true).unwrap();
        assert_eq!(s.provider_part, 200_000_000);
        assert_eq!(s.fee_new, 360_000_000); // 20 % of the users' 1.8 SOL
        assert_eq!(s.buy, 1_440_000_000);
        assert_eq!(s.fee_new + s.provider_part + s.buy, 2 * SOL);
        assert_eq!(s.withdraw, s.provider_part + s.buy);
    }

    #[test]
    fn without_contributors_the_fee_share_stays_staked() {
        let s = plan_buyback(2 * SOL, 900 * SOL, 100 * SOL, false).unwrap();
        assert_eq!(s.provider_part, 0);
        assert_eq!(s.fee_new, 360_000_000 + 200_000_000);
        assert_eq!(s.fee_new + s.buy, 2 * SOL);
    }

    #[test]
    fn too_small_to_split_waits() {
        // 1 SOL of rewards: 20 % stay staked, only 0.8 SOL could leave: below the 1 SOL piece
        assert_eq!(plan_buyback(SOL, 500 * SOL, 0, true), None);
        // 1.25 SOL is the smallest amount that leaves exactly 1 SOL
        let s = plan_buyback(1_250_000_000, 500 * SOL, 0, true).unwrap();
        assert_eq!(s.withdraw, SOL);
    }

    #[test]
    fn nothing_overflows_at_extremes() {
        let s = plan_buyback(u64::MAX / 2, u64::MAX / 2, u64::MAX / 2, true).unwrap();
        assert_eq!(s.fee_new + s.provider_part + s.buy, u64::MAX / 2);
    }
}
