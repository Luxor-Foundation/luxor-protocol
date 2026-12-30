//! Partner docking module ("Andockmodul"), see `states/partner.rs` for the rules.
//!
//! Life of a partner:
//! 1. `partner_register` (the project, bond) → the stakers vote (`partner_vote`) → `partner_finalize`.
//! 2. The project sends its fees to the inbox address (a plain SOL transfer, from any wallet or program).
//! 3. Anyone sweeps the inbox with `partner_deposit` (a bot, the project, or any user): SOL → stake,
//!    LXR at the pool price → partner LXR vault.
//! 4. Anyone moves the position's LXR rewards to the treasury with `partner_route_rewards`; the
//!    beneficiary collects the SOL they earn with `partner_claim_sol`.
//! 5. The beneficiary leaves with `partner_set_paused(true)` and, after the quiet period, `partner_exit`.
use crate::constants::*;
use crate::error::ErrorCode;
use crate::curve::CurveCalculator;
use crate::instructions::contribute_treasury::is_active_swapper;
use crate::instructions::sell_with_refund::LOCK_SECS;
use crate::states::*;
use crate::utils::transfer_from_pool_vault_to_user;
use crate::AUTH_SEED;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::program::invoke_signed;
use anchor_lang::solana_program::system_instruction;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::spl_token::native_mint;
use anchor_spl::token::Token;
use anchor_spl::token_interface::{Mint, TokenAccount};

fn move_lamports(from: &AccountInfo, to: &AccountInfo, amount: u64) -> Result<()> {
    **from.try_borrow_mut_lamports()? = from.lamports().checked_sub(amount).ok_or(ErrorCode::MathOverflow)?;
    **to.try_borrow_mut_lamports()? = to.lamports().checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    Ok(())
}

/// A `ShareAdjust` that may not exist yet counts as all zero.
fn read_adjust(ai: &AccountInfo) -> ShareAdjust {
    if *ai.owner != crate::ID {
        return ShareAdjust::default();
    }
    let Ok(d) = ai.try_borrow_data() else { return ShareAdjust::default() };
    ShareAdjust::try_deserialize(&mut &d[..]).unwrap_or_default()
}

/// Settles a contribution claim up to the current index and returns what it has earned in total.
fn settle_contribution(c: &mut Contribution, pool: &TreasuryPool) -> Result<u64> {
    let eff = c.effective(pool.decay_factor, pool.epoch);
    let earned = (eff as u128)
        .checked_mul(pool.provider_reward_index.checked_sub(c.index_checkpoint).ok_or(ErrorCode::MathOverflow)?)
        .ok_or(ErrorCode::MathOverflow)?
        / POOL_SCALE;
    c.pending_sol = c.pending_sol.checked_add(u64::try_from(earned).map_err(|_| error!(ErrorCode::MathOverflow))?).ok_or(ErrorCode::MathOverflow)?;
    c.index_checkpoint = pool.provider_reward_index;
    Ok(c.pending_sol)
}

// ---- register --------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct PartnerRegister<'info> {
    /// The project wallet. Pays the bond and the rent; has no rights over the position afterwards.
    #[account(mut)]
    pub partner: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,
    #[account(
        init,
        payer = partner,
        seeds = [PARTNER_SEED.as_bytes(), partner.key().as_ref()],
        bump,
        space = PartnerPosition::LEN,
    )]
    pub position: Box<Account<'info, PartnerPosition>>,
    /// CHECK: system account at the inbox PDA; only its bump is recorded here.
    #[account(seeds = [PARTNER_INBOX_SEED.as_bytes(), position.key().as_ref()], bump)]
    pub inbox: UncheckedAccount<'info>,
    #[account(
        init,
        payer = partner,
        seeds = [PARTNER_LXR_VAULT_SEED.as_bytes(), position.key().as_ref()],
        bump,
        token::mint = luxor_mint,
        token::authority = authority,
        token::token_program = token_program,
    )]
    pub partner_lxr_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: program authority PDA (owner of the partner LXR vault).
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,
    #[account(address = crate::luxor_mint::id() @ ErrorCode::InvalidLuxorMint)]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

