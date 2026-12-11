use crate::error::ErrorCode;
use crate::states::*;
use crate::AUTH_SEED;
use crate::DEPOSIT_STAKE_ACCOUNT_SEED;
use crate::STAKE_ACCOUNT_SEED;
use anchor_lang::prelude::*;
use anchor_lang::solana_program;
use anchor_lang::solana_program::program::invoke;
use anchor_lang::solana_program::program::invoke_signed;
use crate::sp::stake;
use crate::sp::stake::instruction as stake_ix;
use crate::sp::stake::state::{Authorized, Lockup, StakeStateV2};
use anchor_lang::solana_program::system_instruction;
use crate::sp::sysvar;
use std::mem::size_of;

/// Folds newly deposited (un-delegated) SOL into the main stake so it earns, WITHOUT unstaking anything.
///
/// Swaps (`purchase`) pile their SOL up in the main stake as un-delegated excess (an active stake cannot be
/// re-delegated). The only way to add lamports to an active stake without unstaking is to delegate them as a
/// separate transient stake account and merge it once it is fully active. Every swap advances this small
/// state machine through `auto_stake_step`; this instruction does the same for anyone who wants to trigger it by
/// hand (a fallback, normally unnecessary).
#[derive(Accounts)]
pub struct StakeDeposits<'info> {
    /// Anyone: pays the fees and fronts the transient account's rent for a moment (it is paid back).
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Account<'info, GlobalConfig>,

    #[account(mut, address = global_config.stake_info)]
    pub stake_info: Account<'info, StakeInfo>,

    /// CHECK: pinned to `global_config.vote_account`.
    #[account(address = global_config.vote_account)]
    pub vote_account: UncheckedAccount<'info>,

    /// CHECK: PDA seeds ensure derivation; owned by the Stake program.
    #[account(mut, seeds = [STAKE_ACCOUNT_SEED.as_bytes()], bump)]
    pub stake_pda: UncheckedAccount<'info>,

    /// Which transient account is in use and what it received.
    #[account(init_if_needed, payer = owner, seeds = [AUTO_STAKE_STATE_SEED.as_bytes()], bump, space = AutoStakeState::LEN)]
    pub auto_stake_state: Box<Account<'info, AutoStakeState>>,

    /// CHECK: PDA `[deposit_stake, cycle]`; System-owned until created, then Stake-owned until merged.
    #[account(mut, seeds = [DEPOSIT_STAKE_ACCOUNT_SEED.as_bytes(), &auto_stake_state.cycle.to_le_bytes()], bump)]
    pub deposit_stake_pda: UncheckedAccount<'info>,

    /// CHECK: PDA derivation enforced by seeds; staker/withdrawer of every protocol stake.
    #[account(seeds = [crate::AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,

    /// CHECK: Stake program ID (CPI target).
    #[account(address = stake::program::ID)]
    pub stake_program: UncheckedAccount<'info>,

    pub clock: Sysvar<'info, Clock>,

    /// CHECK: Stake history sysvar (read lazily through the runtime, never decoded into memory).
    #[account(address = sysvar::stake_history::ID)]
    pub stake_history: UncheckedAccount<'info>,

    /// CHECK: Stake config account (fixed address), required by `delegate_stake`.
    #[account(address = crate::sp::stake::config::ID)]
    pub stake_config: UncheckedAccount<'info>,

    /// CHECK: Rent sysvar, required by the Stake `initialize` CPI.
    #[account(address = sysvar::rent::ID)]
    pub rent: UncheckedAccount<'info>,

    /// CHECK: EpochRewards sysvar account (may be missing on test validators: then "not active").
    #[account(address = sysvar::epoch_rewards::ID)]
    pub epoch_rewards: UncheckedAccount<'info>,

    pub system_program: Program<'info, System>,
}

pub fn stake_deposits(ctx: Context<StakeDeposits>) -> Result<()> {
    let stake_info = &mut ctx.accounts.stake_info;
    // book rewards that accrued on the main stake before anything moves
    if ctx.accounts.stake_pda.lamports() > stake_info.last_tracked_sol_balance {
        let accrued = ctx.accounts.stake_pda.lamports() - stake_info.last_tracked_sol_balance;
        stake_info.total_sol_rewards_accrued = stake_info.total_sol_rewards_accrued.checked_add(accrued).ok_or(ErrorCode::MathOverflow)?;
        stake_info.last_tracked_sol_balance = ctx.accounts.stake_pda.lamports();
    }
    let state = &mut ctx.accounts.auto_stake_state;
    state.bump = ctx.bumps.auto_stake_state;
    let a = AutoStakeAccounts {
        payer: &ctx.accounts.owner.to_account_info(),
        authority: &ctx.accounts.authority.to_account_info(),
        auth_bump: ctx.bumps.authority,
        stake_pda: &ctx.accounts.stake_pda.to_account_info(),
        deposit_stake_pda: &ctx.accounts.deposit_stake_pda.to_account_info(),
        deposit_bump: ctx.bumps.deposit_stake_pda,
        vote_account: &ctx.accounts.vote_account.to_account_info(),
        clock: &ctx.accounts.clock.to_account_info(),
        stake_history: &ctx.accounts.stake_history.to_account_info(),
        stake_config: &ctx.accounts.stake_config.to_account_info(),
        rent: &ctx.accounts.rent.to_account_info(),
        epoch_rewards: &ctx.accounts.epoch_rewards.to_account_info(),
        system_program: &ctx.accounts.system_program.to_account_info(),
    };
    let result = auto_stake_step(&a, state)?;
    require!(result != AutoStake::Nothing, ErrorCode::NoDepositsToStake);
    book_auto_stake(stake_info, &result, ctx.accounts.stake_pda.lamports())?;
    stake_info.last_update_timestamp = Clock::get()?.unix_timestamp as u64;
    Ok(())
}

