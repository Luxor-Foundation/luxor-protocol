//! Protocol constants. Nothing here can be changed after deployment except by a program upgrade.
//! (There is no admin and no `update_config` any more.)

/// Denominator for rates (matches `curve::FEE_RATE_DENOMINATOR_VALUE`).
pub const RATE_DENOMINATOR: u64 = 1_000_000;

/// 20 % of the staking rewards stay staked as the "fee principal"; the yield they
/// produce is paid in SOL to the treasury contributors. Fixed.
pub const FEE_TREASURY_RATE: u64 = 200_000;

/// Hard cap of LXR in the treasury vault (9 decimals).
pub const MAX_LXR_TREASURY: u64 = 5_000_000 * 1_000_000_000;

/// Smallest piece the Stake program lets us split off an active stake (minimum delegation).
pub const MIN_STAKE_SPLIT: u64 = 1_000_000_000;

/// Price oracle bands, in basis points below the oracle price.
/// A buyback swap is chunked: at most `BUYBACK_MAX_POOL_BPS` of the pool's SOL reserve per swap,
/// so its own price impact stays inside `BUYBACK_DEVIATION_BPS`.
pub const BUYBACK_DEVIATION_BPS: u128 = 300; // 3 % under the impact-adjusted TWAP expectation
pub const BUYBACK_MAX_POOL_BPS: u128 = 400; // 4 % of the pool's SOL reserve
pub const BPS_DENOMINATOR: u128 = 10_000;

// ---- Eligibility: SOL swapped against LXR and still staked (`UserStakeInfo.total_staked_sol`) ----
#[cfg(not(feature = "devnet"))]
pub const MIN_SWAPPED_TO_CONTRIBUTE: u64 = 3_000_000_000; //   3 SOL: add LXR to the treasury
#[cfg(not(feature = "devnet"))]
pub const MIN_SWAPPED_TO_PROPOSE_BLACKLIST: u64 = 5_000_000_000; //   5 SOL: blacklist proposals and votes
#[cfg(not(feature = "devnet"))]
pub const MIN_SWAPPED_TO_VOTE_VALIDATOR: u64 = 100_000_000_000; // 100 SOL: validator votes
// Devnet: much smaller so the flows can be tried with little test SOL.
#[cfg(feature = "devnet")]
pub const MIN_SWAPPED_TO_CONTRIBUTE: u64 = 2_000_000_000;
#[cfg(feature = "devnet")]
pub const MIN_SWAPPED_TO_PROPOSE_BLACKLIST: u64 = 1_500_000_000;
#[cfg(feature = "devnet")]
pub const MIN_SWAPPED_TO_VOTE_VALIDATOR: u64 = 10_000_000_000;

/// Swapped SOL a position needs to take part in the rewards of the ownerless stake (see `BonusState`).
#[cfg(not(feature = "devnet"))]
pub const MIN_SWAPPED_FOR_BONUS: u64 = 10_000_000_000; // 10 SOL
#[cfg(feature = "devnet")]
pub const MIN_SWAPPED_FOR_BONUS: u64 = 5_000_000_000;

/// Smallest single treasury contribution, as its SOL value at the current pool price (spam guard for
/// the contribution queue; a fixed LXR amount would get too expensive as the price rises). A short-term
/// pool price move does not matter for this purpose.
pub const MIN_CONTRIBUTION_SOL: u64 = 10_000_000; // 0.01 SOL

/// Of the old admin stake account (blacklisted users' shares) this much goes to the refund reserve
/// (as orphan principal + reserve debt, refilled by `refill_reserve`); the rest becomes reward shares
/// of the wallet that owns the admin stake account.
#[cfg(not(feature = "devnet"))]
pub const ADMIN_STAKE_TO_RESERVE: u64 = 20_000_000_000; // 20 SOL
#[cfg(feature = "devnet")]
pub const ADMIN_STAKE_TO_RESERVE: u64 = 2_000_000_000; // 2 SOL

// ---- Blacklist vote (cartel protection) ----
pub const PPM: u128 = 1_000_000;
/// One wallet counts at most this share of the total stake (snapshot at proposal start).
pub const WEIGHT_CAP_PPM: u128 = 250_000; // 25 %
/// Approval unless objected (no turnout quorum): no-votes from this share of the snapshot stake
/// (target excluded) stop a proposal, however many said yes.
pub const OBJECTION_PPM: u128 = 100_000; // 10 %
/// Distinct wallets that must vote yes (support; the yes-voters also receive the handed-over shares).
pub const MIN_YES_VOTERS: u32 = 5;
/// Nay-votes from this share of the voting wallets (by count) cancel the proposal.
pub const VETO_BY_COUNT_PPM: u128 = 150_000; // 15 %
/// The target must have sold at least this share of its LXR basis to be proposed.
pub const MIN_SOLD_PPM: u32 = 100_000; // 10 %
/// At most this share of all reward shares may be handed over per epoch.
pub const EPOCH_MOVE_CAP_PPM: u128 = 100_000; // 10 %

