//! Exit through the treasury.
//!
//! Instead of selling the position's LXR into the pool (`sell_with_refund`), the holder hands them back
//! to the treasury and gets the pool-priced fair basis of his share in SOL:
//!
//! 1. `exit_to_treasury`: LXR → treasury waiting line (and on into the treasury as far as the 5 M cap
//!    allows). SOL owed = fair basis; paid from the reserve at once, the rest waits as a refund ticket.
//!    Of the surplus (paid − fair, the premium of the purchase) `EXIT_SURPLUS_BUYBACK_BPS` is booked
//!    for a buyback; the rest stays staked as orphan principal and keeps earning for the users.
//!    Nothing is sold in the pool.
//! 2. `exit_buyback` (anyone): spends booked surplus from the free reserve on LXR in the pool, at most
//!    4 % of the pool's SOL per call, TWAP floor as the reward buyback; the LXR go to the waiting line.
//! 3. `drain_treasury_queue` (anyone): moves waiting LXR into the treasury as far as the cap allows.
//!    Contributions and partner rewards only get the room that is left after the waiting line.
//!
//! The SOL for 1 and 2 comes from the SOL reserve, refilled from orphan principal by `refill_reserve`
//! (the exit adds the fair basis and the buyback share to `reserve_debt`).
use crate::constants::*;
use crate::error::ErrorCode;
use crate::instructions::buyback::{isqrt, POOL_FEE_DEN, POOL_FEE_NUM};
use crate::instructions::sell_with_refund::{check_pool_accounts, lock_expired, pro_rata_basis, twap_token1_price_x32, LOCK_SECS, MAX_ORACLE_AGE_SECS, TWAP_MIN_WINDOW_SECS};
use crate::states::*;
use crate::utils::{transfer_from_pool_vault_to_user, transfer_from_user_to_pool_vault};
use crate::{AUTH_SEED, PRECISION};
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::Instruction;
use anchor_lang::solana_program::program::invoke_signed;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::spl_token::native_mint;
use anchor_spl::token::Token;
use anchor_spl::token_interface::{Mint, TokenAccount};

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested below)
// ---------------------------------------------------------------------------

/// Part of the exit surplus that buys LXR back; the rest stays staked.
pub fn exit_buyback_share(paid: u64, fair: u64) -> u64 {
    let surplus = paid.saturating_sub(fair) as u128;
    (surplus * EXIT_SURPLUS_BUYBACK_BPS as u128 / BPS_DENOMINATOR) as u64
}

/// Purchase scaling, in bps of the treasury vault: the price is the pool price × max(alloc / vault,
/// 1 + MIN_PREMIUM_BPS), so there is at least a 1 % premium also with a full treasury.
pub fn premium_numerator(initial_alloc: u64, vault: u64) -> u128 {
    let by_inventory = initial_alloc as u128 * BPS_DENOMINATOR;
    let floor = vault as u128 * (BPS_DENOMINATOR + MIN_PREMIUM_BPS);
    by_inventory.max(floor)
}

/// LXR the treasury can still take: cap − vault.
pub fn treasury_room(vault: u64) -> u64 {
    MAX_LXR_TREASURY.saturating_sub(vault)
}

/// Room left for contributions and partner rewards: the waiting line goes first.
pub fn room_after_queue(vault: u64, queued: u64) -> u64 {
    treasury_room(vault).saturating_sub(queued)
}

/// LXR in the treasury waiting line, read from its token account (0 while it does not exist yet).
/// The address is checked by the caller's seeds constraint.
pub fn queued_lxr(ai: &AccountInfo) -> u64 {
    if ai.owner != &anchor_spl::token::ID {
        return 0;
    }
    let Ok(d) = ai.try_borrow_data() else { return 0 };
    if d.len() < 72 {
        return 0;
    }
    u64::from_le_bytes(d[64..72].try_into().unwrap())
}

/// Moves what fits from the waiting line into the treasury. Returns the amount moved.
fn drain<'a>(
    authority: AccountInfo<'a>,
    queue: &mut Box<InterfaceAccount<'a, TokenAccount>>,
    treasury: &mut Box<InterfaceAccount<'a, TokenAccount>>,
    mint: &Box<InterfaceAccount<'a, Mint>>,
    token_program: AccountInfo<'a>,
    auth_bump: u8,
) -> Result<u64> {
    queue.reload()?;
    treasury.reload()?;
    let amount = queue.amount.min(treasury_room(treasury.amount));
    if amount > 0 {
        transfer_from_pool_vault_to_user(
            authority,
            queue.to_account_info(),
            treasury.to_account_info(),
            mint.to_account_info(),
            token_program,
            amount,
            mint.decimals,
            &[&[AUTH_SEED.as_bytes(), &[auth_bump]]],
        )?;
        queue.reload()?;
        treasury.reload()?;
    }
    Ok(amount)
}

