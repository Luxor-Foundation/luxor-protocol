use crate::constants::*;
use crate::error::ErrorCode;
use crate::states::*;
use crate::utils::transfer_from_pool_vault_to_user;
use crate::AUTH_SEED;
use anchor_lang::prelude::*;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::spl_token::native_mint;
use anchor_spl::token::Token;
use anchor_spl::token_interface::{Mint, TokenAccount};

/// Add LXR to the protocol treasury (the inventory the protocol sells to buyers).
///
/// - Only users who swapped at least `MIN_SWAPPED_TO_CONTRIBUTE` SOL for LXR and whose stake is
///   still active (`total_staked_sol` ≥ threshold, reward shares > 0, LXR basis > 0).
/// - Worth at least `MIN_CONTRIBUTION_SOL` at the pool price; the vault never exceeds `MAX_LXR_TREASURY` (5 M LXR).
///   What does not fit (or arrives while others are already waiting) joins the contribution queue and
///   enters the treasury first come, first served as room frees up; LXR returned by sellers go first.
///   A queued contribution earns from the moment it enters the treasury (see `activate_contribution`).
/// - The contributor earns SOL: the staking yield of the fee principal is paid pro rata to the
///   contributors. Claims shrink in step with the contributed LXR being sold (see `TreasuryPool`).
///   The LXR cannot be taken back.
#[derive(Accounts)]
pub struct ContributeTreasury<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,

    #[account(
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), owner.key().as_ref()],
        bump = user_stake_info.bump,
        constraint = user_stake_info.owner == owner.key() @ ErrorCode::InvalidOwner,
    )]
    pub user_stake_info: Box<Account<'info, UserStakeInfo>>,

    #[account(
        init_if_needed,
        payer = owner,
        seeds = [SHARE_ADJUST_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        space = ShareAdjust::LEN,
    )]
    pub share_adjust: Box<Account<'info, ShareAdjust>>,

    #[account(
        init_if_needed,
        payer = owner,
        seeds = [TREASURY_POOL_SEED.as_bytes()],
        bump,
        space = TreasuryPool::LEN,
    )]
    pub treasury_pool: Box<Account<'info, TreasuryPool>>,

    #[account(
        init_if_needed,
        payer = owner,
        seeds = [CONTRIBUTION_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        space = Contribution::LEN,
    )]
    pub contribution: Box<Account<'info, Contribution>>,

    #[account(mut, address = global_config.lxr_treasury_vault)]
    pub luxor_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// CHECK: LXR waiting line in front of the treasury (may not exist yet); it goes first.
    #[account(seeds = [TREASURY_QUEUE_VAULT_SEED.as_bytes()], bump)]
    pub treasury_queue_vault: UncheckedAccount<'info>,

    #[account(init_if_needed, payer = owner, seeds = [CONTRIBUTION_QUEUE_SEED.as_bytes()], bump, space = ContributionQueue::LEN)]
    pub contribution_queue: Box<Account<'info, ContributionQueue>>,

    #[account(
        init_if_needed,
        payer = owner,
        seeds = [CONTRIBUTION_QUEUE_VAULT_SEED.as_bytes()],
        bump,
        token::mint = luxor_mint,
        token::authority = authority,
        token::token_program = token_program,
    )]
    pub contribution_queue_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    #[account(
        init_if_needed,
        payer = owner,
        seeds = [QUEUED_CONTRIBUTION_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        space = QueuedContribution::LEN,
    )]
    pub queued_contribution: Box<Account<'info, QueuedContribution>>,

    /// CHECK: program authority PDA (owns the contribution queue vault).
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,

    #[account(address = crate::luxor_mint::id() @ ErrorCode::InvalidLuxorMint)]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,

    #[account(
        mut,
        associated_token::mint = luxor_mint,
        associated_token::authority = owner,
        associated_token::token_program = token_program,
    )]
    pub owner_lxr_token: Box<InterfaceAccount<'info, TokenAccount>>,

    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,

    /// LXR–SOL pool: its vault balances price the minimum contribution.
    /// CHECK: address pinned; deserialized and checked against the vaults below.
    #[account(address = crate::luxor_pool_state::id())]
    pub pool_state: UncheckedAccount<'info>,
    pub token_0_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_1_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