pub fn partner_register(ctx: Context<PartnerRegister>, name: String, beneficiary: Pubkey) -> Result<()> {
    let name = name_bytes(&name).ok_or(ErrorCode::InvalidPartnerName)?;
    require_keys_neq!(beneficiary, Pubkey::default(), ErrorCode::InvalidOwner);
    let now = Clock::get()?.unix_timestamp;

    invoke_signed(
        &system_instruction::transfer(&ctx.accounts.partner.key(), &ctx.accounts.position.key(), PARTNER_BOND),
        &[ctx.accounts.partner.to_account_info(), ctx.accounts.position.to_account_info(), ctx.accounts.system_program.to_account_info()],
        &[],
    )?;

    let p = &mut ctx.accounts.position;
    p.bump = ctx.bumps.position;
    p.inbox_bump = ctx.bumps.inbox;
    p.vault_bump = ctx.bumps.partner_lxr_vault;
    p.partner = ctx.accounts.partner.key();
    p.name = name;
    p.status = PARTNER_STATUS_VOTING;
    p.beneficiary = beneficiary;
    p.vote_start = now;
    p.vote_end = now.checked_add(VOTE_PERIOD_SECS).ok_or(ErrorCode::MathOverflow)?;
    p.snapshot_total = ctx.accounts.stake_info.total_staked_sol;
    p.bond = PARTNER_BOND;
    p.reward_checkpoint = ctx.accounts.stake_info.reward_per_token_lxr_stored;
    emit!(PartnerRegistered { partner: p.partner, beneficiary, inbox: ctx.accounts.inbox.key(), vote_end: p.vote_end });
    Ok(())
}

// ---- vote ------------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct PartnerVoteCast<'info> {
    #[account(mut)]
    pub voter: Signer<'info>,
    #[account(
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), voter.key().as_ref()],
        bump = voter_user.bump,
        constraint = voter_user.owner == voter.key() @ ErrorCode::InvalidOwner,
    )]
    pub voter_user: Box<Account<'info, UserStakeInfo>>,
    /// CHECK: read as a ShareAdjust if it exists (seeds pinned).
    #[account(seeds = [SHARE_ADJUST_SEED.as_bytes(), voter.key().as_ref()], bump)]
    pub voter_adjust: UncheckedAccount<'info>,
    /// Refund snapshot. A position from before the upgrade has none yet: it is created here
    /// (`PositionLock::ensure_legacy`), so no separate registration is needed.
    #[account(
        init_if_needed,
        payer = voter,
        seeds = [POSITION_LOCK_SEED.as_bytes(), voter.key().as_ref()],
        bump,
        space = PositionLock::LEN,
    )]
    pub position_lock: Box<Account<'info, PositionLock>>,
    #[account(mut, seeds = [PARTNER_SEED.as_bytes(), position.partner.as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, PartnerPosition>>,
    #[account(
        init,
        payer = voter,
        seeds = [PARTNER_VOTE_SEED.as_bytes(), position.key().as_ref(), voter.key().as_ref()],
        bump,
        space = PartnerVote::LEN,
    )]
    pub vote_record: Box<Account<'info, PartnerVote>>,
    pub system_program: Program<'info, System>,
}

pub fn partner_vote(ctx: Context<PartnerVoteCast>, support: bool) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let p = &mut ctx.accounts.position;
    require!(p.status == PARTNER_STATUS_VOTING && now < p.vote_end, ErrorCode::VotingClosed);
    let voter = ctx.accounts.voter.key();
    require!(voter != p.partner && voter != p.beneficiary, ErrorCode::SelfTarget);

    let vu = &ctx.accounts.voter_user;
    let shares = read_adjust(&ctx.accounts.voter_adjust).effective_shares(vu.total_staked_sol);
    require!(
        is_active_swapper(vu.total_staked_sol, vu.base_lxr_holdings, shares, MIN_SWAPPED_TO_PROPOSE_BLACKLIST),
        ErrorCode::NotEligible
    );
    ctx.accounts.position_lock.ensure_legacy(ctx.accounts.voter.key(), ctx.bumps.position_lock, vu.base_lxr_holdings, vu.total_staked_sol)?;
    // only stake that existed before the request counts (no buying in to swing the vote)
    let lock = &mut ctx.accounts.position_lock;
    require!(lock.registered_at > 0 && lock.registered_at < p.vote_start, ErrorCode::NotEligible);
    // the same SOL cannot vote, leave with a refund and vote again from another wallet
    lock.vote_lock_until = lock.vote_lock_until.max(p.vote_end);

    let weight = capped_weight(vu.total_staked_sol, p.snapshot_total);
    if support {
        p.yes_weight += weight as u128;
        p.yes_count += 1;
    } else {
        p.no_weight += weight as u128;
        p.no_count += 1;
    }
    let v = &mut ctx.accounts.vote_record;
    v.bump = ctx.bumps.vote_record;
    v.voter = voter;
    v.partner = p.partner;
    v.weight = weight;
    v.support = support;
    emit!(PartnerVoted { partner: p.partner, voter, support, weight });
    Ok(())
}

