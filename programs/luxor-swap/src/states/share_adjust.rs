use anchor_lang::prelude::*;

pub const SHARE_ADJUST_SEED: &str = "share_adjust";

/// Separates a user's *reward shares* from the deposit that backs refunds.
///
/// `UserStakeInfo.total_staked_sol` stays the SOL really paid (basis of the refund). The shares that
/// earn LXR rewards are `total_staked_sol - shares_out + shares_in`:
/// - `shares_out`: shares handed to others (a blacklist, or reserved for the reserve)
/// - `shares_in`: shares received (an approved blacklist, the one-time admin stake transfer)
/// - `base_out`: the part of `base_lxr_holdings` that belongs to the shares handed out; it is left out
///   of the forfeiture ratio in `redeem` so that nobody is charged twice.
/// The global divisor `StakeInfo.total_staked_sol` does not change when shares move between users.
#[account]
#[derive(Default, Debug)]
pub struct ShareAdjust {
    pub owner: Pubkey,
    pub bump: u8,
    pub shares_in: u64,
    pub shares_out: u64,
    pub base_out: u64,
}

impl ShareAdjust {
    /// 8 + 32 + 1 + 8 * 3
    pub const LEN: usize = 8 + 32 + 1 + 8 * 3;

    /// Shares that earn rewards.
    pub fn effective_shares(&self, total_staked_sol: u64) -> u64 {
        // add before subtracting: shares received from others can be handed on again, so `shares_out`
        // may exceed the own deposit
        total_staked_sol
            .saturating_add(self.shares_in)
            .saturating_sub(self.shares_out)
    }

    /// LXR base used in the forfeiture ratio.
    pub fn effective_base(&self, base_lxr_holdings: u64) -> u64 {
        base_lxr_holdings.saturating_sub(self.base_out)
    }

    /// A sale of `paid_basis` SOL / `lxr_amount` LXR of the old position first uses up what was
    /// handed out, so the user's newer shares keep earning.
    /// Returns the part of `paid_basis` whose shares were already handed to voters.
    pub fn after_sale(&mut self, paid_basis: u64, lxr_amount: u64) -> u64 {
        let consumed = self.shares_out.min(paid_basis);
        self.shares_out -= consumed;
        self.base_out -= self.base_out.min(lxr_amount);
        consumed
    }

    /// Withdrawal of `amount` from the admin deposit (credited as `shares_in`). Like a refunded sale it first
    /// uses up what a blacklist handed out, so those shares are not counted a second time as ownerless shares.
    /// Returns the part whose shares were already handed to voters (to be added to `divisor_exempt`).
    pub fn withdraw_deposit(&mut self, amount: u64) -> u64 {
        self.shares_in -= amount;
        let consumed = self.shares_out.min(amount);
        self.shares_out -= consumed;
        consumed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reported 2026-12-27: owner with 10 SOL own stake and 80 SOL admin deposit, a voter with 50 SOL, 20 SOL
    /// orphan principal (divisor 160). A full blacklist moves 90 SOL of shares; the owner then withdraws 80 SOL.
    /// Active shares plus ownerless shares must still equal the divisor.
    #[test]
    fn deposit_withdrawal_after_blacklist_keeps_shares_conserved() {
        let sol = 1_000_000_000u64;
        let (owner_staked, voter_staked, divisor) = (10 * sol, 50 * sol, 160 * sol);
        let mut owner = ShareAdjust { shares_in: 80 * sol, ..Default::default() };
        let mut voter = ShareAdjust::default();
        let (mut orphan, mut exempt) = (20 * sol, 0u64);
        let moved = owner.effective_shares(owner_staked); // everything sold: all shares move
        owner.shares_out += moved;
        voter.shares_in += moved;
        let conserved = |o: &ShareAdjust, v: &ShareAdjust, orphan: u64, exempt: u64| {
            o.effective_shares(owner_staked) + v.effective_shares(voter_staked) + orphan.saturating_sub(exempt)
        };
        assert_eq!(conserved(&owner, &voter, orphan, exempt), divisor);
        exempt += owner.withdraw_deposit(80 * sol);
        orphan += 80 * sol;
        assert_eq!(conserved(&owner, &voter, orphan, exempt), divisor);
        assert_eq!((owner.shares_in, owner.shares_out, exempt), (0, 10 * sol, 80 * sol));
    }

    /// Without a blacklist nothing is exempt: the withdrawn shares become ownerless shares.
    #[test]
    fn deposit_withdrawal_without_blacklist_exempts_nothing() {
        let mut a = ShareAdjust { shares_in: 80, ..Default::default() };
        assert_eq!(a.withdraw_deposit(30), 0);
        assert_eq!((a.shares_in, a.shares_out), (50, 0));
        // partial blacklist: only the handed-out part is exempt
        let mut b = ShareAdjust { shares_in: 80, shares_out: 20, ..Default::default() };
        assert_eq!(b.withdraw_deposit(50), 20);
        assert_eq!((b.shares_in, b.shares_out), (30, 0));
    }

    #[test]
    fn handing_on_received_shares_never_creates_shares() {
        // deposit 10, received 100, half of the 110 effective shares handed away
        let mut a = ShareAdjust { shares_in: 100, shares_out: 55, ..Default::default() };
        assert_eq!(a.effective_shares(10), 55);
        // selling the whole own deposit afterwards removes exactly that deposit's remaining effect
        let consumed = a.after_sale(10, 0);
        assert_eq!((consumed, a.effective_shares(0)), (10, 55));
    }

    #[test]
    fn effective_shares_and_base() {
        let a = ShareAdjust { shares_in: 40, shares_out: 10, base_out: 7, ..Default::default() };
        assert_eq!(a.effective_shares(100), 130);
        assert_eq!(a.effective_base(50), 43);
        // never negative, never wraps
        let b = ShareAdjust { shares_out: 500, base_out: 500, ..Default::default() };
        assert_eq!(b.effective_shares(100), 0);
        assert_eq!(b.effective_base(100), 0);
        assert_eq!(ShareAdjust::default().effective_shares(u64::MAX), u64::MAX);
    }

    #[test]
    fn a_sale_uses_up_the_handed_out_part_first() {
        let mut a = ShareAdjust { shares_out: 60, base_out: 600, ..Default::default() };
        assert_eq!(a.after_sale(25, 100), 25);
        assert_eq!((a.shares_out, a.base_out), (35, 500));
        assert_eq!(a.after_sale(1_000, 1_000_000), 35); // sells more than was handed out
        assert_eq!((a.shares_out, a.base_out), (0, 0));
    }

    #[test]
    fn selling_the_old_position_keeps_the_new_shares_intact() {
        // old stake 100 (all handed out), then a new purchase of 30: total 130
        let mut a = ShareAdjust { shares_out: 100, ..Default::default() };
        assert_eq!(a.effective_shares(130), 30);
        // the old 100 are sold: total 30, shares_out 0 -> still 30
        a.after_sale(100, 0);
        assert_eq!(a.effective_shares(30), 30);
    }
}