/// SOL value of `lxr` at the pool price (vault balances), rounded down.
pub fn sol_value_of_lxr(lxr: u64, pool_sol: u64, pool_lxr: u64) -> u64 {
    if pool_lxr == 0 {
        return 0;
    }
    (lxr as u128 * pool_sol as u128 / pool_lxr as u128).min(u64::MAX as u128) as u64
}

/// Pure eligibility rule shared by the tests: swapped SOL that is still staked.
pub fn is_active_swapper(total_staked_sol: u64, base_lxr_holdings: u64, effective_shares: u64, threshold: u64) -> bool {
    total_staked_sol >= threshold && base_lxr_holdings > 0 && effective_shares > 0
}

pub fn contribute_treasury(ctx: Context<ContributeTreasury>, amount: u64) -> Result<()> {
    {
        let pool = PoolState::try_deserialize(&mut &ctx.accounts.pool_state.data.borrow()[..])?;
        require_keys_eq!(pool.token_0_mint, native_mint::ID, ErrorCode::InvalidPoolAccount);
        require_keys_eq!(pool.token_1_mint, crate::luxor_mint::id(), ErrorCode::InvalidPoolAccount);
        require_keys_eq!(pool.token_0_vault, ctx.accounts.token_0_vault.key(), ErrorCode::InvalidPoolAccount);
        require_keys_eq!(pool.token_1_vault, ctx.accounts.token_1_vault.key(), ErrorCode::InvalidPoolAccount);
        let value = sol_value_of_lxr(amount, ctx.accounts.token_0_vault.amount, ctx.accounts.token_1_vault.amount);
        require!(amount > 0 && value >= MIN_CONTRIBUTION_SOL, ErrorCode::ContributionTooSmall);
    }
    let user = &ctx.accounts.user_stake_info;
    let shares = ctx.accounts.share_adjust.effective_shares(user.total_staked_sol);
    require!(
        is_active_swapper(user.total_staked_sol, user.base_lxr_holdings, shares, MIN_SWAPPED_TO_CONTRIBUTE),
        ErrorCode::NotEligible
    );
    require!(user.blacklisted_sol == 0, ErrorCode::UserBlacklisted);
    let pool = &mut ctx.accounts.treasury_pool;
    pool.ensure_init(ctx.bumps.treasury_pool);
    require!(!pool.cycle_active, ErrorCode::CycleActive);
    let q = &mut ctx.accounts.contribution_queue;
    q.bump = ctx.bumps.contribution_queue;
    let e = &mut ctx.accounts.queued_contribution;
    if e.owner == Pubkey::default() {
        e.owner = ctx.accounts.owner.key();
        e.bump = ctx.bumps.queued_contribution;
    }
    let c = &mut ctx.accounts.contribution;
    if c.owner == Pubkey::default() {
        c.owner = ctx.accounts.owner.key();
        c.bump = ctx.bumps.contribution;
        c.nominal = 0;
        c.index_checkpoint = pool.provider_reward_index;
    }
    // an earlier queued contribution that has arrived is booked first
    activate_queued(c, e, q, pool)?;

    // the exit waiting line goes first, then queued contributions; a new one only gets the room after them
    let exit_queued = crate::instructions::exit_to_treasury::queued_lxr(&ctx.accounts.treasury_queue_vault.to_account_info());
    let contrib_queued = ctx.accounts.contribution_queue_vault.amount;
    let room = crate::instructions::exit_to_treasury::room_after_queue(ctx.accounts.luxor_vault.amount, exit_queued.saturating_add(contrib_queued));
    pool.total_contributed_ever = pool.total_contributed_ever.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;

    if contrib_queued == 0 && amount <= room {
        // fits: straight into the treasury, earning from now
        settle(c, pool)?;
        let eff_now = c.effective(pool.decay_factor, pool.epoch);
        c.nominal = eff_now.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
        c.entry_factor = pool.decay_factor;
        c.entry_epoch = pool.epoch;
        pool.contributed_total = pool.contributed_total.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
        crate::utils::transfer_from_user_to_pool_vault(
            ctx.accounts.owner.to_account_info(),
            ctx.accounts.owner_lxr_token.to_account_info(),
            ctx.accounts.luxor_vault.to_account_info(),
            ctx.accounts.luxor_mint.to_account_info(),
            ctx.accounts.token_program.to_account_info(),
            amount,
            ctx.accounts.luxor_mint.decimals,
        )?;
    } else {
        // does not fit (or others wait already): into the contribution queue, end of the line.
        // One waiting contribution per wallet, so its place in the line stays one piece.
        require!(e.amount == 0, ErrorCode::QueuedContributionPending);
        crate::utils::transfer_from_user_to_pool_vault(
            ctx.accounts.owner.to_account_info(),
            ctx.accounts.owner_lxr_token.to_account_info(),
            ctx.accounts.contribution_queue_vault.to_account_info(),
            ctx.accounts.luxor_mint.to_account_info(),
            ctx.accounts.token_program.to_account_info(),
            amount,
            ctx.accounts.luxor_mint.decimals,
        )?;
        q.in_total = q.in_total.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
        e.amount = e.amount.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
        e.end = q.in_total;
        // move what fits right away, then book this contribution if it is already in
        let moved = drain_contributions(
            &ctx.accounts.authority.to_account_info(),
            ctx.bumps.authority,
            &mut ctx.accounts.contribution_queue_vault,
            &mut ctx.accounts.luxor_vault,
            &ctx.accounts.luxor_mint,
            &ctx.accounts.token_program.to_account_info(),
            exit_queued,
            q,
            pool,
        )?;
        let booked = activate_queued(c, e, q, pool)?;
        emit!(ContributionQueued { owner: ctx.accounts.owner.key(), amount, position: e.end, moved, booked });
    }

    emit!(TreasuryContributed {
        owner: ctx.accounts.owner.key(),
        amount,
        claim_effective: c.effective(pool.decay_factor, pool.epoch),
        contributed_total: pool.contributed_total,
    });
    crate::utils::charge_service_fee(
        &ctx.accounts.owner.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        0,
    )?;
    Ok(())
}