// ---- finalize --------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct PartnerFinalize<'info> {
    #[account(mut)]
    pub caller: Signer<'info>,
    #[account(mut, seeds = [PARTNER_SEED.as_bytes(), position.partner.as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, PartnerPosition>>,
    /// CHECK: receives the bond back; pinned to the registering wallet.
    #[account(mut, address = position.partner)]
    pub partner: UncheckedAccount<'info>,
}

pub fn partner_finalize(ctx: Context<PartnerFinalize>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let p = &mut ctx.accounts.position;
    require!(p.status == PARTNER_STATUS_VOTING && now >= p.vote_end, ErrorCode::VotingOpen);
    let (passes, backed) = partner_vote_passes(p.yes_weight, p.no_weight, p.yes_count, p.no_count, p.snapshot_total);
    let bond = p.bond;
    p.bond = 0;
    p.status = if passes { PARTNER_STATUS_APPROVED } else { PARTNER_STATUS_REJECTED };
    let pa = p.to_account_info();
    // the bond comes back when enough wallets backed the request (even if it was objected to); otherwise it goes
    // to whoever settles it (no spam for free), unless that is the partner itself (then it stays in the account)
    if passes || backed {
        move_lamports(&pa, &ctx.accounts.partner.to_account_info(), bond)?;
    } else if ctx.accounts.caller.key() != ctx.accounts.partner.key() {
        move_lamports(&pa, &ctx.accounts.caller.to_account_info(), bond)?;
    }
    emit!(PartnerFinalized { partner: ctx.accounts.partner.key(), approved: passes, supported: backed });
    Ok(())
}

// ---- deposit (sweep the inbox) ---------------------------------------------------------------

#[derive(Accounts)]
pub struct PartnerDeposit<'info> {
    /// Anyone (a bot, the project, a user). Pays only the transaction fee and, once, the treasury pool rent.
    #[account(mut)]
    pub cranker: Signer<'info>,
    #[account(
        seeds = [GLOBAL_CONFIG_SEED.as_bytes()],
        bump,
        constraint = global_config.purchase_enabled @ ErrorCode::PurchaseDisabled,
    )]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(mut, seeds = [PARTNER_SEED.as_bytes(), position.partner.as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, PartnerPosition>>,
    #[account(mut, seeds = [PARTNER_INBOX_SEED.as_bytes(), position.key().as_ref()], bump = position.inbox_bump)]
    pub inbox: SystemAccount<'info>,
    #[account(mut, seeds = [PARTNER_LXR_VAULT_SEED.as_bytes(), position.key().as_ref()], bump = position.vault_bump)]
    pub partner_lxr_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = global_config.lxr_treasury_vault)]
    pub luxor_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(
        init_if_needed,
        payer = cranker,
        seeds = [TREASURY_POOL_SEED.as_bytes()],
        bump,
        space = TreasuryPool::LEN,
    )]
    pub treasury_pool: Box<Account<'info, TreasuryPool>>,
    #[account(mut, address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,
    /// CHECK: the main stake account (address from the config); receives the SOL.
    #[account(mut, address = global_config.stake_account)]
    pub stake_pda: UncheckedAccount<'info>,
    /// CHECK: program authority PDA (signs the LXR transfer).
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,
    /// CHECK: pinned Raydium pool; read for the price.
    #[account(address = crate::luxor_pool_state::id())]
    pub pool_state: UncheckedAccount<'info>,
    pub token_0_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_1_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = crate::luxor_mint::id() @ ErrorCode::InvalidLuxorMint)]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
    /// CHECK: Raydium observation of the LXR pool (key checked against the pool state): TWAP price floor.
    #[account(owner = crate::raydium_cpmm::id() @ ErrorCode::InvalidPoolAccount)]
    pub observation_state: UncheckedAccount<'info>,
}

