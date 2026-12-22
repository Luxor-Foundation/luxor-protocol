use crate::constants::*;
use crate::error::ErrorCode;
use crate::states::*;
use crate::PRECISION;
use anchor_lang::prelude::*;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token_interface::{Mint, TokenAccount, TokenInterface};
use crate::instructions::sell_with_refund::{check_pool_accounts, fresh_twap};
use crate::utils::transfer_from_pool_vault_to_user;

/// One-time handover of the old admin stake account (the shares of blacklisted users) so that the
/// protocol can work without an admin:
/// - `ADMIN_STAKE_TO_RESERVE` of the shares become orphan principal and reserve debt (the normal
///   `refill_reserve` then moves that stake into the refund reserve),
/// - the rest is booked like a purchase at the pool price for the wallet that owns the admin stake
///   account: that SOL becomes its deposit, it receives the matching LXR from the treasury vault
///   (pool price, the higher of spot and TWAP, so never more LXR than the market gives) and all of
///   that SOL is refundable (the stake was paid in full, no protocol premium); the usual holding
///   lock (`LOCK_SECS`) starts,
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

    /// Refund snapshot of the wallet (a position from before the upgrade gets `legacy_fair` first).
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [POSITION_LOCK_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        space = PositionLock::LEN,
    )]
    pub position_lock: Box<Account<'info, PositionLock>>,

    /// Treasury vault the LXR come from.
    #[account(mut, address = global_config.lxr_treasury_vault)]
    pub luxor_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// Contributors' claims shrink as LXR leave the treasury vault (as in `purchase`).
    #[account(init_if_needed, payer = owner, seeds = [TREASURY_POOL_SEED.as_bytes()], bump, space = TreasuryPool::LEN)]
    pub treasury_pool: Box<Account<'info, TreasuryPool>>,
    /// CHECK: program authority PDA (signs the vault transfer).
    #[account(seeds = [crate::AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,
    #[account(address = crate::luxor_mint::id())]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        init_if_needed,
        payer = owner,
        associated_token::mint = luxor_mint,
        associated_token::authority = owner,
        associated_token::token_program = token_program,
    )]
    pub owner_lxr_token: Box<InterfaceAccount<'info, TokenAccount>>,

    /// CHECK: the pinned LXR/SOL pool (price of the LXR).
    #[account(address = crate::luxor_pool_state::id())]
    pub pool_state: UncheckedAccount<'info>,
    pub token_0_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    pub token_1_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: oracle of the pool (checked against the pool state).
    #[account(owner = crate::raydium_cpmm::id() @ ErrorCode::InvalidPoolAccount)]
    pub observation_state: UncheckedAccount<'info>,

    pub token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
}

/// LXR worth `sol` at the pool: the higher of spot and TWAP price, i.e. the fewer LXR.
pub fn lxr_for_sol(sol: u64, vault_sol: u64, vault_lxr: u64, twap_x32: u128) -> Result<u64> {
    require!(vault_sol > 0 && twap_x32 > 0, ErrorCode::OracleNotReady);
    let spot = (sol as u128).checked_mul(vault_lxr as u128).ok_or(ErrorCode::MathOverflow)? / (vault_sol as u128);
    let twap = ((sol as u128) << 32) / twap_x32;
    u64::try_from(spot.min(twap)).map_err(|_| error!(ErrorCode::MathOverflow))
}

pub fn claim_admin_stake(ctx: Context<ClaimAdminStake>) -> Result<()> {
    // price of the LXR the wallet receives for its part (pinned pool, fresh oracle)
    let pool = PoolState::try_deserialize(&mut &ctx.accounts.pool_state.data.borrow()[..])?;
    check_pool_accounts(&pool, &ctx.accounts.token_0_vault.key(), &ctx.accounts.token_1_vault.key(), &ctx.accounts.observation_state.key())?;
    let now = Clock::get()?.unix_timestamp;
    let twap = fresh_twap(&ctx.accounts.observation_state, &ctx.accounts.pool_state.key(), now)?;
    let (vault_sol, vault_lxr) = (ctx.accounts.token_0_vault.amount, ctx.accounts.token_1_vault.amount);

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
    // the wallet's part becomes its deposit, with LXR from the treasury at the pool price, fully refundable
    let lxr = lxr_for_sol(to_wallet, vault_sol, vault_lxr, twap)?;
    require_gte!(ctx.accounts.luxor_vault.amount, lxr, ErrorCode::InsufficientLxr);
    let before = (user.base_lxr_holdings, user.total_staked_sol);
    user.total_staked_sol = user.total_staked_sol.checked_add(to_wallet).ok_or(ErrorCode::MathOverflow)?;
    user.base_lxr_holdings = user.base_lxr_holdings.checked_add(lxr).ok_or(ErrorCode::MathOverflow)?;
    let after = (user.base_lxr_holdings, user.total_staked_sol);
    ctx.accounts.position_lock.after_purchase(ctx.accounts.owner.key(), ctx.bumps.position_lock, before, after, to_wallet, now)?;
    admin.total_staked_sol = 0;
    admin.lxr_rewards_pending = 0;
    admin.lxr_reward_per_token_completed = idx;

    let rs = &mut ctx.accounts.reserve_state;
    rs.bump = ctx.bumps.reserve_state;
    rs.orphan_principal = rs.orphan_principal.checked_add(to_reserve).ok_or(ErrorCode::MathOverflow)?;
    rs.reserve_debt = rs.reserve_debt.checked_add(to_reserve).ok_or(ErrorCode::MathOverflow)?;

    ctx.accounts.treasury_pool.ensure_init(ctx.bumps.treasury_pool);
    ctx.accounts.treasury_pool.on_lxr_sold(lxr, ctx.accounts.luxor_vault.amount);
    transfer_from_pool_vault_to_user(
        ctx.accounts.authority.to_account_info(),
        ctx.accounts.luxor_vault.to_account_info(),
        ctx.accounts.owner_lxr_token.to_account_info(),
        ctx.accounts.luxor_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        lxr,
        ctx.accounts.luxor_mint.decimals,
        &[&[crate::AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
    )?;

    emit!(AdminStakeClaimed { owner: ctx.accounts.owner.key(), to_reserve, to_wallet, lxr_rewards_moved: moved_lxr, lxr_received: lxr });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lxr_for_sol_takes_the_higher_price() {
        // pool 40 SOL / 1,000,000 LXR: spot 25,000 LXR per SOL
        let (sol, lxr) = (40_000_000_000u64, 1_000_000_000_000u64);
        // TWAP is the price of 1 LXR in SOL (x32): 40 / 1,000,000
        let twap = ((sol as u128) << 32) / (lxr as u128);
        let got = lxr_for_sol(1_000_000_000, sol, lxr, twap).unwrap();
        assert!(got.abs_diff(25_000_000_000) < 1_000, "{got}");
        // TWAP twice as high: half the LXR
        let got2 = lxr_for_sol(1_000_000_000, sol, lxr, twap * 2).unwrap();
        assert!(got2.abs_diff(12_500_000_000) < 1_000, "{got2}");
        assert!(lxr_for_sol(1, 0, lxr, twap).is_err());
    }
}
