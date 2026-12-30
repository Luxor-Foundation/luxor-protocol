use crate::constants::*;
use crate::error::ErrorCode;
use crate::instructions::sell_with_refund::LOCK_SECS;
use crate::states::*;
use crate::utils::transfer_from_pool_vault_to_user;
use crate::{AUTH_SEED, PRECISION};
use anchor_lang::prelude::*;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::spl_token::native_mint;
use anchor_spl::token::Token;
use anchor_spl::token_interface::{Mint, TokenAccount};

/// One-time handover of the old admin stake account (the shares of blacklisted users) so that the
/// protocol can work without an admin:
/// - `ADMIN_STAKE_TO_RESERVE` of the shares become orphan principal and reserve debt (the normal
///   `refill_reserve` then moves that stake into the refund reserve),
/// - the rest become reward shares (`shares_in`) of the wallet that owns the admin stake account and,
///   to the same amount, its refundable admin deposit (`AdminDeposit`): after the holding period the
///   wallet can take 100 % of that SOL back with `withdraw_admin_deposit`. No LXR are moved, so the
///   treasury and the purchase price are not touched,
/// - the account's open LXR rewards are booked to that wallet's position.
/// Only the owner of the admin stake account can sign it. Afterwards the account is empty and the
/// instruction fails with `NothingToClaim`.
#[derive(Accounts)]
pub struct ClaimAdminStake<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,

    #[account(address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,

    #[account(
        mut,
        seeds = [ADMIN_STAKE_INFO_SEED.as_bytes()],
        bump,
        constraint = admin_stake_info.owner == owner.key() @ ErrorCode::InvalidOwner,
    )]
    pub admin_stake_info: Box<Account<'info, UserStakeInfo>>,

    /// The wallet's own position (created if it has none).
    #[account(
        init_if_needed,
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        payer = owner,
        space = UserStakeInfo::LEN,
    )]
    pub user_stake_info: Box<Account<'info, UserStakeInfo>>,

    #[account(
        init_if_needed,
        seeds = [SHARE_ADJUST_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        payer = owner,
        space = ShareAdjust::LEN,
    )]
    pub share_adjust: Box<Account<'info, ShareAdjust>>,

    #[account(
        init_if_needed,
        payer = owner,
        seeds = [RESERVE_STATE_SEED.as_bytes()],
        bump,
        space = ReserveState::LEN,
    )]
    pub reserve_state: Box<Account<'info, ReserveState>>,

    pub system_program: Program<'info, System>,
    /// Rewards of the ownerless stake (see `BonusState`).
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [BONUS_STATE_SEED.as_bytes()],
        bump,
        space = BonusState::LEN,
    )]
    pub bonus_state: Box<Account<'info, BonusState>>,
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [BONUS_POSITION_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        space = BonusPosition::LEN,
    )]
    pub bonus_position: Box<Account<'info, BonusPosition>>,
    /// The refundable part (created here, once).
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [ADMIN_DEPOSIT_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        space = AdminDeposit::LEN,
    )]
    pub admin_deposit: Box<Account<'info, AdminDeposit>>,
}

