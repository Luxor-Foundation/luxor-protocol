use crate::constants::*;
use anchor_lang::prelude::*;

/// Partner docking module ("Andockmodul").
///
/// A partner project (for example a launchpad) sends its SOL fees to its own **inbox** address. Anyone may
/// sweep the inbox (`partner_deposit`): the SOL is staked like a purchase, at the pure pool price (no
/// protocol premium), and the LXR it buys are kept in a program vault for the partner position.
///
/// - The position belongs to a **beneficiary** wallet the partner chose; no protocol admin can touch it.
/// - While the LXR are in the position, its LXR rewards go to the treasury vault and are booked as a
///   treasury contribution of the position: the beneficiary earns SOL from them (`partner_claim_sol`).
/// - On exit (`partner_exit`) the LXR go back to the treasury vault and the beneficiary gets 100 % of the
///   SOL deposited for them: at once as far as the refund reserve allows, the rest as a refund ticket.
/// - Any project may dock, but only after the current stakers approved it by vote (same objection, weight
///   cap, supermajority and veto rules as the blacklist vote).
/// - The beneficiary can be changed: the current one proposes, the new one accepts after 7 days.
pub const PARTNER_SEED: &str = "partner";
pub const PARTNER_INBOX_SEED: &str = "partner_inbox";
pub const PARTNER_LXR_VAULT_SEED: &str = "partner_lxr";
pub const PARTNER_VOTE_SEED: &str = "partner_vote";

pub const PARTNER_STATUS_VOTING: u8 = 1;
pub const PARTNER_STATUS_APPROVED: u8 = 2;
pub const PARTNER_STATUS_REJECTED: u8 = 3;

/// Bond for a docking request (same size as a blacklist proposal).
pub const PARTNER_BOND: u64 = BLACKLIST_BOND;

/// Smallest sweep of the inbox (keeps the crank from being spammed with dust).
#[cfg(not(feature = "devnet"))]
pub const PARTNER_MIN_DEPOSIT: u64 = 50_000_000; // 0.05 SOL
#[cfg(feature = "devnet")]
pub const PARTNER_MIN_DEPOSIT: u64 = 10_000_000; // 0.01 SOL

/// Waiting time before a new beneficiary can take over.
#[cfg(not(feature = "fastgov"))]
pub const BENEFICIARY_DELAY_SECS: i64 = 7 * 24 * 3600;
#[cfg(feature = "fastgov")]
pub const BENEFICIARY_DELAY_SECS: i64 = 60;

/// Longest partner name in bytes (shown in dashboards and in the vote).
pub const PARTNER_NAME_LEN: usize = 32;

#[account]
#[derive(Default, Debug)]
pub struct PartnerPosition {
    pub bump: u8,
    pub inbox_bump: u8,
    pub vault_bump: u8,
    /// Wallet that registered the partner; part of the PDA seeds. It has no rights afterwards.
    pub partner: Pubkey,
    pub name: [u8; PARTNER_NAME_LEN],
    pub status: u8,
    /// Owner of the position: receives the SOL income and the SOL on exit.
    pub beneficiary: Pubkey,
    pub pending_beneficiary: Pubkey,
    pub pending_since: i64,
    /// Set by the beneficiary: no sweeps while paused (needed to leave, see `exit_allowed`).
    pub paused: bool,

    /// SOL deposited for the beneficiary and not yet paid back (refund basis, 100 %).
    pub deposited_sol: u64,
    /// LXR held for the position in the partner LXR vault.
    pub lxr_held: u64,
    pub last_deposit_at: i64,
    pub total_deposited: u64,
    pub total_exited: u64,

    /// `StakeInfo.reward_per_token_lxr_stored` at the last settlement.
    pub reward_checkpoint: u128,
    /// LXR rewards earned but not yet moved to the treasury.
    pub lxr_rewards_pending: u64,
    pub total_lxr_routed: u64,

    // ---- approval vote ----
    pub vote_start: i64,
    pub vote_end: i64,
    pub snapshot_total: u64,
    pub yes_weight: u128,
    pub no_weight: u128,
    pub yes_count: u32,
    pub no_count: u32,
    pub bond: u64,
}

