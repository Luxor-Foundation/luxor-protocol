use anchor_lang::prelude::*;

pub const TREASURY_POOL_SEED: &str = "treasury_pool";
pub const PROVIDER_VAULT_SEED: &str = "provider_vault";
/// Fixed-point scale of the contributor decay factor and reward index.
pub const POOL_SCALE: u128 = 1_000_000_000_000_000_000; // 1e18
/// Below this the decay factor is too imprecise; a new epoch starts instead.
pub const MIN_DECAY_FACTOR: u128 = 1_000_000_000; // 1e-9

/// Bookkeeping for the fee principal and the treasury contributors.
///
/// - `fee_principal`: lamports of the main stake that belong to the fee (20 % of the rewards that
///   users' stake earned, kept staked). Its own yield is paid in SOL to the contributors.
/// - `contributed_total`: LXR contributed by users that are still unsold in the treasury vault.
/// - `decay_factor`: shrinks every time LXR leave the treasury vault, so contributors' claims
///   shrink in step with their LXR being sold (effective = nominal × decay_now / decay_at_entry).
/// - `provider_reward_index`: SOL (lamports) per effective contributed LXR base unit, × POOL_SCALE.
#[account]
#[derive(Debug)]
pub struct TreasuryPool {
    pub bump: u8,
    pub fee_principal: u64,
    pub contributed_total: u64,
    pub decay_factor: u128,
    pub provider_reward_index: u128,
    pub total_provider_paid: u64,
    pub total_contributed_ever: u64,
    /// Raised when the decay factor would reach 0 or lose precision; claims of older epochs are void.
    pub epoch: u64,
    /// True between step 1 and step 3 of a buyback: no new contributions then (they would share
    /// in yield earned before they joined).
    pub cycle_active: bool,
}

impl Default for TreasuryPool {
    fn default() -> Self {
        Self {
            bump: 0,
            fee_principal: 0,
            contributed_total: 0,
            decay_factor: POOL_SCALE,
            provider_reward_index: 0,
            total_provider_paid: 0,
            total_contributed_ever: 0,
            epoch: 0,
            cycle_active: false,
        }
    }
}

impl TreasuryPool {
    /// 8 + 1 + 8 + 8 + 16 + 16 + 8 + 8
    pub const LEN: usize = 8 + 1 + 8 + 8 + 16 + 16 + 8 + 8 + 8 + 1;

    /// Anchor creates accounts zeroed: a new pool starts with `decay_factor == 0`. Call this first
    /// in every instruction that touches the pool.
    pub fn ensure_init(&mut self, bump: u8) {
        if self.decay_factor == 0 {
            self.decay_factor = POOL_SCALE;
        }
        if self.bump == 0 {
            self.bump = bump;
        }
    }

    /// Called whenever `sold` LXR leave a treasury vault that held `vault_before`: contributed LXR
    /// are sold pro rata (they are mixed with the protocol's own LXR).
    pub fn on_lxr_sold(&mut self, sold: u64, vault_before: u64) {
        if self.contributed_total == 0 || vault_before == 0 || sold == 0 {
            return;
        }
        let keep = vault_before.saturating_sub(sold) as u128;
        let before = vault_before as u128;
        let next = self.decay_factor * keep / before;
        if next < MIN_DECAY_FACTOR {
            // (almost) everything is sold: start a new epoch; old claims are worth (almost) nothing
            self.epoch += 1;
            self.decay_factor = POOL_SCALE;
            self.contributed_total = 0;
        } else {
            self.decay_factor = next;
            self.contributed_total = (self.contributed_total as u128 * keep / before) as u64;
        }
    }
}

/// One contributor's claim.
#[account]
#[derive(Default, Debug)]
pub struct Contribution {
    pub owner: Pubkey,
    pub bump: u8,
    /// LXR deposited, in units of the decay factor at entry (see `effective`).
    pub nominal: u64,
    pub entry_factor: u128,
    /// `provider_reward_index` at the last settlement.
    pub index_checkpoint: u128,
    /// Settled but not yet claimed SOL (lamports).
    pub pending_sol: u64,
    /// `TreasuryPool.epoch` at entry; a claim of an older epoch is void.
    pub entry_epoch: u64,
}

pub const CONTRIBUTION_SEED: &str = "contribution";

impl Contribution {
    /// 8 + 32 + 1 + 8 + 16 + 16 + 8
    pub const LEN: usize = 8 + 32 + 1 + 8 + 16 + 16 + 8 + 8;

    /// Effective (still unsold) contributed LXR of this contributor.
    pub fn effective(&self, decay_now: u128, pool_epoch: u64) -> u64 {
        if self.entry_factor == 0 || self.entry_epoch != pool_epoch {
            return 0;
        }
        (self.nominal as u128 * decay_now / self.entry_factor) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_shrink_with_sales_pro_rata() {
        let mut p = TreasuryPool::default();
        p.contributed_total = 300;
        let c = Contribution { nominal: 300, entry_factor: p.decay_factor, ..Default::default() };
        // 1,000 LXR in the vault, 100 sold: 10 % of the contributed LXR are gone
        p.on_lxr_sold(100, 1_000);
        assert_eq!(p.contributed_total, 270);
        assert_eq!(c.effective(p.decay_factor, p.epoch), 270);
        // sold again, 90 of 900
        p.on_lxr_sold(90, 900);
        assert_eq!(p.contributed_total, 243);
        assert_eq!(c.effective(p.decay_factor, p.epoch), 243);
    }

    #[test]
    fn late_contributor_is_not_hit_by_earlier_sales() {
        let mut p = TreasuryPool::default();
        p.contributed_total = 100;
        p.on_lxr_sold(500, 1_000); // factor halves
        let late = Contribution { nominal: 50, entry_factor: p.decay_factor, ..Default::default() };
        p.contributed_total += 50;
        assert_eq!(late.effective(p.decay_factor, p.epoch), 50);
        p.on_lxr_sold(100, 1_000); // another 10 %
        assert_eq!(late.effective(p.decay_factor, p.epoch), 45);
    }

    #[test]
    fn selling_everything_kills_all_claims() {
        let mut p = TreasuryPool::default();
        p.contributed_total = 10;
        let c = Contribution { nominal: 10, entry_factor: p.decay_factor, ..Default::default() };
        p.on_lxr_sold(1_000, 1_000);
        assert_eq!(p.contributed_total, 0);
        assert_eq!(c.effective(p.decay_factor, p.epoch), 0);
    }

    #[test]
    fn a_zeroed_account_is_initialised_once() {
        let mut p = TreasuryPool { bump: 0, fee_principal: 0, contributed_total: 0, decay_factor: 0, provider_reward_index: 0, total_provider_paid: 0, total_contributed_ever: 0, epoch: 0, cycle_active: false };
        p.ensure_init(254);
        assert_eq!((p.decay_factor, p.bump), (POOL_SCALE, 254));
        p.decay_factor = 5;
        p.ensure_init(1);
        assert_eq!((p.decay_factor, p.bump), (5, 254), "an existing pool is left alone");
    }

    #[test]
    fn nothing_changes_without_contributors_or_sales() {
        let mut p = TreasuryPool::default();
        p.on_lxr_sold(10, 100);
        assert_eq!(p.decay_factor, POOL_SCALE);
        p.contributed_total = 5;
        p.on_lxr_sold(0, 100);
        assert_eq!(p.contributed_total, 5);
    }
}