// ---------------------------------------------------------------------------
// exit_to_treasury
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct ExitToTreasury<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(
        seeds = [GLOBAL_CONFIG_SEED.as_bytes()],
        bump,
        constraint = global_config.redeem_enabled @ ErrorCode::PurchaseDisabled,
    )]
    pub global_config: Box<Account<'info, GlobalConfig>>,

    #[account(
        mut,
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), owner.key().as_ref()],
        bump = user_stake_info.bump,
        constraint = user_stake_info.owner == owner.key() @ ErrorCode::InvalidOwner,
    )]
    pub user_stake_info: Box<Account<'info, UserStakeInfo>>,

    /// Refund snapshot. A position from before the upgrade has none yet: it is created here
    /// (`PositionLock::ensure_legacy`), so no separate registration is needed.
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [POSITION_LOCK_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        space = PositionLock::LEN,
    )]
    pub position_lock: Box<Account<'info, PositionLock>>,

    #[account(init_if_needed, seeds = [SHARE_ADJUST_SEED.as_bytes(), owner.key().as_ref()], bump, payer = owner, space = ShareAdjust::LEN)]
    pub share_adjust: Box<Account<'info, ShareAdjust>>,

    #[account(init_if_needed, payer = owner, seeds = [RESERVE_STATE_SEED.as_bytes()], bump, space = ReserveState::LEN)]
    pub reserve_state: Box<Account<'info, ReserveState>>,

    #[account(init_if_needed, payer = owner, seeds = [QUEUE_STATE_SEED.as_bytes()], bump, space = QueueState::LEN)]
    pub queue_state: Box<Account<'info, QueueState>>,

    /// CHECK: refund ticket `[refund_ticket, owner, ticket_nonce]`, only created when part of the payout waits.
    #[account(mut)]
    pub ticket: UncheckedAccount<'info>,

    #[account(mut, address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,

    #[account(mut, address = global_config.lxr_reward_vault)]
    pub luxor_reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// LXR treasury vault.
    #[account(mut, address = global_config.lxr_treasury_vault)]
    pub luxor_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// Waiting line in front of the treasury.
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

    /// CHECK: program authority PDA.
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,

    #[account(address = crate::luxor_mint::id() @ ErrorCode::InvalidLuxorMint)]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,

    #[account(address = native_mint::ID @ ErrorCode::InvalidPoolAccount)]
    pub wsol_mint: Box<InterfaceAccount<'info, Mint>>,

    #[account(mut, associated_token::mint = luxor_mint, associated_token::authority = owner, associated_token::token_program = token_program)]
    pub owner_lxr_token: Box<InterfaceAccount<'info, TokenAccount>>,

    /// Receives the payout (WSOL).
    #[account(init_if_needed, payer = owner, associated_token::mint = wsol_mint, associated_token::authority = owner, associated_token::token_program = token_program)]
    pub owner_wsol_token: Box<InterfaceAccount<'info, TokenAccount>>,

    #[account(mut, address = global_config.sol_treasury_vault)]
    pub sol_treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,

    #[account(init_if_needed, payer = owner, seeds = [BONUS_STATE_SEED.as_bytes()], bump, space = BonusState::LEN)]
    pub bonus_state: Box<Account<'info, BonusState>>,
    #[account(init_if_needed, payer = owner, seeds = [BONUS_POSITION_SEED.as_bytes(), owner.key().as_ref()], bump, space = BonusPosition::LEN)]
    pub bonus_position: Box<Account<'info, BonusPosition>>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

