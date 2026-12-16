///! 128 and 256 bit numbers
///! U128 is more efficient that u128
///! https://github.com/solana-labs/solana/issues/19549
use uint::construct_uint;
construct_uint! {
    pub struct U128(2);
}

construct_uint! {
    pub struct U256(4);
}

pub trait CheckedCeilDiv: Sized {
    /// Perform ceiling division
    fn checked_ceil_div(&self, rhs: Self) -> Option<Self>;
}

impl CheckedCeilDiv for u128 {
    fn checked_ceil_div(&self, rhs: Self) -> Option<Self> {
        let mut quotient = self.checked_div(rhs)?;
        let remainder = self.checked_rem(rhs)?;
        if remainder != 0 {
            quotient = quotient.checked_add(1)?;
        }
        Some(quotient)
    }
}

pub trait DownCast {
    fn to_u64(&self) -> Option<u64>;
}

impl DownCast for u128 {
    fn to_u64(&self) -> Option<u64> {
        if *self > u64::MAX as u128 {
            None
        } else {
            Some(*self as u64)
        }
    }
}

/// Holding rule for LXR rewards: a wallet that holds less than its LXR basis keeps only that share of
/// the rewards it earned; the rest is forfeited. Returns (kept, forfeited). Same rule as `redeem`.
pub fn holding_cut(rewards: u64, holdings: u64, base: u64) -> (u64, u64) {
    if base == 0 || holdings >= base {
        return (rewards, 0);
    }
    let kept = (holdings as u128 * rewards as u128 / base as u128) as u64;
    (kept, rewards - kept)
}

#[cfg(test)]
mod holding_cut_tests {
    use super::holding_cut;

    #[test]
    fn keeps_the_share_still_held() {
        assert_eq!(holding_cut(100, 1000, 1000), (100, 0));
        assert_eq!(holding_cut(100, 2000, 1000), (100, 0));
        assert_eq!(holding_cut(100, 250, 1000), (25, 75));
        assert_eq!(holding_cut(100, 0, 1000), (0, 100));
        assert_eq!(holding_cut(100, 5, 0), (100, 0)); // nothing left to hold
    }
}
