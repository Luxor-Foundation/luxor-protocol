use anchor_lang::prelude::*;

//
// ──────────────────────────────────────────────────────────────────────────────
// Events: Emitted for off-chain indexers/clients to track protocol state changes
// ──────────────────────────────────────────────────────────────────────────────
//

/// Emitted once when the global configuration is initialized.
///
/// Captures all critical addresses and tunable parameters at genesis so
/// indexers/frontends can cache protocol settings without re-reading accounts.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct GlobalConfigInitialized {
    /// Protocol admin pubkey (may later be updated).
    pub admin: Pubkey,
    /// Canonical LUXOR mint.
    pub luxor_mint: Pubkey,
    /// Treasury LXR vault (protocol-owned).
    pub lxr_treasury_vault: Pubkey,
    /// Rewards LXR vault (pays user redemptions).
    pub lxr_reward_vault: Pubkey,
    /// Stake account PDA (owned by Stake program).
    pub stake_account: Pubkey,
    /// Chosen validator vote account for delegation.
    pub vote_account: Pubkey,
    /// Aggregate staking state account.
    pub stake_info: Pubkey,
    /// Early-bird bonus rate applied to purchases (denominated against a common fee denominator).
    pub bonus_rate: u64,
    /// Maximum stake count threshold where bonus still applies.
    pub max_stake_count_to_get_bonus: u64,
    /// Minimum LXR allowed per swap/purchase.
    pub min_swap_amount: u64,
    /// Maximum LXR allowed per swap/purchase.
    pub max_swap_amount: u64,
    /// Treasury fee rate applied to certain flows (e.g., buybacks).
    pub fee_treasury_rate: u64,
    /// Global switch to enable purchasing.
    pub purchase_enabled: bool,
    /// Global switch to enable redemption.
    pub redeem_enabled: bool,
    /// Initial LXR allocation reference used in pricing/scaling logic.
    pub initial_lxr_allocation_vault: u64,
}

/// Emitted whenever configuration parameters are modified via `update_config`.
///
/// Useful for tracking governance/admin actions that change economic parameters.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct ConfigUpdated {
    /// Current admin (may be the same or newly set).
    pub admin: Pubkey,
    /// New minimum swap/purchase amount.
    pub min_swap_amount: u64,
    /// New maximum swap/purchase amount.
    pub max_swap_amount: u64,
    /// Updated treasury fee rate.
    pub fee_treasury_rate: u64,
    /// Whether purchasing is enabled after the update.
    pub purchase_enabled: bool,
    /// Whether redemption is enabled after the update.
    pub redeem_enabled: bool,
}

/// Emitted when a user buys LXR through the regular purchase path.
///
/// Encodes the exact SOL paid and LXR received for auditing/analytics.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct LxrPurchased {
    /// The user who performed the purchase.
    pub purchaser: Pubkey,
    /// SOL paid (in lamports).
    pub sol_amount: u64,
    /// LXR received (base units).
    pub lxr_amount: u64,
}

/// Emitted when an admin records a manual purchase on behalf of a user.
///
/// Used for backfills/adjustments where pricing was handled externally.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct ManualLxrPurchased {
    /// Beneficiary user for whom the manual purchase is recorded.
    pub purchaser: Pubkey,
    /// SOL counted as spent (in lamports).
    pub sol_amount: u64,
    /// LXR credited (base units).
    pub lxr_amount: u64,
}

/// Emitted after executing a buyback using accrued SOL stake rewards.
///
/// Shows SOL consumed, LXR acquired, and protocol fee routed to treasury.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct BuybackExecuted {
    /// Total SOL rewards used for this buyback (before fee), in lamports.
    pub sol_amount: u64,
    /// LXR acquired from the market (base units).
    pub lxr_bought: u64,
    /// Fee portion of SOL sent to treasury (in lamports).
    pub fee_to_treasury: u64,
}

/// Emitted when a user redeems their LXR rewards.
///
/// Includes both the amount collected and any forfeiture applied due to
/// holdings falling below recorded base holdings.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct RewardsCollected {
    /// The user who claimed rewards.
    pub collector: Pubkey,
    /// LXR paid out to the user (base units).
    pub lxr_collected: u64,
    /// LXR forfeited to treasury due to shortfall vs base holdings (base units).
    pub lxr_forfeited: u64,
}