pub fn claim_admin_stake(ctx: Context<ClaimAdminStake>) -> Result<()> {
    let idx = ctx.accounts.stake_info.reward_per_token_lxr_stored;
    let admin = &mut ctx.accounts.admin_stake_info;
    let user = &mut ctx.accounts.user_stake_info;
    let sa = &mut ctx.accounts.share_adjust;

    let shares = admin.total_staked_sol;
    require_gt!(shares, 0, ErrorCode::NothingToClaim);

    // settle the admin account's open rewards up to now
    let admin_accrued = (shares as u128)
        .checked_mul(idx.checked_sub(admin.lxr_reward_per_token_completed).ok_or(ErrorCode::MathOverflow)?)
        .ok_or(ErrorCode::MathOverflow)?
        / PRECISION;
    let moved_lxr = admin
        .lxr_rewards_pending
        .checked_add(u64::try_from(admin_accrued).map_err(|_| error!(ErrorCode::MathOverflow))?)
        .ok_or(ErrorCode::MathOverflow)?;

    // settle the wallet's own rewards with its OLD shares before they change
    if user.owner == Pubkey::default() {
        user.owner = ctx.accounts.owner.key();
        user.bump = ctx.bumps.user_stake_info;
    } else {
        let own_accrued = (sa.effective_shares(user.total_staked_sol) as u128)
            .checked_mul(idx.checked_sub(user.lxr_reward_per_token_completed).ok_or(ErrorCode::MathOverflow)?)
            .ok_or(ErrorCode::MathOverflow)?
            / PRECISION;
        user.lxr_rewards_pending = user
            .lxr_rewards_pending
            .checked_add(u64::try_from(own_accrued).map_err(|_| error!(ErrorCode::MathOverflow))?)
            .ok_or(ErrorCode::MathOverflow)?;
    }
    user.lxr_reward_per_token_completed = idx;
    sa.owner = ctx.accounts.owner.key();
    sa.bump = ctx.bumps.share_adjust;

    let to_reserve = shares.min(ADMIN_STAKE_TO_RESERVE);
    let to_wallet = shares - to_reserve;

    user.lxr_rewards_pending = user.lxr_rewards_pending.checked_add(moved_lxr).ok_or(ErrorCode::MathOverflow)?;
    sa.shares_in = sa.shares_in.checked_add(to_wallet).ok_or(ErrorCode::MathOverflow)?;
    admin.total_staked_sol = 0;
    admin.lxr_rewards_pending = 0;
    admin.lxr_reward_per_token_completed = idx;

    let rs = &mut ctx.accounts.reserve_state;
    rs.bump = ctx.bumps.reserve_state;
    rs.orphan_principal = rs.orphan_principal.checked_add(to_reserve).ok_or(ErrorCode::MathOverflow)?;
    rs.reserve_debt = rs.reserve_debt.checked_add(to_reserve).ok_or(ErrorCode::MathOverflow)?;

    let d = &mut ctx.accounts.admin_deposit;
    d.bump = ctx.bumps.admin_deposit;
    d.owner = ctx.accounts.owner.key();
    d.amount = d.amount.checked_add(to_wallet).ok_or(ErrorCode::MathOverflow)?;
    d.unlock_at = Clock::get()?.unix_timestamp.checked_add(LOCK_SECS).ok_or(ErrorCode::MathOverflow)?;

    emit!(AdminStakeClaimed { owner: ctx.accounts.owner.key(), to_reserve, to_wallet, lxr_rewards_moved: moved_lxr });
    {
        let shares = ctx.accounts.share_adjust.effective_shares(ctx.accounts.user_stake_info.total_staked_sol);
        let u = &ctx.accounts.user_stake_info;
        let weight = bonus_weight(u.total_staked_sol, u.base_lxr_holdings, shares, u.blacklisted_sol);
        ctx.accounts.bonus_state.bump = ctx.bumps.bonus_state;
        ctx.accounts.bonus_position.init(ctx.accounts.owner.key(), ctx.bumps.bonus_position);
        ctx.accounts.bonus_position.set_weight(&mut ctx.accounts.bonus_state, weight)?;
    }
    Ok(())
}


