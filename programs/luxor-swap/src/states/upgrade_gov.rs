use crate::constants::*;
use anchor_lang::prelude::*;

/// PDA that holds the program's upgrade authority. Only `upgrade_execute` signs with it, and only for a
/// proposal the stakers did not veto.
pub const UPGRADE_AUTH_SEED: &str = "upgrade_auth";
/// The single upgrade proposal slot (reused for every proposal).
pub const UPGRADE_GOV_SEED: &str = "upgrade_gov";
pub const UPGRADE_VOTE_SEED: &str = "upgrade_vote";
/// What the proposer declares about the code of the open proposal (kept apart from `UpgradeGov`,
/// whose size is fixed on chain).
pub const UPGRADE_META_SEED: &str = "upgrade_meta";

pub const UPGRADE_NONE: u8 = 0;
pub const UPGRADE_OPEN: u8 = 1;
pub const UPGRADE_EXECUTED: u8 = 2;
pub const UPGRADE_CLOSED: u8 = 3; // withdrawn, vetoed or expired; the buffer was closed

/// Upgrades with a staker veto ("approval unless objected"):
/// 1. The admin (multisig) writes the new program to a buffer, hands the buffer authority to the
///    `upgrade_auth` PDA (from then on nobody can change the code in it) and calls `upgrade_propose`.
/// 2. During the veto period eligible stakers may vote (`upgrade_vote`). A yes-vote only counts
///    against a veto by wallet count; no vote at all means the proposal passes.
/// 3. After the veto period anyone runs `upgrade_execute` (within the execution window).
///    A vetoed, withdrawn or expired proposal is closed with `upgrade_close` (buffer rent back to the proposer).
/// A larger program needs more room first: anyone can send the loader's `ExtendProgram` directly (no
/// authority needed, at least 10 KB; a program cannot do this through a CPI).
#[account]
#[derive(Default, Debug)]
pub struct UpgradeGov {
    pub bump: u8,
    /// Counts proposals; the open one has this id.
    pub proposal_id: u64,
    pub status: u8,
    pub proposer: Pubkey,
    /// Buffer account with the new program (its authority is the `upgrade_auth` PDA).
    pub buffer: Pubkey,
    /// Size of the buffer account when proposed (code can no longer change; shown for verification).
    pub buffer_len: u64,
    pub start_ts: i64,
    pub end_ts: i64,
    /// Total stake when proposed (basis of the veto threshold and the weight cap).
    pub snapshot_total: u64,
    pub yes_weight: u128,
    pub no_weight: u128,
    pub yes_count: u32,
    pub no_count: u32,
}

impl UpgradeGov {
    pub const LEN: usize = 8 + 1 + 8 + 1 + 32 + 32 + 8 + 8 + 8 + 8 + 16 + 16 + 4 + 4;
}

#[account]
#[derive(Default, Debug)]
pub struct UpgradeVote {
    pub bump: u8,
    pub voter: Pubkey,
    pub proposal_id: u64,
    pub weight: u64,
    pub support: bool,
}

/// The proposer's declaration for proposal `proposal_id`: the SHA-256 of the program in the buffer (the
/// buffer data after its 37-byte header, trailing zero bytes removed, the same value as
/// `solana-verify get-buffer-hash`) and the git commit of the published source it was built from.
/// The program cannot hash 1.8 MB inside one transaction; the buffer can no longer change, so anyone
/// can recompute the hash and build the commit to compare before the veto period ends.
#[account]
#[derive(Default, Debug)]
pub struct UpgradeMeta {
    pub bump: u8,
    pub proposal_id: u64,
    pub code_hash: [u8; 32],
    pub source_commit: [u8; 20],
}

impl UpgradeMeta {
    pub const LEN: usize = 8 + 1 + 8 + 32 + 20 + 64; // 64 bytes spare
}

impl UpgradeVote {
    pub const LEN: usize = 8 + 1 + 32 + 8 + 8 + 1;
}

/// The stakers stop an upgrade when the no-votes reach `OBJECTION_PPM` of the snapshot stake, or when at
/// least `MIN_YES_VOTERS` wallets voted no and they carry more than a third of the weight cast.
pub fn upgrade_vetoed(yes_w: u128, no_w: u128, no_n: u32, snapshot_total: u64) -> bool {
    let by_stake = no_w > 0 && no_w * PPM >= snapshot_total as u128 * OBJECTION_PPM;
    let by_wallets = no_n >= MIN_YES_VOTERS && no_w * 3 > yes_w + no_w;
    by_stake || by_wallets
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOL: u128 = 1_000_000_000;

    #[test]
    fn silence_passes() {
        assert!(!upgrade_vetoed(0, 0, 0, 100 * SOL as u64));
    }

    #[test]
    fn ten_percent_of_the_stake_vetoes() {
        assert!(!upgrade_vetoed(0, 9 * SOL, 1, 100 * SOL as u64));
        assert!(upgrade_vetoed(0, 10 * SOL, 1, 100 * SOL as u64));
        // yes-votes do not outweigh a stake veto
        assert!(upgrade_vetoed(80 * SOL, 10 * SOL, 1, 100 * SOL as u64));
    }

    #[test]
    fn many_small_wallets_veto_unless_outweighed() {
        // five small no-wallets, nobody for it: a third of the weight cast is against
        assert!(upgrade_vetoed(0, 5 * SOL, 5, 1000 * SOL as u64));
        // four are not enough
        assert!(!upgrade_vetoed(0, 4 * SOL, 4, 1000 * SOL as u64));
        // yes-weight of more than twice the no-weight keeps it
        assert!(!upgrade_vetoed(11 * SOL, 5 * SOL, 5, 1000 * SOL as u64));
    }
}
