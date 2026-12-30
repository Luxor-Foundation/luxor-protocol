//! Upgrades with a staker veto and the emergency purchase pause. Rules in `states/upgrade_gov.rs`.
//!
//! The program's upgrade authority is the `upgrade_auth` PDA. The admin (multisig) can only propose an
//! upgrade and pause new purchases; it can no longer upgrade on its own. Exits are never paused.
use crate::constants::*;
use crate::error::ErrorCode;
use crate::instructions::contribute_treasury::is_active_swapper;
use crate::states::*;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::bpf_loader_upgradeable::{self as loader, UpgradeableLoaderState};
use anchor_lang::solana_program::program::invoke_signed;

/// A `ShareAdjust` that may not exist yet counts as all zero.
fn read_adjust(ai: &AccountInfo) -> ShareAdjust {
    if *ai.owner != crate::ID {
        return ShareAdjust::default();
    }
    let Ok(d) = ai.try_borrow_data() else { return ShareAdjust::default() };
    ShareAdjust::try_deserialize(&mut &d[..]).unwrap_or_default()
}

fn auth_seeds(bump: &[u8; 1]) -> [&[u8]; 2] {
    [UPGRADE_AUTH_SEED.as_bytes(), bump]
}

// ---- propose ---------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct UpgradePropose<'info> {
    #[account(mut, address = crate::admin::id() @ ErrorCode::InvalidOwner)]
    pub admin: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,
    #[account(init_if_needed, payer = admin, seeds = [UPGRADE_GOV_SEED.as_bytes()], bump, space = UpgradeGov::LEN)]
    pub upgrade_gov: Box<Account<'info, UpgradeGov>>,
    #[account(init_if_needed, payer = admin, seeds = [UPGRADE_META_SEED.as_bytes()], bump, space = UpgradeMeta::LEN)]
    pub upgrade_meta: Box<Account<'info, UpgradeMeta>>,
    /// CHECK: program buffer; owner and authority are checked in the handler.
    #[account(owner = loader::ID @ ErrorCode::InvalidUpgradeBuffer)]
    pub buffer: UncheckedAccount<'info>,
    /// CHECK: the upgrade authority PDA (only its address is compared).
    #[account(seeds = [UPGRADE_AUTH_SEED.as_bytes()], bump)]
    pub upgrade_auth: UncheckedAccount<'info>,
    pub system_program: Program<'info, System>,
}

pub fn upgrade_propose(ctx: Context<UpgradePropose>, code_hash: [u8; 32], source_commit: [u8; 20]) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    require!(code_hash != [0u8; 32] && source_commit != [0u8; 20], ErrorCode::MissingCodeHash);
    {
        let data = ctx.accounts.buffer.try_borrow_data()?;
        let state: UpgradeableLoaderState =
            bincode::deserialize(&data[..data.len().min(64)]).map_err(|_| error!(ErrorCode::InvalidUpgradeBuffer))?;
        match state {
            // from now on only the PDA could write to or close the buffer: the code under vote can not change
            UpgradeableLoaderState::Buffer { authority_address: Some(a) } if a == ctx.accounts.upgrade_auth.key() => {}
            _ => return err!(ErrorCode::InvalidUpgradeBuffer),
        }
    }
    let g = &mut ctx.accounts.upgrade_gov;
    require!(g.status != UPGRADE_OPEN, ErrorCode::UpgradeOpen);
    g.bump = ctx.bumps.upgrade_gov;
    g.proposal_id = g.proposal_id.checked_add(1).ok_or(ErrorCode::MathOverflow)?;
    g.status = UPGRADE_OPEN;
    g.proposer = ctx.accounts.admin.key();
    g.buffer = ctx.accounts.buffer.key();
    g.buffer_len = ctx.accounts.buffer.data_len() as u64;
    g.start_ts = now;
    g.end_ts = now.checked_add(UPGRADE_VETO_SECS).ok_or(ErrorCode::MathOverflow)?;
    g.snapshot_total = ctx.accounts.stake_info.total_staked_sol;
    g.yes_weight = 0;
    g.no_weight = 0;
    g.yes_count = 0;
    g.no_count = 0;
    let m = &mut ctx.accounts.upgrade_meta;
    m.bump = ctx.bumps.upgrade_meta;
    m.proposal_id = g.proposal_id;
    m.code_hash = code_hash;
    m.source_commit = source_commit;
    emit!(UpgradeProposed { proposal_id: g.proposal_id, proposer: g.proposer, buffer: g.buffer, buffer_len: g.buffer_len, end_ts: g.end_ts, code_hash, source_commit });
    Ok(())
}

