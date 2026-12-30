use crate::error::ErrorCode;
use crate::states::*;
use crate::utils::{transfer_from_pool_vault_to_user, transfer_from_user_to_pool_vault};
use anchor_lang::prelude::*;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::spl_token::native_mint;
use anchor_spl::token::Token;
use anchor_spl::token_interface::{Mint, TokenAccount};

// ---- claim_refund_ticket ---------------------------------------------------------------------

/// Pays what the refund queue has released for one ticket. Anyone may call it; the money always goes
/// to the ticket owner's WSOL account (created on the way if it is missing, paid by the caller).
#[derive(Accounts)]
pub struct ClaimRefundTicket<'info> {
    #[account(mut)]
    pub caller: Signer<'info>,

    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,

    #[account(mut, seeds = [QUEUE_STATE_SEED.as_bytes()], bump = queue_state.bump)]
    pub queue_state: Box<Account<'info, QueueState>>,

    #[account(
        mut,
        seeds = [REFUND_TICKET_SEED.as_bytes(), ticket.owner.as_ref(), &ticket.nonce.to_le_bytes()],
        bump = ticket.bump,
    )]
    pub ticket: Box<Account<'info, RefundTicket>>,

    /// CHECK: the ticket owner; receives the money and, when the ticket is done, its rent back.
    #[account(mut, address = ticket.owner @ ErrorCode::InvalidOwner)]
    pub owner: UncheckedAccount<'info>,

    #[account(address = native_mint::ID @ ErrorCode::InvalidPoolAccount)]
    pub wsol_mint: Box<InterfaceAccount<'info, Mint>>,

    #[account(
        init_if_needed,
        payer = caller,
        associated_token::mint = wsol_mint,
        associated_token::authority = owner,
        associated_token::token_program = token_program,
    )]
    pub owner_wsol_token: Box<InterfaceAccount<'info, TokenAccount>>,

    #[account(mut, address = global_config.sol_treasury_vault)]
    pub sol_treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// CHECK: PDA that owns the reserve vault.
    #[account(seeds = [crate::AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,

    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

pub fn claim_refund_ticket<'info>(ctx: Context<'info, ClaimRefundTicket<'info>>) -> Result<()> {
    let q = &mut ctx.accounts.queue_state;
    let t = &mut ctx.accounts.ticket;
    let amount = t.claimable(q.released);
    require_gt!(amount, 0, ErrorCode::NothingToClaim);
    // the vault always holds what the queue has released and not yet paid
    require!(ctx.accounts.sol_treasury_vault.amount >= amount, ErrorCode::MathOverflow);

    transfer_from_pool_vault_to_user(
        ctx.accounts.authority.to_account_info(),
        ctx.accounts.sol_treasury_vault.to_account_info(),
        ctx.accounts.owner_wsol_token.to_account_info(),
        ctx.accounts.wsol_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        amount,
        ctx.accounts.wsol_mint.decimals,
        &[&[crate::AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
    )?;
    q.paid = q.paid.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    t.paid = t.paid.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    let remaining = t.amount - t.paid;
    emit!(RefundTicketPaid { owner: t.owner, id: t.id, amount, remaining });
    // --- automatic exit buyback with free reserve money (optional: remaining = [reserve_state, ...11]) ---
    let rem = ctx.remaining_accounts;
    if rem.len() > crate::instructions::exit_to_treasury::AUTO_BUYBACK_ACCOUNTS {
        let rs_ai = &rem[0];
        let (rs_pda, _) = Pubkey::find_program_address(&[RESERVE_STATE_SEED.as_bytes()], ctx.program_id);
        require_keys_eq!(rs_ai.key(), rs_pda, ErrorCode::InvalidPoolAccount);
        require!(rs_ai.is_writable, ErrorCode::InvalidPoolAccount);
        let mut rs = ReserveState::try_deserialize(&mut &rs_ai.data.borrow()[..])?;
        ctx.accounts.sol_treasury_vault.reload()?;
        let lxr_vault = ctx.accounts.global_config.lxr_treasury_vault;
        let spent = crate::instructions::exit_to_treasury::auto_exit_buyback(&rem[1..], &ctx.accounts.authority.to_account_info(), ctx.bumps.authority,
            &ctx.accounts.token_program.to_account_info(), &ctx.accounts.sol_treasury_vault.to_account_info(), &lxr_vault, &mut rs, &ctx.accounts.queue_state, ctx.program_id)?;
        if spent > 0 {
            rs.try_serialize(&mut &mut rs_ai.try_borrow_mut_data()?[..])?;
        }
    }
    if remaining == 0 {
        ctx.accounts.ticket.close(ctx.accounts.owner.to_account_info())?;
    }
    crate::utils::charge_service_fee(
        &ctx.accounts.caller.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        amount,
    )?;
    Ok(())
}

// ---- top_up_reserve --------------------------------------------------------------------------

/// Anyone can add SOL (as WSOL) to the refund reserve, for example when the protocol has grown. The money
/// first goes to waiting tickets, the rest enlarges the free reserve. It also lowers the reserve debt,
/// because that part no longer has to be refilled from orphaned stake.
#[derive(Accounts)]
pub struct TopUpReserve<'info> {
    #[account(mut)]
    pub donor: Signer<'info>,

    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,

    #[account(address = native_mint::ID @ ErrorCode::InvalidPoolAccount)]
    pub wsol_mint: Box<InterfaceAccount<'info, Mint>>,

    #[account(
        mut,
        token::mint = wsol_mint,
        token::authority = donor,
        token::token_program = token_program,
    )]
    pub donor_wsol_token: Box<InterfaceAccount<'info, TokenAccount>>,

    #[account(mut, address = global_config.sol_treasury_vault)]
    pub sol_treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    #[account(init_if_needed, payer = donor, seeds = [QUEUE_STATE_SEED.as_bytes()], bump, space = QueueState::LEN)]
    pub queue_state: Box<Account<'info, QueueState>>,

    #[account(init_if_needed, payer = donor, seeds = [RESERVE_STATE_SEED.as_bytes()], bump, space = ReserveState::LEN)]
    pub reserve_state: Box<Account<'info, ReserveState>>,

    pub token_program: Program<'info, Token>,
    pub system_program: Program<'info, System>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