pub fn exit_to_treasury<'info>(mut ctx: Context<'info, ExitToTreasury<'info>>, lxr_amount: u64, ticket_nonce: u64) -> Result<()> {
    let user = &mut ctx.accounts.user_stake_info;
    let stake_info = &mut ctx.accounts.stake_info;
    require!(user.blacklisted_sol == 0, ErrorCode::UserBlacklisted);
    ctx.accounts.position_lock.ensure_legacy(ctx.accounts.owner.key(), ctx.bumps.position_lock, user.base_lxr_holdings, user.total_staked_sol)?;

    // --- Lock: registered, unchanged, rested (same rules as sell_with_refund) ---
    let now = Clock::get()?.unix_timestamp;
    {
        let lock = &ctx.accounts.position_lock;
        require!(lock.locked_base == user.base_lxr_holdings && lock.locked_sol == user.total_staked_sol, ErrorCode::PositionChanged);
        require!(lock_expired(lock.registered_at, now, LOCK_SECS), ErrorCode::LockNotExpired);
        require!(now >= lock.vote_lock_until, ErrorCode::VoteLocked);
    }
    let paid_basis = pro_rata_basis(user.total_staked_sol, user.base_lxr_holdings, lxr_amount)?;
    let fair_basis = pro_rata_basis(ctx.accounts.position_lock.fair_sol, user.base_lxr_holdings, lxr_amount)?.min(paid_basis);
    require_gte!(ctx.accounts.owner_lxr_token.amount, lxr_amount, ErrorCode::InsufficientLxr);

    // --- Settle pending LXR rewards before the stake shrinks (as sell_with_refund) ---
    let pending_idx = stake_info
        .reward_per_token_lxr_stored
        .checked_sub(user.lxr_reward_per_token_completed)
        .ok_or(ErrorCode::MathOverflow)?;
    let accrued = u64::try_from(
        (ctx.accounts.share_adjust.effective_shares(user.total_staked_sol) as u128).checked_mul(pending_idx).ok_or(ErrorCode::MathOverflow)? / PRECISION,
    )
    .map_err(|_| error!(ErrorCode::MathOverflow))?;
    ctx.accounts.bonus_position.settle(&ctx.accounts.bonus_state)?;
    let accrued = accrued.checked_add(ctx.accounts.bonus_position.accrued).ok_or(ErrorCode::MathOverflow)?;
    ctx.accounts.bonus_position.accrued = 0;
    let wallet_lxr = ctx.accounts.owner_lxr_token.amount;
    let effective_base = ctx.accounts.share_adjust.effective_base(user.base_lxr_holdings);
    let (kept, forfeited) = if wallet_lxr < effective_base {
        let kept = u64::try_from((accrued as u128).checked_mul(wallet_lxr as u128).ok_or(ErrorCode::MathOverflow)? / (effective_base as u128))
            .map_err(|_| error!(ErrorCode::MathOverflow))?;
        (kept, accrued - kept)
    } else {
        (accrued, 0)
    };
    user.lxr_rewards_pending = user.lxr_rewards_pending.checked_add(kept).ok_or(ErrorCode::MathOverflow)?;
    user.total_lxr_forfeited = user.total_lxr_forfeited.checked_add(forfeited).ok_or(ErrorCode::MathOverflow)?;
    stake_info.total_lxr_forfeited = stake_info.total_lxr_forfeited.checked_add(forfeited).ok_or(ErrorCode::MathOverflow)?;
    user.lxr_reward_per_token_completed = stake_info.reward_per_token_lxr_stored;
    // forfeited rewards go to the waiting line too (the treasury may be full)
    if forfeited > 0 {
        transfer_from_pool_vault_to_user(
            ctx.accounts.authority.to_account_info(),
            ctx.accounts.luxor_reward_vault.to_account_info(),
            ctx.accounts.treasury_queue_vault.to_account_info(),
            ctx.accounts.luxor_mint.to_account_info(),
            ctx.accounts.token_program.to_account_info(),
            forfeited,
            ctx.accounts.luxor_mint.decimals,
            &[&[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
        )?;
    }

    // --- LXR back: holder → waiting line → treasury (as far as the cap allows). Nothing is sold. ---
    transfer_from_user_to_pool_vault(
        ctx.accounts.owner.to_account_info(),
        ctx.accounts.owner_lxr_token.to_account_info(),
        ctx.accounts.treasury_queue_vault.to_account_info(),
        ctx.accounts.luxor_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        lxr_amount,
        ctx.accounts.luxor_mint.decimals,
    )?;
    {
        let a = &mut ctx.accounts;
        drain(a.authority.to_account_info(), &mut a.treasury_queue_vault, &mut a.luxor_vault, &a.luxor_mint, a.token_program.to_account_info(), ctx.bumps.authority)?;
    }

    // --- Payout of the fair basis from the reserve; what it cannot pay now waits as a ticket ---
    let q = &mut ctx.accounts.queue_state;
    q.bump = ctx.bumps.queue_state;
    let free = if q.unreleased() > 0 { 0 } else { q.free_reserve(ctx.accounts.sol_treasury_vault.amount) };
    let (paid_now, queued_raw) = split_refund(fair_basis, free);
    let queued = if queued_raw >= MIN_TICKET_LAMPORTS { queued_raw } else { 0 };
    transfer_from_pool_vault_to_user(
        ctx.accounts.authority.to_account_info(),
        ctx.accounts.sol_treasury_vault.to_account_info(),
        ctx.accounts.owner_wsol_token.to_account_info(),
        ctx.accounts.wsol_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        paid_now,
        ctx.accounts.wsol_mint.decimals,
        &[&[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
    )?;
    let buyback = exit_buyback_share(paid_basis, fair_basis);

    // --- Close out the share (same bookkeeping as sell_with_refund) ---
    let user = &mut ctx.accounts.user_stake_info;
    user.total_staked_sol = user.total_staked_sol.checked_sub(paid_basis).ok_or(ErrorCode::MathOverflow)?;
    user.base_lxr_holdings = user.base_lxr_holdings.checked_sub(lxr_amount).ok_or(ErrorCode::MathOverflow)?;
    let sa = &mut ctx.accounts.share_adjust;
    sa.owner = ctx.accounts.owner.key();
    sa.bump = ctx.bumps.share_adjust;
    let consumed = sa.after_sale(paid_basis, lxr_amount);
    let lock = &mut ctx.accounts.position_lock;
    lock.locked_base = user.base_lxr_holdings;
    lock.locked_sol = user.total_staked_sol;
    lock.fair_sol = lock.fair_sol.checked_sub(fair_basis).ok_or(ErrorCode::MathOverflow)?;

    // The paid share becomes orphan principal. The reserve gets back the payout and the buyback share
    // from it; the rest of the surplus stays staked for the users.
    let rs = &mut ctx.accounts.reserve_state;
    rs.bump = ctx.bumps.reserve_state;
    rs.orphan_principal = rs.orphan_principal.checked_add(paid_basis).ok_or(ErrorCode::MathOverflow)?;
    rs.divisor_exempt = rs.divisor_exempt.checked_add(consumed).ok_or(ErrorCode::MathOverflow)?;
    rs.reserve_debt = rs
        .reserve_debt
        .checked_add(paid_now)
        .and_then(|v| v.checked_add(queued))
        .and_then(|v| v.checked_add(buyback))
        .ok_or(ErrorCode::MathOverflow)?;
    rs.exit_buyback_pending = rs.exit_buyback_pending.checked_add(buyback).ok_or(ErrorCode::MathOverflow)?;
    rs.total_refunded = rs.total_refunded.checked_add(paid_now).ok_or(ErrorCode::MathOverflow)?;

    if queued > 0 {
        let q = &mut ctx.accounts.queue_state;
        require!(q.unreleased().checked_add(queued).ok_or(ErrorCode::MathOverflow)? <= rs.queue_cover(), ErrorCode::RefundQueueFull);
        let id = q.ticket_count;
        let owner_key = ctx.accounts.owner.key();
        let nonce_bytes = ticket_nonce.to_le_bytes();
        let (expected, bump) = Pubkey::find_program_address(&[REFUND_TICKET_SEED.as_bytes(), owner_key.as_ref(), &nonce_bytes], ctx.program_id);
        require_keys_eq!(ctx.accounts.ticket.key(), expected, ErrorCode::InvalidTicket);
        require_keys_eq!(*ctx.accounts.ticket.owner, ctx.accounts.system_program.key(), ErrorCode::InvalidTicket);
        let ticket_ai = ctx.accounts.ticket.to_account_info();
        crate::utils::create_pda_account(
            &ctx.accounts.owner.to_account_info(),
            &ticket_ai,
            &ctx.accounts.system_program.to_account_info(),
            &[REFUND_TICKET_SEED.as_bytes(), owner_key.as_ref(), &nonce_bytes, &[bump]],
            RefundTicket::LEN as u64,
            Rent::get()?.minimum_balance(RefundTicket::LEN),
            ctx.program_id,
        )?;
        let t = RefundTicket { owner: owner_key, id, nonce: ticket_nonce, start: q.total, amount: queued, paid: 0, bump };
        t.try_serialize(&mut &mut ticket_ai.try_borrow_mut_data()?[..])?;
        q.total = q.total.checked_add(queued).ok_or(ErrorCode::MathOverflow)?;
        q.ticket_count = q.ticket_count.checked_add(1).ok_or(ErrorCode::MathOverflow)?;
        emit!(RefundTicketCreated { owner: t.owner, id, amount: queued, start: t.start });
    }

    // --- one automatic reserve refill step (optional accounts after the 11 buyback accounts) ---
    let rem = ctx.remaining_accounts;
    if rem.len() >= AUTO_BUYBACK_ACCOUNTS + crate::instructions::auto_refill::AUTO_REFILL_EXIT_ACCOUNTS {
        let r = &rem[AUTO_BUYBACK_ACCOUNTS..];
        let a = &mut ctx.accounts;
        let (auth, vault, tp, sp) = (a.authority.to_account_info(), a.sol_treasury_vault.to_account_info(), a.token_program.to_account_info(), a.system_program.to_account_info());
        let ra = crate::instructions::auto_refill::AutoRefillAccounts {
            authority: &auth, auth_bump: ctx.bumps.authority, stake_pda: &r[0], split: &r[1], fund: &r[2], rent_receiver: &r[3],
            sol_vault: &vault, token_program: &tp, stake_program: &r[4], system_program: &sp, clock: &r[5], stake_history: &r[6],
            stake_config: &r[7], epoch_rewards: &r[8],
        };
        crate::instructions::auto_refill::check_auto_refill_accounts(&ra, &a.global_config, ctx.program_id)?;
        crate::instructions::auto_refill::auto_refill_step(&ra, &mut a.reserve_state, &mut a.queue_state, &mut a.stake_info, ctx.program_id)?;
    }

    // --- if the reserve has free money right now, buy back at once (accounts optional) ---
    {
        let a = &mut ctx.accounts;
        let lxr_vault = a.global_config.lxr_treasury_vault;
        a.sol_treasury_vault.reload()?;
        auto_exit_buyback(ctx.remaining_accounts, &a.authority.to_account_info(), ctx.bumps.authority, &a.token_program.to_account_info(),
            &a.sol_treasury_vault.to_account_info(), &lxr_vault, &mut a.reserve_state, &a.queue_state, ctx.program_id)?;
    }

    emit!(ExitedToTreasury {
        user: ctx.accounts.owner.key(),
        lxr_returned: lxr_amount,
        sol_basis: paid_basis,
        sol_fair: fair_basis,
        sol_paid: paid_now,
        sol_queued: queued,
        sol_buyback: buyback,
    });
    {
        let shares = ctx.accounts.share_adjust.effective_shares(ctx.accounts.user_stake_info.total_staked_sol);
        let u = &ctx.accounts.user_stake_info;
        let weight = bonus_weight(u.total_staked_sol, u.base_lxr_holdings, shares, u.blacklisted_sol);
        ctx.accounts.bonus_state.bump = ctx.bumps.bonus_state;
        ctx.accounts.bonus_position.init(ctx.accounts.owner.key(), ctx.bumps.bonus_position);
        ctx.accounts.bonus_position.set_weight(&mut ctx.accounts.bonus_state, weight)?;
    }
    crate::utils::charge_service_fee(
        &ctx.accounts.owner.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        paid_now,
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Automatic exit buyback (shared core)
// ---------------------------------------------------------------------------

/// Accounts the automatic buyback needs, passed as `remaining_accounts` (in this order) to
/// `exit_to_treasury`, `claim_refund_ticket` (after `reserve_state`) and `refill_reserve` step 3.
/// Without them those instructions simply skip the buyback.
pub const AUTO_BUYBACK_ACCOUNTS: usize = 11;
// [0] treasury_queue_vault (mut)  [1] luxor treasury vault (mut)  [2] luxor_mint  [3] wsol_mint
// [4] pool_state (mut)  [5] amm_config  [6] raydium_authority  [7] token_0_vault (mut)
// [8] token_1_vault (mut)  [9] observation_state (mut)  [10] cp_swap_program

fn token_amount(ai: &AccountInfo) -> Result<u64> {
    require_keys_eq!(*ai.owner, anchor_spl::token::ID, ErrorCode::InvalidPoolAccount);
    let d = ai.try_borrow_data()?;
    require!(d.len() >= 72, ErrorCode::InvalidPoolAccount);
    Ok(u64::from_le_bytes(d[64..72].try_into().unwrap()))
}
fn mint_decimals(ai: &AccountInfo) -> Result<u8> {
    let d = ai.try_borrow_data()?;
    require!(d.len() >= 45, ErrorCode::InvalidLuxorMint);
    Ok(d[44])
}

/// Moves what fits from the waiting line into the treasury (raw accounts). Returns the amount moved.
fn drain_raw<'a>(authority: &AccountInfo<'a>, auth_bump: u8, queue: &AccountInfo<'a>, treasury: &AccountInfo<'a>, mint: &AccountInfo<'a>, token_program: &AccountInfo<'a>) -> Result<u64> {
    let amount = token_amount(queue)?.min(treasury_room(token_amount(treasury)?));
    if amount > 0 {
        transfer_from_pool_vault_to_user(authority.clone(), queue.clone(), treasury.clone(), mint.clone(), token_program.clone(), amount, mint_decimals(mint)?, &[&[AUTH_SEED.as_bytes(), &[auth_bump]]])?;
    }
    Ok(amount)
}

/// Buys LXR for the treasury with booked exit surplus, as far as free reserve money and the 4 % pool cap
/// allow. Checks every account it is given; returns 0 without doing anything when nothing is due, the
/// reserve has no free money (waiting tickets go first) or the oracle is not ready. Returns SOL spent.
pub fn auto_exit_buyback<'a>(
    rem: &[AccountInfo<'a>],
    authority: &AccountInfo<'a>,
    auth_bump: u8,
    token_program: &AccountInfo<'a>,
    sol_vault: &AccountInfo<'a>,
    lxr_treasury_vault: &Pubkey,
    rs: &mut ReserveState,
    q: &QueueState,
    program_id: &Pubkey,
) -> Result<u64> {
    if rem.len() < AUTO_BUYBACK_ACCOUNTS || rs.exit_buyback_pending == 0 {
        return Ok(0);
    }
    let (queue, treasury, lxr_mint, wsol_mint) = (&rem[0], &rem[1], &rem[2], &rem[3]);
    let (pool_ai, amm_config, ray_auth, v0, v1, obs, cpmm) = (&rem[4], &rem[5], &rem[6], &rem[7], &rem[8], &rem[9], &rem[10]);
    // --- every account pinned ---
    let (queue_pda, _) = Pubkey::find_program_address(&[TREASURY_QUEUE_VAULT_SEED.as_bytes()], program_id);
    require_keys_eq!(queue.key(), queue_pda, ErrorCode::InvalidPoolAccount);
    require_keys_eq!(treasury.key(), *lxr_treasury_vault, ErrorCode::InvalidPoolAccount);
    require_keys_eq!(lxr_mint.key(), crate::luxor_mint::id(), ErrorCode::InvalidLuxorMint);
    require_keys_eq!(wsol_mint.key(), native_mint::ID, ErrorCode::InvalidPoolAccount);
    require_keys_eq!(pool_ai.key(), crate::luxor_pool_state::id(), ErrorCode::InvalidPoolAccount);
    require_keys_eq!(ray_auth.key(), crate::vault_and_lp_mint_auth::id(), ErrorCode::InvalidPoolAccount);
    require_keys_eq!(cpmm.key(), crate::raydium_cpmm::id(), ErrorCode::InvalidPoolAccount);
    require_keys_eq!(*obs.owner, crate::raydium_cpmm::id(), ErrorCode::InvalidPoolAccount);
    let pool = PoolState::try_deserialize(&mut &pool_ai.data.borrow()[..])?;
    check_pool_accounts(&pool, &v0.key(), &v1.key(), &obs.key())?;
    require_keys_eq!(pool.amm_config, amm_config.key(), ErrorCode::InvalidPoolAccount);

    // --- how much ---
    let reserve = token_amount(sol_vault)?;
    let free = if q.unreleased() > 0 { 0 } else { q.free_reserve(reserve) };
    let (pool_sol, pool_lxr) = (token_amount(v0)?, token_amount(v1)?);
    let amount_in = exit_buyback_amount(rs.exit_buyback_pending, free, pool_sol);
    if amount_in == 0 {
        return Ok(0);
    }
    // --- oracle: skip (not fail) while it is not ready or stale ---
    let now = Clock::get()?.unix_timestamp;
    let Ok((twap, newest)) = twap_token1_price_x32(&obs.data.borrow(), &pool_ai.key(), TWAP_MIN_WINDOW_SECS) else { return Ok(0) };
    if twap == 0 || (now.max(0) as u64).saturating_sub(newest) > MAX_ORACLE_AGE_SECS {
        return Ok(0);
    }
    let k = (pool_sol as u128) * (pool_lxr as u128);
    let r0 = isqrt(k.checked_mul(twap).ok_or(ErrorCode::MathOverflow)? >> 32).max(1);
    let r1 = k / r0;
    let a_net = amount_in as u128 * POOL_FEE_NUM / POOL_FEE_DEN;
    let expected = a_net * r1 / (r0 + a_net);
    let min_out = u64::try_from(expected * (BPS_DENOMINATOR - BUYBACK_DEVIATION_BPS) / BPS_DENOMINATOR).map_err(|_| error!(ErrorCode::MathOverflow))?;
    // the pool must not be far above the TWAP right now, otherwise the swap would fail and take the caller's
    // instruction with it: compare with the spot quote and skip instead
    let spot = (amount_in as u128 * POOL_FEE_NUM / POOL_FEE_DEN) * pool_lxr as u128 / (pool_sol as u128 + amount_in as u128 * POOL_FEE_NUM / POOL_FEE_DEN);
    if min_out == 0 || spot < min_out as u128 {
        return Ok(0);
    }

    // --- swap: WSOL reserve -> LXR waiting line, signed by the program authority ---
    let lxr_before = token_amount(queue)?;
    let mut data = crate::sp::hash::hash(b"global:swap_base_input").to_bytes()[..8].to_vec();
    data.extend(amount_in.to_le_bytes());
    data.extend(min_out.to_le_bytes());
    let metas = vec![
        AccountMeta::new_readonly(authority.key(), true),
        AccountMeta::new_readonly(ray_auth.key(), false),
        AccountMeta::new_readonly(amm_config.key(), false),
        AccountMeta::new(pool_ai.key(), false),
        AccountMeta::new(sol_vault.key(), false),
        AccountMeta::new(queue.key(), false),
        AccountMeta::new(v0.key(), false),
        AccountMeta::new(v1.key(), false),
        AccountMeta::new_readonly(token_program.key(), false),
        AccountMeta::new_readonly(token_program.key(), false),
        AccountMeta::new_readonly(wsol_mint.key(), false),
        AccountMeta::new_readonly(lxr_mint.key(), false),
        AccountMeta::new(obs.key(), false),
    ];
    let infos = vec![
        authority.clone(), ray_auth.clone(), amm_config.clone(), pool_ai.clone(), sol_vault.clone(), queue.clone(),
        v0.clone(), v1.clone(), token_program.clone(), token_program.clone(), wsol_mint.clone(), lxr_mint.clone(), obs.clone(), cpmm.clone(),
    ];
    invoke_signed(&Instruction { program_id: crate::raydium_cpmm::id(), accounts: metas, data }, &infos, &[&[AUTH_SEED.as_bytes(), &[auth_bump]]])?;
    let lxr_out = token_amount(queue)?.checked_sub(lxr_before).ok_or(ErrorCode::MathOverflow)?;
    require_gte!(lxr_out, min_out, ErrorCode::PriceBelowOracleFloor);

    rs.exit_buyback_pending -= amount_in;
    rs.total_exit_buyback = rs.total_exit_buyback.checked_add(amount_in).ok_or(ErrorCode::MathOverflow)?;
    drain_raw(authority, auth_bump, queue, treasury, lxr_mint, token_program)?;
    emit!(ExitBuybackDone { sol_in: amount_in, lxr_out, pending_after: rs.exit_buyback_pending });
    Ok(amount_in)
}

// ---------------------------------------------------------------------------
// exit_buyback
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct ExitBuyback<'info> {
    /// Anyone (bot, user). Pays only the transaction fee.
    pub caller: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(mut, seeds = [RESERVE_STATE_SEED.as_bytes()], bump = reserve_state.bump)]
    pub reserve_state: Box<Account<'info, ReserveState>>,
    #[account(seeds = [QUEUE_STATE_SEED.as_bytes()], bump = queue_state.bump)]
    pub queue_state: Box<Account<'info, QueueState>>,
    /// SOL reserve (WSOL, owned by the program authority): input of the swap.
    #[account(mut, address = global_config.sol_treasury_vault)]
    pub sol_treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, seeds = [TREASURY_QUEUE_VAULT_SEED.as_bytes()], bump)]
    pub treasury_queue_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = global_config.lxr_treasury_vault)]
    pub luxor_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: program authority PDA (signs the swap).
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,
    #[account(address = crate::luxor_mint::id() @ ErrorCode::InvalidLuxorMint)]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(address = native_mint::ID @ ErrorCode::InvalidPoolAccount)]
    pub wsol_mint: Box<InterfaceAccount<'info, Mint>>,
    /// CHECK: Raydium pool, address pinned.
    #[account(mut, address = crate::luxor_pool_state::id())]
    pub pool_state: UncheckedAccount<'info>,
    /// CHECK: pinned to `pool_state.amm_config` in the handler.
    pub amm_config: UncheckedAccount<'info>,
    /// CHECK: Raydium vault authority PDA, address pinned.
    #[account(address = crate::vault_and_lp_mint_auth::id())]
    pub raydium_authority: UncheckedAccount<'info>,
    #[account(mut)]
    pub token_0_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut)]
    pub token_1_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: pinned to `pool_state.observation_key`, owner pinned to Raydium.
    #[account(mut, owner = crate::raydium_cpmm::id() @ ErrorCode::InvalidPoolAccount)]
    pub observation_state: UncheckedAccount<'info>,
    /// CHECK: Raydium CPMM program, address pinned.
    #[account(address = crate::raydium_cpmm::id())]
    pub cp_swap_program: UncheckedAccount<'info>,
    pub token_program: Program<'info, Token>,
}