/// Takes (part of) the admin deposit back: 100 % of the SOL, after the holding period. The reserve pays
/// what it can now, the rest becomes a refund ticket (same rules as every exit). The reward shares of that
/// SOL leave the wallet with it; the stake stays as orphan principal and refills the reserve, exactly as
/// after a refunded sale.
#[derive(Accounts)]
pub struct WithdrawAdminDeposit<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,
    #[account(
        mut,
        seeds = [ADMIN_DEPOSIT_SEED.as_bytes(), owner.key().as_ref()],
        bump = admin_deposit.bump,
        constraint = admin_deposit.owner == owner.key() @ ErrorCode::InvalidOwner,
    )]
    pub admin_deposit: Box<Account<'info, AdminDeposit>>,
    #[account(mut, seeds = [USER_STAKE_INFO_SEED.as_bytes(), owner.key().as_ref()], bump = user_stake_info.bump)]
    pub user_stake_info: Box<Account<'info, UserStakeInfo>>,
    #[account(mut, seeds = [SHARE_ADJUST_SEED.as_bytes(), owner.key().as_ref()], bump = share_adjust.bump)]
    pub share_adjust: Box<Account<'info, ShareAdjust>>,
    /// CHECK: the wallet's position lock `[refund_lock, owner]`; if it exists, an open vote must not lock it.
    #[account(seeds = [POSITION_LOCK_SEED.as_bytes(), owner.key().as_ref()], bump)]
    pub position_lock: UncheckedAccount<'info>,
    #[account(init_if_needed, payer = owner, seeds = [RESERVE_STATE_SEED.as_bytes()], bump, space = ReserveState::LEN)]
    pub reserve_state: Box<Account<'info, ReserveState>>,
    #[account(init_if_needed, payer = owner, seeds = [QUEUE_STATE_SEED.as_bytes()], bump, space = QueueState::LEN)]
    pub queue_state: Box<Account<'info, QueueState>>,
    /// CHECK: refund ticket PDA `[refund_ticket, owner, nonce]`, created by the handler only when part of the
    /// payout has to wait.
    #[account(mut)]
    pub ticket: UncheckedAccount<'info>,
    #[account(mut, address = global_config.sol_treasury_vault)]
    pub sol_treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(address = native_mint::ID @ ErrorCode::InvalidPoolAccount)]
    pub wsol_mint: Box<InterfaceAccount<'info, Mint>>,
    #[account(
        init_if_needed,
        payer = owner,
        associated_token::mint = wsol_mint,
        associated_token::authority = owner,
        associated_token::token_program = token_program,
    )]
    pub owner_wsol: Box<InterfaceAccount<'info, TokenAccount>>,
    /// CHECK: program authority PDA (signs the transfer).
    #[account(seeds = [AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,
    #[account(init_if_needed, payer = owner, seeds = [BONUS_STATE_SEED.as_bytes()], bump, space = BonusState::LEN)]
    pub bonus_state: Box<Account<'info, BonusState>>,
    #[account(init_if_needed, payer = owner, seeds = [BONUS_POSITION_SEED.as_bytes(), owner.key().as_ref()], bump, space = BonusPosition::LEN)]
    pub bonus_position: Box<Account<'info, BonusPosition>>,
    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