pub fn top_up_reserve(ctx: Context<TopUpReserve>, amount: u64) -> Result<()> {
    require_gt!(amount, 0, ErrorCode::InvalidSellAmount);
    transfer_from_user_to_pool_vault(
        ctx.accounts.donor.to_account_info(),
        ctx.accounts.donor_wsol_token.to_account_info(),
        ctx.accounts.sol_treasury_vault.to_account_info(),
        ctx.accounts.wsol_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        amount,
        ctx.accounts.wsol_mint.decimals,
    )?;
    let q = &mut ctx.accounts.queue_state;
    q.bump = ctx.bumps.queue_state;
    let released = q.release(amount);
    q.total_donated = q.total_donated.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
    let rs = &mut ctx.accounts.reserve_state;
    rs.bump = ctx.bumps.reserve_state;
    rs.reserve_debt = rs.reserve_debt.saturating_sub(amount);
    emit!(ReserveToppedUp { donor: ctx.accounts.donor.key(), amount, released_to_queue: released });
    crate::utils::charge_service_fee(
        &ctx.accounts.donor.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        amount,
    )?;
    Ok(())
}

// ---- sync_reserve ----------------------------------------------------------------------------

/// Assigns money that reached the reserve vault outside the normal paths (a plain WSOL transfer) to waiting
/// tickets. Anyone may call it. It also lowers the reserve debt by that amount, like a top-up.
#[derive(Accounts)]
pub struct SyncReserve<'info> {
    #[account(mut)]
    pub caller: Signer<'info>,

    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,

    #[account(mut, seeds = [QUEUE_STATE_SEED.as_bytes()], bump = queue_state.bump)]
    pub queue_state: Box<Account<'info, QueueState>>,

    #[account(mut, seeds = [RESERVE_STATE_SEED.as_bytes()], bump = reserve_state.bump)]
    pub reserve_state: Box<Account<'info, ReserveState>>,

    #[account(address = global_config.sol_treasury_vault)]
    pub sol_treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
}

pub fn sync_reserve(ctx: Context<SyncReserve>) -> Result<()> {
    let q = &mut ctx.accounts.queue_state;
    let extra = q.free_reserve(ctx.accounts.sol_treasury_vault.amount);
    let released = q.release(extra);
    require_gt!(released, 0, ErrorCode::NothingToClaim);
    let rs = &mut ctx.accounts.reserve_state;
    rs.reserve_debt = rs.reserve_debt.saturating_sub(released);
    emit!(ReserveToppedUp { donor: ctx.accounts.caller.key(), amount: 0, released_to_queue: released });
    Ok(())
}