/// SOL for this call: booked surplus, only free reserve money (waiting tickets go first), at most 4 % of the pool.
pub fn exit_buyback_amount(pending: u64, free_reserve: u64, pool_sol: u64) -> u64 {
    let cap = (pool_sol as u128 * BUYBACK_MAX_POOL_BPS / BPS_DENOMINATOR) as u64;
    pending.min(free_reserve).min(cap)
}

pub fn exit_buyback(mut ctx: Context<ExitBuyback>) -> Result<()> {
    let a = &mut ctx.accounts;
    let rem = [
        a.treasury_queue_vault.to_account_info(), a.luxor_vault.to_account_info(), a.luxor_mint.to_account_info(), a.wsol_mint.to_account_info(),
        a.pool_state.to_account_info(), a.amm_config.to_account_info(), a.raydium_authority.to_account_info(),
        a.token_0_vault.to_account_info(), a.token_1_vault.to_account_info(), a.observation_state.to_account_info(), a.cp_swap_program.to_account_info(),
    ];
    let lxr_vault = a.global_config.lxr_treasury_vault;
    let spent = auto_exit_buyback(&rem, &a.authority.to_account_info(), ctx.bumps.authority, &a.token_program.to_account_info(),
        &a.sol_treasury_vault.to_account_info(), &lxr_vault, &mut a.reserve_state, &a.queue_state, ctx.program_id)?;
    require_gt!(spent, 0, ErrorCode::ExitBuybackNothing);
    Ok(())
}

