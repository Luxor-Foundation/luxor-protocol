use anchor_lang::prelude::*;

#[cfg(not(feature = "no-entrypoint"))]
solana_security_txt::security_txt! {
    name: "luxor-swap",
    project_url: "https://stake.lxr-network.com/",
    contacts: "email:security@lxr-network.com",
    policy: "https://github.com/Luxor-Foundation/luxor-protocol/blob/main/SECURITY.md",
    source_code: "https://github.com/Luxor-Foundation/luxor-protocol",
    preferred_languages: "en,de"
}

// ---------------------------------------------------------------------------
// Addresses. The default build (no features) is the MAINNET program and its
// addresses are unchanged. `anchor build -- --features devnet` swaps in the
// devnet test deployment (own program id, test admin/keeper, test LXR mint,
// Raydium's devnet CPMM program and a devnet LXR/WSOL pool). See devnet/README.md.
// ---------------------------------------------------------------------------

#[cfg(not(feature = "devnet"))]
declare_id!("LuxnEkqEwYi9VGxGd5oyc7ddHHYCEhnq42ZrGeYfzgg");
#[cfg(feature = "devnet")]
declare_id!("5WosqYXzooY9mtUYohfCYwW7T1SAoPikhSDAyMc95QvD");

pub mod raydium_cpmm {
    use anchor_lang::prelude::declare_id;
    #[cfg(not(feature = "devnet"))]
    declare_id!("CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C");
    #[cfg(feature = "devnet")]
    declare_id!("DRaycpLY18LhpbydsBWbVJtxpNv9oXPgjRSfpF2bWpYb");
}

/// Raydium CPMM PDA, seeds ["vault_and_lp_mint_auth_seed"] under `raydium_cpmm`.
pub mod vault_and_lp_mint_auth {
    use anchor_lang::prelude::declare_id;
    #[cfg(not(feature = "devnet"))]
    declare_id!("GpMZbSM2GgvTKHJirzeGfMFoaZ8UR2X7F4v8vHTvxFbL");
    #[cfg(feature = "devnet")]
    declare_id!("CXniRufdq5xL8t8jZAPxsPZDpuudwuJSPWnbcD5Y5Nxq");
}

/// Raydium CPMM pool for WSOL (token_0) / LXR (token_1).
/// Devnet: seeds ["pool", amm_config #0, WSOL, LXR] under the devnet CPMM.
pub mod luxor_pool_state {
    use anchor_lang::prelude::declare_id;
    #[cfg(not(feature = "devnet"))]
    declare_id!("J7qwfj5wmLNFTN7XYyv1BfQa6xkqo94pohBPPrVEavz7");
    #[cfg(feature = "devnet")]
    declare_id!("3EyfibcLkHqXDDQV7hGLjFWzBPn8WsUShxnY4cu1HJs8");
}

