use crate::constants::*;
use crate::error::ErrorCode;
use crate::instructions::contribute_treasury::is_active_swapper;
use crate::states::*;
use crate::PRECISION;
use anchor_lang::prelude::*;
use anchor_lang::system_program;
use anchor_spl::token::Token;
use anchor_spl::token_interface::{Mint, TokenAccount};

/// Blacklist by vote (no admin). What it does: the target loses the reward entitlement of the part
/// of its position that it has already sold (`sold` share of its LXR basis); the yes-voters receive
/// those reward shares in proportion to their weight. No SOL moves, the deposit stays in the
/// protocol, and the target may buy again at any time (new purchases earn normally).
///
/// Cartel protection (see `constants.rs`): only wallets that swapped enough SOL and still have an
/// active stake may propose and vote, the target must have sold at least 10 % of its LXR, a bond is
/// paid by the proposer, voting lasts days, weights are capped at 25 % of the total stake, a
/// approval unless objected (no-votes of 10 % of the stake or a third of the votes cast stop it; no
/// turnout quorum), at least five distinct yes-wallets, a veto by a minority of wallets, a timelock, a re-check of the target's holdings at execution (buying LXR back cures
/// it), a cooldown after every proposal and a per-epoch cap on handed-over shares. Voters cannot
/// leave through `sell_with_refund` while their vote is open.

// ---- helpers --------------------------------------------------------------------------------

/// LXR balance of `owner`'s associated token account, 0 if it does not exist.
fn lxr_balance(ai: &AccountInfo, owner: &Pubkey) -> u64 {
    if *ai.owner != anchor_spl::token::ID {
        return 0;
    }
    let Ok(d) = ai.try_borrow_data() else { return 0 };
    if d.len() < 165 {
        return 0;
    }
    if d[0..32] != crate::luxor_mint::id().to_bytes() || d[32..64] != owner.to_bytes() {
        return 0;
    }
    u64::from_le_bytes(d[64..72].try_into().unwrap())
}

/// A `ShareAdjust` that may not exist yet counts as all zero.
fn read_adjust(ai: &AccountInfo) -> ShareAdjust {
    if *ai.owner != crate::ID {
        return ShareAdjust::default();
    }
    let Ok(d) = ai.try_borrow_data() else { return ShareAdjust::default() };
    ShareAdjust::try_deserialize(&mut &d[..]).unwrap_or_default()
}

fn settle(user: &mut UserStakeInfo, shares: u64, idx: u128) -> Result<()> {
    let gained = (shares as u128)
        .checked_mul(idx.checked_sub(user.lxr_reward_per_token_completed).ok_or(ErrorCode::MathOverflow)?)
        .ok_or(ErrorCode::MathOverflow)?
        / PRECISION;
    user.lxr_rewards_pending = user
        .lxr_rewards_pending
        .checked_add(u64::try_from(gained).map_err(|_| error!(ErrorCode::MathOverflow))?)
        .ok_or(ErrorCode::MathOverflow)?;
    user.lxr_reward_per_token_completed = idx;
    Ok(())
}

fn pay_out_bond(case: &AccountInfo, to: &AccountInfo, amount: u64) -> Result<()> {
    **case.try_borrow_mut_lamports()? = case.lamports().checked_sub(amount).ok_or(ErrorCode::MathOverflow)?;
    **to.try_borrow_mut_lamports()? = to.lamports().checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    Ok(())
}

