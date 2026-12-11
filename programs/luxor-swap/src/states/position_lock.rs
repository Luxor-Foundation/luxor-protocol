use anchor_lang::prelude::*;

/// PDA seed of the per-user refund lock.
pub const POSITION_LOCK_SEED: &str = "refund_lock";

/// Snapshot of a user's position plus the refundable ("fair") SOL basis.
///
/// `purchase` keeps it up to date automatically for every buyer that starts
/// with an empty position. Positions that existed before the upgrade, or were
/// changed by the admin, are (re-)registered with `register_position`.
///
/// `sell_with_refund` only works on an unchanged snapshot that has rested for
/// `LOCK_SECS`. Any change of the position (purchase, manual purchase,
/// blacklist) restarts the lock or forces a new registration. This stops
/// "buy, sell and refund" loops inside one transaction or block.
#[account]
#[derive(Default, Debug)]
pub struct PositionLock {
    pub owner: Pubkey,
    pub bump: u8,
    /// Unix time of the last change of the snapshot.
    pub registered_at: i64,
    /// `UserStakeInfo.base_lxr_holdings` of the snapshot.
    pub locked_base: u64,
    /// `UserStakeInfo.total_staked_sol` of the snapshot (SOL really paid).
    pub locked_sol: u64,
    /// SOL the pool would have charged for the same LXR (never more than
    /// `locked_sol`). The protocol's price premium over the pool is not part
    /// of it and is therefore never refunded.
    pub fair_sol: u64,
    /// Open votes keep the position from being sold with a refund until this time.
    pub vote_lock_until: i64,
}

impl PositionLock {
    /// 8 discriminator + 32 owner + 1 bump + 8 + 8 + 8 + 8
    pub const LEN: usize = 8 + 32 + 1 + 8 + 8 + 8 + 8 + 8;

    /// Called by `purchase`. Extends the snapshot when it is consistent; fails for a
    /// non-empty position that has to be registered with `register_position` first.
    pub fn after_purchase(
        &mut self,
        owner: Pubkey,
        bump: u8,
        before: (u64, u64), // (base_lxr_holdings, total_staked_sol) before the purchase
        after: (u64, u64),
        fair_add: u64,
        now: i64,
    ) -> Result<()> {
        let is_new = self.owner == Pubkey::default();
        if is_new {
            self.owner = owner;
            self.bump = bump;
        }
        let fresh_user = before.0 == 0 && before.1 == 0;
        let consistent = !is_new && self.locked_base == before.0 && self.locked_sol == before.1;
        // A non-empty position without a consistent snapshot (bought before the upgrade, or
        // changed by the admin) must be registered first: otherwise the pool price of this
        // purchase would be mixed with an unknown history.
        if !(consistent || (is_new && fresh_user)) {
            return Err(error!(if is_new {
                crate::error::ErrorCode::PositionNotRegistered
            } else {
                crate::error::ErrorCode::PositionChanged
            }));
        }
        self.fair_sol = self
            .fair_sol
            .checked_add(fair_add)
            .ok_or(error!(crate::error::ErrorCode::MathOverflow))?;
        self.locked_base = after.0;
        self.locked_sol = after.1;
        self.registered_at = now;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_user_first_purchase_and_second() {
        let mut l = PositionLock::default();
        let o = Pubkey::new_unique();
        l.after_purchase(o, 7, (0, 0), (100, 50), 40, 1_000).unwrap();
        assert_eq!((l.locked_base, l.locked_sol, l.fair_sol, l.registered_at), (100, 50, 40, 1_000));
        // second purchase extends and restarts the lock
        l.after_purchase(o, 7, (100, 50), (150, 80), 25, 2_000).unwrap();
        assert_eq!((l.locked_base, l.locked_sol, l.fair_sol, l.registered_at), (150, 80, 65, 2_000));
    }

    #[test]
    fn legacy_or_changed_position_must_register_first() {
        let o = Pubkey::new_unique();
        // legacy holder buying more: no lock yet, position not empty -> refused
        let mut l = PositionLock::default();
        assert!(l.after_purchase(o, 1, (500, 200), (600, 260), 30, 1_000).is_err());
        // position changed by the admin between purchases: snapshot no longer matches -> refused
        let mut l = PositionLock { owner: o, bump: 1, locked_base: 100, locked_sol: 50, fair_sol: 40, registered_at: 5, ..Default::default() };
        assert!(l.after_purchase(o, 1, (130, 70), (160, 90), 20, 9_999).is_err());
        assert_eq!((l.locked_base, l.locked_sol, l.fair_sol, l.registered_at), (100, 50, 40, 5), "unchanged on error");
    }

    #[test]
    fn fair_overflow_is_an_error() {
        let o = Pubkey::new_unique();
        let mut l = PositionLock { owner: o, bump: 1, locked_base: 1, locked_sol: 1, fair_sol: u64::MAX, registered_at: 0, ..Default::default() };
        assert!(l.after_purchase(o, 1, (1, 1), (2, 2), 1, 1).is_err());
    }
}