/// Stablecoins accepted by `purchase_with_stable` (swapped to SOL at once; the protocol keeps working in SOL).
/// Devnet: test mints of the admin with 6 decimals, mainnet: Circle USDC and Tether USDT.
pub mod usdc_mint {
    use anchor_lang::prelude::declare_id;
    #[cfg(not(feature = "devnet"))]
    declare_id!("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
    #[cfg(feature = "devnet")]
    declare_id!("A5XuDM55Z81Z8ytm3pu5mnxpQc9FQKdfVBnJvLpt5a8Q");
}
pub mod usdt_mint {
    use anchor_lang::prelude::declare_id;
    #[cfg(not(feature = "devnet"))]
    declare_id!("Es9vMFrzaCERmJfrF4H2FYD4KCoNkY11McCe8BenwNYB");
    #[cfg(feature = "devnet")]
    declare_id!("9TeG4LLb5YPHrDUZjVAvMqu4Z3YfzqeLQ4HssxvoUvwe");
}

pub mod admin {
    use anchor_lang::prelude::declare_id;
    // mainnet: the Squads v4 vault that also holds the upgrade authority (proposals and the purchase pause need the multisig)
    #[cfg(not(feature = "devnet"))]
    declare_id!("A9KvLgB1RTybNgW5ptDtpZ95HFHfzUkwQqfSG1BJnaUH");
    #[cfg(feature = "devnet")]
    declare_id!("7h46oPWPJbQypNmaQ765zyQkFsWA6PifTtQQGeerXzDv");
}

pub mod luxor_mint {
    use anchor_lang::prelude::declare_id;
    #[cfg(not(feature = "devnet"))]
    declare_id!("EBHC7XpycnQhCd3zq8iWmSuhvpGVyM6krjb6pvwgZ4zE");
    #[cfg(feature = "devnet")]
    declare_id!("77cR5Jn5rzXWtnVTJB3kSyDHjm5bnkiKCMy3s364DLwu");
}

/// Legacy keeper key. Nothing in the program is restricted to it any more: staking of deposits happens
/// automatically inside every swap, and `stake_deposits`, `buyback` and `refill_reserve` are permissionless.
/// The constant is kept only so that older clients and the upgrade history stay readable.
pub mod keeper {
    use anchor_lang::prelude::declare_id;
    #[cfg(not(feature = "devnet"))]
    declare_id!("HrSVp4GMFjUoYbNszh8UzHTo9ca8U4A4m3utVeg3WoRh");
    #[cfg(feature = "devnet")]
    declare_id!("14GtECq7nd2Pj6HVKMG5sqF4Bu65PSFRpn4gm93RafZQ");
}

pub const AUTH_SEED: &str = "stake_and_treasury_auth";
pub const LUXOR_VAULT_SEED: &str = "luxor_vault";
pub const LUXOR_REWARD_VAULT_SEED: &str = "luxor_reward_vault";
pub const SOL_TREASURY_VAULT_SEED: &str = "sol_treasury_vault";
pub const STAKE_ACCOUNT_SEED: &str = "stake";
pub const STAKE_SPLIT_ACCOUNT_SEED: &str = "stake_split";
/// Seed for the transient stake account used to delegate + merge new deposits
/// into the main stake (see `StakeDeposits`).
pub const DEPOSIT_STAKE_ACCOUNT_SEED: &str = "deposit_stake";
pub const PRECISION: u128 = 1_000_000_000;

/// Solana program interfaces that Anchor 1.x no longer re-exports, kept under the paths the code always used.
pub mod sp {
    pub mod stake {
        pub use solana_stake_interface::{instruction, state};
        pub mod program {
            pub use solana_sdk_ids::stake::ID;
        }
        pub mod config {
            pub use solana_sdk_ids::stake::config::ID;
        }
    }
    pub mod sysvar {
        pub use solana_sdk_ids::sysvar::{clock, epoch_rewards, rent};
        pub mod stake_history {
            pub use solana_sdk_ids::sysvar::stake_history::ID;
            pub use solana_stake_interface::sysvar::stake_history::StakeHistorySysvar;
        }
    }
    pub mod vote {
        pub mod program {
            pub use solana_sdk_ids::vote::ID;
        }
    }
    pub mod hash {
        pub use solana_sha256_hasher::hash;
    }
}

pub mod constants;
pub mod curve;
pub mod error;
pub mod instructions;
pub mod states;
pub mod utils;

use instructions::*;
use solana_security_txt::security_txt;

#[program]
pub mod luxor_swap {

    use super::*;

    pub fn buyback(ctx: Context<Buyback>) -> Result<()> {
        instructions::buyback(ctx)
    }

    /// Fold newly deposited (un-delegated) SOL into the main stake without
    /// unstaking. Two steps, ~1 epoch apart (delegate → merge); callable by the
    /// admin or the dedicated keeper key. See `StakeDeposits`.
    pub fn stake_deposits(ctx: Context<StakeDeposits>) -> Result<()> {
        instructions::stake_deposits(ctx)
    }

    pub fn redeem(ctx: Context<Redeem>) -> Result<()> {
        instructions::redeem(ctx)
    }

    /// Move orphan principal (stake of refunded, exited users) back into the SOL
    /// reserve, in pieces of at least 1 SOL. Permissionless, one step per call.
    pub fn refill_reserve<'info>(ctx: Context<'info, RefillReserve<'info>>) -> Result<()> {
        instructions::refill_reserve(ctx)
    }

    /// Add LXR to the protocol treasury (eligible: swapped >= threshold SOL, stake still active).
    pub fn contribute_treasury(ctx: Context<ContributeTreasury>, amount: u64) -> Result<()> {
        instructions::contribute_treasury(ctx, amount)
    }

    /// Move queued treasury contributions into the treasury as far as there is room (permissionless).
    pub fn drain_contribution_queue(ctx: Context<DrainContributionQueue>) -> Result<()> {
        instructions::drain_contribution_queue(ctx)
    }

    /// Book a queued contribution that has entered the treasury into its owner's claim (permissionless).
    pub fn activate_contribution(ctx: Context<ActivateContribution>) -> Result<()> {
        instructions::activate_contribution(ctx)
    }

    /// Pay the contributor's earned SOL.
    pub fn claim_provider_rewards(ctx: Context<ClaimProviderRewards>) -> Result<()> {
        instructions::claim_provider_rewards(ctx)
    }

    /// Propose to hand a user's already-sold reward shares to the yes-voters (see `blacklist_vote`).
    pub fn propose_blacklist(ctx: Context<ProposeBlacklist>) -> Result<()> {
        instructions::propose_blacklist(ctx)
    }