// ---- propose ---------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct ProposeBlacklist<'info> {
    #[account(mut)]
    pub proposer: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,
    #[account(
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), proposer.key().as_ref()],
        bump = proposer_user.bump,
        constraint = proposer_user.owner == proposer.key() @ ErrorCode::InvalidOwner,
    )]
    pub proposer_user: Box<Account<'info, UserStakeInfo>>,
    /// CHECK: read as a ShareAdjust if it exists (seeds pinned).
    #[account(seeds = [SHARE_ADJUST_SEED.as_bytes(), proposer.key().as_ref()], bump)]
    pub proposer_adjust: UncheckedAccount<'info>,
    /// CHECK: only its address is used.
    pub target: UncheckedAccount<'info>,
    #[account(
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), target.key().as_ref()],
        bump = target_user.bump,
        constraint = target_user.owner == target.key() @ ErrorCode::InvalidOwner,
    )]
    pub target_user: Box<Account<'info, UserStakeInfo>>,
    /// CHECK: read as a ShareAdjust if it exists (seeds pinned).
    #[account(seeds = [SHARE_ADJUST_SEED.as_bytes(), target.key().as_ref()], bump)]
    pub target_adjust: UncheckedAccount<'info>,
    /// CHECK: the target's LXR associated token account (address pinned); missing = no LXR.
    #[account(address = anchor_spl::associated_token::get_associated_token_address(&target.key(), &crate::luxor_mint::id()))]
    pub target_lxr: UncheckedAccount<'info>,
    #[account(
        init_if_needed,
        payer = proposer,
        seeds = [BLACKLIST_CASE_SEED.as_bytes(), target.key().as_ref()],
        bump,
        space = BlacklistCase::LEN,
    )]
    pub case: Box<Account<'info, BlacklistCase>>,
    pub system_program: Program<'info, System>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

pub fn propose_blacklist(ctx: Context<ProposeBlacklist>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    require_keys_neq!(ctx.accounts.proposer.key(), ctx.accounts.target.key(), ErrorCode::SelfTarget);

    let pu = &ctx.accounts.proposer_user;
    let p_shares = read_adjust(&ctx.accounts.proposer_adjust).effective_shares(pu.total_staked_sol);
    require!(
        is_active_swapper(pu.total_staked_sol, pu.base_lxr_holdings, p_shares, MIN_SWAPPED_TO_PROPOSE_BLACKLIST),
        ErrorCode::NotEligible
    );

    let case = &mut ctx.accounts.case;
    if case.target == Pubkey::default() {
        case.target = ctx.accounts.target.key();
        case.bump = ctx.bumps.case;
    } else {
        let expired_pass = case.status == STATUS_PASSED && now > case.exec_after_ts.saturating_add(EXEC_WINDOW_SECS);
        require!(case.status != STATUS_OPEN && (case.status != STATUS_PASSED || expired_pass), ErrorCode::ProposalNotAllowed);
        require!(now >= case.cooldown_until, ErrorCode::ProposalNotAllowed);
        // the slot is reused: voters of an executed case must have collected their shares first
        // (or the grace period for that has passed)
        if case.status == STATUS_EXECUTED && case.claimed_weight < case.yes_weight {
            require!(now >= case.cooldown_until.saturating_add(CLAIM_GRACE_SECS), ErrorCode::ProposalNotAllowed);
        }
    }

    // the target must really have sold part of its LXR
    let tu = &ctx.accounts.target_user;
    let t_adj = read_adjust(&ctx.accounts.target_adjust);
    let t_shares = t_adj.effective_shares(tu.total_staked_sol);
    let wallet = lxr_balance(&ctx.accounts.target_lxr, &ctx.accounts.target.key());
    let sold_ppm = sold_fraction_ppm(t_adj.effective_base(tu.base_lxr_holdings), wallet);
    require!(t_shares > 0 && sold_ppm >= MIN_SOLD_PPM, ErrorCode::NotBlacklistable);

    // bond into the case account (paid back at the end, or to the finalizer if nobody votes)
    system_program::transfer(
        CpiContext::new(
            ctx.accounts.system_program.key(),
            system_program::Transfer { from: ctx.accounts.proposer.to_account_info(), to: ctx.accounts.case.to_account_info() },
        ),
        BLACKLIST_BOND,
    )?;

    let case = &mut ctx.accounts.case;
    case.case_id = case.case_id.checked_add(1).ok_or(ErrorCode::MathOverflow)?;
    case.status = STATUS_OPEN;
    case.proposer = ctx.accounts.proposer.key();
    case.bond = BLACKLIST_BOND;
    case.start_ts = now;
    case.end_ts = now.checked_add(VOTE_PERIOD_SECS).ok_or(ErrorCode::MathOverflow)?;
    case.exec_after_ts = case.end_ts.checked_add(EXEC_TIMELOCK_SECS).ok_or(ErrorCode::MathOverflow)?;
    case.snapshot_total = ctx.accounts.stake_info.total_staked_sol;
    case.snapshot_target_shares = t_shares;
    case.sold_ppm_start = sold_ppm;
    case.yes_weight = 0;
    case.no_weight = 0;
    case.yes_count = 0;
    case.no_count = 0;
    case.moved_shares = 0;
    case.claimed_weight = 0;
    emit!(BlacklistProposed { target: case.target, proposer: case.proposer, case_id: case.case_id, sold_ppm });
    crate::utils::charge_service_fee(
        &ctx.accounts.proposer.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        0,
    )?;
    Ok(())
}

