//! Service fee of the protocol: 0.25 % of the SOL an action moves, a flat 0.0005 SOL for actions that move
//! none. The signer pays it from its own SOL wallet in the same instruction, so the stake, the reserve and
//! every refund stay exactly as before.
use crate::constants::{FEE_WALLET, SERVICE_FEE_BPS, SERVICE_FEE_FLAT};
use crate::error::ErrorCode;
use anchor_lang::prelude::*;
use anchor_lang::system_program::{transfer, Transfer};

/// Fee for an action that moves `sol_moved` lamports (0 = no SOL moved: flat fee).
pub fn service_fee(sol_moved: u64) -> u64 {
    if sol_moved == 0 {
        SERVICE_FEE_FLAT
    } else {
        (sol_moved as u128 * SERVICE_FEE_BPS as u128 / 10_000) as u64
    }
}

/// Moves the fee from `payer` (a signing wallet) to the fee wallet. While the fee wallet holds nothing,
/// the fee is at least the rent minimum, so the transfer can create it. Returns the fee paid.
///
/// The fee never blocks an action: sales, exits and payouts pay out in WSOL, so a wallet may hold almost no
/// native SOL. The fee is capped at what the payer holds above its own rent minimum (and skipped if that cannot
/// cover the fee wallet's rent minimum yet).
pub fn charge_service_fee<'info>(
    payer: &AccountInfo<'info>,
    fee_wallet: &AccountInfo<'info>,
    system_program: &AccountInfo<'info>,
    sol_moved: u64,
) -> Result<u64> {
    require_keys_eq!(fee_wallet.key(), FEE_WALLET, ErrorCode::InvalidFeeWallet);
    let mut fee = service_fee(sol_moved);
    let rent = Rent::get()?;
    let wallet_min = rent.minimum_balance(0);
    let spare = payer.lamports().saturating_sub(rent.minimum_balance(payer.data_len()));
    fee = capped_fee(fee, spare, fee_wallet.lamports(), wallet_min);
    if fee == 0 {
        return Ok(0);
    }
    transfer(CpiContext::new(system_program.key(), Transfer { from: payer.clone(), to: fee_wallet.clone() }), fee)?;
    Ok(fee)
}

/// Fee actually charged: at most `spare`; while the fee wallet is empty at least `wallet_min` (or nothing).
pub fn capped_fee(fee: u64, spare: u64, fee_wallet_lamports: u64, wallet_min: u64) -> u64 {
    let fee = if fee_wallet_lamports == 0 && fee > 0 { fee.max(wallet_min) } else { fee };
    if fee_wallet_lamports == 0 && fee > spare {
        return 0; // a smaller transfer could not create the fee wallet
    }
    fee.min(spare)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fee_is_quarter_percent_or_flat() {
        assert_eq!(service_fee(0), 500_000);
        assert_eq!(service_fee(1_000_000_000), 2_500_000); // 1 SOL -> 0.0025 SOL
        assert_eq!(service_fee(1_100_000_000), 2_750_000);
        assert_eq!(service_fee(399), 0); // below 1 lamport of fee: nothing
        assert_eq!(service_fee(u64::MAX), (u64::MAX as u128 * 25 / 10_000) as u64); // no overflow
    }

    #[test]
    fn fee_never_blocks_and_creates_wallet_only_in_full() {
        let min = 890_880;
        assert_eq!(capped_fee(2_500_000, 10_000_000_000, 5, min), 2_500_000); // normal case
        assert_eq!(capped_fee(2_500_000, 1_000_000, 5, min), 1_000_000); // capped at what the payer can spare
        assert_eq!(capped_fee(2_500_000, 0, 5, min), 0); // nothing to spare: action still goes through
        assert_eq!(capped_fee(500_000, 10_000_000, 0, min), min); // empty fee wallet: at least its rent minimum
        assert_eq!(capped_fee(500_000, 800_000, 0, min), 0); // cannot create it yet: skip instead of failing
        assert_eq!(capped_fee(0, 10_000_000, 0, min), 0); // fee rounded to 0 stays 0
    }
}