pub fn withdraw_admin_deposit(ctx: Context<WithdrawAdminDeposit>, sol_amount: u64, ticket_nonce: u64) -> Result<()> {
    let now = Clock::get()?.unix_timestamp;
    let d = &ctx.accounts.admin_deposit;
    require!(now >= d.unlock_at, ErrorCode::AdminDepositLocked);
    require!(sol_amount > 0 && sol_amount <= d.amount, ErrorCode::AdminDepositAmount);
    require!(ctx.accounts.share_adjust.shares_in >= sol_amount, ErrorCode::AdminDepositAmount);
    {
        let lock = &ctx.accounts.position_lock;
        if *lock.owner == crate::ID && lock.data_len() >= PositionLock::LEN {
            let l = PositionLock::try_deserialize(&mut &lock.data.borrow()[..])?;
            require!(now >= l.vote_lock_until, ErrorCode::VoteLocked);
        }
    }

    // settle the wallet's rewards with its shares before they shrink
    let idx = ctx.accounts.stake_info.reward_per_token_lxr_stored;
    {
        let user = &mut ctx.accounts.user_stake_info;
        let sa = &ctx.accounts.share_adjust;
        let accrued = (sa.effective_shares(user.total_staked_sol) as u128)
            .checked_mul(idx.checked_sub(user.lxr_reward_per_token_completed).ok_or(ErrorCode::MathOverflow)?)
            .ok_or(ErrorCode::MathOverflow)?
            / PRECISION;
        user.lxr_rewards_pending = user
            .lxr_rewards_pending
            .checked_add(u64::try_from(accrued).map_err(|_| error!(ErrorCode::MathOverflow))?)
            .ok_or(ErrorCode::MathOverflow)?;
        user.lxr_reward_per_token_completed = idx;
    }
    // as after a refunded sale: shares a blacklist already handed to voters leave the divisor with the
    // withdrawal (`divisor_exempt`), so they are not counted again as ownerless shares
    let consumed = ctx.accounts.share_adjust.withdraw_deposit(sol_amount);

    // --- payout: what the reserve can pay now, the rest waits in the refund queue ---
    let q = &mut ctx.accounts.queue_state;
    q.bump = ctx.bumps.queue_state;
    let free = if q.unreleased() > 0 { 0 } else { q.free_reserve(ctx.accounts.sol_treasury_vault.amount) };
    let (pay_now, queued) = split_refund(sol_amount, free);
    // 100 % means nothing may be dropped: a remainder too small for a ticket must be avoided by the amount
    require!(queued == 0 || queued >= MIN_TICKET_LAMPORTS, ErrorCode::PartnerExitDust);
    if pay_now > 0 {
        transfer_from_pool_vault_to_user(
            ctx.accounts.authority.to_account_info(),
            ctx.accounts.sol_treasury_vault.to_account_info(),
            ctx.accounts.owner_wsol.to_account_info(),
            ctx.accounts.wsol_mint.to_account_info(),
            ctx.accounts.token_program.to_account_info(),
            pay_now,
            ctx.accounts.wsol_mint.decimals,
            &[&[AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
        )?;
    }

    let d = &mut ctx.accounts.admin_deposit;
    d.amount -= sol_amount;
    d.withdrawn = d.withdrawn.checked_add(sol_amount).ok_or(ErrorCode::MathOverflow)?;
    let remaining = d.amount;

    // the SOL stays staked as orphan principal; the payout is debt of the reserve (as after a refunded sale)
    let rs = &mut ctx.accounts.reserve_state;
    rs.bump = ctx.bumps.reserve_state;
    rs.orphan_principal = rs.orphan_principal.checked_add(sol_amount).ok_or(ErrorCode::MathOverflow)?;
    rs.divisor_exempt = rs.divisor_exempt.checked_add(consumed).ok_or(ErrorCode::MathOverflow)?;
    rs.reserve_debt = rs.reserve_debt.checked_add(sol_amount).ok_or(ErrorCode::MathOverflow)?;
    rs.total_refunded = rs.total_refunded.checked_add(pay_now).ok_or(ErrorCode::MathOverflow)?;

    if queued > 0 {
        let q = &mut ctx.accounts.queue_state;
        require!(q.unreleased().checked_add(queued).ok_or(ErrorCode::MathOverflow)? <= rs.queue_cover(), ErrorCode::RefundQueueFull);
        let id = q.ticket_count;
        let owner_key = ctx.accounts.owner.key();
        let nonce_bytes = ticket_nonce.to_le_bytes();
        let (expected, bump) = Pubkey::find_program_address(&[REFUND_TICKET_SEED.as_bytes(), owner_key.as_ref(), &nonce_bytes], ctx.program_id);
        require_keys_eq!(ctx.accounts.ticket.key(), expected, ErrorCode::InvalidTicket);
        require_keys_eq!(*ctx.accounts.ticket.owner, ctx.accounts.system_program.key(), ErrorCode::InvalidTicket);
        let ticket_ai = ctx.accounts.ticket.to_account_info();
        crate::utils::create_pda_account(
            &ctx.accounts.owner.to_account_info(),
            &ticket_ai,
            &ctx.accounts.system_program.to_account_info(),
            &[REFUND_TICKET_SEED.as_bytes(), owner_key.as_ref(), &nonce_bytes, &[bump]],
            RefundTicket::LEN as u64,
            Rent::get()?.minimum_balance(RefundTicket::LEN),
            ctx.program_id,
        )?;
        let t = RefundTicket { owner: owner_key, id, nonce: ticket_nonce, start: q.total, amount: queued, paid: 0, bump };
        t.try_serialize(&mut &mut ticket_ai.try_borrow_mut_data()?[..])?;
        q.total = q.total.checked_add(queued).ok_or(ErrorCode::MathOverflow)?;
        q.ticket_count = q.ticket_count.checked_add(1).ok_or(ErrorCode::MathOverflow)?;
        emit!(RefundTicketCreated { owner: t.owner, id, amount: queued, start: t.start });
    }

    // fewer reward shares: new bonus weight
    {
        let shares = ctx.accounts.share_adjust.effective_shares(ctx.accounts.user_stake_info.total_staked_sol);
        let u = &ctx.accounts.user_stake_info;
        let weight = bonus_weight(u.total_staked_sol, u.base_lxr_holdings, shares, u.blacklisted_sol);
        ctx.accounts.bonus_state.bump = ctx.bumps.bonus_state;
        ctx.accounts.bonus_position.init(ctx.accounts.owner.key(), ctx.bumps.bonus_position);
        ctx.accounts.bonus_position.set_weight(&mut ctx.accounts.bonus_state, weight)?;
    }

    emit!(AdminDepositWithdrawn { owner: ctx.accounts.owner.key(), sol: sol_amount, sol_paid_now: pay_now, sol_queued: queued, remaining });
    crate::utils::charge_service_fee(
        &ctx.accounts.owner.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        pay_now,
    )?;
    Ok(())
}

/// TEST HELPER: only does anything in the devnet build (feature `devnet`). It creates shares for the
/// admin stake account out of thin air so that `claim_admin_stake` can be tried on a test network.
/// In every other build it fails at once.
#[derive(Accounts)]
pub struct DevSeedAdminStake<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,
    #[account(seeds = [GLOBAL_CONFIG_SEED.as_bytes()], bump)]
    pub global_config: Box<Account<'info, GlobalConfig>>,
    #[account(mut, address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,
    #[account(mut, seeds = [ADMIN_STAKE_INFO_SEED.as_bytes()], bump)]
    pub admin_stake_info: Box<Account<'info, UserStakeInfo>>,
}

pub fn dev_seed_admin_stake(ctx: Context<DevSeedAdminStake>, amount: u64) -> Result<()> {
    #[cfg(feature = "devnet")]
    {
        let admin = &mut ctx.accounts.admin_stake_info;
        require!(admin.owner == Pubkey::default() || admin.owner == ctx.accounts.owner.key(), ErrorCode::InvalidOwner);
        admin.owner = ctx.accounts.owner.key();
        admin.lxr_reward_per_token_completed = ctx.accounts.stake_info.reward_per_token_lxr_stored;
        admin.total_staked_sol = admin.total_staked_sol.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
        let si = &mut ctx.accounts.stake_info;
        si.total_staked_sol = si.total_staked_sol.checked_add(amount).ok_or(ErrorCode::MathOverflow)?;
        return Ok(());
    }
    #[cfg(not(feature = "devnet"))]
    {
        let _ = (ctx, amount);
        err!(ErrorCode::NotApproved)
    }
}

/// TEST HELPER (devnet build only): closes an account that an OLDER test version of this program
/// created with a smaller layout (reserve state or a position lock), so the new version can create
/// it afresh. It only touches accounts whose size is exactly the legacy size. On mainnet such
/// accounts never existed, and in every non-devnet build this fails at once.
#[derive(Accounts)]
pub struct DevCloseLegacy<'info> {
    #[account(mut)]
    pub caller: Signer<'info>,
    /// CHECK: address is derived and compared in the handler.
    #[account(mut)]
    pub target: UncheckedAccount<'info>,
}

