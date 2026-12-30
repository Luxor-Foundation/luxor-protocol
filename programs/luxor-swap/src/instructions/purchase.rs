use crate::curve::{CurveCalculator, FEE_RATE_DENOMINATOR_VALUE};
use crate::error::ErrorCode;
use crate::utils::transfer_from_pool_vault_to_user;
use crate::constants::TREASURY_QUEUE_VAULT_SEED;
use crate::{states::*, PRECISION};
use crate::sp::stake::state::StakeStateV2;
use anchor_lang::{prelude::*, solana_program};
use anchor_lang::solana_program::program::{invoke, invoke_signed};
use crate::sp::stake::instruction as stake_ix;
use anchor_lang::solana_program::system_instruction::transfer;
use crate::sp::stake;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token_interface::{Mint, TokenAccount, TokenInterface};

/// Accounts required for purchasing LXR with SOL and delegating stake.
///
/// Flow summary:
/// 1) Validate pool state & vaults, compute SOL required for target `lxr_to_purchase`.
/// 2) Apply bonus pricing until `max_stake_count_to_get_bonus`; after that, scale price
///    by treasury inventory vs initial allocation.
/// 3) Realize any newly accrued SOL rewards on the stake PDA and update `stake_info`.
/// 4) Transfer SOL from user → stake PDA, then delegate the stake to a `vote_account`
///    using the program authority PDA.
/// 5) Mint/transfer LXR from vault to user ATA and update per-user aggregates.
/// 6) Emit `LxrPurchased` event.
#[derive(Accounts)]
pub struct Purchase<'info> {
    /// User paying SOL and receiving LXR.
    #[account(mut)]
    pub owner: Signer<'info>,

    /// Global configuration; purchase must be enabled.
    #[account(
        seeds = [GLOBAL_CONFIG_SEED.as_bytes()],
        bump,
        constraint = global_config.purchase_enabled @ ErrorCode::PurchaseDisabled,
    )]
    pub global_config: Box<Account<'info, GlobalConfig>>,

    /// Program treasury vault that holds LUXOR to be sold to users.
    #[account(
        mut,
        address = global_config.lxr_treasury_vault,
    )]
    pub luxor_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// Per-user staking metadata (created lazily).
    #[account(
        init_if_needed,
        seeds = [
            USER_STAKE_INFO_SEED.as_bytes(), 
            owner.key().as_ref()
        ],
        bump,
        payer = owner,
        space = UserStakeInfo::LEN
    )]
    pub user_stake_info: Box<Account<'info, UserStakeInfo>>,

    /// Refund snapshot and lock (see `sell_with_refund`). Created on the first
    /// purchase; kept up to date by every later one.
    #[account(
        init_if_needed,
        seeds = [POSITION_LOCK_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        payer = owner,
        space = PositionLock::LEN,
    )]
    pub position_lock: Box<Account<'info, PositionLock>>,

    /// Reward shares handed in/out (blacklist, one-time admin stake transfer). Created on first use.
    #[account(
        init_if_needed,
        seeds = [SHARE_ADJUST_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        payer = owner,
        space = ShareAdjust::LEN,
    )]
    pub share_adjust: Box<Account<'info, ShareAdjust>>,

    /// Contributor bookkeeping: their claims shrink as LXR leave the treasury vault.
    #[account(
        init_if_needed,
        seeds = [TREASURY_POOL_SEED.as_bytes()],
        bump,
        payer = owner,
        space = TreasuryPool::LEN,
    )]
    pub treasury_pool: Box<Account<'info, TreasuryPool>>,

    /// Global stake meta (totals and reward indices).
    #[account(
        mut,
        address = global_config.stake_info,
    )]
    pub stake_info: Box<Account<'info, StakeInfo>>,

    /// Program authority PDA used for stake delegation.
    ///
    /// CHECK: PDA derivation is enforced by seeds; used as a signing PDA.
    #[account(
        seeds = [crate::AUTH_SEED.as_bytes()],
        bump,
    )]
    pub authority: UncheckedAccount<'info>,

    /// Canonical LUXOR mint.
    #[account(address = crate::luxor_mint::id())]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,

    /// Payer's LXR ATA; created if missing so they can receive purchased LXR.
    #[account(
        init_if_needed,
        payer = owner,
        associated_token::mint = luxor_mint,
        associated_token::authority = owner,
        associated_token::token_program = token_program,  
    )]
    pub owner_lxr_token: Box<InterfaceAccount<'info, TokenAccount>>,

    /// Stake account (PDA) that receives SOL and is delegated to `vote_account`.
    ///
    /// CHECK: Address comes from `global_config.stake_account`; owned by Stake program.
    #[account(
        mut,
        address = global_config.stake_account
    )]
    pub stake_pda: UncheckedAccount<'info>,

    /// Target validator vote account to which stake is delegated.
    ///
    /// CHECK: Externally provided, validated by CPI to Stake program.
    #[account(address = global_config.vote_account)]
    pub vote_account: UncheckedAccount<'info>,

    /// Stake program (CPI target).
    ///
    /// CHECK: Program ID only.
    #[account(address = stake::program::ID)]
    pub stake_program: UncheckedAccount<'info>,

    /// Clock sysvar required by `delegate_stake`.
    ///
    /// CHECK: Program ID only.
    pub clock:  Sysvar<'info, Clock>,

    /// Stake history sysvar required by `delegate_stake` (not decoded: the automatic staking step reads it lazily).
    ///
    /// CHECK: Sysvar address.
    #[account(address = crate::sp::sysvar::stake_history::ID)]
    pub stake_history: UncheckedAccount<'info>,

    /// Stake config account required by `delegate_stake` (fixed program address).
    ///
    /// CHECK: Program ID only.
    #[account(address = crate::sp::stake::config::ID)]
    pub stake_config: UncheckedAccount<'info>,

    /// Which transient stake account is in use and what it received (see `auto_stake_step`).
    #[account(init_if_needed, payer = owner, seeds = [AUTO_STAKE_STATE_SEED.as_bytes()], bump, space = AutoStakeState::LEN)]
    pub auto_stake_state: Box<Account<'info, AutoStakeState>>,

    /// Transient stake account used to stake new deposits automatically.
    ///
    /// CHECK: expected to be the PDA `[deposit_stake, cycle]`; the handler compares the address and skips the
    /// automatic staking when it is not (a swap must never fail because a client used a stale cycle).
    #[account(mut)]
    pub deposit_stake_pda: UncheckedAccount<'info>,

    /// EpochRewards sysvar: while it is active the Stake program refuses stake operations, so the automatic
    /// staking step waits (read as an account; it may be missing on test validators, which counts as "not active").
    ///
    /// CHECK: Sysvar address.
    #[account(address = crate::sp::sysvar::epoch_rewards::ID)]
    pub epoch_rewards: UncheckedAccount<'info>,

    /// Rent sysvar, required by the Stake `initialize` CPI of the automatic staking step.
    ///
    /// CHECK: Sysvar address.
    #[account(address = crate::sp::sysvar::rent::ID)]
    pub rent: UncheckedAccount<'info>,

    /// Raydium pool state used to compute swap price for LXR in SOL terms.
    ///
    /// CHECK: Address pinned via `luxor_pool_state::id()`.
    #[account(
        address = crate::luxor_pool_state::id()
    )]
    pub pool_state: UncheckedAccount<'info>,

    /// Pool vault for token_0 (pricing input).
    pub token_0_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// Pool vault for token_1 (pricing output).
    pub token_1_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// SPL Token-2022 interface program.
    pub token_program: Interface<'info, TokenInterface>,

    /// Associated Token Program (for ATA creation).
    pub associated_token_program: Program<'info, AssociatedToken>,

    /// System Program (for SOL transfers).
    pub system_program: Program<'info, System>,
    /// Rewards of the ownerless stake (see `BonusState`).
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [BONUS_STATE_SEED.as_bytes()],
        bump,
        space = BonusState::LEN,
    )]
    pub bonus_state: Box<Account<'info, BonusState>>,
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [BONUS_POSITION_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        space = BonusPosition::LEN,
    )]
    pub bonus_position: Box<Account<'info, BonusPosition>>,

    /// Reward vault: forfeited rewards of a wallet that holds less than its basis leave it.
    #[account(mut, address = global_config.lxr_reward_vault)]
    pub luxor_reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// Waiting line in front of the treasury: forfeited rewards go there (the treasury may be full).
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [TREASURY_QUEUE_VAULT_SEED.as_bytes()],
        bump,
        token::mint = luxor_mint,
        token::authority = authority,
        token::token_program = token_program,
    )]
    pub treasury_queue_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,

    /// CHECK: Raydium observation of the LXR pool (key checked against the pool state in the quote):
    /// its TWAP is the price floor of the purchase, see `guarded_reserves`.
    #[account(owner = crate::raydium_cpmm::id() @ ErrorCode::InvalidPoolAccount)]
    pub observation_state: UncheckedAccount<'info>,
}

