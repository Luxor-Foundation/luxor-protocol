use crate::error::ErrorCode;
use crate::states::*;
use anchor_lang::prelude::*;
use anchor_spl::token_interface::TokenAccount;

/// Registers the caller's current position for `sell_with_refund` and starts
/// the lock period. Needed for positions that were bought before the upgrade or
/// changed by the admin; positions bought with `purchase` after the upgrade are
/// registered automatically.
///
/// The refundable basis of such a position is `min(SOL paid, market value of
/// its LXR)` with the market value taken at the lower of spot and TWAP. Calling
/// it again with an unchanged position changes nothing and does not restart the
/// lock.
#[derive(Accounts)]
pub struct RegisterPosition<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), owner.key().as_ref()],
        bump = user_stake_info.bump,
        constraint = user_stake_info.owner == owner.key() @ ErrorCode::InvalidOwner,
    )]
    pub user_stake_info: Account<'info, UserStakeInfo>,

    #[account(
        init_if_needed,
        payer = owner,
        seeds = [POSITION_LOCK_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        space = PositionLock::LEN,
    )]
    pub position_lock: Account<'info, PositionLock>,

    /// CHECK: Raydium pool, address pinned.
    #[account(address = crate::luxor_pool_state::id())]
    pub pool_state: UncheckedAccount<'info>,

    pub token_0_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_1_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// CHECK: pinned to `pool_state.observation_key`, owner pinned to Raydium.
    #[account(owner = crate::raydium_cpmm::id() @ ErrorCode::InvalidPoolAccount)]
    pub observation_state: UncheckedAccount<'info>,

    pub system_program: Program<'info, System>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

/// Kept for older clients. A position from before the upgrade gets its snapshot automatically on
/// first use (`PositionLock::ensure_legacy`: `legacy_fair`, no waiting time); this does the same
/// explicitly. The pool accounts are no longer read.
pub fn register_position(ctx: Context<RegisterPosition>) -> Result<()> {
    let user = &ctx.accounts.user_stake_info;
    require!(user.base_lxr_holdings > 0 && user.total_staked_sol > 0, ErrorCode::InvalidSellAmount);
    require!(user.blacklisted_sol == 0, ErrorCode::UserBlacklisted);
    let (base, paid) = (user.base_lxr_holdings, user.total_staked_sol);
    let lock = &mut ctx.accounts.position_lock;
    lock.ensure_legacy(ctx.accounts.owner.key(), ctx.bumps.position_lock, base, paid)?;
    require!(lock.locked_base == base && lock.locked_sol == paid, ErrorCode::PositionChanged);
    crate::utils::charge_service_fee(
        &ctx.accounts.owner.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        0,
    )?;
    Ok(())
}
