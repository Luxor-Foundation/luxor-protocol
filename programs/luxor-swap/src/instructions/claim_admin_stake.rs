use crate::constants::*;
use crate::error::ErrorCode;
use crate::states::*;
use crate::PRECISION;
use anchor_lang::prelude::*;

/// One-time handover of the old admin stake account (the shares of blacklisted users) so that the
/// protocol can work without an admin:
/// - `ADMIN_STAKE_TO_RESERVE` of the shares become orphan principal and reserve debt (the normal
///   `refill_reserve` then moves that stake into the refund reserve),
/// - the rest become reward shares (`shares_in`) of the wallet that owns the admin stake account,
///   no deposit, no refund basis, no exit,
/// - the account's open LXR rewards are booked to that wallet's position.
/// Only the owner of the admin stake account can sign it. Afterwards the account is empty and the
/// instruction fails with `NothingToClaim`.
#[derive(Accounts)]
pub struct ClaimAdminStake<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,

    #[account(address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,

    #[account(
        mut,
        seeds = [ADMIN_STAKE_INFO_SEED.as_bytes()],
        bump,
        constraint = admin_stake_info.owner == owner.key() @ ErrorCode::InvalidOwner,
    )]
    pub admin_stake_info: Box<Account<'info, UserStakeInfo>>,

    /// The wallet's own position (created if it has none).
    #[account(
        init_if_needed,
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        payer = owner,
        space = UserStakeInfo::LEN,
    )]
    pub user_stake_info: Box<Account<'info, UserStakeInfo>>,

    #[account(
        init_if_needed,
        seeds = [SHARE_ADJUST_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        payer = owner,
        space = ShareAdjust::LEN,
    )]
    pub share_adjust: Box<Account<'info, ShareAdjust>>,

    #[account(
        init_if_needed,
        payer = owner,
        seeds = [RESERVE_STATE_SEED.as_bytes()],
        bump,
        space = ReserveState::LEN,
    )]
    pub reserve_state: Box<Account<'info, ReserveState>>,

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
}

pub fn claim_admin_stake(ctx: Context<ClaimAdminStake>) -> Result<()> {
    let idx = ctx.accounts.stake_info.reward_per_token_lxr_stored;
    let admin = &mut ctx.accounts.admin_stake_info;
    let user = &mut ctx.accounts.user_stake_info;
    let sa = &mut ctx.accounts.share_adjust;

    let shares = admin.total_staked_sol;
    require_gt!(shares, 0, ErrorCode::NothingToClaim);

    // settle the admin account's open rewards up to now
    let admin_accrued = (shares as u128)
        .checked_mul(idx.checked_sub(admin.lxr_reward_per_token_completed).ok_or(ErrorCode::MathOverflow)?)
        .ok_or(ErrorCode::MathOverflow)?
        / PRECISION;
    let moved_lxr = admin
        .lxr_rewards_pending
        .checked_add(u64::try_from(admin_accrued).map_err(|_| error!(ErrorCode::MathOverflow))?)
        .ok_or(ErrorCode::MathOverflow)?;

    // settle the wallet's own rewards with its OLD shares before they change
    if user.owner == Pubkey::default() {
        user.owner = ctx.accounts.owner.key();
        user.bump = ctx.bumps.user_stake_info;
    } else {
        let own_accrued = (sa.effective_shares(user.total_staked_sol) as u128)
            .checked_mul(idx.checked_sub(user.lxr_reward_per_token_completed).ok_or(ErrorCode::MathOverflow)?)
            .ok_or(ErrorCode::MathOverflow)?
            / PRECISION;
        user.lxr_rewards_pending = user
            .lxr_rewards_pending
            .checked_add(u64::try_from(own_accrued).map_err(|_| error!(ErrorCode::MathOverflow))?)
            .ok_or(ErrorCode::MathOverflow)?;
    }
    user.lxr_reward_per_token_completed = idx;
    sa.owner = ctx.accounts.owner.key();
    sa.bump = ctx.bumps.share_adjust;

    let to_reserve = shares.min(ADMIN_STAKE_TO_RESERVE);
    let to_wallet = shares - to_reserve;

    user.lxr_rewards_pending = user.lxr_rewards_pending.checked_add(moved_lxr).ok_or(ErrorCode::MathOverflow)?;
    sa.shares_in = sa.shares_in.checked_add(to_wallet).ok_or(ErrorCode::MathOverflow)?;
    admin.total_staked_sol = 0;
    admin.lxr_rewards_pending = 0;
    admin.lxr_reward_per_token_completed = idx;

    let rs = &mut ctx.accounts.reserve_state;
    rs.bump = ctx.bumps.reserve_state;
    rs.orphan_principal = rs.orphan_principal.checked_add(to_reserve).ok_or(ErrorCode::MathOverflow)?;
    rs.reserve_debt = rs.reserve_debt.checked_add(to_reserve).ok_or(ErrorCode::MathOverflow)?;

    emit!(AdminStakeClaimed { owner: ctx.accounts.owner.key(), to_reserve, to_wallet, lxr_rewards_moved: moved_lxr });
    {
        let shares = ctx.accounts.share_adjust.effective_shares(ctx.accounts.user_stake_info.total_staked_sol);
        let u = &ctx.accounts.user_stake_info;
        let weight = bonus_weight(u.total_staked_sol, u.base_lxr_holdings, shares, u.blacklisted_sol);
        ctx.accounts.bonus_state.bump = ctx.bumps.bonus_state;
        ctx.accounts.bonus_position.init(ctx.accounts.owner.key(), ctx.bumps.bonus_position);
        ctx.accounts.bonus_position.set_weight(&mut ctx.accounts.bonus_state, weight)?;
    }
    Ok(())
}