/// Purchase LXR with SOL and immediately delegate the deposited SOL as stake.
///
/// # Parameters
/// - `lxr_to_purchase`: Exact LXR amount desired by the user (base units).
/// - `max_sol_amount`: Max SOL the user is willing to pay for the purchase (slippage cap).
///
/// # Pricing / Mechanics
/// - Uses pool state (`pool_state`) to compute the required SOL input for the exact LXR output
///   via `CurveCalculator::swap_base_output(...)`.
/// - Applies an early-bird bonus discount to the SOL needed if `total_stake_count + 1` is within
///   `max_stake_count_to_get_bonus`; otherwise scales price with treasury inventory.
/// - Ensures constant product is non-decreasing and the exact output matches `lxr_to_purchase`.
///
/// # Rewards Accrual
/// - If the stake PDA balance has increased since last observation, considers it accrued rewards:
///   updates `total_sol_rewards_accrued`, `last_tracked_sol_balance`, and
///   increases `reward_per_token_sol_stored` based on `PRECISION / total_staked_sol`.
///
/// # Side Effects
/// - Transfers `total_sol_needed` SOL from user to stake PDA, delegates to `vote_account`.
/// - Sends `lxr_to_purchase` LXR from treasury vault to the user's ATA.
/// - Updates global and per-user staking aggregates; emits `LxrPurchased`.
///
/// # Fails
/// - `PurchaseDisabled` if purchases are globally disabled.
/// - `ZeroTradingTokens` or arithmetic errors if pricing fails.
/// - `require_*` guards for invariants, slippage (`max_sol_amount`), and pool addresses.
pub fn purchase<'info>(mut ctx: Context<'info, Purchase<'info>>, lxr_to_purchase: u64, max_sol_amount: u64) -> Result<()> {
    require_gt!(lxr_to_purchase, 0);

    let stake_pda_ai = ctx.accounts.stake_pda.to_account_info();
    let stake_pda_state = load_stake_state(&stake_pda_ai)?;
    let clock = &*ctx.accounts.clock;               
    let stake_history = &*ctx.accounts.stake_history;
    let mut to_delegate = true;
    match stake_pda_state {
        StakeStateV2::Stake(_,stake , _) => {
            let status = stake.delegation.stake_activating_and_deactivating(
                clock.epoch,
                &crate::sp::sysvar::stake_history::StakeHistorySysvar(clock.epoch),
                None,
            );
            msg!("status {:#?}",status);
            if status.effective > 0 {
               to_delegate = false;
            }

        }
        StakeStateV2::Initialized(_) => {
          msg!("Stake account is in Initialized state, using it for delegation");
        }
        _ => {}
    }

    
    let (total_sol_needed, fair_sol) = quote_purchase(&ctx.accounts, lxr_to_purchase)?;
    let stake_info = &mut ctx.accounts.stake_info;
    let user_stake_info = &mut ctx.accounts.user_stake_info;
    let global_config = &ctx.accounts.global_config;

    // --- Bonus / post-bonus pricing adjustments ---
    // if user_stake_info.owner == Pubkey::default() && stake_info.total_stake_count + 1  <= global_config.max_stake_count_to_get_bonus {
    //    total_sol_needed = total_sol_needed
    //     .checked_sub(
    //         total_sol_needed
    //     .checked_mul(global_config.bonus_rate).unwrap()
    //     .checked_div(FEE_RATE_DENOMINATOR_VALUE).unwrap()
    //    ).unwrap();
    // } else {
    //     // After bonus phase, scale price against inventory depth.
    //     total_sol_needed = u128::from(total_sol_needed)
    //     .checked_mul(global_config.initial_lxr_allocation_vault as u128).unwrap()
    //     .checked_div(ctx.accounts.luxor_vault.amount as u128).unwrap() as u64; 
    // }
    
    msg!("total_sol_needed (post-bonus/scaling): {}", total_sol_needed);

    // Slippage/limit check from the payer.
    require_gte!(max_sol_amount, total_sol_needed);
    require_gte!(total_sol_needed,global_config.min_swap_amount);
    require_gte!(max_sol_amount,total_sol_needed);

    // --- Realize newly accrued SOL rewards on stake PDA (if any) ---
    if ctx.accounts.stake_pda.lamports() > stake_info.last_tracked_sol_balance {
        let rewards_accured = ctx.accounts.stake_pda.lamports()
            .checked_sub(stake_info.last_tracked_sol_balance).unwrap();
        stake_info.total_sol_rewards_accrued = stake_info.total_sol_rewards_accrued
            .checked_add(rewards_accured).unwrap();
        stake_info.last_tracked_sol_balance = ctx.accounts.stake_pda.lamports();
    }

    // --- Transfer SOL from user to stake PDA (fund stake) ---
    let ix = transfer(&ctx.accounts.owner.key(), &ctx.accounts.stake_pda.key(), total_sol_needed);
    invoke(
    &ix,
    &[
        ctx.accounts.owner.to_account_info(),
        ctx.accounts.stake_pda.to_account_info(),
        ctx.accounts.system_program.to_account_info(),
    ],)?;

    // --- Delegate stake to the configured validator ---
    let stake_key = ctx.accounts.stake_pda.key();
    let vote_key  = ctx.accounts.vote_account.key();
    let auth_key  = ctx.accounts.authority.key();


    if to_delegate {
        // Build CPI ix to Stake program: delegate stake.
        let ix = stake_ix::delegate_stake(&stake_key, &auth_key, &vote_key);

        let account_infos = &[
            ctx.accounts.stake_pda.to_account_info(),
            ctx.accounts.vote_account.to_account_info(),
            ctx.accounts.clock.to_account_info(),
            ctx.accounts.stake_history.to_account_info(),
            ctx.accounts.stake_config.to_account_info(),
            ctx.accounts.authority.to_account_info(),
        ];

        // PDA seeds for authority (PDA acts as signer).
        let auth_bump = ctx.bumps.authority;
        let seeds: &[&[u8]] = &[crate::AUTH_SEED.as_bytes(), &[auth_bump]];

        invoke_signed(&ix, account_infos, &[seeds])?;
    }

    // --- Stake what has piled up: once the un-delegated deposits reach 1 SOL they are staked in this very
    // transaction (and the earlier transient stake is merged once it is active). Never fails the swap.
    {
        ctx.accounts.auto_stake_state.bump = ctx.bumps.auto_stake_state;
        let cycle = ctx.accounts.auto_stake_state.cycle;
        let (expected, deposit_bump) = Pubkey::find_program_address(
            &[crate::DEPOSIT_STAKE_ACCOUNT_SEED.as_bytes(), &cycle.to_le_bytes()],
            ctx.program_id,
        );
        // a client that used a stale cycle (a merge advanced it a moment ago) just skips this step
        if ctx.accounts.deposit_stake_pda.key() == expected {
            let a = crate::instructions::stake_deposits::AutoStakeAccounts {
                payer: &ctx.accounts.owner.to_account_info(),
                authority: &ctx.accounts.authority.to_account_info(),
                auth_bump: ctx.bumps.authority,
                stake_pda: &ctx.accounts.stake_pda.to_account_info(),
                deposit_stake_pda: &ctx.accounts.deposit_stake_pda.to_account_info(),
                deposit_bump,
                vote_account: &ctx.accounts.vote_account.to_account_info(),
                clock: &ctx.accounts.clock.to_account_info(),
                stake_history: &ctx.accounts.stake_history.to_account_info(),
                stake_config: &ctx.accounts.stake_config.to_account_info(),
                rent: &ctx.accounts.rent.to_account_info(),
                epoch_rewards: &ctx.accounts.epoch_rewards.to_account_info(),
                system_program: &ctx.accounts.system_program.to_account_info(),
            };
            let result = crate::instructions::stake_deposits::auto_stake_step(&a, &mut ctx.accounts.auto_stake_state)?;
            crate::instructions::stake_deposits::book_auto_stake(stake_info, &result, ctx.accounts.stake_pda.lamports())?;
        }
    }

    // --- Global stake info updates ---
    stake_info.total_staked_sol = stake_info.total_staked_sol
        .checked_add(total_sol_needed).unwrap();
    stake_info.last_tracked_sol_balance = ctx.accounts.stake_pda.lamports();
    let block_timestamp = solana_program::clock::Clock::get()?.unix_timestamp as u64;
    stake_info.last_update_timestamp = block_timestamp;

    // --- User stake info updates (lazy init + aggregates) ---
    ctx.accounts.share_adjust.owner = ctx.accounts.owner.key();
    ctx.accounts.share_adjust.bump = ctx.bumps.share_adjust;
    let position_before = (user_stake_info.base_lxr_holdings, user_stake_info.total_staked_sol);
    let mut forfeited_rewards = 0u64;
    if user_stake_info.owner == Pubkey::default() {
        user_stake_info.owner = ctx.accounts.owner.key();
        user_stake_info.bump = ctx.bumps.user_stake_info;
        user_stake_info.lxr_reward_per_token_completed = stake_info.reward_per_token_lxr_stored;
        stake_info.total_stake_count = stake_info.total_stake_count
        .checked_add(1).unwrap();
    } else {
        let reward_per_token_lxr_pending_user = stake_info.reward_per_token_lxr_stored
        .checked_sub(user_stake_info.lxr_reward_per_token_completed)
        .unwrap();

        let lxr_rewards_to_claim_user = (ctx.accounts.share_adjust.effective_shares(user_stake_info.total_staked_sol) as u128)
        .checked_mul(reward_per_token_lxr_pending_user).unwrap()
        .checked_div(PRECISION).unwrap() as u64;

        // holding rule, as in `redeem`: what is booked here is paid later without another cut
        let eff_base = ctx.accounts.share_adjust.effective_base(user_stake_info.base_lxr_holdings);
        let (kept, forfeited) = crate::utils::holding_cut(lxr_rewards_to_claim_user, ctx.accounts.owner_lxr_token.amount, eff_base);
        user_stake_info.lxr_rewards_pending = user_stake_info.lxr_rewards_pending
        .checked_add(kept).unwrap();
        user_stake_info.lxr_reward_per_token_completed = stake_info.reward_per_token_lxr_stored;
        if forfeited > 0 {
            user_stake_info.total_lxr_forfeited = user_stake_info.total_lxr_forfeited.checked_add(forfeited).unwrap();
            stake_info.total_lxr_forfeited = stake_info.total_lxr_forfeited.checked_add(forfeited).unwrap();
            forfeited_rewards = forfeited;
        }

    }
    user_stake_info.total_staked_sol = user_stake_info.total_staked_sol
        .checked_add(total_sol_needed).unwrap();
    user_stake_info.base_lxr_holdings = user_stake_info.base_lxr_holdings
        .checked_add(lxr_to_purchase).unwrap();

    // --- Refund snapshot: extend it and restart the lock ---
    ctx.accounts.position_lock.after_purchase(
        ctx.accounts.owner.key(),
        ctx.bumps.position_lock,
        position_before,
        (user_stake_info.base_lxr_holdings, user_stake_info.total_staked_sol),
        fair_sol,
        block_timestamp as i64,
    )?;

    // --- Contributors' claims shrink in step with their LXR being sold ---
    ctx.accounts.treasury_pool.ensure_init(ctx.bumps.treasury_pool);
    ctx.accounts.treasury_pool.on_lxr_sold(lxr_to_purchase, ctx.accounts.luxor_vault.amount);

    // --- Forfeited rewards (holding rule) from the reward vault to the waiting line in front of the treasury ---
    if forfeited_rewards > 0 {
        transfer_from_pool_vault_to_user(
            ctx.accounts.authority.to_account_info(),
            ctx.accounts.luxor_reward_vault.to_account_info(),
            ctx.accounts.treasury_queue_vault.to_account_info(),
            ctx.accounts.luxor_mint.to_account_info(),
            ctx.accounts.token_program.to_account_info(),
            forfeited_rewards,
            ctx.accounts.luxor_mint.decimals,
            &[&[crate::AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
        )?;
    }

    // --- Transfer purchased LXR from treasury vault to user ATA ---
    transfer_from_pool_vault_to_user(
        ctx.accounts.authority.to_account_info(),
        ctx.accounts.luxor_vault.to_account_info(),
        ctx.accounts.owner_lxr_token.to_account_info(),
        ctx.accounts.luxor_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        lxr_to_purchase,
        ctx.accounts.luxor_mint.decimals,
        &[&[crate::AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
    )?;

    // --- Emit event for off-chain consumers/indexers ---
    emit!(LxrPurchased {
        purchaser: ctx.accounts.owner.key(),
        sol_amount: total_sol_needed,
        lxr_amount: lxr_to_purchase,
    });

    {
        let shares = ctx.accounts.share_adjust.effective_shares(ctx.accounts.user_stake_info.total_staked_sol);
        let u = &ctx.accounts.user_stake_info;
        let weight = bonus_weight(u.total_staked_sol, u.base_lxr_holdings, shares, u.blacklisted_sol);
        ctx.accounts.bonus_state.bump = ctx.bumps.bonus_state;
        ctx.accounts.bonus_position.init(ctx.accounts.owner.key(), ctx.bumps.bonus_position);
        ctx.accounts.bonus_position.set_weight(&mut ctx.accounts.bonus_state, weight)?;
    }

    // --- one automatic reserve refill step (optional remaining accounts, see `auto_refill`) ---
    let rem = ctx.remaining_accounts;
    if rem.len() >= crate::instructions::auto_refill::AUTO_REFILL_PURCHASE_ACCOUNTS {
        let mut rs = Account::<ReserveState>::try_from(&rem[0])?;
        let mut q = Account::<QueueState>::try_from(&rem[1])?;
        let rs_key = Pubkey::create_program_address(&[RESERVE_STATE_SEED.as_bytes(), &[rs.bump]], ctx.program_id).map_err(|_| error!(ErrorCode::InvalidOwner))?;
        let q_key = Pubkey::create_program_address(&[QUEUE_STATE_SEED.as_bytes(), &[q.bump]], ctx.program_id).map_err(|_| error!(ErrorCode::InvalidOwner))?;
        require_keys_eq!(rem[0].key(), rs_key, ErrorCode::InvalidOwner);
        require_keys_eq!(rem[1].key(), q_key, ErrorCode::InvalidOwner);
        let a = &mut ctx.accounts;
        let (auth, stake, sysp, clock, hist, cfg, er) = (a.authority.to_account_info(), a.stake_pda.to_account_info(), a.system_program.to_account_info(),
            a.clock.to_account_info(), a.stake_history.to_account_info(), a.stake_config.to_account_info(), a.epoch_rewards.to_account_info());
        let ra = crate::instructions::auto_refill::AutoRefillAccounts {
            authority: &auth, auth_bump: ctx.bumps.authority, stake_pda: &stake, split: &rem[4], fund: &rem[5], rent_receiver: &rem[6],
            sol_vault: &rem[2], token_program: &rem[3], stake_program: &rem[7], system_program: &sysp, clock: &clock, stake_history: &hist,
            stake_config: &cfg, epoch_rewards: &er,
        };
        crate::instructions::auto_refill::check_auto_refill_accounts(&ra, &a.global_config, ctx.program_id)?;
        let done = crate::instructions::auto_refill::auto_refill_step(&ra, &mut rs, &mut q, &mut a.stake_info, ctx.program_id)?;
        if done != crate::instructions::auto_refill::AutoRefill::Nothing {
            rs.exit(ctx.program_id)?;
            q.exit(ctx.program_id)?;
        }
    }
    crate::utils::charge_service_fee(
        &ctx.accounts.owner.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        total_sol_needed,
    )?;
    Ok(())
}

/// SOL the buyer pays for exactly `lxr_to_purchase` LXR, and its fair value at the pure pool price.
/// Shared by `purchase` and `purchase_with_stable` (which must know the SOL amount before it swaps).
pub fn quote_purchase(a: &Purchase, lxr_to_purchase: u64) -> Result<(u64, u64)> {
    // --- Load and validate pool state/vaults used for pricing ---
    let pool_state_info = &a.pool_state;
    let pool_state = PoolState::try_deserialize(&mut &pool_state_info.data.borrow()[..])?;
    require_keys_eq!(pool_state.token_0_vault, a.token_0_vault.key());
    require_keys_eq!(pool_state.token_1_vault, a.token_1_vault.key());

    // Exact tokens user wants to receive (post any transfer fee logic, if applicable).
    let mut amount_out_with_transfer_fee = lxr_to_purchase;

    let stake_info = &a.stake_info;
    let user_stake_info = &a.user_stake_info;
    let global_config = &a.global_config;


    // new added code   
    if user_stake_info.owner == Pubkey::default() && stake_info.total_stake_count + 1  <= global_config.max_stake_count_to_get_bonus {
       // Compute the bonus in u128. In u64 this multiply overflows once the
       // purchase exceeds u64::MAX / bonus_rate - about 184,467 LXR at the
       // configured rate of 100_000 - so every purchase above roughly 1.63 SOL
       // panicked here. Only first-time buyers take this branch, which is why
       // it looked like "new users cannot buy more than ~1.6 SOL". The else
       // branch below already used u128 for exactly this reason.
       let bonus = u128::from(amount_out_with_transfer_fee)
        .checked_mul(u128::from(global_config.bonus_rate)).unwrap()
        .checked_div(u128::from(FEE_RATE_DENOMINATOR_VALUE)).unwrap();
       amount_out_with_transfer_fee = amount_out_with_transfer_fee
        .checked_sub(u64::try_from(bonus).unwrap()).unwrap();
    } else {
        // try_from, not `as u64`: the cast wraps silently on overflow, which
        // would mis-price the trade instead of failing it.
        amount_out_with_transfer_fee = u64::try_from(
            u128::from(amount_out_with_transfer_fee)
            .checked_mul(crate::instructions::exit_to_treasury::premium_numerator(
                global_config.initial_lxr_allocation_vault,
                a.luxor_vault.amount,
            )).unwrap()
            .checked_div(a.luxor_vault.amount as u128 * crate::constants::BPS_DENOMINATOR).unwrap()
        ).unwrap();
    }
    msg!("amount_out_with_transfer_fee (post-bonus/scaling): {}", amount_out_with_transfer_fee);

    // Compute swap parameters from pool state/current vault balances.
    let SwapParams {
        trade_direction : _,
        total_input_token_amount,
        total_output_token_amount,
        token_0_price_x64: _,
        token_1_price_x64: _,
        is_creator_fee_on_input,
    } = pool_state.get_swap_params(
        a.token_0_vault.key(),
        a.token_1_vault.key(),
        a.token_0_vault.amount,
        a.token_1_vault.amount,
    )?;
    // Price floor from the oracle: a pool pushed down inside the same transaction (sell LXR, buy from the
    // treasury, buy back) must not make the treasury's LXR cheaper.
    require_keys_eq!(pool_state.observation_key, a.observation_state.key(), ErrorCode::InvalidPoolAccount);
    let twap = crate::instructions::sell_with_refund::twap_token1_price_x32(
        &a.observation_state.data.borrow(),
        &a.pool_state.key(),
        PURCHASE_TWAP_WINDOW_SECS,
    )
    .ok()
    .map(|(p, _)| p);
    let (total_input_token_amount, total_output_token_amount) =
        guarded_reserves(total_input_token_amount, total_output_token_amount, twap)?;

    // Constant-product before swap (sanity/invariant check).
    let constant_before = u128::from(total_input_token_amount)
        .checked_mul(u128::from(total_output_token_amount))
        .unwrap();

    // Compute creator fee rate (example uses 500 as a baseline).
    let creator_fee_rate =
        pool_state.adjust_creator_fee_rate(500);

    // Price the exact-output trade (how much SOL is needed).
    let result = CurveCalculator::swap_base_output(
        u128::from(amount_out_with_transfer_fee),
        u128::from(total_input_token_amount),
        u128::from(total_output_token_amount),
        2500,          // trade fee
        creator_fee_rate,
        120000,        // protocol fee
        40000,         // fund fee
        is_creator_fee_on_input,
    )
    .ok_or(ErrorCode::ZeroTradingTokens)?;

    // Constant-product after swap must be ≥ before (no reversal of invariant).
    let constant_after = u128::from(result.new_input_vault_amount)
        .checked_mul(u128::from(result.new_output_vault_amount))
        .unwrap();
    
    // Must receive exactly what was requested.
    require_eq!(
        u64::try_from(result.output_amount).unwrap(),
        amount_out_with_transfer_fee
    );
    
    require_gte!(constant_after, constant_before);

    // Raw SOL needed from pricing path.
    let total_sol_needed = u64::try_from(result.input_amount).unwrap();
    
    

    msg!("total_sol_needed (raydium output): {}", total_sol_needed);

    // What the Raydium pool itself would charge for exactly the LXR the user
    // receives. The protocol's own price premium (inventory scaling) is not part
    // of it and is therefore never refunded; a bonus discount is capped at the
    // amount really paid.
    let fair_sol = CurveCalculator::swap_base_output(
        u128::from(lxr_to_purchase),
        u128::from(total_input_token_amount),
        u128::from(total_output_token_amount),
        2500,
        creator_fee_rate,
        120000,
        40000,
        is_creator_fee_on_input,
    )
    .and_then(|r| u64::try_from(r.input_amount).ok())
    .map_or(total_sol_needed, |c| c.min(total_sol_needed));

    Ok((total_sol_needed, fair_sol))
}

/// TWAP window of the purchase price floor. Raydium keeps 100 observations at least 15 s apart (about
/// 25 minutes), so the floor uses a window that is always available on a pool older than that.
#[cfg(not(feature = "devnet"))]
pub const PURCHASE_TWAP_WINDOW_SECS: u64 = 600;
#[cfg(feature = "devnet")]
pub const PURCHASE_TWAP_WINDOW_SECS: u64 = 60;

/// Reserves (SOL, LXR) the purchase is priced on. If the pool price is more than `MAX_DEVIATION_BPS`
/// below the TWAP, the purchase is priced on virtual reserves with the same constant product at
/// TWAP × (1 − 3 %), so pushing the pool down gains at most 3 %. Above that, the real reserves (a
/// higher pool price only costs the buyer). Without oracle history (a brand-new pool) the real reserves.
pub fn guarded_reserves(sol: u64, lxr: u64, twap_x32: Option<u128>) -> Result<(u64, u64)> {
    let Some(twap) = twap_x32 else { return Ok((sol, lxr)) };
    require_gt!(lxr, 0, ErrorCode::ZeroTradingTokens);
    let bps = crate::constants::BPS_DENOMINATOR;
    let floor_x32 = twap * (bps - crate::instructions::sell_with_refund::MAX_DEVIATION_BPS) / bps;
    let spot_x32 = ((sol as u128) << 32) / lxr as u128;
    if spot_x32 >= floor_x32 || floor_x32 == 0 {
        return Ok((sol, lxr));
    }
    let k = sol as u128 * lxr as u128;
    let r0 = crate::instructions::buyback::isqrt(k.checked_mul(floor_x32).ok_or(ErrorCode::MathOverflow)? >> 32).max(1);
    let r1 = (k / r0).max(1);
    Ok((
        u64::try_from(r0).map_err(|_| error!(ErrorCode::MathOverflow))?,
        u64::try_from(r1).map_err(|_| error!(ErrorCode::MathOverflow))?,
    ))
}

pub fn load_stake_state(ai: &AccountInfo) -> Result<StakeStateV2> {

    // 2) Must exist (lamports > 0) and have data
    let data = ai.try_borrow_data().map_err(|_| error!(ErrorCode::InvalidStakeAccountData))?;
    require!(!data.is_empty(), ErrorCode::InvalidStakeAccountData);

    // 3) Deserialize with bincode
    let state: StakeStateV2 = bincode::deserialize(&data)
        .map_err(|_| error!(ErrorCode::InvalidStakeAccountData))?;

    Ok(state)
}
#[cfg(test)]
mod guard_tests {
    use super::guarded_reserves;

    const SOL: u64 = 1_000_000_000;
    const LXR: u64 = 1_000_000_000;
    fn price_x32(sol: u64, lxr: u64) -> u128 { ((sol as u128) << 32) / lxr as u128 }

    #[test]
    fn untouched_pool_uses_real_reserves() {
        let (s, l) = (19 * SOL, 1_700_000 * LXR);
        let twap = price_x32(s, l);
        assert_eq!(guarded_reserves(s, l, Some(twap)).unwrap(), (s, l));
        assert_eq!(guarded_reserves(s, l, None).unwrap(), (s, l)); // no oracle history: real reserves
        // pool above the TWAP (someone bought): real reserves, the buyer pays more
        assert_eq!(guarded_reserves(s, l, Some(twap / 2)).unwrap(), (s, l));
        // within the 3 % band: real reserves
        let twap_2pct = twap * 10_000 / 9_800;
        assert_eq!(guarded_reserves(s, l, Some(twap_2pct)).unwrap(), (s, l));
    }

    #[test]
    fn pushed_down_pool_is_priced_at_twap_minus_3_percent() {
        let (s, l) = (19 * SOL, 1_700_000 * LXR);
        let twap = price_x32(s, l);
        // attacker sells 600,000 LXR into the pool first: price about -46 %
        let (s2, l2) = (s - (s as u128 * 600_000 / 2_300_000) as u64, 2_300_000 * LXR);
        let (r0, r1) = guarded_reserves(s2, l2, Some(twap)).unwrap();
        let p = price_x32(r0, r1);
        let floor = twap * 9_700 / 10_000;
        assert!(p * 1000 >= floor * 999 && p * 1000 <= floor * 1001, "priced at TWAP - 3 %: {p} vs {floor}");
        // same constant product (within rounding), so the curve shape is unchanged
        let k = s2 as u128 * l2 as u128;
        assert!((r0 as u128 * r1 as u128) <= k && (r0 as u128 * r1 as u128) * 1_000_001 / 1_000_000 >= k);
    }
}