    pub fn vote_blacklist(ctx: Context<VoteBlacklist>, support: bool) -> Result<()> {
        instructions::vote_blacklist(ctx, support)
    }

    pub fn finalize_blacklist(ctx: Context<FinalizeBlacklist>) -> Result<()> {
        instructions::finalize_blacklist(ctx)
    }

    pub fn execute_blacklist(ctx: Context<ExecuteBlacklist>) -> Result<()> {
        instructions::execute_blacklist(ctx)
    }

    pub fn claim_blacklist_shares(ctx: Context<ClaimBlacklistShares>) -> Result<()> {
        instructions::claim_blacklist_shares(ctx)
    }

    /// One-time handover of the old admin stake account (see `ClaimAdminStake`).
    pub fn claim_admin_stake(ctx: Context<ClaimAdminStake>) -> Result<()> {
        instructions::claim_admin_stake(ctx)
    }

    /// Takes (part of) the refundable admin deposit back after the holding period (100 % of the SOL).
    pub fn withdraw_admin_deposit(ctx: Context<WithdrawAdminDeposit>, sol_amount: u64, ticket_nonce: u64) -> Result<()> {
        instructions::withdraw_admin_deposit(ctx, sol_amount, ticket_nonce)
    }

    /// Bring a wallet's bonus weight up to date (anyone may call).
    pub fn sync_bonus(ctx: Context<SyncBonus>) -> Result<()> {
        instructions::sync_bonus(ctx)
    }

    /// Test helper, works only in the devnet build.
    pub fn dev_close_legacy(ctx: Context<DevCloseLegacy>, kind: u8, owner: Pubkey) -> Result<()> {
        instructions::dev_close_legacy(ctx, kind, owner)
    }

    pub fn dev_seed_admin_stake(ctx: Context<DevSeedAdminStake>, amount: u64) -> Result<()> {
        instructions::dev_seed_admin_stake(ctx, amount)
    }

    /// Register the caller's position for `sell_with_refund` (starts the lock).
    pub fn register_position(ctx: Context<RegisterPosition>) -> Result<()> {
        instructions::register_position(ctx)
    }

    /// Sell purchased LXR through the Raydium pool and receive the SOL shortfall
    /// (SOL paid − SOL received) from the SOL treasury. See `SellWithRefund`.
    pub fn sell_with_refund(ctx: Context<SellWithRefund>, lxr_amount: u64, ticket_nonce: u64) -> Result<()> {
        instructions::sell_with_refund(ctx, lxr_amount, ticket_nonce)
    }

