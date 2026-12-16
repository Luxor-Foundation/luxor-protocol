use crate::constants::*;
use crate::error::ErrorCode;
use crate::instructions::sell_with_refund::{check_pool_accounts, fresh_twap};
use crate::states::*;
use crate::utils::{create_stake_owned_account, transfer_from_pool_vault_to_user};
use crate::AUTH_SEED;
use crate::PRECISION;
use crate::STAKE_ACCOUNT_SEED;
use crate::STAKE_SPLIT_ACCOUNT_SEED;
use anchor_lang::prelude::*;
use anchor_lang::solana_program;
use anchor_lang::solana_program::instruction::Instruction;
use anchor_lang::solana_program::program::{invoke, invoke_signed};
use crate::sp::stake;
use crate::sp::stake::instruction as stake_ix;
use crate::sp::stake::state::StakeStateV2;
use crate::sp::sysvar;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::spl_token::{self, instruction::sync_native};
use anchor_spl::token::Token;
use anchor_spl::token_interface::{Mint, TokenAccount};
use std::mem::size_of;


/// Autonomous buyback of LXR with the staking rewards. **Anyone can call it** (no admin).
///
/// A small state machine, one step per call (driven by the split stake account):
/// 1. **Split**: decide how the unspent rewards are divided (see `plan_buyback`), split the part
///    that leaves the stake off the main stake. 20 % of the users' rewards stay staked as the
///    *fee principal*. The share earned by the fee principal itself is paid to the treasury
///    contributors in SOL, the rest buys LXR for the stakers.
/// 2. **Deactivate** the split account (separate transaction).
/// 3. **Withdraw and swap** after the cooldown: SOL goes to the program's own WSOL account, the
///    contributors' part to the provider vault, the rest is swapped for LXR on Raydium with a
///    TWAP price floor and at most 4 % of the pool's SOL reserve per swap (the rest waits in the
///    program's WSOL account for the next cycle). LXR go to the reward vault.
/// The caller pays the split account's rent in step 1 and gets it back in step 3 (a small tip).
#[derive(Accounts)]
pub struct Buyback<'info> {
    /// Anyone. Pays fees and the split account's rent, receives that rent back in step 3.
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,

    #[account(mut, address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,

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
        seeds = [BUYBACK_PLAN_SEED.as_bytes()],
        bump,
        space = BuybackPlan::LEN,
    )]
    pub buyback_plan: Box<Account<'info, BuybackPlan>>,

    /// CHECK: main stake PDA (owned by the Stake program).
    #[account(mut, seeds = [STAKE_ACCOUNT_SEED.as_bytes()], bump)]
    pub stake_pda: UncheckedAccount<'info>,

    /// CHECK: transient split stake of this cycle.
    #[account(
        mut,
        seeds = [STAKE_SPLIT_ACCOUNT_SEED.as_bytes(), &stake_info.buyback_count.to_le_bytes()],
        bump
    )]
    pub stake_split_pda: UncheckedAccount<'info>,

    /// CHECK: program authority PDA (stake authority, owner of the temporary token accounts).
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,

    #[account(mut, address = global_config.lxr_reward_vault)]
    pub luxor_reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// WSOL vault that holds the contributors' SOL until they claim it.
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [PROVIDER_VAULT_SEED.as_bytes()],
        bump,
        token::mint = vault_0_mint,
        token::authority = authority,
        token::token_program = token_program,
    )]
    pub provider_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// The program's own WSOL account: receives the withdrawn rewards and is the swap input.
    #[account(
        init_if_needed,
        payer = owner,
        associated_token::mint = vault_0_mint,
        associated_token::authority = authority,
        associated_token::token_program = token_program,
    )]
    pub token_0_account: Box<InterfaceAccount<'info, TokenAccount>>,

    /// The program's own LXR account: receives the swap output.
    #[account(
        init_if_needed,
        payer = owner,
        associated_token::mint = vault_1_mint,
        associated_token::authority = authority,
        associated_token::token_program = token_program,
    )]
    pub token_1_account: Box<InterfaceAccount<'info, TokenAccount>>,

    #[account(mut)]
    pub token_0_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut)]
    pub token_1_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    #[account(address = token_0_vault.mint)]
    pub vault_0_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(address = token_1_vault.mint)]
    pub vault_1_mint: Box<InterfaceAccount<'info, Mint>>,

    /// CHECK: Raydium pool, address pinned.
    #[account(mut, address = crate::luxor_pool_state::id())]
    pub pool_state: UncheckedAccount<'info>,

    /// CHECK: Raydium vault authority PDA, address pinned.
    #[account(address = crate::vault_and_lp_mint_auth::id())]
    pub raydium_authority: UncheckedAccount<'info>,

    /// CHECK: pinned to `pool_state.amm_config` in the handler.
    pub amm_config: UncheckedAccount<'info>,

    /// CHECK: pinned to `pool_state.observation_key`, owner pinned to Raydium.
    #[account(mut, owner = crate::raydium_cpmm::id() @ ErrorCode::InvalidPoolAccount)]
    pub observation_state: UncheckedAccount<'info>,

    /// CHECK: Raydium CPMM program, address pinned.
    #[account(address = crate::raydium_cpmm::id())]
    pub raydium_cpmm_program: UncheckedAccount<'info>,

    /// CHECK: Stake program.
    #[account(address = stake::program::ID)]
    pub stake_program: UncheckedAccount<'info>,
    /// CHECK: sysvar.
    #[account(address = sysvar::clock::ID)]
    pub clock: UncheckedAccount<'info>,
    /// CHECK: sysvar.
    #[account(address = sysvar::stake_history::ID)]
    pub stake_history: UncheckedAccount<'info>,
    /// CHECK: stake config.
    #[account(address = crate::sp::stake::config::ID)]
    pub stake_config: UncheckedAccount<'info>,

    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [BONUS_STATE_SEED.as_bytes()],
        bump,
        space = BonusState::LEN,
    )]
    pub bonus_state: Box<Account<'info, BonusState>>,
    /// CHECK: the reserve bookkeeping (read only: how much stake has no owner); may not exist yet.
    #[account(seeds = [RESERVE_STATE_SEED.as_bytes()], bump)]
    pub reserve_state: UncheckedAccount<'info>,
}

