use crate::error::ErrorCode;
use crate::states::*;
use crate::AUTH_SEED;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::program::{invoke, invoke_signed};
use crate::sp::stake::instruction as stake_ix;
use crate::sp::stake::state::StakeStateV2;
use crate::sp::stake;
use anchor_lang::solana_program::system_instruction;
use anchor_spl::token::spl_token::{self, instruction::sync_native};
use anchor_spl::token::Token;
use anchor_spl::token_interface::TokenAccount;
use std::mem::size_of;

/// Moves "orphan" principal (stake of users who were refunded and left) back
/// into the SOL reserve, in pieces of at least 1 SOL (the Stake program refuses
/// smaller splits from an active stake).
///
/// Anyone may call it, no admin needed: amount and destination come from the
/// on-chain `ReserveState` only. Like the buyback it is a small state machine
/// that advances one step per call (so a keeper can run it on a schedule):
///
/// 1. **Split**: needs `reserve_debt >= 1 SOL` and `orphan_principal >= 1 SOL`.
///    Splits `min(debt, orphan)` off the active main stake. The global stake
///    divisor shrinks by the same amount (the share was nobody's).
/// 2. **Deactivate** the split account (separate transaction).
/// 3. **Withdraw** after the cooldown epoch: the piece goes into the reserve
///    (WSOL vault, `sync_native`), the rent back to the caller.
///
/// The piece can never exceed the orphan principal, so no user's stake is touched.
#[derive(Accounts)]
pub struct RefillReserve<'info> {
    /// Anyone: pays the fees and the rent of the split account, gets the rent back.
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,

    #[account(mut, seeds = [RESERVE_STATE_SEED.as_bytes()], bump = reserve_state.bump)]
    pub reserve_state: Box<Account<'info, ReserveState>>,

    /// Refund queue: the money that arrives is assigned to waiting tickets first.
    #[account(init_if_needed, payer = owner, seeds = [QUEUE_STATE_SEED.as_bytes()], bump, space = QueueState::LEN)]
    pub queue_state: Box<Account<'info, QueueState>>,

    #[account(mut, address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,

    /// CHECK: PDA derivation enforced by seeds; stake authority for the CPIs.
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,

    /// CHECK: main stake account, address from the config.
    #[account(mut, address = global_config.stake_account)]
    pub stake_pda: UncheckedAccount<'info>,

    /// CHECK: transient split stake, derived from the refill counter.
    #[account(
        mut,
        seeds = [REFILL_SPLIT_SEED.as_bytes(), &reserve_state.refill_count.to_le_bytes()],
        bump
    )]
    pub stake_split_pda: UncheckedAccount<'info>,

    /// SOL reserve (WSOL).
    #[account(mut, address = global_config.sol_treasury_vault)]
    pub sol_treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// CHECK: receives the split account's rent in step 3; must be the step 1 payer
    /// (checked in the handler), so nobody can take the rent by front-running.
    #[account(mut)]
    pub rent_receiver: UncheckedAccount<'info>,

    /// CHECK: Stake program.
    #[account(address = stake::program::ID)]
    pub stake_program: UncheckedAccount<'info>,

    pub clock: Sysvar<'info, Clock>,
    pub stake_history: Sysvar<'info, StakeHistory>,

    /// CHECK: Stake config, fixed address.
    #[account(address = stake::config::ID)]
    pub stake_config: UncheckedAccount<'info>,

    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
}