// ---- vote ------------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct UpgradeVoteCast<'info> {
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
    #[account(mut, seeds = [UPGRADE_GOV_SEED.as_bytes()], bump = upgrade_gov.bump)]
    pub upgrade_gov: Box<Account<'info, UpgradeGov>>,
    #[account(
        init,
        payer = voter,
        seeds = [UPGRADE_VOTE_SEED.as_bytes(), &upgrade_gov.proposal_id.to_le_bytes(), voter.key().as_ref()],
        bump,
        space = UpgradeVote::LEN,
    )]
    pub vote_record: Box<Account<'info, UpgradeVote>>,
    pub system_program: Program<'info, System>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

pub fn upgrade_vote(ctx: Context<UpgradeVoteCast>, support: bool) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let g = &mut ctx.accounts.upgrade_gov;
    require!(g.status == UPGRADE_OPEN && now < g.end_ts, ErrorCode::VotingClosed);

    let vu = &ctx.accounts.voter_user;
    let shares = read_adjust(&ctx.accounts.voter_adjust).effective_shares(vu.total_staked_sol);
    require!(
        is_active_swapper(vu.total_staked_sol, vu.base_lxr_holdings, shares, MIN_SWAPPED_TO_PROPOSE_BLACKLIST),
        ErrorCode::NotEligible
    );
    ctx.accounts.position_lock.ensure_legacy(ctx.accounts.voter.key(), ctx.bumps.position_lock, vu.base_lxr_holdings, vu.total_staked_sol)?;
    // only stake that existed before the proposal counts (no buying in to swing the vote)
    let lock = &mut ctx.accounts.position_lock;
    require!(lock.registered_at > 0 && lock.registered_at < g.start_ts, ErrorCode::NotEligible);
    // the same SOL cannot vote, leave with a refund and vote again from another wallet
    lock.vote_lock_until = lock.vote_lock_until.max(g.end_ts);

    let weight = capped_weight(vu.total_staked_sol, g.snapshot_total);
    if support {
        g.yes_weight += weight as u128;
        g.yes_count += 1;
    } else {
        g.no_weight += weight as u128;
        g.no_count += 1;
    }
    let v = &mut ctx.accounts.vote_record;
    v.bump = ctx.bumps.vote_record;
    v.voter = ctx.accounts.voter.key();
    v.proposal_id = g.proposal_id;
    v.weight = weight;
    v.support = support;
    emit!(UpgradeVoted { proposal_id: g.proposal_id, voter: v.voter, support, weight });
    crate::utils::charge_service_fee(
        &ctx.accounts.voter.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        0,
    )?;
    Ok(())
}

// ---- execute ---------------------------------------------------------------------------------

#[derive(Accounts)]
pub struct UpgradeExecute<'info> {
    /// Anyone, once the veto period is over.
    pub caller: Signer<'info>,
    #[account(mut, seeds = [UPGRADE_GOV_SEED.as_bytes()], bump = upgrade_gov.bump)]
    pub upgrade_gov: Box<Account<'info, UpgradeGov>>,
    /// CHECK: this program's program-data account (address checked in the handler).
    #[account(mut)]
    pub program_data: UncheckedAccount<'info>,
    /// CHECK: this program.
    #[account(mut, address = crate::ID)]
    pub program: UncheckedAccount<'info>,
    /// CHECK: the buffer under vote.
    #[account(mut, address = upgrade_gov.buffer)]
    pub buffer: UncheckedAccount<'info>,
    /// CHECK: receives the buffer rent; pinned to the proposer.
    #[account(mut, address = upgrade_gov.proposer)]
    pub spill: UncheckedAccount<'info>,
    /// CHECK: upgrade authority PDA (signs the upgrade).
    #[account(seeds = [UPGRADE_AUTH_SEED.as_bytes()], bump)]
    pub upgrade_auth: UncheckedAccount<'info>,
    pub rent: Sysvar<'info, Rent>,
    pub clock: Sysvar<'info, Clock>,
    /// CHECK: the upgradeable BPF loader.
    #[account(address = loader::ID)]
    pub bpf_loader: UncheckedAccount<'info>,
}