// ---- vote ------------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct VoteBlacklist<'info> {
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
    /// CHECK: only its address is used.
    pub target: UncheckedAccount<'info>,
    #[account(mut, seeds = [BLACKLIST_CASE_SEED.as_bytes(), target.key().as_ref()], bump = case.bump)]
    pub case: Box<Account<'info, BlacklistCase>>,
    #[account(
        init,
        payer = voter,
        seeds = [BLACKLIST_VOTE_SEED.as_bytes(), target.key().as_ref(), &case.case_id.to_le_bytes(), voter.key().as_ref()],
        bump,
        space = VoteRecord::LEN,
    )]
    pub vote_record: Box<Account<'info, VoteRecord>>,
    pub system_program: Program<'info, System>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

pub fn vote_blacklist(ctx: Context<VoteBlacklist>, support: bool) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let case = &mut ctx.accounts.case;
    require!(case.status == STATUS_OPEN && now < case.end_ts, ErrorCode::VotingClosed);
    require_keys_neq!(ctx.accounts.voter.key(), case.target, ErrorCode::SelfTarget);

    let vu = &ctx.accounts.voter_user;
    let shares = read_adjust(&ctx.accounts.voter_adjust).effective_shares(vu.total_staked_sol);
    require!(
        is_active_swapper(vu.total_staked_sol, vu.base_lxr_holdings, shares, MIN_SWAPPED_TO_PROPOSE_BLACKLIST),
        ErrorCode::NotEligible
    );
    ctx.accounts.position_lock.ensure_legacy(ctx.accounts.voter.key(), ctx.bumps.position_lock, vu.base_lxr_holdings, vu.total_staked_sol)?;
    // only stake that existed before the proposal counts: a purchase or registration since then
    // (which restarts the snapshot time) cannot be used to vote
    {
        let lock = &ctx.accounts.position_lock;
        require!(lock.registered_at > 0 && lock.registered_at < case.start_ts, ErrorCode::NotEligible);
    }
    // the weight is the voter's own swapped stake (not shares received by votes), capped
    let weight = capped_weight(vu.total_staked_sol, case.snapshot_total);
    if support {
        case.yes_weight += weight as u128;
        case.yes_count += 1;
    } else {
        case.no_weight += weight as u128;
        case.no_count += 1;
    }
    let v = &mut ctx.accounts.vote_record;
    v.bump = ctx.bumps.vote_record;
    v.voter = ctx.accounts.voter.key();
    v.case_id = case.case_id;
    v.weight = weight;
    v.support = support;
    v.claimed = false;
    // an open vote keeps the voter from leaving with a refund until the case is settled
    let lock = &mut ctx.accounts.position_lock;
    lock.vote_lock_until = lock.vote_lock_until.max(case.exec_after_ts);
    emit!(BlacklistVoted { target: case.target, voter: v.voter, case_id: case.case_id, support, weight });
    crate::utils::charge_service_fee(
        &ctx.accounts.voter.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        0,
    )?;
    Ok(())
}

// ---- finalize --------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct FinalizeBlacklist<'info> {
    #[account(mut)]
    pub caller: Signer<'info>,
    /// CHECK: only its address is used.
    pub target: UncheckedAccount<'info>,
    #[account(mut, seeds = [BLACKLIST_CASE_SEED.as_bytes(), target.key().as_ref()], bump = case.bump)]
    pub case: Box<Account<'info, BlacklistCase>>,
    /// CHECK: receives the bond back; must be the proposer.
    #[account(mut, address = case.proposer)]
    pub proposer: UncheckedAccount<'info>,
}

