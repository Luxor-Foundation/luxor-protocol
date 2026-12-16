//! Automatic reserve refill: the same three steps as `refill_reserve` (split → deactivate → withdraw into the
//! reserve), advanced by one step inside every swap (`purchase`) and every sale (`exit_to_treasury`) whose
//! client passes the accounts as remaining accounts. Nobody has to press the refill button any more.
//!
//! * It never fails the swap or the sale because of a state it can check beforehand (nothing owed, cooldown
//!   not over, epoch rewards being paid, a client that read the refill counter a moment too early, ...): it
//!   simply does nothing and a later transaction tries again. Fixed accounts are still pinned and refused.
//! * The rent of the transient split account is fronted by the protocol's refill fund (PDA `refill_fund`,
//!   a plain System account anyone can top up). Step 3 pays it back into the fund, so the fund revolves and
//!   the user of the swap pays nothing. Without enough money in the fund the step is skipped.
//! * Step 3 brings money into the reserve: the caller runs the automatic exit buyback afterwards.
use crate::error::ErrorCode;
use crate::sp::stake;
use crate::sp::stake::instruction as stake_ix;
use crate::sp::stake::state::StakeStateV2;
use crate::states::*;
use crate::AUTH_SEED;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::program::{invoke, invoke_signed};
use anchor_lang::solana_program::system_instruction;
use anchor_spl::token::spl_token::{self, instruction::sync_native};
use std::mem::size_of;

pub const REFILL_FUND_SEED: &str = "refill_fund";
/// Remaining accounts of `purchase` (in this order): reserve_state, queue_state, sol_treasury_vault,
/// token_program, refill split PDA, refill fund, rent receiver (= `reserve_state.refill_payer`), stake program.
pub const AUTO_REFILL_PURCHASE_ACCOUNTS: usize = 8;
/// Remaining accounts of `exit_to_treasury` after the 11 buyback accounts: main stake, refill split PDA,
/// refill fund, rent receiver, stake program, clock, stake history, stake config, epoch rewards.
pub const AUTO_REFILL_EXIT_ACCOUNTS: usize = 9;

/// What the automatic step did.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum AutoRefill {
    Nothing,
    Split(u64),
    Deactivated,
    Withdrawn(u64),
}

pub struct AutoRefillAccounts<'a, 'info> {
    pub authority: &'a AccountInfo<'info>,
    pub auth_bump: u8,
    pub stake_pda: &'a AccountInfo<'info>,
    pub split: &'a AccountInfo<'info>,
    pub fund: &'a AccountInfo<'info>,
    pub rent_receiver: &'a AccountInfo<'info>,
    pub sol_vault: &'a AccountInfo<'info>,
    pub token_program: &'a AccountInfo<'info>,
    pub stake_program: &'a AccountInfo<'info>,
    pub system_program: &'a AccountInfo<'info>,
    pub clock: &'a AccountInfo<'info>,
    pub stake_history: &'a AccountInfo<'info>,
    pub stake_config: &'a AccountInfo<'info>,
    pub epoch_rewards: &'a AccountInfo<'info>,
}

/// Pins every fixed account (a wrong one is a client error and is refused).
pub fn check_auto_refill_accounts(a: &AutoRefillAccounts, gc: &GlobalConfig, program_id: &Pubkey) -> Result<()> {
    require_keys_eq!(a.stake_pda.key(), gc.stake_account, ErrorCode::InvalidStakeAccountData);
    require_keys_eq!(a.sol_vault.key(), gc.sol_treasury_vault, ErrorCode::InvalidOwner);
    require_keys_eq!(a.token_program.key(), spl_token::ID, ErrorCode::InvalidOwner);
    require_keys_eq!(a.stake_program.key(), stake::program::ID, ErrorCode::InvalidOwner);
    require_keys_eq!(a.system_program.key(), anchor_lang::solana_program::system_program::ID, ErrorCode::InvalidOwner);
    require_keys_eq!(a.clock.key(), crate::sp::sysvar::clock::ID, ErrorCode::InvalidOwner);
    require_keys_eq!(a.stake_history.key(), crate::sp::sysvar::stake_history::ID, ErrorCode::InvalidOwner);
    require_keys_eq!(a.stake_config.key(), stake::config::ID, ErrorCode::InvalidOwner);
    require_keys_eq!(a.epoch_rewards.key(), crate::sp::sysvar::epoch_rewards::ID, ErrorCode::InvalidOwner);
    let (fund, _) = Pubkey::find_program_address(&[REFILL_FUND_SEED.as_bytes()], program_id);
    require_keys_eq!(a.fund.key(), fund, ErrorCode::InvalidOwner);
    Ok(())
}

