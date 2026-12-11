use crate::error::ErrorCode;
use crate::instructions::sell_with_refund::{
    check_pool_accounts, fresh_twap, market_value, registered_fair,
};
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
}

pub fn register_position(ctx: Context<RegisterPosition>) -> Result<()> {
    let user = &ctx.accounts.user_stake_info;
    require!(user.base_lxr_holdings > 0 && user.total_staked_sol > 0, ErrorCode::InvalidSellAmount);
    require!(user.blacklisted_sol == 0, ErrorCode::UserBlacklisted);

    let lock = &mut ctx.accounts.position_lock;
    let unchanged = lock.owner == ctx.accounts.owner.key()
        && lock.locked_base == user.base_lxr_holdings
        && lock.locked_sol == user.total_staked_sol;
    if unchanged {
        return Ok(());
    }

    let pool = PoolState::try_deserialize(&mut &ctx.accounts.pool_state.data.borrow()[..])?;
    check_pool_accounts(
        &pool,
        &ctx.accounts.token_0_vault.key(),
        &ctx.accounts.token_1_vault.key(),
        &ctx.accounts.observation_state.key(),
    )?;
    let now = Clock::get()?.unix_timestamp;
    let twap = fresh_twap(&ctx.accounts.observation_state, &ctx.accounts.pool_state.key(), now)?;
    let value = market_value(
        user.base_lxr_holdings,
        ctx.accounts.token_0_vault.amount,
        ctx.accounts.token_1_vault.amount,
        twap,
    )?;

    lock.owner = ctx.accounts.owner.key();
    lock.bump = ctx.bumps.position_lock;
    lock.locked_base = user.base_lxr_holdings;
    lock.locked_sol = user.total_staked_sol;
    lock.fair_sol = registered_fair(user.total_staked_sol, value);
    lock.registered_at = now;
    Ok(())
}