    /// Exit through the treasury: LXR back to the treasury (waiting line first), fair basis paid in SOL,
    /// half the premium booked for an LXR buyback into the treasury.
    pub fn exit_to_treasury<'info>(ctx: Context<'info, ExitToTreasury<'info>>, lxr_amount: u64, ticket_nonce: u64) -> Result<()> {
        instructions::exit_to_treasury(ctx, lxr_amount, ticket_nonce)
    }

    /// Spend booked exit surplus from the free reserve on LXR for the treasury (permissionless).
    pub fn exit_buyback(ctx: Context<ExitBuyback>) -> Result<()> {
        instructions::exit_buyback(ctx)
    }

    /// One-time migration: grows an existing reserve state by the two exit-buyback fields (permissionless).
    pub fn grow_reserve_state(ctx: Context<GrowReserveState>) -> Result<()> {
        instructions::grow_reserve_state(ctx)
    }

    /// Move waiting LXR into the treasury as far as the 5 M cap allows (permissionless).
    pub fn drain_treasury_queue(ctx: Context<DrainTreasuryQueue>) -> Result<()> {
        instructions::drain_treasury_queue(ctx)
    }

    /// Assign money that reached the refund reserve outside the normal paths to waiting tickets.
    pub fn sync_reserve(ctx: Context<SyncReserve>) -> Result<()> {
        instructions::sync_reserve(ctx)
    }

    /// Pay what the refund queue has released for one ticket (anyone may call; the owner receives it).
    pub fn claim_refund_ticket<'info>(ctx: Context<'info, ClaimRefundTicket<'info>>) -> Result<()> {
        instructions::claim_refund_ticket(ctx)
    }

    /// Add SOL (as WSOL) to the refund reserve; waiting tickets are served first.
    pub fn top_up_reserve(ctx: Context<TopUpReserve>, amount: u64) -> Result<()> {
        instructions::top_up_reserve(ctx, amount)
    }

    // ---- partner docking module (see `states/partner.rs`) ----

    /// A project asks to dock (bond); the stakers vote on it.
    pub fn partner_register(ctx: Context<PartnerRegister>, name: String, beneficiary: Pubkey) -> Result<()> {
        instructions::partner_register(ctx, name, beneficiary)
    }

    pub fn partner_vote(ctx: Context<PartnerVoteCast>, support: bool) -> Result<()> {
        instructions::partner_vote(ctx, support)
    }

    pub fn partner_finalize(ctx: Context<PartnerFinalize>) -> Result<()> {
        instructions::partner_finalize(ctx)
    }

    /// Sweep the partner's inbox into the protocol (anyone may call).
    pub fn partner_deposit(ctx: Context<PartnerDeposit>) -> Result<()> {
        instructions::partner_deposit(ctx)
    }

    /// Move the position's LXR rewards to the treasury as its contribution (anyone may call).
    pub fn partner_route_rewards(ctx: Context<PartnerRouteRewards>) -> Result<()> {
        instructions::partner_route_rewards(ctx)
    }

    pub fn partner_claim_sol(ctx: Context<PartnerClaimSol>) -> Result<()> {
        instructions::partner_claim_sol(ctx)
    }

    pub fn partner_set_paused(ctx: Context<PartnerBeneficiary>, paused: bool) -> Result<()> {
        instructions::partner_set_paused(ctx, paused)
    }

    pub fn partner_propose_beneficiary(ctx: Context<PartnerBeneficiary>, new_beneficiary: Pubkey) -> Result<()> {
        instructions::partner_propose_beneficiary(ctx, new_beneficiary)
    }

    pub fn partner_accept_beneficiary(ctx: Context<PartnerAcceptBeneficiary>) -> Result<()> {
        instructions::partner_accept_beneficiary(ctx)
    }

    /// Leave: LXR back to the treasury, 100 % of the deposited SOL to the beneficiary.
    pub fn partner_exit(ctx: Context<PartnerExit>, sol_amount: u64, ticket_nonce: u64) -> Result<()> {
        instructions::partner_exit(ctx, sol_amount, ticket_nonce)
    }

    pub fn purchase<'info>(
        ctx: Context<'info, Purchase<'info>>,
        lxr_to_purchase: u64,
        max_sol_amount: u64,
    ) -> Result<()> {
        instructions::purchase(ctx, lxr_to_purchase, max_sol_amount)
    }

    /// Upgrades with a staker veto: the admin proposes a buffer, the stakers may veto, anyone executes.
    /// `code_hash`: SHA-256 of the program in the buffer (as `solana-verify get-buffer-hash`),
    /// `source_commit`: git commit of the published source it was built from.
    pub fn upgrade_propose(ctx: Context<UpgradePropose>, code_hash: [u8; 32], source_commit: [u8; 20]) -> Result<()> {
        instructions::upgrade_propose(ctx, code_hash, source_commit)
    }

    pub fn upgrade_vote(ctx: Context<UpgradeVoteCast>, support: bool) -> Result<()> {
        instructions::upgrade_vote(ctx, support)
    }

    pub fn upgrade_execute(ctx: Context<UpgradeExecute>) -> Result<()> {
        instructions::upgrade_execute(ctx)
    }

    pub fn upgrade_close(ctx: Context<UpgradeClose>) -> Result<()> {
        instructions::upgrade_close(ctx)
    }

    /// Emergency pause of new purchases (admin). Exits keep working.
    pub fn set_purchase_pause(ctx: Context<SetPurchasePause>, paused: bool) -> Result<()> {
        instructions::set_purchase_pause(ctx, paused)
    }

    /// Buy LXR with USDC or USDT: the stablecoin is swapped to exactly the SOL price in a Raydium
    /// stablecoin/SOL pool, then the purchase runs as with SOL.
    pub fn purchase_with_stable<'info>(
        ctx: Context<'info, PurchaseWithStable<'info>>,
        lxr_to_purchase: u64,
        max_stable_in: u64,
    ) -> Result<()> {
        instructions::purchase_with_stable(ctx, lxr_to_purchase, max_stable_in)
    }

    pub fn initialise_configs(
        ctx: Context<InitialiseConfigs>,
        admin: Pubkey,
        vote_account: Pubkey,
        bonus_rate: u64,
        max_stake_count_to_get_bonus: u64,
        min_swap_amount: u64,
        max_swap_amount: u64,
        fee_treasury_rate: u64,
        purchase_enabled: bool,
        redeem_enabled: bool,
        initial_lxr_allocation_vault: u64,
    ) -> Result<()> {
        instructions::initialise_configs(
            ctx,
            admin,
            vote_account,
            bonus_rate,
            max_stake_count_to_get_bonus,
            min_swap_amount,
            max_swap_amount,
            fee_treasury_rate,
            purchase_enabled,
            redeem_enabled,
            initial_lxr_allocation_vault,
        )
    }
}