pub fn refill_reserve<'info>(ctx: Context<'info, RefillReserve<'info>>) -> Result<()> {
    let space = size_of::<StakeStateV2>();
    let min_rent = Rent::get()?.minimum_balance(space);
    require!(min_rent > 0, ErrorCode::InsufficientRent);

    let auth_seeds: &[&[u8]] = &[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]];
    let authority_ai = ctx.accounts.authority.to_account_info();
    let clock_ai = ctx.accounts.clock.to_account_info();
    let stake_history_ai = ctx.accounts.stake_history.to_account_info();
    let stake_config_ai = ctx.accounts.stake_config.to_account_info();
    let split_ai = ctx.accounts.stake_split_pda.to_account_info();
    let vault_ai = ctx.accounts.sol_treasury_vault.to_account_info();

    // ===================== STEP 1: split =====================
    if *ctx.accounts.stake_split_pda.owner == ctx.accounts.system_program.key() {
        // Delegated stake of the main account (what the Stake program checks on a split).
        let delegated = match crate::instructions::load_stake_state(&ctx.accounts.stake_pda.to_account_info())? {
            StakeStateV2::Stake(_, st, _) => st.delegation.stake,
            _ => 0,
        };
        // Only unstake when it is needed: tickets are waiting for money, or the debt is at least one piece.
        require!(
            ctx.accounts.queue_state.unreleased() > 0 || ctx.accounts.reserve_state.reserve_debt >= MIN_REFILL_CHUNK,
            ErrorCode::NothingToRefill
        );
        let chunk = ctx
            .accounts
            .reserve_state
            .refill_piece(delegated, ctx.accounts.stake_info.total_staked_sol)
            .ok_or(ErrorCode::NothingToRefill)?;

        // Book rewards that accrued so far, so the re-baselining below cannot hide them.
        let stake_info = &mut ctx.accounts.stake_info;
        if ctx.accounts.stake_pda.lamports() > stake_info.last_tracked_sol_balance {
            let accrued = ctx.accounts.stake_pda.lamports() - stake_info.last_tracked_sol_balance;
            stake_info.total_sol_rewards_accrued =
                stake_info.total_sol_rewards_accrued.checked_add(accrued).ok_or(ErrorCode::MathOverflow)?;
            stake_info.last_tracked_sol_balance = ctx.accounts.stake_pda.lamports();
        }

        let split_seeds: &[&[u8]] = &[
            REFILL_SPLIT_SEED.as_bytes(),
            &ctx.accounts.reserve_state.refill_count.to_le_bytes(),
            &[ctx.bumps.stake_split_pda],
        ];
        let sys_ai = ctx.accounts.system_program.to_account_info();
        if split_ai.lamports() == 0 {
            invoke_signed(
                &system_instruction::create_account(
                    &ctx.accounts.owner.key(),
                    &ctx.accounts.stake_split_pda.key(),
                    min_rent,
                    space as u64,
                    &stake::program::ID,
                ),
                &[ctx.accounts.owner.to_account_info(), split_ai.clone(), sys_ai.clone()],
                &[split_seeds],
            )?;
        } else {
            // Somebody sent lamports to the (public) address: `create_account` would fail
            // forever. Top up the rent if needed, then allocate and assign it ourselves.
            if split_ai.lamports() < min_rent {
                invoke(
                    &system_instruction::transfer(
                        &ctx.accounts.owner.key(),
                        &ctx.accounts.stake_split_pda.key(),
                        min_rent - split_ai.lamports(),
                    ),
                    &[ctx.accounts.owner.to_account_info(), split_ai.clone(), sys_ai.clone()],
                )?;
            }
            invoke_signed(
                &system_instruction::allocate(&ctx.accounts.stake_split_pda.key(), space as u64),
                &[split_ai.clone(), sys_ai.clone()],
                &[split_seeds],
            )?;
            invoke_signed(
                &system_instruction::assign(&ctx.accounts.stake_split_pda.key(), &stake::program::ID),
                &[split_ai.clone(), sys_ai.clone()],
                &[split_seeds],
            )?;
        }
        let split_ix = &stake_ix::split(
            &ctx.accounts.stake_pda.key(),
            &ctx.accounts.authority.key(),
            chunk,
            &ctx.accounts.stake_split_pda.key(),
        )[2];
        invoke_signed(
            split_ix,
            &[ctx.accounts.stake_pda.to_account_info(), split_ai.clone(), authority_ai.clone()],
            &[auth_seeds],
        )?;

        // Bookkeeping: the piece leaves the orphan principal and the divisor of
        // the reward index (it belonged to nobody).
        let rs = &mut ctx.accounts.reserve_state;
        rs.orphan_principal = rs.orphan_principal.checked_sub(chunk).ok_or(ErrorCode::MathOverflow)?;
        // it keeps backing the waiting tickets until step 3 releases them
        rs.refill_in_transit = chunk;
        // the part that voters hold shares for stays in the divisor
        let exempt_used = chunk.min(rs.divisor_exempt);
        rs.divisor_exempt -= exempt_used;
        let divisor_cut = chunk - exempt_used;
        rs.refill_payer = ctx.accounts.owner.key();
        let stake_info = &mut ctx.accounts.stake_info;
        stake_info.total_staked_sol = stake_info.total_staked_sol.checked_sub(divisor_cut).ok_or(ErrorCode::MathOverflow)?;
        stake_info.last_tracked_sol_balance = ctx.accounts.stake_pda.lamports();
        stake_info.last_update_timestamp = Clock::get()?.unix_timestamp as u64;
        return Ok(());
    }

    // The split account must exist and belong to the Stake program.
    require_keys_eq!(*ctx.accounts.stake_split_pda.owner, ctx.accounts.stake_program.key(), ErrorCode::InvalidSplitState);
    let current_epoch = Clock::get()?.epoch;
    if let StakeStateV2::Stake(_, st, _) = crate::instructions::load_stake_state(&split_ai)? {
        // ===================== STEP 2: deactivate =====================
        if st.delegation.deactivation_epoch == u64::MAX {
            invoke_signed(
                &stake_ix::deactivate_stake(&ctx.accounts.stake_split_pda.key(), &ctx.accounts.authority.key()),
                &[split_ai.clone(), clock_ai.clone(), authority_ai.clone()],
                &[auth_seeds],
            )?;
            return Ok(());
        }
        require!(current_epoch > st.delegation.deactivation_epoch, ErrorCode::CooldownInProgress);
    }

    // ===================== STEP 3: withdraw into the reserve =====================
    let chunk = ctx.accounts.stake_split_pda.lamports().checked_sub(min_rent).ok_or(ErrorCode::MathOverflow)?;
    require_gt!(chunk, 0);
    // 3a) the piece to the WSOL reserve, then credit it as WSOL balance
    invoke_signed(
        &stake_ix::withdraw(&ctx.accounts.stake_split_pda.key(), &ctx.accounts.authority.key(), &vault_ai.key(), chunk, None),
        &[split_ai.clone(), vault_ai.clone(), clock_ai.clone(), stake_history_ai.clone(), stake_config_ai.clone(), authority_ai.clone()],
        &[auth_seeds],
    )?;
    invoke(
        &sync_native(&spl_token::id(), &vault_ai.key())?,
        &[vault_ai.clone(), ctx.accounts.token_program.to_account_info()],
    )?;
    // 3b) close the split account: the rent goes back to whoever paid it in step 1
    require_keys_eq!(ctx.accounts.rent_receiver.key(), ctx.accounts.reserve_state.refill_payer, ErrorCode::InvalidOwner);
    let owner_ai = ctx.accounts.rent_receiver.to_account_info();
    invoke_signed(
        &stake_ix::withdraw(
            &ctx.accounts.stake_split_pda.key(),
            &ctx.accounts.authority.key(),
            &owner_ai.key(),
            ctx.accounts.stake_split_pda.lamports(),
            None,
        ),
        &[split_ai.clone(), owner_ai.clone(), clock_ai.clone(), stake_history_ai.clone(), stake_config_ai.clone(), authority_ai.clone()],
        &[auth_seeds],
    )?;

    let q = &mut ctx.accounts.queue_state;
    q.bump = ctx.bumps.queue_state;
    let released = q.release(chunk);
    let rs = &mut ctx.accounts.reserve_state;
    rs.reserve_debt = rs.reserve_debt.saturating_sub(chunk);
    rs.refill_in_transit = 0;
    rs.total_refilled = rs.total_refilled.checked_add(chunk).ok_or(ErrorCode::MathOverflow)?;
    rs.refill_count = rs.refill_count.checked_add(1).ok_or(ErrorCode::MathOverflow)?;
    emit!(ReserveRefilled { amount: chunk, debt_after: rs.reserve_debt, orphan_after: rs.orphan_principal, released_to_queue: released });
    // the reserve just got money: automatic exit buyback (optional remaining accounts)
    let lxr_vault = ctx.accounts.global_config.lxr_treasury_vault;
    let sol_vault = ctx.accounts.sol_treasury_vault.to_account_info();
    crate::instructions::exit_to_treasury::auto_exit_buyback(ctx.remaining_accounts, &ctx.accounts.authority.to_account_info(), ctx.bumps.authority,
        &ctx.accounts.token_program.to_account_info(), &sol_vault, &lxr_vault, &mut ctx.accounts.reserve_state, &ctx.accounts.queue_state, ctx.program_id)?;
    Ok(())
}