pub fn finalize_blacklist(ctx: Context<FinalizeBlacklist>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let case = &mut ctx.accounts.case;
    require!(case.status == STATUS_OPEN && now >= case.end_ts, ErrorCode::VotingOpen);
    // approved unless objected: no turnout quorum
    let backed = supported(case.yes_weight, case.yes_count);
    let passes = proposal_passes(
        case.yes_weight, case.no_weight, case.yes_count, case.no_count, case.snapshot_total, case.snapshot_target_shares,
    );
    let bond = case.bond;
    case.bond = 0;
    if passes {
        case.status = STATUS_PASSED;
        pay_out_bond(&case.to_account_info(), &ctx.accounts.proposer.to_account_info(), bond)?;
    } else {
        case.status = STATUS_FAILED;
        case.cooldown_until = now.checked_add(PROPOSAL_COOLDOWN_SECS).ok_or(ErrorCode::MathOverflow)?;
        // not supported by enough wallets: the bond is forfeited to whoever settles the case (no spam for
        // free); supported but objected to: the proposer gets it back
        // (the proposer cannot take it back by settling its own case: then it stays in the case account)
        if backed {
            pay_out_bond(&case.to_account_info(), &ctx.accounts.proposer.to_account_info(), bond)?;
        } else if ctx.accounts.caller.key() != case.proposer {
            pay_out_bond(&case.to_account_info(), &ctx.accounts.caller.to_account_info(), bond)?;
        }
    }
    emit!(BlacklistFinalized { target: case.target, case_id: case.case_id, passed: passes, supported: backed });
    Ok(())
}

// ---- execute ---------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct ExecuteBlacklist<'info> {
    #[account(mut)]
    pub executor: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(mut, address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,
    #[account(
        init_if_needed,
        payer = executor,
        seeds = [GOV_STATE_SEED.as_bytes()],
        bump,
        space = GovernanceState::LEN,
    )]
    pub gov_state: Box<Account<'info, GovernanceState>>,
    /// CHECK: only its address is used.
    pub target: UncheckedAccount<'info>,
    #[account(mut, seeds = [BLACKLIST_CASE_SEED.as_bytes(), target.key().as_ref()], bump = case.bump)]
    pub case: Box<Account<'info, BlacklistCase>>,
    #[account(
        mut,
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), target.key().as_ref()],
        bump = target_user.bump,
        constraint = target_user.owner == target.key() @ ErrorCode::InvalidOwner,
    )]
    pub target_user: Box<Account<'info, UserStakeInfo>>,
    #[account(
        init_if_needed,
        payer = executor,
        seeds = [SHARE_ADJUST_SEED.as_bytes(), target.key().as_ref()],
        bump,
        space = ShareAdjust::LEN,
    )]
    pub target_adjust: Box<Account<'info, ShareAdjust>>,
    /// CHECK: the target's LXR associated token account (address pinned); missing = no LXR.
    #[account(address = anchor_spl::associated_token::get_associated_token_address(&target.key(), &crate::luxor_mint::id()))]
    pub target_lxr: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
    /// Rewards of the ownerless stake (see `BonusState`).
    #[account(
        init_if_needed,
        payer = executor,
        seeds = [BONUS_STATE_SEED.as_bytes()],
        bump,
        space = BonusState::LEN,
    )]
    pub bonus_state: Box<Account<'info, BonusState>>,
    #[account(
        init_if_needed,
        payer = executor,
        seeds = [BONUS_POSITION_SEED.as_bytes(), target.key().as_ref()],
        bump,
        space = BonusPosition::LEN,
    )]
    pub bonus_position: Box<Account<'info, BonusPosition>>,
    /// Reward vault: the target's forfeited rewards leave it (holding rule, as in `redeem`).
    #[account(mut, address = global_config.lxr_reward_vault)]
    pub luxor_reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// Waiting line in front of the treasury: forfeited rewards go there (the treasury may be full).
    #[account(
        init_if_needed,
        payer = executor,
        seeds = [TREASURY_QUEUE_VAULT_SEED.as_bytes()],
        bump,
        token::mint = luxor_mint,
        token::authority = authority,
        token::token_program = token_program,
    )]
    pub treasury_queue_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: program authority PDA.
    #[account(seeds = [crate::AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,
    #[account(address = crate::luxor_mint::id() @ ErrorCode::InvalidLuxorMint)]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,
    pub token_program: Program<'info, Token>,
}