pub fn buyback(mut ctx: Context<Buyback>) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let block_timestamp = now as u64;
    let space = size_of::<StakeStateV2>();
    let min_rent = Rent::get()?.minimum_balance(space);
    require!(min_rent > 0, ErrorCode::InsufficientRent);

    // Pin the pool accounts and mints for every step (the provider vault is created with these mints).
    require_keys_eq!(ctx.accounts.vault_0_mint.key(), anchor_spl::token::spl_token::native_mint::ID, ErrorCode::InvalidPoolAccount);
    require_keys_eq!(ctx.accounts.vault_1_mint.key(), crate::luxor_mint::id(), ErrorCode::InvalidPoolAccount);
    {
        let pool = PoolState::try_deserialize(&mut &ctx.accounts.pool_state.data.borrow()[..])?;
        check_pool_accounts(&pool, &ctx.accounts.token_0_vault.key(), &ctx.accounts.token_1_vault.key(), &ctx.accounts.observation_state.key())?;
        require_keys_eq!(pool.amm_config, ctx.accounts.amm_config.key(), ErrorCode::InvalidPoolAccount);
    }

    ctx.accounts.treasury_pool.ensure_init(ctx.bumps.treasury_pool);
    ctx.accounts.buyback_plan.bump = ctx.bumps.buyback_plan;

    // --- Book rewards that accrued on the main stake ---
    {
        let stake_info = &mut ctx.accounts.stake_info;
        if ctx.accounts.stake_pda.lamports() > stake_info.last_tracked_sol_balance {
            let accrued = ctx.accounts.stake_pda.lamports() - stake_info.last_tracked_sol_balance;
            stake_info.total_sol_rewards_accrued =
                stake_info.total_sol_rewards_accrued.checked_add(accrued).ok_or(ErrorCode::MathOverflow)?;
            stake_info.last_tracked_sol_balance = ctx.accounts.stake_pda.lamports();
        }
    }

    let auth_seeds: &[&[u8]] = &[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]];
    let authority_ai = ctx.accounts.authority.to_account_info();
    let clock_ai = ctx.accounts.clock.to_account_info();
    let stake_history_ai = ctx.accounts.stake_history.to_account_info();
    let stake_config_ai = ctx.accounts.stake_config.to_account_info();
    let split_ai = ctx.accounts.stake_split_pda.to_account_info();
    let sys_ai = ctx.accounts.system_program.to_account_info();

    // ===================== STEP 1: split =====================
    if *ctx.accounts.stake_split_pda.owner == ctx.accounts.system_program.key() {
        // WSOL left over from an earlier cycle (the pool takes only a slice per swap): swap it first.
        if ctx.accounts.token_0_account.amount >= MIN_CARRY_SWAP && !ctx.accounts.stake_info.buyback_requested {
            let (sol, lxr) = swap_and_index(&mut ctx, now)?;
            emit!(BuybackExecuted { sol_amount: sol, lxr_bought: lxr, fee_to_treasury: 0 });
            return Ok(());
        }
        require!(!ctx.accounts.stake_info.buyback_requested, ErrorCode::BuybackAlreadyRequested);
        let avail = ctx
            .accounts
            .stake_info
            .total_sol_rewards_accrued
            .checked_sub(ctx.accounts.stake_info.total_sol_used_for_buyback)
            .ok_or(ErrorCode::MathOverflow)?;
        let plan = plan_buyback(
            avail,
            ctx.accounts.stake_info.total_staked_sol,
            ctx.accounts.treasury_pool.fee_principal,
            ctx.accounts.treasury_pool.contributed_total > 0,
        )
        .ok_or(ErrorCode::BuybackTooSmall)?;
        if let StakeStateV2::Stake(_, st, _) = crate::instructions::load_stake_state(&ctx.accounts.stake_pda.to_account_info())? {
            require!(
                st.delegation.stake >= plan.withdraw.saturating_add(MIN_STAKE_SPLIT),
                ErrorCode::StakeTooSmallForSplit
            );
        }
        msg!("Buyback step 1: rewards {} -> withdraw {} (providers {}), stay staked {}", avail, plan.withdraw, plan.provider_part, plan.fee_new);

        let split_seeds: &[&[u8]] = &[
            STAKE_SPLIT_ACCOUNT_SEED.as_bytes(),
            &ctx.accounts.stake_info.buyback_count.to_le_bytes(),
            &[ctx.bumps.stake_split_pda],
        ];
        create_stake_owned_account(&ctx.accounts.owner.to_account_info(), &split_ai, &sys_ai, split_seeds, space as u64, min_rent)?;
        let split_ix = &stake_ix::split(
            &ctx.accounts.stake_pda.key(),
            &ctx.accounts.authority.key(),
            plan.withdraw,
            &ctx.accounts.stake_split_pda.key(),
        )[2];
        invoke_signed(
            split_ix,
            &[ctx.accounts.stake_pda.to_account_info(), split_ai.clone(), authority_ai.clone()],
            &[auth_seeds],
        )?;

        let p = &mut ctx.accounts.buyback_plan;
        p.active = true;
        p.withdraw = plan.withdraw;
        p.provider_part = plan.provider_part;
        p.fee_new = plan.fee_new;
        let pool = &mut ctx.accounts.treasury_pool;
        pool.fee_principal = pool.fee_principal.checked_add(plan.fee_new).ok_or(ErrorCode::MathOverflow)?;
        pool.cycle_active = true;
        let stake_info = &mut ctx.accounts.stake_info;
        stake_info.total_sol_used_for_buyback = stake_info
            .total_sol_used_for_buyback
            .checked_add(avail)
            .ok_or(ErrorCode::MathOverflow)?;
        stake_info.buyback_requested = true;
        stake_info.last_tracked_sol_balance = ctx.accounts.stake_pda.lamports();
        stake_info.last_update_timestamp = block_timestamp;
        return Ok(());
    }

    require_keys_eq!(*ctx.accounts.stake_split_pda.owner, ctx.accounts.stake_program.key(), ErrorCode::InvalidSplitState);
    require!(ctx.accounts.stake_info.buyback_requested && ctx.accounts.buyback_plan.active, ErrorCode::NoBuybackRequested);

    let current_epoch = Clock::get()?.epoch;
    if let StakeStateV2::Stake(_, st, _) = crate::instructions::load_stake_state(&split_ai)? {
        // ===================== STEP 2: deactivate =====================
        if st.delegation.deactivation_epoch == u64::MAX {
            invoke_signed(
                &stake_ix::deactivate_stake(&ctx.accounts.stake_split_pda.key(), &ctx.accounts.authority.key()),
                &[split_ai.clone(), clock_ai.clone(), authority_ai.clone()],
                &[auth_seeds],
            )?;
            ctx.accounts.stake_info.last_update_timestamp = block_timestamp;
            return Ok(());
        }
        require!(current_epoch > st.delegation.deactivation_epoch, ErrorCode::CooldownInProgress);
    }

    // ===================== STEP 3: withdraw, pay contributors, swap =====================
    let pool = PoolState::try_deserialize(&mut &ctx.accounts.pool_state.data.borrow()[..])?;
    check_pool_accounts(
        &pool,
        &ctx.accounts.token_0_vault.key(),
        &ctx.accounts.token_1_vault.key(),
        &ctx.accounts.observation_state.key(),
    )?;
    require_keys_eq!(pool.amm_config, ctx.accounts.amm_config.key(), ErrorCode::InvalidPoolAccount);

    let withdraw_total = ctx.accounts.stake_split_pda.lamports().checked_sub(min_rent).ok_or(ErrorCode::MathOverflow)?;
    require!(withdraw_total >= ctx.accounts.buyback_plan.withdraw, ErrorCode::InvalidSplitState);
    let token0_ai = ctx.accounts.token_0_account.to_account_info();
    // piece (plus any rewards the piece earned while cooling down) to the program's WSOL account
    invoke_signed(
        &stake_ix::withdraw(&ctx.accounts.stake_split_pda.key(), &ctx.accounts.authority.key(), &token0_ai.key(), withdraw_total, None),
        &[split_ai.clone(), token0_ai.clone(), clock_ai.clone(), stake_history_ai.clone(), stake_config_ai.clone(), authority_ai.clone()],
        &[auth_seeds],
    )?;
    invoke(
        &sync_native(&spl_token::id(), &token0_ai.key())?,
        &[token0_ai.clone(), ctx.accounts.token_program.to_account_info()],
    )?;
    // rent back to the caller (tip for finishing the cycle)
    let owner_ai = ctx.accounts.owner.to_account_info();
    invoke_signed(
        &stake_ix::withdraw(&ctx.accounts.stake_split_pda.key(), &ctx.accounts.authority.key(), &owner_ai.key(), ctx.accounts.stake_split_pda.lamports(), None),
        &[split_ai.clone(), owner_ai.clone(), clock_ai.clone(), stake_history_ai.clone(), stake_config_ai.clone(), authority_ai.clone()],
        &[auth_seeds],
    )?;
    ctx.accounts.token_0_account.reload()?;

    // --- contributors' part, in SOL ---
    let mut provider_paid = 0u64;
    let provider_part = ctx.accounts.buyback_plan.provider_part;
    if provider_part > 0 && ctx.accounts.treasury_pool.contributed_total > 0 {
        transfer_from_pool_vault_to_user(
            authority_ai.clone(),
            token0_ai.clone(),
            ctx.accounts.provider_vault.to_account_info(),
            ctx.accounts.vault_0_mint.to_account_info(),
            ctx.accounts.token_program.to_account_info(),
            provider_part,
            ctx.accounts.vault_0_mint.decimals,
            &[auth_seeds],
        )?;
        let tp = &mut ctx.accounts.treasury_pool;
        tp.provider_reward_index = tp
            .provider_reward_index
            .checked_add((provider_part as u128).checked_mul(POOL_SCALE).ok_or(ErrorCode::MathOverflow)? / tp.contributed_total as u128)
            .ok_or(ErrorCode::MathOverflow)?;
        tp.total_provider_paid = tp.total_provider_paid.checked_add(provider_part).ok_or(ErrorCode::MathOverflow)?;
        provider_paid = provider_part;
    }
    ctx.accounts.token_0_account.reload()?;

    ctx.accounts.treasury_pool.cycle_active = false;
    let (amount_in, lxr_bought) = swap_and_index(&mut ctx, now)?;
    let stake_info = &mut ctx.accounts.stake_info;
    stake_info.buyback_requested = false;
    stake_info.buyback_count = stake_info.buyback_count.checked_add(1).ok_or(ErrorCode::MathOverflow)?;
    stake_info.last_update_timestamp = block_timestamp;
    let plan = &mut ctx.accounts.buyback_plan;
    let fee_new = plan.fee_new;
    plan.active = false;

    emit!(BuybackExecuted { sol_amount: amount_in + provider_paid, lxr_bought, fee_to_treasury: fee_new });
    Ok(())
}