pub fn partner_deposit(ctx: Context<PartnerDeposit>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    {
        let p = &ctx.accounts.position;
        require!(p.status == PARTNER_STATUS_APPROVED, ErrorCode::PartnerNotApproved);
        require!(!p.paused, ErrorCode::PartnerPaused);
    }
    let rent_min = Rent::get()?.minimum_balance(0);
    let amount = sweepable(ctx.accounts.inbox.lamports(), rent_min).ok_or(ErrorCode::PartnerNothingToSweep)?;

    // --- LXR at the pure pool price (pool fees included, no protocol premium, no bonus) ---
    let pool = PoolState::try_deserialize(&mut &ctx.accounts.pool_state.data.borrow()[..])?;
    require_keys_eq!(pool.token_0_vault, ctx.accounts.token_0_vault.key(), ErrorCode::InvalidPoolAccount);
    require_keys_eq!(pool.token_1_vault, ctx.accounts.token_1_vault.key(), ErrorCode::InvalidPoolAccount);
    let SwapParams { total_input_token_amount, total_output_token_amount, is_creator_fee_on_input, .. } = pool.get_swap_params(
        ctx.accounts.token_0_vault.key(),
        ctx.accounts.token_1_vault.key(),
        ctx.accounts.token_0_vault.amount,
        ctx.accounts.token_1_vault.amount,
    )?;
    // same oracle floor as a purchase: a pool pushed down in this transaction does not make the LXR cheaper
    require_keys_eq!(pool.observation_key, ctx.accounts.observation_state.key(), ErrorCode::InvalidPoolAccount);
    let twap = crate::instructions::sell_with_refund::twap_token1_price_x32(
        &ctx.accounts.observation_state.data.borrow(),
        &ctx.accounts.pool_state.key(),
        crate::instructions::purchase::PURCHASE_TWAP_WINDOW_SECS,
    )
    .ok()
    .map(|(p, _)| p);
    let (total_input_token_amount, total_output_token_amount) =
        crate::instructions::purchase::guarded_reserves(total_input_token_amount, total_output_token_amount, twap)?;
    let lxr_out = CurveCalculator::swap_base_input(
        u128::from(amount),
        u128::from(total_input_token_amount),
        u128::from(total_output_token_amount),
        2500,
        pool.adjust_creator_fee_rate(500),
        120000,
        40000,
        is_creator_fee_on_input,
    )
    .and_then(|r| u64::try_from(r.output_amount).ok())
    .ok_or(ErrorCode::ZeroTradingTokens)?;
    require_gt!(lxr_out, 0, ErrorCode::ZeroTradingTokens);
    require_gte!(ctx.accounts.luxor_vault.amount, lxr_out, ErrorCode::InsufficientLxr);

    // --- rewards earned so far belong to the old deposit ---
    let stake_info = &mut ctx.accounts.stake_info;
    ctx.accounts.position.accrue(stake_info.reward_per_token_lxr_stored)?;

    // --- realize staking rewards that arrived since the last update (same as `purchase`) ---
    let stake_lamports = ctx.accounts.stake_pda.lamports();
    if stake_lamports > stake_info.last_tracked_sol_balance {
        let gained = stake_lamports - stake_info.last_tracked_sol_balance;
        stake_info.total_sol_rewards_accrued = stake_info.total_sol_rewards_accrued.checked_add(gained).ok_or(ErrorCode::MathOverflow)?;
        stake_info.last_tracked_sol_balance = stake_lamports;
    }

    // --- SOL: inbox → main stake account (staked by the next `stake_deposits` / purchase) ---
    let position_key = ctx.accounts.position.key();
    let inbox_seeds: &[&[u8]] = &[PARTNER_INBOX_SEED.as_bytes(), position_key.as_ref(), &[ctx.accounts.position.inbox_bump]];
    invoke_signed(
        &system_instruction::transfer(&ctx.accounts.inbox.key(), &ctx.accounts.stake_pda.key(), amount),
        &[ctx.accounts.inbox.to_account_info(), ctx.accounts.stake_pda.to_account_info(), ctx.accounts.system_program.to_account_info()],
        &[inbox_seeds],
    )?;
    stake_info.total_staked_sol = stake_info.total_staked_sol.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    stake_info.last_tracked_sol_balance = ctx.accounts.stake_pda.lamports();
    stake_info.last_update_timestamp = now as u64;

    // --- LXR: treasury vault → partner LXR vault (contributors' claims shrink as for any sale) ---
    ctx.accounts.treasury_pool.ensure_init(ctx.bumps.treasury_pool);
    ctx.accounts.treasury_pool.on_lxr_sold(lxr_out, ctx.accounts.luxor_vault.amount);
    transfer_from_pool_vault_to_user(
        ctx.accounts.authority.to_account_info(),
        ctx.accounts.luxor_vault.to_account_info(),
        ctx.accounts.partner_lxr_vault.to_account_info(),
        ctx.accounts.luxor_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        lxr_out,
        ctx.accounts.luxor_mint.decimals,
        &[&[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
    )?;

    let p = &mut ctx.accounts.position;
    p.deposited_sol = p.deposited_sol.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    p.lxr_held = p.lxr_held.checked_add(lxr_out).ok_or(ErrorCode::MathOverflow)?;
    p.total_deposited = p.total_deposited.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    p.last_deposit_at = now;
    emit!(PartnerDeposited { partner: p.partner, sol: amount, lxr: lxr_out, deposited_total: p.deposited_sol });
    Ok(())
}

// ---- rewards → treasury ----------------------------------------------------------------------

#[derive(Accounts)]
pub struct PartnerRouteRewards<'info> {
    #[account(mut)]
    pub caller: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(mut, seeds = [PARTNER_SEED.as_bytes(), position.partner.as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, PartnerPosition>>,
    #[account(address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,
    #[account(mut, seeds = [TREASURY_POOL_SEED.as_bytes()], bump = treasury_pool.bump)]
    pub treasury_pool: Box<Account<'info, TreasuryPool>>,
    /// The position's treasury claim (owner = the position PDA, so it survives a beneficiary change).
    #[account(
        init_if_needed,
        payer = caller,
        seeds = [CONTRIBUTION_SEED.as_bytes(), position.key().as_ref()],
        bump,
        space = Contribution::LEN,
    )]
    pub contribution: Box<Account<'info, Contribution>>,
    #[account(mut, address = global_config.lxr_reward_vault)]
    pub luxor_reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = global_config.lxr_treasury_vault)]
    pub luxor_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: program authority PDA (signs the transfer).
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,
    /// CHECK: LXR waiting line in front of the treasury (may not exist yet); it goes first.
    #[account(seeds = [TREASURY_QUEUE_VAULT_SEED.as_bytes()], bump)]
    pub treasury_queue_vault: UncheckedAccount<'info>,
    /// CHECK: queued treasury contributions (may not exist yet); they go before partner rewards too.
    #[account(seeds = [CONTRIBUTION_QUEUE_VAULT_SEED.as_bytes()], bump)]
    pub contribution_queue_vault: UncheckedAccount<'info>,

    #[account(address = crate::luxor_mint::id() @ ErrorCode::InvalidLuxorMint)]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