pub fn execute_blacklist(ctx: Context<ExecuteBlacklist>) -> Result<()> {
    let clock = Clock::get()?;
    let case = &mut ctx.accounts.case;
    require!(case.status == STATUS_PASSED, ErrorCode::NotPassed);
    require!(clock.unix_timestamp >= case.exec_after_ts, ErrorCode::TimelockActive);
    require!(clock.unix_timestamp <= case.exec_after_ts.saturating_add(EXEC_WINDOW_SECS), ErrorCode::ExecutionExpired);

    let idx = ctx.accounts.stake_info.reward_per_token_lxr_stored;
    let tu = &mut ctx.accounts.target_user;
    let adj = &mut ctx.accounts.target_adjust;
    adj.owner = case.target;
    adj.bump = ctx.bumps.target_adjust;

    // re-check the target's holdings now: buying LXR back cures the proposal
    let wallet = lxr_balance(&ctx.accounts.target_lxr, &case.target);
    let eff_base = adj.effective_base(tu.base_lxr_holdings);
    let sold_now = sold_fraction_ppm(eff_base, wallet);
    // A target that holds LXR again blocks execution (the call reverts instead of closing the case),
    // so a flash purchase inside one transaction cannot cancel a passed case; only a real, lasting
    // purchase keeps it from being executed until the window ends.
    require!(sold_now >= case.sold_ppm_start, ErrorCode::TargetCured);
    let sold = case.sold_ppm_start;
    let eff = adj.effective_shares(tu.total_staked_sol);
    let moved = moved_shares(eff, sold);

    let gov = &mut ctx.accounts.gov_state;
    gov.bump = ctx.bumps.gov_state;
    if gov.epoch != clock.epoch {
        gov.epoch = clock.epoch;
        gov.moved_this_epoch = 0;
    }
    require!(within_epoch_cap(gov.moved_this_epoch, moved, ctx.accounts.stake_info.total_staked_sol), ErrorCode::EpochCapExceeded);

    // settle the target's open rewards with the OLD shares (holding rule, as in `redeem`), then hand the part over
    let gained = (eff as u128)
        .checked_mul(idx.checked_sub(tu.lxr_reward_per_token_completed).ok_or(ErrorCode::MathOverflow)?)
        .ok_or(ErrorCode::MathOverflow)?
        / PRECISION;
    let (kept, forfeited) = crate::utils::holding_cut(u64::try_from(gained).map_err(|_| error!(ErrorCode::MathOverflow))?, wallet, eff_base);
    tu.lxr_rewards_pending = tu.lxr_rewards_pending.checked_add(kept).ok_or(ErrorCode::MathOverflow)?;
    tu.lxr_reward_per_token_completed = idx;
    tu.total_lxr_forfeited = tu.total_lxr_forfeited.checked_add(forfeited).ok_or(ErrorCode::MathOverflow)?;
    adj.shares_out = adj.shares_out.checked_add(moved).ok_or(ErrorCode::MathOverflow)?;
    adj.base_out = adj
        .base_out
        .checked_add((eff_base as u128 * sold as u128 / PPM) as u64)
        .ok_or(ErrorCode::MathOverflow)?;
    gov.moved_this_epoch = gov.moved_this_epoch.checked_add(moved).ok_or(ErrorCode::MathOverflow)?;
    case.moved_shares = moved;
    case.status = STATUS_EXECUTED;
    case.cooldown_until = clock.unix_timestamp.checked_add(PROPOSAL_COOLDOWN_SECS).ok_or(ErrorCode::MathOverflow)?;
    emit!(BlacklistExecuted { target: case.target, case_id: case.case_id, moved_shares: moved });
    if forfeited > 0 {
        let si = &mut ctx.accounts.stake_info;
        si.total_lxr_forfeited = si.total_lxr_forfeited.checked_add(forfeited).ok_or(ErrorCode::MathOverflow)?;
        crate::utils::transfer_from_pool_vault_to_user(
            ctx.accounts.authority.to_account_info(),
            ctx.accounts.luxor_reward_vault.to_account_info(),
            ctx.accounts.treasury_queue_vault.to_account_info(),
            ctx.accounts.luxor_mint.to_account_info(),
            ctx.accounts.token_program.to_account_info(),
            forfeited,
            ctx.accounts.luxor_mint.decimals,
            &[&[crate::AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
        )?;
    }
    {
        let shares = ctx.accounts.target_adjust.effective_shares(ctx.accounts.target_user.total_staked_sol);
        let u = &ctx.accounts.target_user;
        let weight = bonus_weight(u.total_staked_sol, u.base_lxr_holdings, shares, u.blacklisted_sol);
        ctx.accounts.bonus_state.bump = ctx.bumps.bonus_state;
        ctx.accounts.bonus_position.init(ctx.accounts.target.key(), ctx.bumps.bonus_position);
        ctx.accounts.bonus_position.set_weight(&mut ctx.accounts.bonus_state, weight)?;
    }
    Ok(())
}

// ---- claim -----------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct ClaimBlacklistShares<'info> {
    #[account(mut)]
    pub voter: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,
    /// CHECK: only its address is used.
    pub target: UncheckedAccount<'info>,
    #[account(mut, seeds = [BLACKLIST_CASE_SEED.as_bytes(), target.key().as_ref()], bump = case.bump)]
    pub case: Box<Account<'info, BlacklistCase>>,
    #[account(
        mut,
        seeds = [BLACKLIST_VOTE_SEED.as_bytes(), target.key().as_ref(), &vote_record.case_id.to_le_bytes(), voter.key().as_ref()],
        bump = vote_record.bump,
        constraint = vote_record.voter == voter.key() @ ErrorCode::InvalidOwner,
    )]
    pub vote_record: Box<Account<'info, VoteRecord>>,
    #[account(
        mut,
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), voter.key().as_ref()],
        bump = voter_user.bump,
        constraint = voter_user.owner == voter.key() @ ErrorCode::InvalidOwner,
    )]
    pub voter_user: Box<Account<'info, UserStakeInfo>>,
    #[account(
        init_if_needed,
        payer = voter,
        seeds = [SHARE_ADJUST_SEED.as_bytes(), voter.key().as_ref()],
        bump,
        space = ShareAdjust::LEN,
    )]
    pub voter_adjust: Box<Account<'info, ShareAdjust>>,
    pub system_program: Program<'info, System>,
    /// Rewards of the ownerless stake (see `BonusState`).
    #[account(
        init_if_needed,
        payer = voter,
        seeds = [BONUS_STATE_SEED.as_bytes()],
        bump,
        space = BonusState::LEN,
    )]
    pub bonus_state: Box<Account<'info, BonusState>>,
    #[account(
        init_if_needed,
        payer = voter,
        seeds = [BONUS_POSITION_SEED.as_bytes(), voter.key().as_ref()],
        bump,
        space = BonusPosition::LEN,
    )]
    pub bonus_position: Box<Account<'info, BonusPosition>>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