/// One best-effort refill step (see the module docs). The accounts must have passed `check_auto_refill_accounts`.
pub fn auto_refill_step<'a, 'info>(
    a: &AutoRefillAccounts<'a, 'info>,
    rs: &mut ReserveState,
    q: &mut QueueState,
    stake_info: &mut StakeInfo,
    program_id: &Pubkey,
) -> Result<AutoRefill> {
    // the Stake program refuses stake operations while the epoch rewards are paid out
    if { use solana_sysvar::SysvarSerialize; solana_sysvar::epoch_rewards::EpochRewards::from_account_info(a.epoch_rewards) }.map(|e| e.active).unwrap_or(false) {
        return Ok(AutoRefill::Nothing);
    }
    // a client that read an older refill counter just skips (the counter moved a moment ago)
    let (split_key, split_bump) = Pubkey::find_program_address(&[REFILL_SPLIT_SEED.as_bytes(), &rs.refill_count.to_le_bytes()], program_id);
    if a.split.key() != split_key {
        return Ok(AutoRefill::Nothing);
    }
    let (_, fund_bump) = Pubkey::find_program_address(&[REFILL_FUND_SEED.as_bytes()], program_id);
    let space = size_of::<StakeStateV2>();
    let rent = Rent::get()?;
    let min_rent = rent.minimum_balance(space);
    let clock = Clock::get()?;
    let auth_seeds: &[&[u8]] = &[AUTH_SEED.as_bytes(), &[a.auth_bump]];
    let split_owner = *a.split.owner;

    // ===================== STEP 1: split =====================
    if split_owner == anchor_lang::solana_program::system_program::ID {
        if a.split.lamports() != 0 {
            return Ok(AutoRefill::Nothing); // stray lamports at the address: the manual refill handles that
        }
        if !(q.unreleased() > 0 || rs.reserve_debt >= MIN_REFILL_CHUNK) {
            return Ok(AutoRefill::Nothing);
        }
        let delegated = match crate::instructions::load_stake_state(a.stake_pda) {
            Ok(StakeStateV2::Stake(_, st, _)) if st.delegation.deactivation_epoch == u64::MAX => st.delegation.stake,
            _ => return Ok(AutoRefill::Nothing),
        };
        let Some(chunk) = rs.refill_piece(delegated, stake_info.total_staked_sol) else {
            return Ok(AutoRefill::Nothing);
        };
        // the fund fronts the rent and must stay rent-exempt itself
        if a.fund.lamports() < min_rent.saturating_add(rent.minimum_balance(0)) {
            return Ok(AutoRefill::Nothing);
        }
        // book rewards that accrued so far, so the re-baselining below cannot hide them
        if a.stake_pda.lamports() > stake_info.last_tracked_sol_balance {
            let accrued = a.stake_pda.lamports() - stake_info.last_tracked_sol_balance;
            stake_info.total_sol_rewards_accrued = stake_info.total_sol_rewards_accrued.checked_add(accrued).ok_or(ErrorCode::MathOverflow)?;
            stake_info.last_tracked_sol_balance = a.stake_pda.lamports();
        }
        let count = rs.refill_count.to_le_bytes();
        let split_seeds: &[&[u8]] = &[REFILL_SPLIT_SEED.as_bytes(), &count, &[split_bump]];
        let fund_seeds: &[&[u8]] = &[REFILL_FUND_SEED.as_bytes(), &[fund_bump]];
        invoke_signed(
            &system_instruction::create_account(a.fund.key, a.split.key, min_rent, space as u64, &stake::program::ID),
            &[a.fund.clone(), a.split.clone(), a.system_program.clone()],
            &[fund_seeds, split_seeds],
        )?;
        let split_ix = &stake_ix::split(a.stake_pda.key, a.authority.key, chunk, a.split.key)[2];
        invoke_signed(split_ix, &[a.stake_pda.clone(), a.split.clone(), a.authority.clone()], &[auth_seeds])?;
        // bookkeeping exactly as in `refill_reserve`
        rs.orphan_principal = rs.orphan_principal.checked_sub(chunk).ok_or(ErrorCode::MathOverflow)?;
        rs.refill_in_transit = chunk;
        let exempt_used = chunk.min(rs.divisor_exempt);
        rs.divisor_exempt -= exempt_used;
        let divisor_cut = chunk - exempt_used;
        rs.refill_payer = a.fund.key();
        stake_info.total_staked_sol = stake_info.total_staked_sol.checked_sub(divisor_cut).ok_or(ErrorCode::MathOverflow)?;
        stake_info.last_tracked_sol_balance = a.stake_pda.lamports();
        stake_info.last_update_timestamp = clock.unix_timestamp as u64;
        return Ok(AutoRefill::Split(chunk));
    }
    if split_owner != stake::program::ID {
        return Ok(AutoRefill::Nothing);
    }

    // ===================== STEP 2: deactivate / wait =====================
    match crate::instructions::load_stake_state(a.split) {
        Ok(StakeStateV2::Stake(_, st, _)) => {
            if st.delegation.deactivation_epoch == u64::MAX {
                invoke_signed(
                    &stake_ix::deactivate_stake(a.split.key, a.authority.key),
                    &[a.split.clone(), a.clock.clone(), a.authority.clone()],
                    &[auth_seeds],
                )?;
                return Ok(AutoRefill::Deactivated);
            }
            // withdrawable only once nothing is effective or still cooling down any more
            let history = &crate::sp::sysvar::stake_history::StakeHistorySysvar(clock.epoch);
            let s = st.delegation.stake_activating_and_deactivating(clock.epoch, history, Some(0));
            if s.effective != 0 || s.deactivating != 0 || s.activating != 0 {
                return Ok(AutoRefill::Nothing);
            }
        }
        Ok(StakeStateV2::Initialized(_)) => {}
        _ => return Ok(AutoRefill::Nothing),
    }

    // ===================== STEP 3: withdraw into the reserve =====================
    if a.rent_receiver.key() != rs.refill_payer {
        return Ok(AutoRefill::Nothing); // the client passed an older payer: a later transaction does it
    }
    let chunk = a.split.lamports().saturating_sub(min_rent);
    if chunk == 0 {
        return Ok(AutoRefill::Nothing);
    }
    invoke_signed(
        &stake_ix::withdraw(a.split.key, a.authority.key, a.sol_vault.key, chunk, None),
        &[a.split.clone(), a.sol_vault.clone(), a.clock.clone(), a.stake_history.clone(), a.stake_config.clone(), a.authority.clone()],
        &[auth_seeds],
    )?;
    invoke(&sync_native(&spl_token::id(), a.sol_vault.key)?, &[a.sol_vault.clone(), a.token_program.clone()])?;
    // close the split account: the rent goes back to whoever fronted it (normally the refill fund)
    invoke_signed(
        &stake_ix::withdraw(a.split.key, a.authority.key, a.rent_receiver.key, a.split.lamports(), None),
        &[a.split.clone(), a.rent_receiver.clone(), a.clock.clone(), a.stake_history.clone(), a.stake_config.clone(), a.authority.clone()],
        &[auth_seeds],
    )?;
    let released = q.release(chunk);
    rs.reserve_debt = rs.reserve_debt.saturating_sub(chunk);
    rs.refill_in_transit = 0;
    rs.total_refilled = rs.total_refilled.checked_add(chunk).ok_or(ErrorCode::MathOverflow)?;
    rs.refill_count = rs.refill_count.checked_add(1).ok_or(ErrorCode::MathOverflow)?;
    emit!(ReserveRefilled { amount: chunk, debt_after: rs.reserve_debt, orphan_after: rs.orphan_principal, released_to_queue: released });
    Ok(AutoRefill::Withdrawn(chunk))
}
