use anchor_lang::prelude::*;

pub const AUTO_STAKE_STATE_SEED: &str = "auto_stake";

/// Bookkeeping of the automatic staking of new deposits (see `auto_stake_step`).
///
/// - `cycle`: number of the transient stake account in use. The transient account lives at the PDA
///   `[deposit_stake, cycle]`. After every merge (or when the account at that address turns out to be foreign)
///   the cycle is advanced, so an address that was merged away can never be taken over to block later swaps.
/// - `principal`: lamports the current transient account received at creation. At the merge, everything above
///   this is staking reward earned by the transient stake and is booked as reward.
#[account]
#[derive(Default, Debug)]
pub struct AutoStakeState {
    pub bump: u8,
    pub cycle: u64,
    pub principal: u64,
}

impl AutoStakeState {
    pub const LEN: usize = 8 + 1 + 8 + 8;
}