pub fn claim_blacklist_shares(ctx: Context<ClaimBlacklistShares>) -> Result<()> {
    let case = &mut ctx.accounts.case;
    let v = &mut ctx.accounts.vote_record;
    require!(case.status == STATUS_EXECUTED && v.case_id == case.case_id, ErrorCode::NotPassed);
    require!(v.support && !v.claimed, ErrorCode::NothingToClaim);
    let amount = claim_amount(case.moved_shares, v.weight, case.yes_weight);
    require_gt!(amount, 0, ErrorCode::NothingToClaim);

    let adj = &mut ctx.accounts.voter_adjust;
    adj.owner = ctx.accounts.voter.key();
    adj.bump = ctx.bumps.voter_adjust;
    let vu = &mut ctx.accounts.voter_user;
    // settle with the old shares before they grow
    let old_shares = adj.effective_shares(vu.total_staked_sol);
    settle(vu, old_shares, ctx.accounts.stake_info.reward_per_token_lxr_stored)?;
    adj.shares_in = adj.shares_in.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    v.claimed = true;
    case.claimed_weight += v.weight as u128;
    emit!(BlacklistSharesClaimed { target: case.target, voter: v.voter, case_id: case.case_id, shares: amount });
    {
        let shares = ctx.accounts.voter_adjust.effective_shares(ctx.accounts.voter_user.total_staked_sol);
        let u = &ctx.accounts.voter_user;
        let weight = bonus_weight(u.total_staked_sol, u.base_lxr_holdings, shares, u.blacklisted_sol);
        ctx.accounts.bonus_state.bump = ctx.bumps.bonus_state;
        ctx.accounts.bonus_position.init(ctx.accounts.voter.key(), ctx.bumps.bonus_position);
        ctx.accounts.bonus_position.set_weight(&mut ctx.accounts.bonus_state, weight)?;
    }
    crate::utils::charge_service_fee(
        &ctx.accounts.voter.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        0,
    )?;
    Ok(())
}