pub fn upgrade_execute(ctx: Context<UpgradeExecute>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let g = &mut ctx.accounts.upgrade_gov;
    require!(g.status == UPGRADE_OPEN, ErrorCode::NoUpgradeProposal);
    require!(now >= g.end_ts, ErrorCode::VotingOpen);
    require!(now < g.end_ts.saturating_add(EXEC_WINDOW_SECS), ErrorCode::UpgradeExpired);
    require!(!upgrade_vetoed(g.yes_weight, g.no_weight, g.no_count, g.snapshot_total), ErrorCode::UpgradeVetoed);
    require_keys_eq!(ctx.accounts.program_data.key(), loader::get_program_data_address(&crate::ID), ErrorCode::InvalidOwner);

    g.status = UPGRADE_EXECUTED;
    let (id, buffer) = (g.proposal_id, g.buffer);
    let a = &ctx.accounts;
    let ix = loader::upgrade(&crate::ID, &a.buffer.key(), &a.upgrade_auth.key(), &a.spill.key());
    let bump = [ctx.bumps.upgrade_auth];
    invoke_signed(
        &ix,
        &[
            a.program_data.to_account_info(), a.program.to_account_info(), a.buffer.to_account_info(), a.spill.to_account_info(),
            a.rent.to_account_info(), a.clock.to_account_info(), a.upgrade_auth.to_account_info(), a.bpf_loader.to_account_info(),
        ],
        &[&auth_seeds(&bump)],
    )?;
    emit!(UpgradeExecuted { proposal_id: id, buffer });
    Ok(())
}

// ---- close (withdrawn, vetoed or expired) ------------------------------------------------------

#[derive(Accounts)]
pub struct UpgradeClose<'info> {
    pub caller: Signer<'info>,
    #[account(mut, seeds = [UPGRADE_GOV_SEED.as_bytes()], bump = upgrade_gov.bump)]
    pub upgrade_gov: Box<Account<'info, UpgradeGov>>,
    /// CHECK: the buffer under vote (closed, rent to the proposer).
    #[account(mut, address = upgrade_gov.buffer)]
    pub buffer: UncheckedAccount<'info>,
    /// CHECK: pinned to the proposer.
    #[account(mut, address = upgrade_gov.proposer)]
    pub proposer: UncheckedAccount<'info>,
    /// CHECK: upgrade authority PDA (signs the close).
    #[account(seeds = [UPGRADE_AUTH_SEED.as_bytes()], bump)]
    pub upgrade_auth: UncheckedAccount<'info>,
    /// CHECK: the upgradeable BPF loader.
    #[account(address = loader::ID)]
    pub bpf_loader: UncheckedAccount<'info>,
}

pub fn upgrade_close(ctx: Context<UpgradeClose>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let g = &mut ctx.accounts.upgrade_gov;
    require!(g.status == UPGRADE_OPEN, ErrorCode::NoUpgradeProposal);
    let withdrawn = ctx.accounts.caller.key() == crate::admin::id();
    let vetoed = now >= g.end_ts && upgrade_vetoed(g.yes_weight, g.no_weight, g.no_count, g.snapshot_total);
    let expired = now >= g.end_ts.saturating_add(EXEC_WINDOW_SECS);
    require!(withdrawn || vetoed || expired, ErrorCode::UpgradeNotClosable);

    g.status = UPGRADE_CLOSED;
    let id = g.proposal_id;
    let a = &ctx.accounts;
    let ix = loader::close_any(&a.buffer.key(), &a.proposer.key(), Some(&a.upgrade_auth.key()), None);
    let bump = [ctx.bumps.upgrade_auth];
    invoke_signed(
        &ix,
        &[a.buffer.to_account_info(), a.proposer.to_account_info(), a.upgrade_auth.to_account_info(), a.bpf_loader.to_account_info()],
        &[&auth_seeds(&bump)],
    )?;
    emit!(UpgradeClosed { proposal_id: id, vetoed });
    Ok(())
}

// ---- emergency pause -----------------------------------------------------------------------------

#[derive(Accounts)]
pub struct SetPurchasePause<'info> {
    #[account(address = crate::admin::id() @ ErrorCode::InvalidOwner)]
    pub admin: Signer<'info>,
    #[account(mut, seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
}

/// Stops (or allows again) new purchases. Selling, refunds, rewards and votes keep working.
pub fn set_purchase_pause(ctx: Context<SetPurchasePause>, paused: bool) -> Result<()> {
    ctx.accounts.global_config.purchase_enabled = !paused;
    emit!(PurchasesPaused { paused });
    Ok(())
}
