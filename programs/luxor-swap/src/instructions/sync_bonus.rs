use crate::states::*;
use anchor_lang::prelude::*;

/// Brings a wallet's bonus weight up to date. **Anyone can call it** for any position; it only ever
/// sets the weight the position is entitled to and books what the previous weight earned. Needed once
/// for positions that existed before the bonus was introduced (purchases, sales, takeovers and reward
/// collection keep the weight current by themselves).
#[derive(Accounts)]
pub struct SyncBonus<'info> {
    #[account(mut)]
    pub payer: Signer<'info>,
    /// CHECK: only its address is used.
    pub target: UncheckedAccount<'info>,
    #[account(
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), target.key().as_ref()],
        bump = user_stake_info.bump,
        constraint = user_stake_info.owner == target.key() @ crate::error::ErrorCode::InvalidOwner,
    )]
    pub user_stake_info: Box<Account<'info, UserStakeInfo>>,
    #[account(
        init_if_needed,
        payer = payer,
        seeds = [SHARE_ADJUST_SEED.as_bytes(), target.key().as_ref()],
        bump,
        space = ShareAdjust::LEN,
    )]
    pub share_adjust: Box<Account<'info, ShareAdjust>>,
    #[account(
        init_if_needed,
        payer = payer,
        seeds = [BONUS_STATE_SEED.as_bytes()],
        bump,
        space = BonusState::LEN,
    )]
    pub bonus_state: Box<Account<'info, BonusState>>,
    #[account(
        init_if_needed,
        payer = payer,
        seeds = [BONUS_POSITION_SEED.as_bytes(), target.key().as_ref()],
        bump,
        space = BonusPosition::LEN,
    )]
    pub bonus_position: Box<Account<'info, BonusPosition>>,
    pub system_program: Program<'info, System>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

pub fn sync_bonus(ctx: Context<SyncBonus>) -> Result<()> {
    let user = &ctx.accounts.user_stake_info;
    ctx.accounts.share_adjust.owner = ctx.accounts.target.key();
    ctx.accounts.share_adjust.bump = ctx.bumps.share_adjust;
    let shares = ctx.accounts.share_adjust.effective_shares(user.total_staked_sol);
    let weight = bonus_weight(user.total_staked_sol, user.base_lxr_holdings, shares, user.blacklisted_sol);
    ctx.accounts.bonus_state.bump = ctx.bumps.bonus_state;
    ctx.accounts.bonus_position.init(ctx.accounts.target.key(), ctx.bumps.bonus_position);
    ctx.accounts.bonus_position.set_weight(&mut ctx.accounts.bonus_state, weight)?;
    crate::utils::charge_service_fee(
        &ctx.accounts.payer.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        0,
    )?;
    Ok(())
}