/// `kind` 0 = reserve state, 1 = position lock of `owner`.
pub fn dev_close_legacy(ctx: Context<DevCloseLegacy>, kind: u8, owner: Pubkey) -> Result<()> {
    #[cfg(feature = "devnet")]
    {
        let (expected, legacy_len) = match kind {
            0 => (Pubkey::find_program_address(&[RESERVE_STATE_SEED.as_bytes()], &crate::ID).0, 81usize),
            1 => (Pubkey::find_program_address(&[POSITION_LOCK_SEED.as_bytes(), owner.as_ref()], &crate::ID).0, 73usize),
            _ => return err!(ErrorCode::NotApproved),
        };
        let target = ctx.accounts.target.to_account_info();
        require_keys_eq!(target.key(), expected, ErrorCode::InvalidOwner);
        require_keys_eq!(*target.owner, crate::ID, ErrorCode::InvalidOwner);
        require!(target.data_len() == legacy_len, ErrorCode::NotApproved);
        let lamports = target.lamports();
        **target.lamports.borrow_mut() = 0;
        **ctx.accounts.caller.to_account_info().lamports.borrow_mut() += lamports;
        target.assign(&anchor_lang::system_program::ID);
        target.resize(0)?;
        return Ok(());
    }
    #[cfg(not(feature = "devnet"))]
    {
        let _ = (ctx, kind, owner);
        err!(ErrorCode::NotApproved)
    }
}
