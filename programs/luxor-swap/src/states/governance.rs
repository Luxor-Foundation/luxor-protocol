use crate::constants::*;
use anchor_lang::prelude::*;

pub const BLACKLIST_CASE_SEED: &str = "bl_case";
pub const BLACKLIST_VOTE_SEED: &str = "bl_vote";
pub const GOV_STATE_SEED: &str = "gov_state";

pub const STATUS_NONE: u8 = 0;
pub const STATUS_OPEN: u8 = 1;
pub const STATUS_PASSED: u8 = 2;
pub const STATUS_FAILED: u8 = 3;
pub const STATUS_EXECUTED: u8 = 4;

/// One blacklist proposal per target at a time; the slot is reused after it ends.
#[account]
#[derive(Default, Debug)]
pub struct BlacklistCase {
    pub bump: u8,
    pub target: Pubkey,
    pub case_id: u64,
    pub status: u8,
    pub proposer: Pubkey,
    pub bond: u64,
    pub start_ts: i64,
    pub end_ts: i64,
    pub exec_after_ts: i64,
    pub cooldown_until: i64,
    /// Total reward shares when the proposal started (basis of the objection threshold and weight cap).
    pub snapshot_total: u64,
    /// The target's reward shares when the proposal started (left out of the objection threshold).
    pub snapshot_target_shares: u64,
    /// Share of its LXR basis the target had sold at the start (ppm).
    pub sold_ppm_start: u32,
    pub yes_weight: u128,
    pub no_weight: u128,
    pub yes_count: u32,
    pub no_count: u32,
    /// Shares handed over when executed.
    pub moved_shares: u64,
    /// Yes-weight of the voters that already collected their part.
    pub claimed_weight: u128,
}

impl BlacklistCase {
    pub const LEN: usize = 8 + 1 + 32 + 8 + 1 + 32 + 8 + 8 * 4 + 8 + 8 + 4 + 16 * 2 + 4 * 2 + 8 + 16 + 16;
}

#[account]
#[derive(Default, Debug)]
pub struct VoteRecord {
    pub bump: u8,
    pub voter: Pubkey,
    pub case_id: u64,
    pub weight: u64,
    pub support: bool,
    pub claimed: bool,
}

impl VoteRecord {
    pub const LEN: usize = 8 + 1 + 32 + 8 + 8 + 1 + 1;
}

/// Global limiter: reward shares handed over per epoch.
#[account]
#[derive(Default, Debug)]
pub struct GovernanceState {
    pub bump: u8,
    pub epoch: u64,
    pub moved_this_epoch: u64,
}

impl GovernanceState {
    pub const LEN: usize = 8 + 1 + 8 + 8;
}

// ---------------------------------------------------------------------------
// Pure rules (unit tested)
// ---------------------------------------------------------------------------

/// A wallet counts with its stake, but never more than `WEIGHT_CAP_PPM` of the snapshot total.
pub fn capped_weight(stake: u64, snapshot_total: u64) -> u64 {
    let cap = (snapshot_total as u128 * WEIGHT_CAP_PPM / PPM) as u64;
    stake.min(cap)
}

/// Share of the LXR basis that is no longer in the wallet, in ppm.
pub fn sold_fraction_ppm(base_lxr_holdings: u64, wallet_lxr: u64) -> u32 {
    if base_lxr_holdings == 0 {
        return 0;
    }
    let sold = base_lxr_holdings - wallet_lxr.min(base_lxr_holdings);
    (sold as u128 * PPM / base_lxr_holdings as u128) as u32
}

/// Approval unless objected: there is no turnout quorum (stake that never votes no longer blocks).
/// A proposal is stopped when the no-votes reach `OBJECTION_PPM` of the snapshot stake without the
/// target's shares, or a third of the weight cast, or `VETO_BY_COUNT_PPM` of the voting wallets.
pub fn objected(yes_w: u128, no_w: u128, yes_n: u32, no_n: u32, snapshot_total: u64, snapshot_target_shares: u64) -> bool {
    let eligible = snapshot_total.saturating_sub(snapshot_target_shares) as u128;
    let by_stake = no_w > 0 && no_w * PPM >= eligible * OBJECTION_PPM;
    let wallets = (yes_n + no_n) as u128;
    let by_count = wallets > 0 && (no_n as u128) * PPM >= VETO_BY_COUNT_PPM * wallets;
    by_stake || by_count || yes_w < no_w * 2
}

/// Enough distinct wallets backed the proposal (its bond comes back even if it is objected to).
pub fn supported(yes_w: u128, yes_n: u32) -> bool {
    yes_n >= MIN_YES_VOTERS && yes_w > 0
}

/// Passes when it is supported and nobody objected strongly enough.
pub fn proposal_passes(yes_w: u128, no_w: u128, yes_n: u32, no_n: u32, snapshot_total: u64, snapshot_target_shares: u64) -> bool {
    supported(yes_w, yes_n) && !objected(yes_w, no_w, yes_n, no_n, snapshot_total, snapshot_target_shares)
}