/// TEST HELPER: only does anything in the devnet build (feature `devnet`). It creates shares for the
/// admin stake account out of thin air so that `claim_admin_stake` can be tried on a test network.
/// In every other build it fails at once.
#[derive(Accounts)]
pub struct DevSeedAdminStake<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(mut, address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,
    #[account(mut, seeds = [ADMIN_STAKE_INFO_SEED.as_bytes()], bump)]
    pub admin_stake_info: Box<Account<'info, UserStakeInfo>>,
}

pub fn dev_seed_admin_stake(ctx: Context<DevSeedAdminStake>, amount: u64) -> Result<()> {
    #[cfg(feature = "devnet")]
    {
        let admin = &mut ctx.accounts.admin_stake_info;
        require!(admin.owner == Pubkey::default() || admin.owner == ctx.accounts.owner.key(), ErrorCode::InvalidOwner);
        admin.owner = ctx.accounts.owner.key();
        admin.lxr_reward_per_token_completed = ctx.accounts.stake_info.reward_per_token_lxr_stored;
        admin.total_staked_sol = admin.total_staked_sol.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
        let si = &mut ctx.accounts.stake_info;
        si.total_staked_sol = si.total_staked_sol.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
        return Ok(());
    }
    #[cfg(not(feature = "devnet"))]
    {
        let _ = (ctx, amount);
        err!(ErrorCode::NotApproved)
    }
}

/// TEST HELPER (devnet build only): closes an account that an OLDER test version of this program
/// created with a smaller layout (reserve state or a position lock), so the new version can create
/// it afresh. It only touches accounts whose size is exactly the legacy size. On mainnet such
/// accounts never existed, and in every non-devnet build this fails at once.
#[derive(Accounts)]
pub struct DevCloseLegacy<'info> {
    #[account(mut)]
    pub caller: Signer<'info>,
    /// CHECK: address is derived and compared in the handler.
    #[account(mut)]
    pub target: UncheckedAccount<'info>,
}

/// `kind` 0 = reserve state, 1 = position lock of `owner`.
pub fn dev_close_legacy(ctx: Context<DevCloseLegacy>, kind: u8, owner: Pubkey) -> Result<()> {
    #[cfg(feature = "devnet")]
    {
        let (expected, legacy_len) = match kind {
            0 => (Pubkey::find_program_address(&[RESERVE_STATE_SEED.as_bytes()], &crate::ID).0, 81usize),
            1 => (Pubkey::find_program_address(&[POSITION_LOCK_SEED.as_bytes(), owner.as_ref()], &crate::ID).0, 73usize),
            _ => return err!(ErrorCode::NotApproved),
        };
        let target = ctx.accounts.target.to_account_info();
        require_keys_eq!(target.key(), expected, ErrorCode::InvalidOwner);
        require_keys_eq!(*target.owner, crate::ID, ErrorCode::InvalidOwner);
        require!(target.data_len() == legacy_len, ErrorCode::NotApproved);
        let lamports = target.lamports();
        **target.lamports.borrow_mut() = 0;
        **ctx.accounts.caller.to_account_info().lamports.borrow_mut() += lamports;
        target.assign(&anchor_lang::system_program::ID);
        target.resize(0)?;
        return Ok(());
    }
    #[cfg(not(feature = "devnet"))]
    {
        let _ = (ctx, kind, owner);
        err!(ErrorCode::NotApproved)
    }
}
