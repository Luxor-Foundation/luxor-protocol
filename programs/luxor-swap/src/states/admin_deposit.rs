use anchor_lang::prelude::*;

/// The refundable part of the old admin stake account after `claim_admin_stake`.
///
/// The SOL stays staked and earns rewards for the owner's wallet as reward shares (`ShareAdjust::shares_in`).
/// No LXR are moved, so the treasury and the purchase price stay as they are. After the holding period the
/// owner can take any part of it back with `withdraw_admin_deposit`: 100 % of the SOL, paid like every exit
/// from the refund reserve, the rest as a refund ticket; the withdrawn reward shares leave with it.
#[account]
#[derive(Default, Debug)]
pub struct AdminDeposit {
    pub bump: u8,
    /// Wallet that owned the admin stake account.
    pub owner: Pubkey,
    /// SOL (lamports) that can still be withdrawn.
    pub amount: u64,
    /// No withdrawal before this time.
    pub unlock_at: i64,
    /// SOL withdrawn so far.
    pub withdrawn: u64,
}

impl AdminDeposit {
    pub const LEN: usize = 8 + 1 + 32 + 8 + 8 + 8;
}