// ---------------------------------------------------------------------------
// drain_treasury_queue
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct DrainTreasuryQueue<'info> {
    pub caller: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(mut, seeds = [TREASURY_QUEUE_VAULT_SEED.as_bytes()], bump)]
    pub treasury_queue_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = global_config.lxr_treasury_vault)]
    pub luxor_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: program authority PDA.
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,
    #[account(address = crate::luxor_mint::id() @ ErrorCode::InvalidLuxorMint)]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Program<'info, Token>,
}

pub fn drain_treasury_queue(mut ctx: Context<DrainTreasuryQueue>) -> Result<()> {
    let a = &mut ctx.accounts;
    let moved = drain(a.authority.to_account_info(), &mut a.treasury_queue_vault, &mut a.luxor_vault, &a.luxor_mint, a.token_program.to_account_info(), ctx.bumps.authority)?;
    require_gt!(moved, 0, ErrorCode::TreasuryQueueNothingToMove);
    emit!(TreasuryQueueDrained { lxr_moved: moved, lxr_waiting: a.treasury_queue_vault.amount });
    Ok(())
}


// ---------------------------------------------------------------------------
// grow_reserve_state (one-time migration of a program that already has a reserve state)
// ---------------------------------------------------------------------------

/// Size of the reserve state before the exit through the treasury added `exit_buyback_pending` and `total_exit_buyback`.
pub const RESERVE_STATE_OLD_LEN: usize = 8 + 1 + 8 * 5 + 32 + 8;
/// Size after the exit-treasury upgrade (before `refill_in_transit`).
pub const RESERVE_STATE_V2_LEN: usize = RESERVE_STATE_OLD_LEN + 16;