/// Emitted when a user is blacklisted, forfeiting their pending rewards.
//// Their staked SOL is transferred to the admin's stake account.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct UserBlacklisted {
    /// The user who was blacklisted.
    pub user: Pubkey,
    /// LXR forfeited to treasury due to blacklisting (base units).
    pub sol_blacklisted: u64,
}

/// Emitted when a user sells LXR through `sell_with_refund`.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct LxrSoldWithRefund {
    /// The seller.
    pub user: Pubkey,
    /// LXR sold into the pool (base units).
    pub lxr_sold: u64,
    /// SOL (lamports) originally paid for the sold share of the position.
    pub sol_basis: u64,
    /// Part of it priced at the Raydium pool (the refundable basis).
    pub sol_fair: u64,
    /// SOL (lamports) received from the pool.
    pub sol_received: u64,
    /// SOL (lamports) refunded from the SOL treasury at once.
    pub sol_refunded: u64,
    /// SOL (lamports) put into the refund queue (ticket).
    pub sol_queued: u64,
}

/// Emitted when a piece of orphan principal is moved into the SOL reserve.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct ReserveRefilled {
    /// Lamports moved into the reserve.
    pub amount: u64,
    /// Remaining reserve debt.
    pub debt_after: u64,
    /// Remaining orphan principal.
    pub orphan_after: u64,
    /// Part of the refill that was assigned to the refund queue.
    pub released_to_queue: u64,
}

#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct RefundTicketCreated {
    pub owner: Pubkey,
    pub id: u64,
    /// Lamports owed (the part of the refund the reserve could not pay at once).
    pub amount: u64,
    /// Start of the ticket on the queue's number line.
    pub start: u64,
}

#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct RefundTicketPaid {
    pub owner: Pubkey,
    pub id: u64,
    pub amount: u64,
    pub remaining: u64,
}

#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct ReserveToppedUp {
    pub donor: Pubkey,
    pub amount: u64,
    /// Part assigned to waiting tickets.
    pub released_to_queue: u64,
}

/// Emitted by the one-time handover of the old admin stake account.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct AdminStakeClaimed {
    pub owner: Pubkey,
    /// Shares that became orphan principal and reserve debt.
    pub to_reserve: u64,
    /// SOL that became reward shares of the wallet and its refundable admin deposit.
    pub to_wallet: u64,
    /// Open LXR rewards that were booked to the wallet's position.
    pub lxr_rewards_moved: u64,
}

/// The owner took (part of) the admin deposit back.
#[event]
pub struct AdminDepositWithdrawn {
    pub owner: Pubkey,
    pub sol: u64,
    pub sol_paid_now: u64,
    pub sol_queued: u64,
    /// Admin deposit still open afterwards.
    pub remaining: u64,
}

/// A user added LXR to the treasury.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct TreasuryContributed {
    pub owner: Pubkey,
    pub amount: u64,
    /// The contributor's claim (unsold contributed LXR) after this contribution.
    pub claim_effective: u64,
    pub contributed_total: u64,
}

/// A contributor claimed earned SOL.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct ProviderRewardsClaimed {
    pub owner: Pubkey,
    pub amount: u64,
}

#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct BlacklistProposed { pub target: Pubkey, pub proposer: Pubkey, pub case_id: u64, pub sold_ppm: u32 }

#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct BlacklistVoted { pub target: Pubkey, pub voter: Pubkey, pub case_id: u64, pub support: bool, pub weight: u64 }

#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct BlacklistFinalized { pub target: Pubkey, pub case_id: u64, pub passed: bool, pub supported: bool }

#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct BlacklistExecuted { pub target: Pubkey, pub case_id: u64, pub moved_shares: u64 }

#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct BlacklistSharesClaimed { pub target: Pubkey, pub voter: Pubkey, pub case_id: u64, pub shares: u64 }