/// Shares handed over: the sold fraction of the target's effective shares.
pub fn moved_shares(effective_shares: u64, sold_ppm: u32) -> u64 {
    (effective_shares as u128 * sold_ppm as u128 / PPM) as u64
}

/// A yes-voter's part of the handed-over shares, by weight.
pub fn claim_amount(moved: u64, weight: u64, yes_weight_total: u128) -> u64 {
    if yes_weight_total == 0 {
        return 0;
    }
    (moved as u128 * weight as u128 / yes_weight_total) as u64
}

/// Handing over `add` more shares must keep the epoch total at or below the cap.
pub fn within_epoch_cap(moved_this_epoch: u64, add: u64, total_shares: u64) -> bool {
    let cap = total_shares as u128 * EPOCH_MOVE_CAP_PPM / PPM;
    moved_this_epoch as u128 + add as u128 <= cap
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOL: u64 = 1_000_000_000;

    #[test]
    fn weight_is_capped_at_a_quarter_of_the_total() {
        assert_eq!(capped_weight(10 * SOL, 100 * SOL), 10 * SOL);
        assert_eq!(capped_weight(95 * SOL, 100 * SOL), 25 * SOL); // the 95 % wallet counts like 25 %
        assert_eq!(capped_weight(5, 0), 0);
    }

    #[test]
    fn sold_fraction() {
        assert_eq!(sold_fraction_ppm(1_000, 1_000), 0);
        assert_eq!(sold_fraction_ppm(1_000, 1_500), 0); // holds more than the basis
        assert_eq!(sold_fraction_ppm(1_000, 0), 1_000_000);
        assert_eq!(sold_fraction_ppm(1_000, 250), 750_000);
        assert_eq!(sold_fraction_ppm(0, 0), 0);
    }

    #[test]
    fn no_turnout_quorum_a_small_supported_vote_passes() {
        // 100 total, target 20 -> 80 eligible; 5 yes wallets with only 2 SOL weight pass without objection
        assert!(proposal_passes(2 * SOL as u128, 0, 5, 0, 100 * SOL, 20 * SOL));
        assert!(!proposal_passes(2 * SOL as u128, 0, 4, 0, 100 * SOL, 20 * SOL)); // too few supporters
        assert!(!proposal_passes(0, 0, 0, 0, 100 * SOL, 0));
    }

    #[test]
    fn objection_by_stake_uses_the_stake_without_the_target() {
        // 80 eligible, 10 % = 8 SOL of no-votes stop it even against a large yes side
        let (t, g) = (100 * SOL, 20 * SOL);
        assert!(!objected(60 * SOL as u128, 7 * SOL as u128, 6, 1, t, g));
        assert!(objected(60 * SOL as u128, 8 * SOL as u128, 6, 1, t, g));
        assert!(!proposal_passes(60 * SOL as u128, 8 * SOL as u128, 6, 1, t, g));
    }

    #[test]
    fn objection_by_share_of_votes_and_by_wallet_count() {
        let t = 1_000 * SOL; // large total: the stake threshold is not reached in these cases
        assert!(proposal_passes(200, 100, 6, 1, t, 0)); // 2:1, 1 of 7 wallets (14 %) nay
        assert!(!proposal_passes(199, 100, 6, 1, t, 0)); // no-votes above a third of the weight
        assert!(!proposal_passes(200, 10, 6, 2, t, 0)); // 2 of 8 wallets (25 %) nay: veto by count
        assert!(proposal_passes(200, 10, 6, 1, t, 0)); // 1 of 7 = 14.3 %: below the veto
    }

    #[test]
    fn support_decides_about_the_bond() {
        assert!(supported(1, 5));
        assert!(!supported(1, 4));
        assert!(!supported(0, 5));
    }

    #[test]
    fn only_the_sold_fraction_moves() {
        assert_eq!(moved_shares(100 * SOL, 1_000_000), 100 * SOL); // sold everything
        assert_eq!(moved_shares(100 * SOL, 250_000), 25 * SOL); // sold a quarter
        assert_eq!(moved_shares(100 * SOL, 0), 0);
    }

    #[test]
    fn claims_split_by_weight_and_never_exceed_the_total() {
        let moved = 10 * SOL;
        let total = 100u128;
        let a = claim_amount(moved, 60, total);
        let b = claim_amount(moved, 40, total);
        assert_eq!(a, 6 * SOL);
        assert_eq!(b, 4 * SOL);
        assert!(a + b <= moved);
        let c = claim_amount(10, 1, 3); // rounding goes down
        assert!(c <= 4);
        assert_eq!(claim_amount(moved, 5, 0), 0);
    }

    #[test]
    fn the_epoch_cap_limits_how_much_can_move() {
        assert!(within_epoch_cap(0, 10 * SOL, 100 * SOL)); // exactly 10 %
        assert!(!within_epoch_cap(0, 10 * SOL + 1, 100 * SOL));
        assert!(!within_epoch_cap(6 * SOL, 5 * SOL, 100 * SOL));
        assert!(within_epoch_cap(6 * SOL, 4 * SOL, 100 * SOL));
    }
}
