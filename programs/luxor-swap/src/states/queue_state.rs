use anchor_lang::prelude::*;

pub const QUEUE_STATE_SEED: &str = "refund_queue";
pub const REFUND_TICKET_SEED: &str = "refund_ticket";
/// A shortfall below this gets no ticket and is not owed (bounded: at most 0.001 SOL per sale).
pub const MIN_TICKET_LAMPORTS: u64 = 1_000_000; // 0.001 SOL

/// Waiting line for refunds the reserve cannot pay yet ("who comes first is paid first").
///
/// All three counters only ever grow and are cumulative, so a ticket is a segment `[start, start+amount)`
/// of one number line:
/// - `total`: everything ever queued,
/// - `released`: everything that incoming reserve money has been assigned to (always `<= total`),
/// - `paid`: everything already paid out (always `<= released`).
/// A ticket can be paid for the part of its segment below `released`, so the order is fixed by when it was
/// created and nobody can jump the line.
///
/// Vault invariant: the reserve vault always holds at least `released - paid`; only the rest is free for
/// new refunds.
#[account]
#[derive(Default, Debug)]
pub struct QueueState {
    pub bump: u8,
    pub total: u64,
    pub released: u64,
    pub paid: u64,
    /// Number of tickets ever created (also the id of the next one).
    pub ticket_count: u64,
    /// SOL donated through `top_up_reserve` (statistics).
    pub total_donated: u64,
}

impl QueueState {
    pub const LEN: usize = 8 + 1 + 8 * 5;

    /// Money in the vault that is already promised to tickets.
    pub fn reserved(&self) -> u64 {
        self.released - self.paid
    }
    /// Everything still owed to tickets (paid out or not yet released).
    pub fn outstanding(&self) -> u64 {
        self.total - self.paid
    }
    /// Part of the queue that has no money assigned yet.
    pub fn unreleased(&self) -> u64 {
        self.total - self.released
    }
    /// What new refunds may take out of a vault that holds `vault` lamports.
    pub fn free_reserve(&self, vault: u64) -> u64 {
        vault.saturating_sub(self.reserved())
    }
    /// Assigns incoming reserve money to the queue (oldest tickets first). Returns the part used.
    pub fn release(&mut self, incoming: u64) -> u64 {
        let used = incoming.min(self.unreleased());
        self.released += used;
        used
    }
}

/// Splits a refund claim into what is paid now and what goes into the queue.
pub fn split_refund(loss: u64, free: u64) -> (u64, u64) {
    let now = loss.min(free);
    (now, loss - now)
}

/// One sale that could not be refunded in full at once.
#[account]
#[derive(Default, Debug)]
pub struct RefundTicket {
    pub owner: Pubkey,
    /// Position in the order of creation (global counter), for display.
    pub id: u64,
    /// Chosen by the seller's client; makes the ticket address `[refund_ticket, owner, nonce]` independent
    /// of other sellers (no race for a shared counter) and impossible to guess in advance.
    pub nonce: u64,
    /// Start of the segment on the queue's number line.
    pub start: u64,
    /// Lamports owed in total.
    pub amount: u64,
    /// Lamports already paid.
    pub paid: u64,
    pub bump: u8,
}

impl RefundTicket {
    pub const LEN: usize = 8 + 32 + 8 * 5 + 1;

    /// What can be paid out now, given the queue's `released` counter.
    pub fn claimable(&self, released: u64) -> u64 {
        let end = self.start + self.amount;
        let covered = released.min(end).saturating_sub(self.start);
        covered.saturating_sub(self.paid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ticket(start: u64, amount: u64) -> RefundTicket {
        RefundTicket { start, amount, ..Default::default() }
    }

    #[test]
    fn refund_is_split_into_now_and_queued() {
        assert_eq!(split_refund(10, 100), (10, 0));
        assert_eq!(split_refund(10, 1), (1, 9));
        assert_eq!(split_refund(10, 0), (0, 10));
        assert_eq!(split_refund(0, 5), (0, 0));
    }

    #[test]
    fn free_reserve_keeps_what_is_promised() {
        let q = QueueState { total: 50, released: 30, paid: 10, ..Default::default() };
        assert_eq!(q.reserved(), 20);
        assert_eq!(q.free_reserve(100), 80);
        assert_eq!(q.free_reserve(15), 0);
        assert_eq!((q.outstanding(), q.unreleased()), (40, 20));
    }

    #[test]
    fn incoming_money_goes_to_the_queue_first_and_never_beyond_it() {
        let mut q = QueueState { total: 10, ..Default::default() };
        assert_eq!(q.release(4), 4);
        assert_eq!(q.release(100), 6);
        assert_eq!(q.released, 10);
        assert_eq!(q.release(7), 0); // empty queue: everything stays free
    }

    #[test]
    fn tickets_are_paid_in_order() {
        let a = ticket(0, 10); // first in line
        let b = ticket(10, 5); // second
        assert_eq!((a.claimable(0), b.claimable(0)), (0, 0));
        assert_eq!((a.claimable(6), b.claimable(6)), (6, 0)); // the first one is served first
        assert_eq!((a.claimable(12), b.claimable(12)), (10, 2));
        assert_eq!((a.claimable(100), b.claimable(100)), (10, 5));
    }

    #[test]
    fn paid_part_is_not_paid_twice() {
        let mut a = ticket(0, 10);
        a.paid = 6;
        assert_eq!(a.claimable(8), 2);
        assert_eq!(a.claimable(10), 4);
        a.paid = 10;
        assert_eq!(a.claimable(10), 0);
    }

    #[test]
    fn segments_never_overlap_and_total_matches() {
        // three sales queue 7, 3 and 5; money arrives in two parts
        let mut q = QueueState::default();
        let mut ts = vec![];
        for amt in [7u64, 3, 5] {
            ts.push(ticket(q.total, amt));
            q.total += amt;
        }
        q.release(9);
        let sum: u64 = ts.iter().map(|t| t.claimable(q.released)).sum();
        assert_eq!(sum, 9);
        q.release(100);
        let sum: u64 = ts.iter().map(|t| t.claimable(q.released)).sum();
        assert_eq!(sum, 15);
    }
}