impl PartnerPosition {
    pub const LEN: usize = 8 + 3 + 32 + PARTNER_NAME_LEN + 1 + 32 + 32 + 8 + 1 // ids, name, status, beneficiaries, pause
        + 8 * 5 // deposits
        + 16 + 8 + 8 // rewards
        + 8 + 8 + 8 + 16 + 16 + 4 + 4 + 8 // vote
        + 64; // room for later fields

    /// Moves the rewards earned since the last settlement into `lxr_rewards_pending`.
    /// The position earns on `deposited_sol`, exactly like a user's stake.
    pub fn accrue(&mut self, reward_per_token: u128) -> Result<()> {
        let delta = reward_per_token.checked_sub(self.reward_checkpoint).ok_or(error!(crate::error::ErrorCode::MathOverflow))?;
        let earned = (self.deposited_sol as u128)
            .checked_mul(delta)
            .ok_or(error!(crate::error::ErrorCode::MathOverflow))?
            / crate::PRECISION;
        self.lxr_rewards_pending = self
            .lxr_rewards_pending
            .checked_add(u64::try_from(earned).map_err(|_| error!(crate::error::ErrorCode::MathOverflow))?)
            .ok_or(error!(crate::error::ErrorCode::MathOverflow))?;
        self.reward_checkpoint = reward_per_token;
        Ok(())
    }
}

/// One staker's vote on a docking request.
#[account]
#[derive(Default, Debug)]
pub struct PartnerVote {
    pub bump: u8,
    pub voter: Pubkey,
    pub partner: Pubkey,
    pub weight: u64,
    pub support: bool,
}

impl PartnerVote {
    pub const LEN: usize = 8 + 1 + 32 + 32 + 8 + 1;
}

// ---------------------------------------------------------------------------
// Pure rules (unit tested)
// ---------------------------------------------------------------------------

/// What a sweep may take from an inbox: everything above the rent minimum, if it reaches the minimum deposit.
pub fn sweepable(inbox_lamports: u64, rent_min: u64) -> Option<u64> {
    let amount = inbox_lamports.checked_sub(rent_min)?;
    (amount >= PARTNER_MIN_DEPOSIT).then_some(amount)
}

/// LXR returned to the treasury when `sol` of `deposited` SOL is paid back (pro rata, rounded down so the
/// last exit takes the rest).
pub fn lxr_for_exit(sol: u64, deposited: u64, lxr_held: u64) -> u64 {
    if sol >= deposited {
        return lxr_held;
    }
    (lxr_held as u128 * sol as u128 / deposited as u128) as u64
}

/// Leaving needs a pause and a quiet period after the last deposit: a deposit right before a buyback
/// and an exit right after it would otherwise collect rewards without having been staked.
pub fn exit_allowed(paused: bool, last_deposit_at: i64, now: i64, lock_secs: i64) -> bool {
    paused && now >= last_deposit_at.saturating_add(lock_secs)
}

/// The new beneficiary may take over after the delay.
pub fn beneficiary_change_ready(pending: Pubkey, pending_since: i64, now: i64, delay: i64) -> bool {
    pending != Pubkey::default() && now >= pending_since.saturating_add(delay)
}

/// Same outcome rules as the blacklist vote: approved unless objected (no turnout quorum), at least
/// `MIN_YES_VOTERS` supporting wallets. Returns (approved, supported).
pub fn partner_vote_passes(yes_w: u128, no_w: u128, yes_n: u32, no_n: u32, snapshot_total: u64) -> (bool, bool) {
    (proposal_passes(yes_w, no_w, yes_n, no_n, snapshot_total, 0), supported(yes_w, yes_n))
}

pub fn name_bytes(name: &str) -> Option<[u8; PARTNER_NAME_LEN]> {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > PARTNER_NAME_LEN {
        return None;
    }
    let mut out = [0u8; PARTNER_NAME_LEN];
    out[..b.len()].copy_from_slice(b);
    Some(out)
}

