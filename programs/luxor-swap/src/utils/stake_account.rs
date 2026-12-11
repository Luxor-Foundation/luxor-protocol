use anchor_lang::prelude::*;
use anchor_lang::solana_program::program::{invoke, invoke_signed};
use crate::sp::stake;
use anchor_lang::solana_program::system_instruction;

/// Creates a Stake-program-owned account at a PDA address, even if someone sent lamports to it
/// first (`create_account` would fail forever on such an address: a cheap blocking attack).
/// Tops up the rent when needed, then `allocate` + `assign` with the PDA seeds.
pub fn create_stake_owned_account<'a>(
    payer: &AccountInfo<'a>,
    pda: &AccountInfo<'a>,
    system_program: &AccountInfo<'a>,
    seeds: &[&[u8]],
    space: u64,
    rent: u64,
) -> Result<()> {
    if pda.lamports() == 0 {
        invoke_signed(
            &system_instruction::create_account(payer.key, pda.key, rent, space, &stake::program::ID),
            &[payer.clone(), pda.clone(), system_program.clone()],
            &[seeds],
        )?;
        return Ok(());
    }
    if pda.lamports() < rent {
        invoke(
            &system_instruction::transfer(payer.key, pda.key, rent - pda.lamports()),
            &[payer.clone(), pda.clone(), system_program.clone()],
        )?;
    }
    invoke_signed(&system_instruction::allocate(pda.key, space), &[pda.clone(), system_program.clone()], &[seeds])?;
    invoke_signed(&system_instruction::assign(pda.key, &stake::program::ID), &[pda.clone(), system_program.clone()], &[seeds])?;
    Ok(())
}

/// Creates a program-owned account at a PDA address of this program, even if someone sent lamports to
/// it first (same blocking attack as above). `owner` is the program that will own the account.
pub fn create_pda_account<'a>(
    payer: &AccountInfo<'a>,
    pda: &AccountInfo<'a>,
    system_program: &AccountInfo<'a>,
    seeds: &[&[u8]],
    space: u64,
    rent: u64,
    owner: &Pubkey,
) -> Result<()> {
    if pda.lamports() == 0 {
        invoke_signed(
            &system_instruction::create_account(payer.key, pda.key, rent, space, owner),
            &[payer.clone(), pda.clone(), system_program.clone()],
            &[seeds],
        )?;
        return Ok(());
    }
    if pda.lamports() < rent {
        invoke(
            &system_instruction::transfer(payer.key, pda.key, rent - pda.lamports()),
            &[payer.clone(), pda.clone(), system_program.clone()],
        )?;
    }
    invoke_signed(&system_instruction::allocate(pda.key, space), &[pda.clone(), system_program.clone()], &[seeds])?;
    invoke_signed(&system_instruction::assign(pda.key, owner), &[pda.clone(), system_program.clone()], &[seeds])?;
    Ok(())
}