pub fn partner_route_rewards(ctx: Context<PartnerRouteRewards>) -> Result<()> {
    let p = &mut ctx.accounts.position;
    p.accrue(ctx.accounts.stake_info.reward_per_token_lxr_stored)?;
    let pool = &mut ctx.accounts.treasury_pool;
    require!(!pool.cycle_active, ErrorCode::CycleActive);
    // as much as the treasury cap and the reward vault allow; the rest waits for the next call
    let queued = crate::instructions::exit_to_treasury::queued_lxr(&ctx.accounts.treasury_queue_vault.to_account_info())
        .saturating_add(crate::instructions::exit_to_treasury::queued_lxr(&ctx.accounts.contribution_queue_vault.to_account_info()));
    let room = crate::instructions::exit_to_treasury::room_after_queue(ctx.accounts.luxor_vault.amount, queued);
    let amount = p.lxr_rewards_pending.min(room).min(ctx.accounts.luxor_reward_vault.amount);
    require_gt!(amount, 0, ErrorCode::NoRewardsToClaim);

    let c = &mut ctx.accounts.contribution;
    if c.owner == Pubkey::default() {
        c.owner = p.key();
        c.bump = ctx.bumps.contribution;
        c.nominal = 0;
        c.index_checkpoint = pool.provider_reward_index;
    } else {
        settle_contribution(c, pool)?;
    }
    let eff_now = c.effective(pool.decay_factor, pool.epoch);
    c.nominal = eff_now.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    c.entry_factor = pool.decay_factor;
    c.entry_epoch = pool.epoch;
    pool.contributed_total = pool.contributed_total.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    pool.total_contributed_ever = pool.total_contributed_ever.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;

    p.lxr_rewards_pending -= amount;
    p.total_lxr_routed = p.total_lxr_routed.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;

    transfer_from_pool_vault_to_user(
        ctx.accounts.authority.to_account_info(),
        ctx.accounts.luxor_reward_vault.to_account_info(),
        ctx.accounts.luxor_vault.to_account_info(),
        ctx.accounts.luxor_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        amount,
        ctx.accounts.luxor_mint.decimals,
        &[&[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
    )?;
    emit!(PartnerRewardsRouted { partner: p.partner, lxr: amount, claim_effective: c.effective(pool.decay_factor, pool.epoch) });
    Ok(())
}

// ---- SOL income for the beneficiary ----------------------------------------------------------

#[derive(Accounts)]
pub struct PartnerClaimSol<'info> {
    #[account(mut, address = position.beneficiary @ ErrorCode::NotBeneficiary)]
    pub beneficiary: Signer<'info>,
    #[account(seeds = [PARTNER_SEED.as_bytes(), position.partner.as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, PartnerPosition>>,
    #[account(mut, seeds = [TREASURY_POOL_SEED.as_bytes()], bump = treasury_pool.bump)]
    pub treasury_pool: Box<Account<'info, TreasuryPool>>,
    #[account(
        mut,
        seeds = [CONTRIBUTION_SEED.as_bytes(), position.key().as_ref()],
        bump = contribution.bump,
        constraint = contribution.owner == position.key() @ ErrorCode::InvalidOwner,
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
        payer = beneficiary,
        associated_token::mint = wsol_mint,
        associated_token::authority = beneficiary,
        associated_token::token_program = token_program,
    )]
    pub beneficiary_wsol: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

