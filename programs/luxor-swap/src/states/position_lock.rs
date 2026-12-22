use anchor_lang::prelude::*;

/// PDA seed of the per-user refund lock.
pub const POSITION_LOCK_SEED: &str = "refund_lock";

/// Snapshot of a user's position plus the refundable ("fair") SOL basis.
///
/// `purchase` keeps it up to date automatically for every buyer that starts
/// with an empty position. A position that existed before the upgrade has no
/// snapshot yet: it is created on its first use (purchase, exit, sale, vote)
/// with `legacy_fair` as refundable basis and no waiting time (`ensure_legacy`).
/// After the upgrade only purchase, sale and exit change a position, and they
/// keep the snapshot up to date, so a missing snapshot always means "from
/// before the upgrade".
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

/// `registered_at` of a snapshot created for a position from before the upgrade: long ago, so the
/// holding lock is over and the holder counts as registered before any vote.
pub const LEGACY_REGISTERED_AT: i64 = 1;

/// Refundable basis of a position bought before the upgrade: what the same LXR would have
/// cost with a full treasury, i.e. the paid SOL without the smallest protocol premium
/// (`MIN_PREMIUM_BPS`, 1 %): paid × 10 000 / 10 100 ≈ 99.01 %.
pub fn legacy_fair(paid: u64) -> u64 {
    let bps = crate::constants::MIN_PREMIUM_BPS;
    ((paid as u128) * 10_000 / (10_000 + bps)) as u64
}

impl PositionLock {
    /// Creates the snapshot of a position from before the upgrade on its first use. Does nothing
    /// when a snapshot exists. Fails for an empty position (nothing to refund or vote with).
    pub fn ensure_legacy(&mut self, owner: Pubkey, bump: u8, base: u64, paid: u64) -> Result<()> {
        if self.owner != Pubkey::default() {
            return Ok(());
        }
        require!(base > 0 && paid > 0, crate::error::ErrorCode::PositionNotRegistered);
        self.owner = owner;
        self.bump = bump;
        self.locked_base = base;
        self.locked_sol = paid;
        self.fair_sol = legacy_fair(paid);
        self.registered_at = LEGACY_REGISTERED_AT;
        self.vote_lock_until = 0;
        Ok(())
    }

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
        let fresh_user = before.0 == 0 && before.1 == 0;
        // a position from before the upgrade gets its snapshot first (`legacy_fair`)
        if self.owner == Pubkey::default() && !fresh_user {
            self.ensure_legacy(owner, bump, before.0, before.1)?;
        }
        let is_new = self.owner == Pubkey::default();
        if is_new {
            self.owner = owner;
            self.bump = bump;
        }
        let consistent = !is_new && self.locked_base == before.0 && self.locked_sol == before.1;
        // a snapshot that no longer matches the position must never be extended
        if !(consistent || (is_new && fresh_user)) {
            return Err(error!(crate::error::ErrorCode::PositionChanged));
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
    fn legacy_fair_is_paid_without_the_smallest_premium() {
        assert_eq!(legacy_fair(10_100), 10_000);
        assert_eq!(legacy_fair(1_000_000_000), 990_099_009); // 1 SOL -> 0.990099009 SOL
        assert_eq!(legacy_fair(0), 0);
    }

    #[test]
    fn legacy_position_gets_its_snapshot_on_first_use() {
        let o = Pubkey::new_unique();
        let mut l = PositionLock::default();
        l.ensure_legacy(o, 3, 500, 200).unwrap();
        assert_eq!((l.owner, l.bump, l.locked_base, l.locked_sol, l.fair_sol, l.registered_at), (o, 3, 500, 200, legacy_fair(200), LEGACY_REGISTERED_AT));
        // an existing snapshot is never touched
        l.ensure_legacy(o, 3, 999, 999).unwrap();
        assert_eq!((l.locked_base, l.locked_sol), (500, 200));
        // an empty position has nothing to snapshot
        assert!(PositionLock::default().ensure_legacy(o, 3, 0, 0).is_err());
    }

    #[test]
    fn legacy_holder_buying_more_and_changed_position() {
        let o = Pubkey::new_unique();
        // legacy holder buying more: snapshot from before (99.01 %) plus the new purchase
        let mut l = PositionLock::default();
        l.after_purchase(o, 1, (500, 200), (600, 260), 30, 1_000).unwrap();
        assert_eq!((l.locked_base, l.locked_sol, l.fair_sol, l.registered_at), (600, 260, legacy_fair(200) + 30, 1_000));
        // snapshot no longer matches the position: refused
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