/// Settles what a claim earned so far into `pending_sol`.
fn settle(c: &mut Contribution, pool: &TreasuryPool) -> Result<()> {
    let eff = c.effective(pool.decay_factor, pool.epoch);
    let earned = (eff as u128)
        .checked_mul(pool.provider_reward_index.checked_sub(c.index_checkpoint).ok_or(ErrorCode::MathOverflow)?)
        .ok_or(ErrorCode::MathOverflow)?
        / POOL_SCALE;
    c.pending_sol = c.pending_sol.checked_add(u64::try_from(earned).map_err(|_| error!(ErrorCode::MathOverflow))?).ok_or(ErrorCode::MathOverflow)?;
    c.index_checkpoint = pool.provider_reward_index;
    Ok(())
}

/// Value of a queued contribution that occupies the queue positions (`start`, `end`]: what is still unsold
/// of it now and the SOL it earned, each piece counted from the move that brought it into the treasury.
/// `None` while it has not fully arrived.
pub fn arrived_claim(q: &ContributionQueue, start: u64, end: u64, pool: &TreasuryPool) -> Result<Option<(u64, u64)>> {
    if end == 0 || q.out_total < end || q.count == 0 {
        return Ok(None);
    }
    let n = q.count as usize;
    let first = (q.head as usize + ARRIVAL_SLOTS - n) % ARRIVAL_SLOTS;
    let (mut eff, mut earned, mut prev) = (0u128, 0u128, 0u64); // the oldest remembered move also stands for older ones
    for i in 0..n {
        let a = q.arrivals[(first + i) % ARRIVAL_SLOTS];
        let (lo, hi) = (start.max(prev), end.min(a.out_after));
        if hi > lo && a.pool_epoch == pool.epoch && a.decay_factor > 0 {
            let part = (hi - lo) as u128 * pool.decay_factor / a.decay_factor;
            eff += part;
            earned += part
                .checked_mul(pool.provider_reward_index.checked_sub(a.reward_index).ok_or(ErrorCode::MathOverflow)?)
                .ok_or(ErrorCode::MathOverflow)?
                / POOL_SCALE;
        }
        prev = a.out_after;
        if a.out_after >= end {
            break;
        }
    }
    Ok(Some((
        u64::try_from(eff).map_err(|_| error!(ErrorCode::MathOverflow))?,
        u64::try_from(earned).map_err(|_| error!(ErrorCode::MathOverflow))?,
    )))
}

