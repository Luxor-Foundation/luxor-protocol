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
/// - At least `MIN_CONTRIBUTION_LXR`; the vault never exceeds `MAX_LXR_TREASURY` (5 M LXR).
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
}

/// Pure eligibility rule shared by the tests: swapped SOL that is still staked.
pub fn is_active_swapper(total_staked_sol: u64, base_lxr_holdings: u64, effective_shares: u64, threshold: u64) -> bool {
    total_staked_sol >= threshold && base_lxr_holdings > 0 && effective_shares > 0
}

pub fn contribute_treasury(ctx: Context<ContributeTreasury>, amount: u64) -> Result<()> {
    require!(amount >= MIN_CONTRIBUTION_LXR, ErrorCode::ContributionTooSmall);
    let user = &ctx.accounts.user_stake_info;
    let shares = ctx.accounts.share_adjust.effective_shares(user.total_staked_sol);
    require!(
        is_active_swapper(user.total_staked_sol, user.base_lxr_holdings, shares, MIN_SWAPPED_TO_CONTRIBUTE),
        ErrorCode::NotEligible
    );
    require!(user.blacklisted_sol == 0, ErrorCode::UserBlacklisted);
    // the waiting line (returned exit LXR) goes first; a contribution only gets the room after it
    let queued = crate::instructions::exit_to_treasury::queued_lxr(&ctx.accounts.treasury_queue_vault.to_account_info());
    let room = crate::instructions::exit_to_treasury::room_after_queue(ctx.accounts.luxor_vault.amount, queued);
    require!(amount <= room, ErrorCode::TreasuryCapExceeded);

    let pool = &mut ctx.accounts.treasury_pool;
    pool.ensure_init(ctx.bumps.treasury_pool);
    require!(!pool.cycle_active, ErrorCode::CycleActive);
    let c = &mut ctx.accounts.contribution;
    if c.owner == Pubkey::default() {
        c.owner = ctx.accounts.owner.key();
        c.bump = ctx.bumps.contribution;
        c.nominal = 0;
        c.index_checkpoint = pool.provider_reward_index;
    } else {
        // settle what the old claim earned before the claim changes
        let eff = c.effective(pool.decay_factor, pool.epoch);
        let earned = (eff as u128)
            .checked_mul(pool.provider_reward_index.checked_sub(c.index_checkpoint).ok_or(ErrorCode::MathOverflow)?)
            .ok_or(ErrorCode::MathOverflow)?
            / POOL_SCALE;
        c.pending_sol = c.pending_sol.checked_add(u64::try_from(earned).map_err(|_| error!(ErrorCode::MathOverflow))?).ok_or(ErrorCode::MathOverflow)?;
        c.index_checkpoint = pool.provider_reward_index;
    }
    // new claim = what is still unsold of the old one + the new contribution, at today's factor
    let eff_now = c.effective(pool.decay_factor, pool.epoch);
    c.nominal = eff_now.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    c.entry_factor = pool.decay_factor;
    c.entry_epoch = pool.epoch;
    pool.contributed_total = pool.contributed_total.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    pool.total_contributed_ever = pool.total_contributed_ever.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;

    // LXR from the contributor into the treasury vault
    crate::utils::transfer_from_user_to_pool_vault(
        ctx.accounts.owner.to_account_info(),
        ctx.accounts.owner_lxr_token.to_account_info(),
        ctx.accounts.luxor_vault.to_account_info(),
        ctx.accounts.luxor_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        amount,
        ctx.accounts.luxor_mint.decimals,
    )?;

    emit!(TreasuryContributed {
        owner: ctx.accounts.owner.key(),
        amount,
        claim_effective: c.effective(pool.decay_factor, pool.epoch),
        contributed_total: pool.contributed_total,
    });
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
}