// ---- partner docking module ----
#[event]
pub struct PartnerRegistered { pub partner: Pubkey, pub beneficiary: Pubkey, pub inbox: Pubkey, pub vote_end: i64 }
#[event]
pub struct PartnerVoted { pub partner: Pubkey, pub voter: Pubkey, pub support: bool, pub weight: u64 }
#[event]
pub struct PartnerFinalized { pub partner: Pubkey, pub approved: bool, pub supported: bool }
#[event]
pub struct PartnerDeposited { pub partner: Pubkey, pub sol: u64, pub lxr: u64, pub deposited_total: u64 }
#[event]
pub struct PartnerRewardsRouted { pub partner: Pubkey, pub lxr: u64, pub claim_effective: u64 }
#[event]
pub struct PartnerSolClaimed { pub partner: Pubkey, pub beneficiary: Pubkey, pub amount: u64 }
#[event]
pub struct PartnerPauseSet { pub partner: Pubkey, pub paused: bool }
#[event]
pub struct PartnerBeneficiaryProposed { pub partner: Pubkey, pub new_beneficiary: Pubkey, pub ready_at: i64 }
#[event]
pub struct PartnerBeneficiaryChanged { pub partner: Pubkey, pub old: Pubkey, pub new: Pubkey }
#[event]
pub struct PartnerExited { pub partner: Pubkey, pub beneficiary: Pubkey, pub sol: u64, pub sol_paid_now: u64, pub sol_queued: u64, pub lxr_returned: u64 }

#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct ExitedToTreasury {
    pub user: Pubkey,
    /// LXR handed back to the treasury (or its waiting line).
    pub lxr_returned: u64,
    /// SOL originally paid for this share.
    pub sol_basis: u64,
    /// SOL owed to the user (the pool-priced fair basis).
    pub sol_fair: u64,
    /// Paid at once / waiting in the refund queue.
    pub sol_paid: u64,
    pub sol_queued: u64,
    /// Part of the surplus booked for the LXR buyback into the treasury.
    pub sol_buyback: u64,
}

#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct ExitBuybackDone {
    pub sol_in: u64,
    pub lxr_out: u64,
    pub pending_after: u64,
}

#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct TreasuryQueueDrained {
    pub lxr_moved: u64,
    pub lxr_waiting: u64,
}

/// A treasury contribution did not fit into the full treasury and joined the contribution queue.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct ContributionQueued {
    pub owner: Pubkey,
    pub amount: u64,
    /// Queue position (running total of queued LXR up to this contribution).
    pub position: u64,
    /// Queued LXR moved into the treasury right away.
    pub moved: u64,
    /// LXR of this wallet booked into its claim right away.
    pub booked: u64,
}

/// Queued contributions moved into the treasury.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct ContributionQueueDrained {
    pub lxr_moved: u64,
    pub lxr_waiting: u64,
}

/// A queued contribution that entered the treasury was booked into its owner's claim.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct ContributionActivated {
    pub owner: Pubkey,
    pub amount: u64,
    pub claim_effective: u64,
}

/// Emitted by `purchase_with_stable`: the stablecoin was swapped to SOL, then `LxrPurchased` follows.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct StableSwappedForPurchase {
    pub purchaser: Pubkey,
    /// USDC or USDT mint.
    pub stable_mint: Pubkey,
    /// Stablecoin paid (base units, 6 decimals).
    pub stable_amount: u64,
    /// SOL received from the swap and paid for the purchase (lamports).
    pub sol_amount: u64,
}

/// Upgrades with a staker veto.
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct UpgradeProposed { pub proposal_id: u64, pub proposer: Pubkey, pub buffer: Pubkey, pub buffer_len: u64, pub end_ts: i64, pub code_hash: [u8; 32], pub source_commit: [u8; 20] }
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct UpgradeVoted { pub proposal_id: u64, pub voter: Pubkey, pub support: bool, pub weight: u64 }
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct UpgradeExecuted { pub proposal_id: u64, pub buffer: Pubkey }
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct UpgradeClosed { pub proposal_id: u64, pub vetoed: bool }
#[event]
#[cfg_attr(feature = "client", derive(Debug))]
pub struct PurchasesPaused { pub paused: bool }