/// Books a queued contribution that has entered the treasury into the contributor's claim.
/// Returns the LXR booked (0 if nothing is queued or it has not fully arrived yet).
pub fn activate_queued(c: &mut Contribution, e: &mut QueuedContribution, q: &ContributionQueue, pool: &TreasuryPool) -> Result<u64> {
    if e.amount == 0 {
        return Ok(0);
    }
    let Some((eff, earned)) = arrived_claim(q, e.end - e.amount, e.end, pool)? else { return Ok(0) };
    settle(c, pool)?;
    c.pending_sol = c.pending_sol.checked_add(earned).ok_or(ErrorCode::MathOverflow)?;
    let eff_now = c.effective(pool.decay_factor, pool.epoch);
    c.nominal = eff_now.checked_add(eff).ok_or(ErrorCode::MathOverflow)?;
    c.entry_factor = pool.decay_factor;
    c.entry_epoch = pool.epoch;
    let booked = e.amount;
    e.amount = 0;
    Ok(booked)
}

/// Moves queued contributions into the treasury as far as the room after the exit waiting line allows,
/// books them into the pool (they share in contributor income from now on) and remembers the moment.
#[allow(clippy::too_many_arguments)]
pub fn drain_contributions<'a>(
    authority: &AccountInfo<'a>,
    auth_bump: u8,
    queue_vault: &mut Box<InterfaceAccount<'a, TokenAccount>>,
    treasury: &mut Box<InterfaceAccount<'a, TokenAccount>>,
    mint: &Box<InterfaceAccount<'a, Mint>>,
    token_program: &AccountInfo<'a>,
    exit_queued: u64,
    q: &mut ContributionQueue,
    pool: &mut TreasuryPool,
) -> Result<u64> {
    queue_vault.reload()?;
    treasury.reload()?;
    let amount = queue_vault.amount.min(crate::instructions::exit_to_treasury::room_after_queue(treasury.amount, exit_queued));
    if amount == 0 || pool.cycle_active {
        return Ok(0); // during a buyback cycle the contributors' share is fixed: wait until it is over
    }
    transfer_from_pool_vault_to_user(
        authority.clone(),
        queue_vault.to_account_info(),
        treasury.to_account_info(),
        mint.to_account_info(),
        token_program.clone(),
        amount,
        mint.decimals,
        &[&[AUTH_SEED.as_bytes(), &[auth_bump]]],
    )?;
    queue_vault.reload()?;
    treasury.reload()?;
    pool.contributed_total = pool.contributed_total.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    q.record(amount, pool.decay_factor, pool.provider_reward_index, pool.epoch);
    Ok(amount)
}

// ---------------------------------------------------------------------------
// drain_contribution_queue / activate_contribution (anyone)
// ---------------------------------------------------------------------------