use super::governance::{proposal_passes, supported};

#[cfg(test)]
mod tests {
    use super::*;
    const SOL: u64 = 1_000_000_000;

    #[test]
    fn sweep_keeps_the_rent_and_ignores_dust() {
        let rent = 890_880;
        assert_eq!(sweepable(rent, rent), None);
        assert_eq!(sweepable(rent - 1, rent), None);
        assert_eq!(sweepable(rent + PARTNER_MIN_DEPOSIT - 1, rent), None);
        assert_eq!(sweepable(rent + PARTNER_MIN_DEPOSIT, rent), Some(PARTNER_MIN_DEPOSIT));
        assert_eq!(sweepable(rent + 5 * SOL, rent), Some(5 * SOL));
    }

    #[test]
    fn exit_returns_lxr_pro_rata_and_the_last_exit_takes_the_rest() {
        assert_eq!(lxr_for_exit(SOL, 4 * SOL, 1_000), 250);
        assert_eq!(lxr_for_exit(4 * SOL, 4 * SOL, 1_000), 1_000);
        assert_eq!(lxr_for_exit(5 * SOL, 4 * SOL, 1_000), 1_000);
        // three thirds never return more than held
        let (a, b) = (lxr_for_exit(1, 3, 100), lxr_for_exit(1, 2, 100 - 33));
        assert_eq!((a, b, lxr_for_exit(1, 1, 100 - 33 - b)), (33, 33, 34));
    }

    #[test]
    fn exit_needs_a_pause_and_a_quiet_period() {
        assert!(!exit_allowed(false, 0, 1_000_000, 90));
        assert!(!exit_allowed(true, 1_000, 1_089, 90));
        assert!(exit_allowed(true, 1_000, 1_090, 90));
    }

    #[test]
    fn beneficiary_change_waits_for_the_delay() {
        let k = Pubkey::new_unique();
        assert!(!beneficiary_change_ready(Pubkey::default(), 0, 1 << 40, 10));
        assert!(!beneficiary_change_ready(k, 100, 109, 10));
        assert!(beneficiary_change_ready(k, 100, 110, 10));
    }

    #[test]
    fn rewards_accrue_on_the_deposit() {
        let mut p = PartnerPosition { deposited_sol: 2 * SOL, reward_checkpoint: 10, ..Default::default() };
        // index is LXR per lamport × PRECISION: +3 × PRECISION per lamport → 6 SOL worth of base units
        p.accrue(10 + 3 * crate::PRECISION).unwrap();
        assert_eq!(p.lxr_rewards_pending, 6 * SOL);
        assert_eq!(p.reward_checkpoint, 10 + 3 * crate::PRECISION);
        p.accrue(10 + 3 * crate::PRECISION).unwrap(); // nothing new
        assert_eq!(p.lxr_rewards_pending, 6 * SOL);
        assert!(p.accrue(0).is_err()); // the index never goes back
    }

    #[test]
    fn vote_uses_the_blacklist_rules() {
        let total = 100 * SOL;
        // 6 yes wallets with 40 SOL, 1 no wallet with 1 SOL: no objection
        assert_eq!(partner_vote_passes(40 * SOL as u128, SOL as u128, 6, 1, total), (true, true));
        // low turnout is fine now: 6 yes wallets with 3 SOL
        assert_eq!(partner_vote_passes(3 * SOL as u128, 0, 6, 0, total), (true, true));
        // objected: 10 SOL (10 %) of no-votes
        assert_eq!(partner_vote_passes(40 * SOL as u128, 10 * SOL as u128, 6, 1, total), (false, true));
        // too few wallets: not supported (bond forfeited)
        assert_eq!(partner_vote_passes(50 * SOL as u128, 0, 4, 0, total), (false, false));
    }

    #[test]
    fn names() {
        assert!(name_bytes("").is_none());
        assert!(name_bytes(&"x".repeat(33)).is_none());
        assert_eq!(&name_bytes("tech.fun").unwrap()[..8], b"tech.fun");
    }
}