#[cfg(not(feature = "devnet"))]
pub const VOTE_PERIOD_SECS: i64 = 5 * 24 * 3600;
#[cfg(not(feature = "devnet"))]
pub const EXEC_TIMELOCK_SECS: i64 = 6 * 24 * 3600;
#[cfg(not(feature = "devnet"))]
pub const CLAIM_GRACE_SECS: i64 = 30 * 24 * 3600;
#[cfg(not(feature = "devnet"))]
pub const EXEC_WINDOW_SECS: i64 = 7 * 24 * 3600;
#[cfg(not(feature = "devnet"))]
pub const PROPOSAL_COOLDOWN_SECS: i64 = 30 * 24 * 3600;
#[cfg(not(feature = "devnet"))]
pub const BLACKLIST_BOND: u64 = 1_000_000_000; // 1 SOL
// Devnet: long enough for real testers (the `fastgov` feature restores second-scale values for the
// automatic tests, which cannot wait a day).
#[cfg(all(feature = "devnet", not(feature = "fastgov")))]
pub const VOTE_PERIOD_SECS: i64 = 24 * 3600;
#[cfg(all(feature = "devnet", not(feature = "fastgov")))]
pub const EXEC_TIMELOCK_SECS: i64 = 600;
#[cfg(all(feature = "devnet", not(feature = "fastgov")))]
pub const CLAIM_GRACE_SECS: i64 = 24 * 3600;
#[cfg(all(feature = "devnet", not(feature = "fastgov")))]
pub const EXEC_WINDOW_SECS: i64 = 24 * 3600;
#[cfg(all(feature = "devnet", not(feature = "fastgov")))]
pub const PROPOSAL_COOLDOWN_SECS: i64 = 3600;
#[cfg(all(feature = "devnet", feature = "fastgov"))]
pub const VOTE_PERIOD_SECS: i64 = 60;
#[cfg(all(feature = "devnet", feature = "fastgov"))]
pub const EXEC_TIMELOCK_SECS: i64 = 60;
#[cfg(all(feature = "devnet", feature = "fastgov"))]
pub const CLAIM_GRACE_SECS: i64 = 120;
#[cfg(all(feature = "devnet", feature = "fastgov"))]
pub const EXEC_WINDOW_SECS: i64 = 600;
#[cfg(all(feature = "devnet", feature = "fastgov"))]
pub const PROPOSAL_COOLDOWN_SECS: i64 = 120;
#[cfg(feature = "devnet")]
pub const BLACKLIST_BOND: u64 = 100_000_000; // 0.1 SOL

// --- Upgrades with a staker veto ---
/// Veto period of an upgrade proposal (the stakers can stop it during this time).
#[cfg(not(feature = "devnet"))]
pub const UPGRADE_VETO_SECS: i64 = 7 * 24 * 3600;
#[cfg(all(feature = "devnet", not(feature = "fastgov")))]
pub const UPGRADE_VETO_SECS: i64 = 3600;
#[cfg(all(feature = "devnet", feature = "fastgov"))]
pub const UPGRADE_VETO_SECS: i64 = 60;

// --- Exit through the treasury ---
/// Share of an exit's surplus (paid − fair) that buys LXR back for the treasury; the rest stays staked
/// as orphan principal and keeps earning for the users.
pub const EXIT_SURPLUS_BUYBACK_BPS: u64 = 5_000; // 50 %
/// Smallest premium of a protocol purchase over the pool price, also with a full treasury.
pub const MIN_PREMIUM_BPS: u128 = 100; // 1 %
/// PDA seed of the LXR waiting line in front of the treasury (token account, authority = AUTH PDA).
pub const TREASURY_QUEUE_VAULT_SEED: &str = "treasury_queue_vault";
pub const ADMIN_DEPOSIT_SEED: &str = "admin_deposit";

// --- Service fee of the protocol ---
/// Wallet that receives the service fee (changeable only by a program upgrade).
pub const FEE_WALLET: anchor_lang::prelude::Pubkey = anchor_lang::prelude::Pubkey::from_str_const("493Ju8uvemdtWUTE9ab4myCRimgMonAfjNtNCBihmXPh");
/// 0.25 % of the SOL an action moves (purchase, refund paid out, payouts, reserve top-up).
pub const SERVICE_FEE_BPS: u64 = 25;
/// Flat fee of actions that move no SOL (rewards, contributions, votes, registration).
pub const SERVICE_FEE_FLAT: u64 = 500_000;