#[derive(Accounts)]
pub struct DrainContributionQueue<'info> {
    pub caller: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(mut, seeds = [TREASURY_POOL_SEED.as_bytes()], bump = treasury_pool.bump)]
    pub treasury_pool: Box<Account<'info, TreasuryPool>>,
    #[account(mut, seeds = [CONTRIBUTION_QUEUE_SEED.as_bytes()], bump = contribution_queue.bump)]
    pub contribution_queue: Box<Account<'info, ContributionQueue>>,
    #[account(mut, seeds = [CONTRIBUTION_QUEUE_VAULT_SEED.as_bytes()], bump)]
    pub contribution_queue_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: LXR waiting line of sellers (may not exist yet); it goes first.
    #[account(seeds = [TREASURY_QUEUE_VAULT_SEED.as_bytes()], bump)]
    pub treasury_queue_vault: UncheckedAccount<'info>,
    #[account(mut, address = global_config.lxr_treasury_vault)]
    pub luxor_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: program authority PDA.
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,
    #[account(address = crate::luxor_mint::id() @ ErrorCode::InvalidLuxorMint)]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Program<'info, Token>,
}

pub fn drain_contribution_queue(ctx: Context<DrainContributionQueue>) -> Result<()> {
    let exit_queued = crate::instructions::exit_to_treasury::queued_lxr(&ctx.accounts.treasury_queue_vault.to_account_info());
    let a = &mut *ctx.accounts;
    require!(!a.treasury_pool.cycle_active, ErrorCode::CycleActive);
    let moved = drain_contributions(
        &a.authority.to_account_info(),
        ctx.bumps.authority,
        &mut a.contribution_queue_vault,
        &mut a.luxor_vault,
        &a.luxor_mint,
        &a.token_program.to_account_info(),
        exit_queued,
        &mut a.contribution_queue,
        &mut a.treasury_pool,
    )?;
    require_gt!(moved, 0, ErrorCode::TreasuryQueueNothingToMove);
    emit!(ContributionQueueDrained { lxr_moved: moved, lxr_waiting: a.contribution_queue_vault.amount });
    Ok(())
}

#[derive(Accounts)]
pub struct ActivateContribution<'info> {
    pub caller: Signer<'info>,
    #[account(seeds = [TREASURY_POOL_SEED.as_bytes()], bump = treasury_pool.bump)]
    pub treasury_pool: Box<Account<'info, TreasuryPool>>,
    #[account(seeds = [CONTRIBUTION_QUEUE_SEED.as_bytes()], bump = contribution_queue.bump)]
    pub contribution_queue: Box<Account<'info, ContributionQueue>>,
    #[account(
        mut,
        seeds = [QUEUED_CONTRIBUTION_SEED.as_bytes(), queued_contribution.owner.as_ref()],
        bump = queued_contribution.bump,
    )]
    pub queued_contribution: Box<Account<'info, QueuedContribution>>,
    #[account(
        mut,
        seeds = [CONTRIBUTION_SEED.as_bytes(), queued_contribution.owner.as_ref()],
        bump = contribution.bump,
        constraint = contribution.owner == queued_contribution.owner @ ErrorCode::InvalidOwner,
    )]
    pub contribution: Box<Account<'info, Contribution>>,
}

/// Books an arrived queued contribution into its owner's claim (anyone may call; it only helps the owner).
pub fn activate_contribution(ctx: Context<ActivateContribution>) -> Result<()> {
    let a = &mut *ctx.accounts;
    let booked = activate_queued(&mut a.contribution, &mut a.queued_contribution, &a.contribution_queue, &a.treasury_pool)?;
    require_gt!(booked, 0, ErrorCode::ContributionNotArrived);
    emit!(ContributionActivated { owner: a.queued_contribution.owner, amount: booked, claim_effective: a.contribution.effective(a.treasury_pool.decay_factor, a.treasury_pool.epoch) });
    Ok(())
}