/// Shares in the buyback divisor that nobody holds: the orphan principal without the part whose
/// shares were handed to voters. No reserve account yet = nothing.
fn ownerless_shares(reserve: &UncheckedAccount) -> u64 {
    if *reserve.owner != crate::ID {
        return 0;
    }
    let Ok(d) = reserve.try_borrow_data() else { return 0 };
    ReserveState::try_deserialize(&mut &d[..]).map_or(0, |r| r.orphan_principal.saturating_sub(r.divisor_exempt))
}

/// Smallest WSOL balance in the program's account that is worth a swap on its own.
const MIN_CARRY_SWAP: u64 = 10_000_000; // 0.01 SOL

/// Swaps WSOL from the program's own account for LXR on Raydium and credits the stakers' reward
/// index. Price floor from the TWAP, at most `BUYBACK_MAX_POOL_BPS` of the pool's SOL reserve per
/// call. Returns (SOL swapped, LXR bought).
fn swap_and_index(ctx: &mut Context<Buyback>, now: i64) -> Result<(u64, u64)> {
    let block_timestamp = now as u64;
    let auth_seeds: &[&[u8]] = &[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]];
    let authority_ai = ctx.accounts.authority.to_account_info();
    let cap = (ctx.accounts.token_0_vault.amount as u128 * BUYBACK_MAX_POOL_BPS / BPS_DENOMINATOR) as u64;
    let amount_in = ctx.accounts.token_0_account.amount.min(cap);
    require_gt!(amount_in, 0, ErrorCode::BuybackTooSmall);
    let twap = fresh_twap(&ctx.accounts.observation_state, &ctx.accounts.pool_state.key(), now)?;
    require_gt!(twap, 0, ErrorCode::OracleNotReady);
    // Expected LXR including the swap's own price impact: reserves are rebuilt from the pool's
    // constant product k and the TWAP price (r0 = sqrt(k * price), r1 = k / r0), so a price push
    // right now cannot lower the floor.
    let k = (ctx.accounts.token_0_vault.amount as u128) * (ctx.accounts.token_1_vault.amount as u128);
    let r0 = isqrt((k as u128).checked_mul(twap).ok_or(ErrorCode::MathOverflow)? >> 32).max(1);
    let r1 = k / r0;
    let a_net = amount_in as u128 * POOL_FEE_NUM / POOL_FEE_DEN;
    let expected = a_net * r1 / (r0 + a_net);
    let min_out = u64::try_from(expected * (BPS_DENOMINATOR - BUYBACK_DEVIATION_BPS) / BPS_DENOMINATOR).map_err(|_| error!(ErrorCode::MathOverflow))?;
    require_gt!(min_out, 0, ErrorCode::OracleNotReady);

    let lxr_before = ctx.accounts.token_1_account.amount;
    let mut data = crate::sp::hash::hash(b"global:swap_base_input").to_bytes()[..8].to_vec();
    data.extend(amount_in.to_le_bytes());
    data.extend(min_out.to_le_bytes()); // Borsh of two u64 values
    let metas = vec![
        AccountMeta::new_readonly(ctx.accounts.authority.key(), true),
        AccountMeta::new_readonly(ctx.accounts.raydium_authority.key(), false),
        AccountMeta::new_readonly(ctx.accounts.amm_config.key(), false),
        AccountMeta::new(ctx.accounts.pool_state.key(), false),
        AccountMeta::new(ctx.accounts.token_0_account.key(), false),
        AccountMeta::new(ctx.accounts.token_1_account.key(), false),
        AccountMeta::new(ctx.accounts.token_0_vault.key(), false),
        AccountMeta::new(ctx.accounts.token_1_vault.key(), false),
        AccountMeta::new_readonly(ctx.accounts.token_program.key(), false),
        AccountMeta::new_readonly(ctx.accounts.token_program.key(), false),
        AccountMeta::new_readonly(ctx.accounts.vault_0_mint.key(), false),
        AccountMeta::new_readonly(ctx.accounts.vault_1_mint.key(), false),
        AccountMeta::new(ctx.accounts.observation_state.key(), false),
    ];
    let infos = vec![
        authority_ai.clone(),
        ctx.accounts.raydium_authority.to_account_info(),
        ctx.accounts.amm_config.to_account_info(),
        ctx.accounts.pool_state.to_account_info(),
        ctx.accounts.token_0_account.to_account_info(),
        ctx.accounts.token_1_account.to_account_info(),
        ctx.accounts.token_0_vault.to_account_info(),
        ctx.accounts.token_1_vault.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        ctx.accounts.vault_0_mint.to_account_info(),
        ctx.accounts.vault_1_mint.to_account_info(),
        ctx.accounts.observation_state.to_account_info(),
        ctx.accounts.raydium_cpmm_program.to_account_info(),
    ];
    invoke_signed(&Instruction { program_id: crate::raydium_cpmm::id(), accounts: metas, data }, &infos, &[auth_seeds])?;

    ctx.accounts.token_1_account.reload()?;
    let lxr_bought = ctx.accounts.token_1_account.amount.checked_sub(lxr_before).ok_or(ErrorCode::MathOverflow)?;
    require_gte!(lxr_bought, min_out, ErrorCode::PriceBelowOracleFloor);

    transfer_from_pool_vault_to_user(
        authority_ai.clone(),
        ctx.accounts.token_1_account.to_account_info(),
        ctx.accounts.luxor_reward_vault.to_account_info(),
        ctx.accounts.vault_1_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        lxr_bought,
        ctx.accounts.vault_1_mint.decimals,
        &[auth_seeds],
    )?;

    // --- reward index for the stakers ---
    let stake_info = &mut ctx.accounts.stake_info;
    require_gt!(stake_info.total_staked_sol, 0, ErrorCode::MathOverflow);
    stake_info.total_luxor_rewards_accrued = stake_info.total_luxor_rewards_accrued.checked_add(lxr_bought).ok_or(ErrorCode::MathOverflow)?;
    stake_info.last_buyback_timestamp = block_timestamp;
    stake_info.reward_per_token_lxr_stored = stake_info
        .reward_per_token_lxr_stored
        .checked_add((lxr_bought as u128).checked_mul(PRECISION).ok_or(ErrorCode::MathOverflow)? / stake_info.total_staked_sol as u128)
        .ok_or(ErrorCode::MathOverflow)?;
    stake_info.last_update_timestamp = block_timestamp;
    let divisor = stake_info.total_staked_sol;

    // the part of this swap that belongs to stake without an owner goes to the bonus positions
    let orphan_shares = ownerless_shares(&ctx.accounts.reserve_state);
    ctx.accounts.bonus_state.bump = ctx.bumps.bonus_state;
    ctx.accounts.bonus_state.fund(lxr_bought, orphan_shares, divisor)?;

    Ok((amount_in, lxr_bought))
}

pub const POOL_FEE_NUM: u128 = 9975;
pub const POOL_FEE_DEN: u128 = 10_000;

/// Integer square root (Newton).
pub fn isqrt(n: u128) -> u128 {
    if n < 2 {
        return n;
    }
    let mut x = n;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + n / x) / 2;
    }
    x
}