/// Reward bookkeeping after an automatic staking step: rewards the transient stake earned before its merge are
/// booked as rewards, and the baseline follows the main stake's new balance (moved lamports are not rewards).
pub fn book_auto_stake(stake_info: &mut StakeInfo, result: &AutoStake, main_lamports: u64) -> Result<()> {
    if let AutoStake::Merged { rewards } = result {
        stake_info.total_sol_rewards_accrued = stake_info.total_sol_rewards_accrued.checked_add(*rewards).ok_or(ErrorCode::MathOverflow)?;
    }
    if *result != AutoStake::Nothing {
        stake_info.last_tracked_sol_balance = main_lamports;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Automatic version, run inside every swap (`purchase`)
// ---------------------------------------------------------------------------------------------

/// What `auto_stake_step` did.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum AutoStake {
    Nothing,
    /// A transient stake of this many lamports (including its rent) was created and delegated.
    Staked(u64),
    /// The transient stake was merged into the main stake; `rewards` is what it earned beforehand.
    Merged { rewards: u64 },
    /// The account at the current address was not ours (or not usable): the cycle was advanced.
    Abandoned,
}

/// The accounts the automatic staking step needs.
pub struct AutoStakeAccounts<'a, 'info> {
    pub payer: &'a AccountInfo<'info>,
    pub authority: &'a AccountInfo<'info>,
    pub auth_bump: u8,
    pub stake_pda: &'a AccountInfo<'info>,
    pub deposit_stake_pda: &'a AccountInfo<'info>,
    pub deposit_bump: u8,
    pub vote_account: &'a AccountInfo<'info>,
    pub clock: &'a AccountInfo<'info>,
    pub stake_history: &'a AccountInfo<'info>,
    pub stake_config: &'a AccountInfo<'info>,
    pub rent: &'a AccountInfo<'info>,
    /// The EpochRewards sysvar account (may be missing on test validators: then "not active").
    pub epoch_rewards: &'a AccountInfo<'info>,
    pub system_program: &'a AccountInfo<'info>,
}

/// Best-effort version of `stake_deposits` for the swap: when the un-delegated deposits in the main stake
/// reach the minimum delegation (1 SOL, plus the transient account's rent) they are staked right away, and the
/// earlier transient stake is merged once it is fully active. It never fails the swap because of a condition
/// it can check beforehand: it simply does nothing and a later swap tries again. A transient account that is
/// not what we created (wrong authorities, lockup, validator, already deactivating) is never merged; the cycle
/// is advanced instead, so nobody can block swaps by taking over an address.
pub fn auto_stake_step<'a, 'info>(a: &AutoStakeAccounts<'a, 'info>, state: &mut AutoStakeState) -> Result<AutoStake> {
    // The Stake program refuses stake operations while the epoch rewards are being distributed
    // (read from the account: the syscall aborts the program on validators that do not have the sysvar).
    if { use solana_sysvar::SysvarSerialize; solana_sysvar::epoch_rewards::EpochRewards::from_account_info(a.epoch_rewards) }.map(|e| e.active).unwrap_or(false) {
        return Ok(AutoStake::Nothing);
    }
    let space = size_of::<StakeStateV2>();
    let min_rent = Rent::get()?.minimum_balance(space);
    let clock = Clock::get()?;
    // Lazy stake history: entries are fetched through the runtime when needed (no 16 KB decode on the heap).
    let history = &crate::sp::sysvar::stake_history::StakeHistorySysvar(clock.epoch);
    let auth_seeds: &[&[u8]] = &[AUTH_SEED.as_bytes(), &[a.auth_bump]];

    // State of the main stake: its rent reserve, its delegation, and whether it is fully active.
    // (Some(0): the slowest warm-up rate for every epoch, so "fully active" here is never earlier than for the Stake program.)
    let (main_rent, main_delegated, main_active) = match crate::instructions::load_stake_state(a.stake_pda)? {
        StakeStateV2::Stake(meta, st, _) => {
            let s = st.delegation.stake_activating_and_deactivating(clock.epoch, history, Some(0));
            (meta.rent_exempt_reserve, st.delegation.stake, s.activating == 0 && s.deactivating == 0 && s.effective > 0)
        }
        _ => return Ok(AutoStake::Nothing), // not delegated yet (the first swap delegates it)
    };

    let deposit_owner = *a.deposit_stake_pda.owner;
    if deposit_owner == solana_program::system_program::ID {
        // ---- stake the new deposits ----
        // The validator must still exist (a closed vote account would make the delegation fail).
        if *a.vote_account.owner != crate::sp::vote::program::ID {
            return Ok(AutoStake::Nothing);
        }
        let excess = a.stake_pda.lamports().saturating_sub(main_delegated).saturating_sub(main_rent);
        // 1 SOL must stay delegable after the transient account's own rent reserve is set aside
        if excess < crate::constants::MIN_STAKE_SPLIT.saturating_add(min_rent) {
            return Ok(AutoStake::Nothing);
        }
        // the payer fronts the rent only for a moment: it is paid back from the excess in this very step
        if a.payer.lamports() < min_rent.saturating_add(10_000) {
            return Ok(AutoStake::Nothing);
        }
        let deposit_seeds: &[&[u8]] = &[DEPOSIT_STAKE_ACCOUNT_SEED.as_bytes(), &state.cycle.to_le_bytes(), &[a.deposit_bump]];
        crate::utils::create_stake_owned_account(a.payer, a.deposit_stake_pda, a.system_program, deposit_seeds, space as u64, min_rent)?;
        let authorized = Authorized { staker: *a.authority.key, withdrawer: *a.authority.key };
        invoke(&stake_ix::initialize(a.deposit_stake_pda.key, &authorized, &Lockup::default()), &[a.deposit_stake_pda.clone(), a.rent.clone()])?;
        // excess - min_rent into the transient stake (with the rent it holds, it ends up with `excess` lamports)
        invoke_signed(
            &stake_ix::withdraw(a.stake_pda.key, a.authority.key, a.deposit_stake_pda.key, excess - min_rent, None),
            &[a.stake_pda.clone(), a.deposit_stake_pda.clone(), a.clock.clone(), a.stake_history.clone(), a.authority.clone()],
            &[auth_seeds],
        )?;
        invoke_signed(
            &stake_ix::delegate_stake(a.deposit_stake_pda.key, a.authority.key, a.vote_account.key),
            &[a.deposit_stake_pda.clone(), a.vote_account.clone(), a.clock.clone(), a.stake_history.clone(), a.stake_config.clone(), a.authority.clone()],
            &[auth_seeds],
        )?;
        // pay the payer back for the rent it fronted
        invoke_signed(
            &stake_ix::withdraw(a.stake_pda.key, a.authority.key, a.payer.key, min_rent, None),
            &[a.stake_pda.clone(), a.payer.clone(), a.clock.clone(), a.stake_history.clone(), a.authority.clone()],
            &[auth_seeds],
        )?;
        state.principal = excess;
        return Ok(AutoStake::Staked(excess));
    }

    // An account that does not belong to the program at all (not Stake-owned, not a delegated stake, other
    // authorities, a lockup) is abandoned, never merged. One that the program controls but that is in an
    // unexpected state (other validator, deactivating) is left alone: it stays recoverable.
    let ours = if deposit_owner == stake::program::ID {
        match crate::instructions::load_stake_state(a.deposit_stake_pda) {
            Ok(StakeStateV2::Stake(meta, st, _)) => {
                if meta.authorized.staker == *a.authority.key
                    && meta.authorized.withdrawer == *a.authority.key
                    && meta.lockup == Lockup::default()
                {
                    Some(st)
                } else {
                    None
                }
            }
            _ => None,
        }
    } else {
        None
    };
    let Some(dst) = ours else {
        state.cycle = state.cycle.saturating_add(1);
        state.principal = 0;
        return Ok(AutoStake::Abandoned);
    };
    if dst.delegation.voter_pubkey != *a.vote_account.key || dst.delegation.deactivation_epoch != u64::MAX {
        return Ok(AutoStake::Nothing); // ours, but not mergeable: leave it (and the funds in it) untouched
    }

    // ---- merge the transient stake once both stakes are fully active ----
    if !main_active {
        return Ok(AutoStake::Nothing);
    }
    let s = dst.delegation.stake_activating_and_deactivating(clock.epoch, history, Some(0));
    if !(s.activating == 0 && s.deactivating == 0 && s.effective > 0) {
        return Ok(AutoStake::Nothing);
    }
    let before = a.deposit_stake_pda.lamports();
    let merge = stake_ix::merge(a.stake_pda.key, a.deposit_stake_pda.key, a.authority.key);
    invoke_signed(
        &merge[0],
        &[a.stake_pda.clone(), a.deposit_stake_pda.clone(), a.clock.clone(), a.stake_history.clone(), a.authority.clone()],
        &[auth_seeds],
    )?;
    // what the transient stake earned beyond what it received is reward; the next cycle uses a fresh address
    let rewards = before.saturating_sub(state.principal);
    state.cycle = state.cycle.saturating_add(1);
    state.principal = 0;
    Ok(AutoStake::Merged { rewards })
}