pub fn partner_claim_sol(ctx: Context<PartnerClaimSol>) -> Result<()> {
    let total = settle_contribution(&mut ctx.accounts.contribution, &ctx.accounts.treasury_pool)?;
    // rounding dust can never make the vault pay more than it holds
    let pay = total.min(ctx.accounts.provider_vault.amount);
    require_gt!(pay, 0, ErrorCode::NothingToClaim);
    ctx.accounts.contribution.pending_sol = total - pay;
    transfer_from_pool_vault_to_user(
        ctx.accounts.authority.to_account_info(),
        ctx.accounts.provider_vault.to_account_info(),
        ctx.accounts.beneficiary_wsol.to_account_info(),
        ctx.accounts.wsol_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        pay,
        ctx.accounts.wsol_mint.decimals,
        &[&[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
    )?;
    emit!(PartnerSolClaimed { partner: ctx.accounts.position.partner, beneficiary: ctx.accounts.beneficiary.key(), amount: pay });
    Ok(())
}

// ---- beneficiary controls --------------------------------------------------------------------

#[derive(Accounts)]
pub struct PartnerBeneficiary<'info> {
    #[account(address = position.beneficiary @ ErrorCode::NotBeneficiary)]
    pub beneficiary: Signer<'info>,
    #[account(mut, seeds = [PARTNER_SEED.as_bytes(), position.partner.as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, PartnerPosition>>,
}

/// Paused: the inbox is not swept (the fees wait there). Needed before leaving.
pub fn partner_set_paused(ctx: Context<PartnerBeneficiary>, paused: bool) -> Result<()> {
    let p = &mut ctx.accounts.position;
    p.paused = paused;
    emit!(PartnerPauseSet { partner: p.partner, paused });
    Ok(())
}

/// Step 1 of a beneficiary change (the default key cancels a pending change).
pub fn partner_propose_beneficiary(ctx: Context<PartnerBeneficiary>, new_beneficiary: Pubkey) -> Result<()> {
    let p = &mut ctx.accounts.position;
    p.pending_beneficiary = new_beneficiary;
    p.pending_since = Clock::get()?.unix_timestamp;
    emit!(PartnerBeneficiaryProposed { partner: p.partner, new_beneficiary, ready_at: p.pending_since.saturating_add(BENEFICIARY_DELAY_SECS) });
    Ok(())
}

#[derive(Accounts)]
pub struct PartnerAcceptBeneficiary<'info> {
    #[account(address = position.pending_beneficiary @ ErrorCode::NotBeneficiary)]
    pub new_beneficiary: Signer<'info>,
    #[account(mut, seeds = [PARTNER_SEED.as_bytes(), position.partner.as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, PartnerPosition>>,
}