/// Pays the contributor's earned SOL (WSOL) from the provider vault.
#[derive(Accounts)]
pub struct ClaimProviderRewards<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(mut, seeds = [TREASURY_POOL_SEED.as_bytes()], bump = treasury_pool.bump)]
    pub treasury_pool: Box<Account<'info, TreasuryPool>>,

    #[account(
        mut,
        seeds = [CONTRIBUTION_SEED.as_bytes(), owner.key().as_ref()],
        bump = contribution.bump,
        constraint = contribution.owner == owner.key() @ ErrorCode::InvalidOwner,
    )]
    pub contribution: Box<Account<'info, Contribution>>,

    /// CHECK: program authority PDA (signs the payout).
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,

    #[account(mut, seeds = [PROVIDER_VAULT_SEED.as_bytes()], bump)]
    pub provider_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    #[account(address = native_mint::ID @ ErrorCode::InvalidPoolAccount)]
    pub wsol_mint: Box<InterfaceAccount<'info, Mint>>,

    #[account(
        init_if_needed,
        payer = owner,
        associated_token::mint = wsol_mint,
        associated_token::authority = owner,
        associated_token::token_program = token_program,
    )]
    pub owner_wsol_token: Box<InterfaceAccount<'info, TokenAccount>>,

    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

pub fn claim_provider_rewards(ctx: Context<ClaimProviderRewards>) -> Result<()> {
    let pool = &mut ctx.accounts.treasury_pool;
    let c = &mut ctx.accounts.contribution;
    let eff = c.effective(pool.decay_factor, pool.epoch);
    let earned = (eff as u128)
        .checked_mul(pool.provider_reward_index.checked_sub(c.index_checkpoint).ok_or(ErrorCode::MathOverflow)?)
        .ok_or(ErrorCode::MathOverflow)?
        / POOL_SCALE;
    let total = c.pending_sol.checked_add(u64::try_from(earned).map_err(|_| error!(ErrorCode::MathOverflow))?).ok_or(ErrorCode::MathOverflow)?;
    c.index_checkpoint = pool.provider_reward_index;
    // rounding dust can never make the vault pay more than it holds
    let pay = total.min(ctx.accounts.provider_vault.amount);
    require_gt!(pay, 0, ErrorCode::NothingToClaim);
    c.pending_sol = total - pay;

    transfer_from_pool_vault_to_user(
        ctx.accounts.authority.to_account_info(),
        ctx.accounts.provider_vault.to_account_info(),
        ctx.accounts.owner_wsol_token.to_account_info(),
        ctx.accounts.wsol_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        pay,
        ctx.accounts.wsol_mint.decimals,
        &[&[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
    )?;
    emit!(ProviderRewardsClaimed { owner: ctx.accounts.owner.key(), amount: pay });
    crate::utils::charge_service_fee(
        &ctx.accounts.owner.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        pay,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOL: u64 = 1_000_000_000;

    #[test]
    fn eligibility_needs_swapped_sol_that_is_still_staked() {
        assert!(is_active_swapper(3 * SOL, 1, 3 * SOL, 3 * SOL));
        assert!(!is_active_swapper(3 * SOL - 1, 1, 3 * SOL, 3 * SOL)); // swapped too little
        assert!(!is_active_swapper(5 * SOL, 0, 5 * SOL, 3 * SOL)); // no LXR basis left (sold everything)
        assert!(!is_active_swapper(5 * SOL, 1, 0, 3 * SOL)); // all shares handed away (blacklisted)
        assert!(!is_active_swapper(0, 0, 0, 3 * SOL)); // exited
    }

    #[test]
    fn minimum_contribution_is_a_sol_value_at_the_pool_price() {
        // pool 30 SOL / 1,000,000 LXR: 0.01 SOL buys about 333.3 LXR
        let (s, l) = (30 * SOL, 1_000_000 * SOL);
        assert!(sol_value_of_lxr(334 * SOL, s, l) >= MIN_CONTRIBUTION_SOL);
        assert!(sol_value_of_lxr(333 * SOL, s, l) < MIN_CONTRIBUTION_SOL);
        // price ten times higher: ten times fewer LXR suffice
        assert!(sol_value_of_lxr(34 * SOL, 10 * s, l) >= MIN_CONTRIBUTION_SOL);
        assert_eq!(sol_value_of_lxr(1, s, 0), 0); // empty pool: nothing qualifies
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    fn queue() -> ContributionQueue {
        ContributionQueue { bump: 0, in_total: 0, out_total: 0, head: 0, count: 0, arrivals: [Arrival::default(); ARRIVAL_SLOTS] }
    }

    #[test]
    fn queued_contribution_is_not_hit_by_sales_or_income_before_it_arrives() {
        let mut pool = TreasuryPool::default();
        pool.contributed_total = 100; // an earlier contributor, treasury holds 1000
        // income and sales before the queued contribution arrives
        pool.provider_reward_index = 5 * POOL_SCALE;
        pool.on_lxr_sold(100, 1000); // 10 % sold: factor 0.9
        let mut q = queue();
        q.in_total = 50;
        let mut e = QueuedContribution { owner: Pubkey::new_unique(), bump: 0, amount: 50, end: 50 };
        let mut c = Contribution { owner: e.owner, nominal: 0, ..Default::default() };
        assert_eq!(activate_queued(&mut c, &mut e, &q, &pool).unwrap(), 0); // not arrived
        // room frees up: it arrives
        pool.contributed_total += 50;
        q.record(50, pool.decay_factor, pool.provider_reward_index, pool.epoch);
        // more income and a sale after the arrival
        pool.provider_reward_index += 2 * POOL_SCALE;
        pool.on_lxr_sold(95, 950); // another 10 %
        assert_eq!(activate_queued(&mut c, &mut e, &q, &pool).unwrap(), 50);
        assert_eq!(e.amount, 0);
        assert_eq!(c.effective(pool.decay_factor, pool.epoch), 45); // only the sale after arrival counts
        assert_eq!(c.pending_sol, 45 * 2); // only the income after arrival (at today's size)
        assert_eq!(activate_queued(&mut c, &mut e, &q, &pool).unwrap(), 0); // once
    }

    #[test]
    fn a_contribution_arriving_in_pieces_counts_each_piece_from_its_own_arrival() {
        let mut pool = TreasuryPool::default();
        let mut q = queue();
        q.in_total = 100;
        let mut e = QueuedContribution { owner: Pubkey::new_unique(), bump: 0, amount: 100, end: 100 };
        let mut c = Contribution { owner: e.owner, ..Default::default() };
        pool.contributed_total = 40;
        q.record(40, pool.decay_factor, pool.provider_reward_index, pool.epoch); // first 40 in
        pool.provider_reward_index += POOL_SCALE; // income 1 per LXR
        pool.on_lxr_sold(100, 1000); // 10 % sold: the 40 become 36
        pool.contributed_total += 60;
        q.record(60, pool.decay_factor, pool.provider_reward_index, pool.epoch); // the other 60 in
        assert_eq!(activate_queued(&mut c, &mut e, &q, &pool).unwrap(), 100);
        assert_eq!(c.effective(pool.decay_factor, pool.epoch), 36 + 60);
        assert_eq!(c.pending_sol, 36); // only the first piece earned the income (at today's size)
        assert_eq!(pool.contributed_total, 36 + 60);
    }

    #[test]
    fn arrival_in_an_older_pool_epoch_is_void() {
        let mut pool = TreasuryPool::default();
        let mut q = queue();
        q.in_total = 10;
        q.record(10, POOL_SCALE, 0, 0);
        pool.epoch = 1;
        assert_eq!(arrived_claim(&q, 0, 10, &pool).unwrap(), Some((0, 0)));
    }
}