#[derive(Accounts)]
pub struct GrowReserveState<'info> {
    /// Anyone; pays the extra rent (a few thousand lamports).
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: the reserve state in its old size; owner, discriminator and size are checked by hand,
    /// because the old size cannot be read as the new struct.
    #[account(mut, seeds = [RESERVE_STATE_SEED.as_bytes()], bump)]
    pub reserve_state: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

/// Grows the reserve state from an older size (89 or 105 bytes) to the current one. Keeps every
/// existing field; new fields start at 0. Refused when the account already has the current size.
pub fn grow_reserve_state(ctx: Context<GrowReserveState>) -> Result<()> {
    let ai = ctx.accounts.reserve_state.to_account_info();
    require_keys_eq!(*ai.owner, *ctx.program_id, ErrorCode::NothingToMigrate);
    let old_len = ai.data_len();
    require!(old_len == RESERVE_STATE_OLD_LEN || old_len == RESERVE_STATE_V2_LEN, ErrorCode::NothingToMigrate);
    require!(ai.try_borrow_data()?[..8] == *ReserveState::DISCRIMINATOR, ErrorCode::NothingToMigrate);
    let need = Rent::get()?.minimum_balance(ReserveState::LEN).saturating_sub(ai.lamports());
    if need > 0 {
        anchor_lang::system_program::transfer(
            CpiContext::new(ctx.accounts.system_program.key(), anchor_lang::system_program::Transfer { from: ctx.accounts.payer.to_account_info(), to: ai.clone() }),
            need,
        )?;
    }
    ai.resize(ReserveState::LEN)?;
    // must read back as the new struct with the old values
    let rs = ReserveState::try_deserialize(&mut &ai.try_borrow_data()?[..])?;
    if old_len == RESERVE_STATE_OLD_LEN {
        require!(rs.exit_buyback_pending == 0 && rs.total_exit_buyback == 0, ErrorCode::NothingToMigrate);
    }
    require!(rs.refill_in_transit == 0, ErrorCode::NothingToMigrate);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_reserve_size_is_new_minus_two_fields() {
        assert_eq!(RESERVE_STATE_V2_LEN + 8, ReserveState::LEN);
    }

    #[test]
    fn premium_at_least_one_percent() {
        let a = 5_000_000u64;
        // half empty treasury: 2x, as before
        assert_eq!(premium_numerator(a, a / 2) / (a / 2) as u128, 2 * BPS_DENOMINATOR);
        // full treasury: 1.01x instead of 1x
        assert_eq!(premium_numerator(a, a), a as u128 * 10_100);
        // 99.5 % full: inventory factor 1.005 < 1.01 -> floor
        assert_eq!(premium_numerator(a, a / 1000 * 995), (a / 1000 * 995) as u128 * 10_100);
    }

    #[test]
    fn buyback_share_is_half_the_surplus() {
        assert_eq!(exit_buyback_share(1_000, 800), 100);
        assert_eq!(exit_buyback_share(1_000, 1_000), 0); // no premium paid
        assert_eq!(exit_buyback_share(800, 1_000), 0); // never negative
        assert_eq!(exit_buyback_share(u64::MAX, 0), u64::MAX / 2);
    }

    #[test]
    fn queue_goes_before_contributions() {
        let full = MAX_LXR_TREASURY;
        assert_eq!(treasury_room(full), 0);
        assert_eq!(treasury_room(full - 10), 10);
        assert_eq!(room_after_queue(full - 10, 4), 6);
        assert_eq!(room_after_queue(full - 10, 40), 0);
        assert_eq!(room_after_queue(full + 5, 0), 0); // above the cap: no room
    }

    #[test]
    fn exit_buyback_respects_all_three_limits() {
        assert_eq!(exit_buyback_amount(5, 100, 10_000), 5); // pending
        assert_eq!(exit_buyback_amount(500, 100, 10_000), 100); // free reserve
        assert_eq!(exit_buyback_amount(500, 1_000, 10_000), 400); // 4 % of the pool
        assert_eq!(exit_buyback_amount(500, 0, 10_000), 0); // tickets waiting
    }
}