/// Step 2: the new wallet signs after the delay (proves it can sign; no transfer to a typo address).
pub fn partner_accept_beneficiary(ctx: Context<PartnerAcceptBeneficiary>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let p = &mut ctx.accounts.position;
    require!(beneficiary_change_ready(p.pending_beneficiary, p.pending_since, now, BENEFICIARY_DELAY_SECS), ErrorCode::BeneficiaryChangeNotReady);
    let old = p.beneficiary;
    p.beneficiary = p.pending_beneficiary;
    p.pending_beneficiary = Pubkey::default();
    p.pending_since = 0;
    emit!(PartnerBeneficiaryChanged { partner: p.partner, old, new: p.beneficiary });
    Ok(())
}

// ---- exit: 100 % of the deposited SOL back ---------------------------------------------------

#[derive(Accounts)]
pub struct PartnerExit<'info> {
    #[account(mut, address = position.beneficiary @ ErrorCode::NotBeneficiary)]
    pub beneficiary: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(mut, seeds = [PARTNER_SEED.as_bytes(), position.partner.as_ref()], bump = position.bump)]
    pub position: Box<Account<'info, PartnerPosition>>,
    #[account(address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,
    #[account(mut, seeds = [PARTNER_LXR_VAULT_SEED.as_bytes(), position.key().as_ref()], bump = position.vault_bump)]
    pub partner_lxr_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut, address = global_config.lxr_treasury_vault)]
    pub luxor_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(init_if_needed, payer = beneficiary, seeds = [RESERVE_STATE_SEED.as_bytes()], bump, space = ReserveState::LEN)]
    pub reserve_state: Box<Account<'info, ReserveState>>,
    #[account(init_if_needed, payer = beneficiary, seeds = [QUEUE_STATE_SEED.as_bytes()], bump, space = QueueState::LEN)]
    pub queue_state: Box<Account<'info, QueueState>>,
    /// CHECK: refund ticket PDA `[refund_ticket, beneficiary, nonce]`, created by the handler only when part
    /// of the payout has to wait.
    #[account(mut)]
    pub ticket: UncheckedAccount<'info>,
    #[account(mut, address = global_config.sol_treasury_vault)]
    pub sol_treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = native_mint::ID @ ErrorCode::InvalidPoolAccount)]
    pub wsol_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        init_if_needed,
        payer = beneficiary,
        associated_token::mint = wsol_mint,
        associated_token::authority = beneficiary,
        associated_token::token_program = token_program,
    )]
    pub beneficiary_wsol: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: program authority PDA (signs the transfers).
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,
    #[account(address = crate::luxor_mint::id() @ ErrorCode::InvalidLuxorMint)]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
}

pub fn partner_exit(ctx: Context<PartnerExit>, sol_amount: u64, ticket_nonce: u64) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let p = &mut ctx.accounts.position;
    require!(exit_allowed(p.paused, p.last_deposit_at, now, LOCK_SECS), ErrorCode::PartnerExitLocked);
    require!(sol_amount > 0 && sol_amount <= p.deposited_sol, ErrorCode::InsufficientLxr);
    // rewards up to now belong to the deposit that is leaving
    p.accrue(ctx.accounts.stake_info.reward_per_token_lxr_stored)?;
    let lxr_back = lxr_for_exit(sol_amount, p.deposited_sol, p.lxr_held);

    // --- payout: what the reserve can pay now, the rest waits in the refund queue (same rules as refunds) ---
    let q = &mut ctx.accounts.queue_state;
    q.bump = ctx.bumps.queue_state;
    let free = if q.unreleased() > 0 { 0 } else { q.free_reserve(ctx.accounts.sol_treasury_vault.amount) };
    let (pay_now, queued) = split_refund(sol_amount, free);
    // 100 % means nothing may be dropped: a remainder too small for a ticket must be avoided by the amount
    require!(queued == 0 || queued >= MIN_TICKET_LAMPORTS, ErrorCode::PartnerExitDust);

    // --- LXR back to the treasury vault (they were never sold on the pool) ---
    if lxr_back > 0 {
        transfer_from_pool_vault_to_user(
            ctx.accounts.authority.to_account_info(),
            ctx.accounts.partner_lxr_vault.to_account_info(),
            ctx.accounts.luxor_vault.to_account_info(),
            ctx.accounts.luxor_mint.to_account_info(),
            ctx.accounts.token_program.to_account_info(),
            lxr_back,
            ctx.accounts.luxor_mint.decimals,
            &[&[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
        )?;
    }
    if pay_now > 0 {
        transfer_from_pool_vault_to_user(
            ctx.accounts.authority.to_account_info(),
            ctx.accounts.sol_treasury_vault.to_account_info(),
            ctx.accounts.beneficiary_wsol.to_account_info(),
            ctx.accounts.wsol_mint.to_account_info(),
            ctx.accounts.token_program.to_account_info(),
            pay_now,
            ctx.accounts.wsol_mint.decimals,
            &[&[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
        )?;
    }

    let p = &mut ctx.accounts.position;
    p.deposited_sol -= sol_amount;
    p.lxr_held -= lxr_back;
    p.total_exited = p.total_exited.checked_add(sol_amount).ok_or(ErrorCode::MathOverflow)?;

    // The deposit stays staked as orphan principal; the payout is debt of the reserve and is refilled
    // from that principal by `refill_reserve` (exactly as after a refunded sale).
    // `stake_info.total_staked_sol` is not reduced here, for the same reason as in `sell_with_refund`.
    let rs = &mut ctx.accounts.reserve_state;
    rs.bump = ctx.bumps.reserve_state;
    rs.orphan_principal = rs.orphan_principal.checked_add(sol_amount).ok_or(ErrorCode::MathOverflow)?;
    rs.reserve_debt = rs.reserve_debt.checked_add(sol_amount).ok_or(ErrorCode::MathOverflow)?;
    rs.total_refunded = rs.total_refunded.checked_add(pay_now).ok_or(ErrorCode::MathOverflow)?;

    if queued > 0 {
        let q = &mut ctx.accounts.queue_state;
        require!(q.unreleased().checked_add(queued).ok_or(ErrorCode::MathOverflow)? <= rs.queue_cover(), ErrorCode::RefundQueueFull);
        let id = q.ticket_count;
        let owner_key = ctx.accounts.beneficiary.key();
        let nonce_bytes = ticket_nonce.to_le_bytes();
        let (expected, bump) = Pubkey::find_program_address(&[REFUND_TICKET_SEED.as_bytes(), owner_key.as_ref(), &nonce_bytes], ctx.program_id);
        require_keys_eq!(ctx.accounts.ticket.key(), expected, ErrorCode::InvalidTicket);
        require_keys_eq!(*ctx.accounts.ticket.owner, ctx.accounts.system_program.key(), ErrorCode::InvalidTicket);
        let ticket_ai = ctx.accounts.ticket.to_account_info();
        crate::utils::create_pda_account(
            &ctx.accounts.beneficiary.to_account_info(),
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

    emit!(PartnerExited {
        partner: ctx.accounts.position.partner,
        beneficiary: ctx.accounts.beneficiary.key(),
        sol: sol_amount,
        sol_paid_now: pay_now,
        sol_queued: queued,
        lxr_returned: lxr_back,
    });
    Ok(())
}
