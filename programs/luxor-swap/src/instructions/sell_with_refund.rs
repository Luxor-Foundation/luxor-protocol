use crate::error::ErrorCode;
use crate::states::*;
use crate::utils::transfer_from_pool_vault_to_user;
use crate::PRECISION;
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::Instruction;
use anchor_lang::solana_program::program::invoke;
use anchor_spl::associated_token::AssociatedToken;
use anchor_spl::token::spl_token::native_mint;
use anchor_spl::token::Token;
use anchor_spl::token_interface::{Mint, TokenAccount};

/// Minimum span (seconds) between the two oracle observations used for the TWAP.
#[cfg(not(feature = "devnet"))]
pub const TWAP_MIN_WINDOW_SECS: u64 = 1_800;
#[cfg(feature = "devnet")]
pub const TWAP_MIN_WINDOW_SECS: u64 = 60;

/// Largest accepted shortfall of the sale proceeds below the oracle fair value.
/// This is the only part of a loss that can be caused by the seller's own
/// price impact, so it is also the most a manipulator can extract per call.
pub const MAX_DEVIATION_BPS: u128 = 300; // 3 %

/// How long a registered position must rest before it can be sold with refund.
#[cfg(not(feature = "devnet"))]
pub const LOCK_SECS: i64 = 7 * 24 * 3600;
#[cfg(feature = "devnet")]
pub const LOCK_SECS: i64 = 90;

/// Newest oracle observation must not be older than this.
#[cfg(not(feature = "devnet"))]
pub const MAX_ORACLE_AGE_SECS: u64 = 3_600;
#[cfg(feature = "devnet")]
pub const MAX_ORACLE_AGE_SECS: u64 = 900;
const BPS_DENOMINATOR: u128 = 10_000;

// Raydium CPMM `ObservationState` layout (8 byte Anchor discriminator first).
const OBS_INITIALIZED_OFFSET: usize = 8;
const OBS_INDEX_OFFSET: usize = 9;
const OBS_POOL_ID_OFFSET: usize = 11;
const OBS_ARRAY_OFFSET: usize = 43;
const OBS_ENTRY_SIZE: usize = 8 + 16 + 16;
const OBS_COUNT: usize = 100;
const OBS_MIN_LEN: usize = OBS_ARRAY_OFFSET + OBS_COUNT * OBS_ENTRY_SIZE;


/// Sell purchased LXR through the Raydium pool and get the SOL shortfall refunded.
///
/// The sale is executed inside this instruction so the received SOL is measured
/// on-chain (balance difference of the user's WSOL account). Nothing the user
/// or the admin claims is trusted.
///
/// Refund = SOL paid for the sold share of the position − SOL received.
/// Never more than that, never more than the SOL treasury holds, and only if the
/// proceeds are within `MAX_DEVIATION_BPS` of the oracle (TWAP) value.
#[derive(Accounts)]
pub struct SellWithRefund<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(
        seeds = [GLOBAL_CONFIG_SEED.as_bytes()],
        bump,
        constraint = global_config.redeem_enabled @ ErrorCode::PurchaseDisabled,
    )]
    pub global_config: Box<Account<'info, GlobalConfig>>,

    #[account(
        mut,
        seeds = [USER_STAKE_INFO_SEED.as_bytes(), owner.key().as_ref()],
        bump = user_stake_info.bump,
        constraint = user_stake_info.owner == owner.key() @ ErrorCode::InvalidOwner,
    )]
    pub user_stake_info: Box<Account<'info, UserStakeInfo>>,

    /// Snapshot + lock from `register_position`.
    /// Refund snapshot. A position from before the upgrade has none yet: it is created here
    /// (`PositionLock::ensure_legacy`), so no separate registration is needed.
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [POSITION_LOCK_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        space = PositionLock::LEN,
    )]
    pub position_lock: Box<Account<'info, PositionLock>>,

    /// Reward shares handed in/out (blacklist, one-time admin stake transfer). Created on first use.
    #[account(
        init_if_needed,
        seeds = [SHARE_ADJUST_SEED.as_bytes(), owner.key().as_ref()],
        bump,
        payer = owner,
        space = ShareAdjust::LEN,
    )]
    pub share_adjust: Box<Account<'info, ShareAdjust>>,

    /// Refund and refill bookkeeping (created by the first seller).
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [RESERVE_STATE_SEED.as_bytes()],
        bump,
        space = ReserveState::LEN,
    )]
    pub reserve_state: Box<Account<'info, ReserveState>>,

    /// Waiting line for refunds the reserve cannot pay at once.
    #[account(
        init_if_needed,
        payer = owner,
        seeds = [QUEUE_STATE_SEED.as_bytes()],
        bump,
        space = QueueState::LEN,
    )]
    pub queue_state: Box<Account<'info, QueueState>>,

    /// CHECK: the ticket for this sale, `[refund_ticket, owner, ticket_nonce]`. Only used (and created, paid
    /// for by the seller) when part of the refund has to wait; checked in the handler.
    #[account(mut)]
    pub ticket: UncheckedAccount<'info>,

    #[account(mut, address = global_config.stake_info)]
    pub stake_info: Box<Account<'info, StakeInfo>>,

    /// LXR rewards vault (source of forfeited rewards).
    #[account(mut, address = global_config.lxr_reward_vault)]
    pub luxor_reward_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// LXR treasury vault (receives forfeited rewards).
    #[account(mut, address = global_config.lxr_treasury_vault)]
    pub luxor_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// CHECK: PDA derivation enforced by seeds; signs the refund transfer.
    #[account(seeds = [crate::AUTH_SEED.as_bytes()], bump)]
    pub authority: UncheckedAccount<'info>,

    #[account(address = crate::luxor_mint::id() @ ErrorCode::InvalidLuxorMint)]
    pub luxor_mint: Box<InterfaceAccount<'info, Mint>>,

    #[account(address = native_mint::ID @ ErrorCode::InvalidPoolAccount)]
    pub wsol_mint: Box<InterfaceAccount<'info, Mint>>,

    /// The user's LXR account the sold LXR is taken from.
    #[account(
        mut,
        associated_token::mint = luxor_mint,
        associated_token::authority = owner,
        associated_token::token_program = token_program,
    )]
    pub owner_lxr_token: Box<InterfaceAccount<'info, TokenAccount>>,

    /// The user's WSOL account: receives the sale proceeds and the refund.
    #[account(
        init_if_needed,
        payer = owner,
        associated_token::mint = wsol_mint,
        associated_token::authority = owner,
        associated_token::token_program = token_program,
    )]
    pub owner_wsol_token: Box<InterfaceAccount<'info, TokenAccount>>,

    /// SOL treasury (WSOL). Funded by buyback fees; pays the refunds.
    #[account(mut, address = global_config.sol_treasury_vault)]
    pub sol_treasury_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// CHECK: Raydium pool, address pinned.
    #[account(mut, address = crate::luxor_pool_state::id())]
    pub pool_state: UncheckedAccount<'info>,

    /// CHECK: pinned to `pool_state.amm_config` in the handler.
    pub amm_config: UncheckedAccount<'info>,

    /// CHECK: Raydium vault authority PDA, address pinned.
    #[account(address = crate::vault_and_lp_mint_auth::id())]
    pub raydium_authority: UncheckedAccount<'info>,

    #[account(mut)]
    pub token_0_vault: Box<InterfaceAccount<'info, TokenAccount>>,
    #[account(mut)]
    pub token_1_vault: Box<InterfaceAccount<'info, TokenAccount>>,

    /// CHECK: pinned to `pool_state.observation_key`, owner pinned to Raydium.
    #[account(mut, owner = crate::raydium_cpmm::id() @ ErrorCode::InvalidPoolAccount)]
    pub observation_state: UncheckedAccount<'info>,

    /// CHECK: Raydium CPMM program, address pinned.
    #[account(address = crate::raydium_cpmm::id())]
    pub cp_swap_program: UncheckedAccount<'info>,

    pub token_program: Program<'info, Token>,
    pub associated_token_program: Program<'info, AssociatedToken>,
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
    /// CHECK: protocol fee wallet (fixed address), receives the service fee
    #[account(mut, address = crate::constants::FEE_WALLET @ crate::error::ErrorCode::InvalidFeeWallet)]
    pub fee_wallet: UncheckedAccount<'info>,
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested below)
// ---------------------------------------------------------------------------

/// SOL basis (lamports) of `amount` LXR out of a position of `base` LXR that cost
/// `total_staked` lamports. Selling the whole position returns the whole basis.
pub fn pro_rata_basis(total_staked: u64, base: u64, amount: u64) -> Result<u64> {
    require!(base > 0 && amount > 0 && amount <= base, ErrorCode::InvalidSellAmount);
    if amount == base {
        return Ok(total_staked);
    }
    let v = (total_staked as u128)
        .checked_mul(amount as u128)
        .ok_or(ErrorCode::MathOverflow)?
        / (base as u128);
    u64::try_from(v).map_err(|_| error!(ErrorCode::MathOverflow))
}

/// Refund claim: shortfall of the proceeds against the (pool-priced) basis. Never above the basis.
pub fn refund_loss(basis: u64, received: u64) -> u64 {
    basis.saturating_sub(received)
}

/// Applies the allowed deviation to a fair value (lamports).
pub fn floor_from_fair(fair: u128) -> Result<u64> {
    let floor = fair
        .checked_mul(BPS_DENOMINATOR - MAX_DEVIATION_BPS)
        .ok_or(ErrorCode::MathOverflow)?
        / BPS_DENOMINATOR;
    let floor = u64::try_from(floor).map_err(|_| error!(ErrorCode::MathOverflow))?;
    require_gt!(floor, 0, ErrorCode::OracleNotReady);
    Ok(floor)
}

/// Lowest acceptable proceeds at oracle price `price_x32` (lamports per LXR
/// base unit, scaled by 2^32).
pub fn oracle_floor(amount: u64, price_x32: u128) -> Result<u64> {
    floor_from_fair(
        (amount as u128).checked_mul(price_x32).ok_or(ErrorCode::MathOverflow)? >> 32,
    )
}

/// Lowest acceptable proceeds at the current pool reserves (no fees, no impact).
/// Together with the TWAP floor this blocks selling into a stale, too-low TWAP.
pub fn spot_floor(amount: u64, vault_sol: u64, vault_lxr: u64) -> Result<u64> {
    require_gt!(vault_lxr, 0, ErrorCode::OracleNotReady);
    floor_from_fair(
        (amount as u128).checked_mul(vault_sol as u128).ok_or(ErrorCode::MathOverflow)?
            / (vault_lxr as u128),
    )
}

/// True once `lock_secs` have passed since `registered_at`.
pub fn lock_expired(registered_at: i64, now: i64, lock_secs: i64) -> bool {
    registered_at.checked_add(lock_secs).map_or(false, |end| now >= end)
}

/// Market value (lamports) of `lxr` at the lower of the pool's spot price and the
/// TWAP. Raising either one needs more than one transaction, so pumping the pool
/// right before registering cannot inflate it.
pub fn market_value(lxr: u64, vault_sol: u64, vault_lxr: u64, twap_x32: u128) -> Result<u64> {
    require_gt!(vault_lxr, 0, ErrorCode::OracleNotReady);
    let spot = (lxr as u128).checked_mul(vault_sol as u128).ok_or(ErrorCode::MathOverflow)? / (vault_lxr as u128);
    let twap = (lxr as u128).checked_mul(twap_x32).ok_or(ErrorCode::MathOverflow)? >> 32;
    u64::try_from(spot.min(twap)).map_err(|_| error!(ErrorCode::MathOverflow))
}

/// Checks that the vaults and the oracle belong to the pinned pool.
pub fn check_pool_accounts(pool: &PoolState, vault0: &Pubkey, vault1: &Pubkey, observation: &Pubkey) -> Result<()> {
    require_keys_eq!(pool.token_0_mint, native_mint::ID, ErrorCode::InvalidPoolAccount);
    require_keys_eq!(pool.token_1_mint, crate::luxor_mint::id(), ErrorCode::InvalidPoolAccount);
    require_keys_eq!(pool.token_0_vault, *vault0, ErrorCode::InvalidPoolAccount);
    require_keys_eq!(pool.token_1_vault, *vault1, ErrorCode::InvalidPoolAccount);
    require_keys_eq!(pool.observation_key, *observation, ErrorCode::InvalidPoolAccount);
    Ok(())
}

/// TWAP price with the age check, shared by sell and register.
pub fn fresh_twap(observation: &UncheckedAccount, pool_key: &Pubkey, now: i64) -> Result<u128> {
    let (price, newest_ts) = twap_token1_price_x32(&observation.data.borrow(), pool_key, TWAP_MIN_WINDOW_SECS)?;
    require!((now.max(0) as u64).saturating_sub(newest_ts) <= MAX_ORACLE_AGE_SECS, ErrorCode::OracleStale);
    Ok(price)
}

fn read_u64(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}
fn read_u128(d: &[u8], o: usize) -> u128 {
    u128::from_le_bytes(d[o..o + 16].try_into().unwrap())
}

/// Time-weighted price of token_1 (LXR) in token_0 (WSOL), x32, from Raydium's
/// observation buffer. Uses the newest observation and the closest older one
/// that is at least `min_window` seconds before it. The current block's swaps
/// are not part of it, so a same-block price push cannot move it.
pub fn twap_token1_price_x32(data: &[u8], pool: &Pubkey, min_window: u64) -> Result<(u128, u64)> {
    require!(data.len() >= OBS_MIN_LEN, ErrorCode::InvalidPoolAccount);
    require!(data[OBS_INITIALIZED_OFFSET] == 1, ErrorCode::OracleNotReady);
    require!(
        &data[OBS_POOL_ID_OFFSET..OBS_POOL_ID_OFFSET + 32] == pool.as_ref(),
        ErrorCode::InvalidPoolAccount
    );
    let idx = u16::from_le_bytes([data[OBS_INDEX_OFFSET], data[OBS_INDEX_OFFSET + 1]]) as usize;
    require!(idx < OBS_COUNT, ErrorCode::InvalidPoolAccount);

    let entry = |i: usize| OBS_ARRAY_OFFSET + i * OBS_ENTRY_SIZE;
    let new_ts = read_u64(data, entry(idx));
    let new_cum = read_u128(data, entry(idx) + 8 + 16);
    require!(new_ts > 0, ErrorCode::OracleNotReady);

    // Walk backwards through the ring for the first observation old enough.
    for step in 1..OBS_COUNT {
        let i = (idx + OBS_COUNT - step) % OBS_COUNT;
        let ts = read_u64(data, entry(i));
        if ts == 0 || ts >= new_ts {
            break; // unused slot or wrapped past the oldest entry
        }
        if new_ts - ts >= min_window {
            let old_cum = read_u128(data, entry(i) + 8 + 16);
            let dt = (new_ts - ts) as u128;
            return Ok((new_cum.wrapping_sub(old_cum) / dt, new_ts));
        }
    }
    err!(ErrorCode::OracleNotReady)
}

// ---------------------------------------------------------------------------
// Instruction
// ---------------------------------------------------------------------------

/// `lxr_amount`: LXR to sell now (1..=`base_lxr_holdings`). Sell everything in
/// one call or in several pro-rata tranches.
///
/// The protocol always works out the refund itself. What the reserve can pay at once is paid at once;
/// the rest becomes a ticket in the refund queue and is paid as the reserve is refilled.
pub fn sell_with_refund(ctx: Context<SellWithRefund>, lxr_amount: u64, ticket_nonce: u64) -> Result<()> {
    let user = &mut ctx.accounts.user_stake_info;
    let stake_info = &mut ctx.accounts.stake_info;

    require!(user.blacklisted_sol == 0, ErrorCode::UserBlacklisted);
    ctx.accounts.position_lock.ensure_legacy(ctx.accounts.owner.key(), ctx.bumps.position_lock, user.base_lxr_holdings, user.total_staked_sol)?;

    // --- Lock: the position must be registered, unchanged and rested ---
    let now = Clock::get()?.unix_timestamp;
    {
        let lock = &ctx.accounts.position_lock;
        require!(
            lock.locked_base == user.base_lxr_holdings && lock.locked_sol == user.total_staked_sol,
            ErrorCode::PositionChanged
        );
        require!(lock_expired(lock.registered_at, now, LOCK_SECS), ErrorCode::LockNotExpired);
        require!(now >= lock.vote_lock_until, ErrorCode::VoteLocked);
    }
    // SOL really paid for this share (leaves the user's position) and the pool-priced
    // share of it (the only part that can be refunded).
    let paid_basis = pro_rata_basis(user.total_staked_sol, user.base_lxr_holdings, lxr_amount)?;
    let fair_basis = pro_rata_basis(ctx.accounts.position_lock.fair_sol, user.base_lxr_holdings, lxr_amount)?
        .min(paid_basis);
    require_gte!(ctx.accounts.owner_lxr_token.amount, lxr_amount, ErrorCode::InsufficientLxr);

    // --- Pool checks: everything the swap touches must belong to the pinned pool ---
    let pool = PoolState::try_deserialize(&mut &ctx.accounts.pool_state.data.borrow()[..])?;
    check_pool_accounts(
        &pool,
        &ctx.accounts.token_0_vault.key(),
        &ctx.accounts.token_1_vault.key(),
        &ctx.accounts.observation_state.key(),
    )?;
    require_keys_eq!(pool.amm_config, ctx.accounts.amm_config.key(), ErrorCode::InvalidPoolAccount);

    // --- Oracle floor for the proceeds ---
    let price_x32 = fresh_twap(&ctx.accounts.observation_state, &ctx.accounts.pool_state.key(), now)?;
    // The higher of the TWAP floor and the spot floor: a stale-low TWAP cannot
    // be used after a price rise, and a same-block price dump cannot lower it.
    let min_out = oracle_floor(lxr_amount, price_x32)?.max(spot_floor(
        lxr_amount,
        ctx.accounts.token_0_vault.amount,
        ctx.accounts.token_1_vault.amount,
    )?);

    // --- Settle the user's pending LXR rewards before the stake shrinks ---
    let pending_idx = stake_info
        .reward_per_token_lxr_stored
        .checked_sub(user.lxr_reward_per_token_completed)
        .ok_or(ErrorCode::MathOverflow)?;
    let accrued = u64::try_from(
        (ctx.accounts.share_adjust.effective_shares(user.total_staked_sol) as u128).checked_mul(pending_idx).ok_or(ErrorCode::MathOverflow)? / PRECISION,
    )
    .map_err(|_| error!(ErrorCode::MathOverflow))?;
    ctx.accounts.bonus_position.settle(&ctx.accounts.bonus_state)?;
    let accrued = accrued.checked_add(ctx.accounts.bonus_position.accrued).ok_or(ErrorCode::MathOverflow)?;
    ctx.accounts.bonus_position.accrued = 0;
    // Same anti-dilution rule as `redeem`: holding less LXR than the recorded
    // base pro-rates the rewards; the rest is forfeited to the treasury.
    let wallet_lxr = ctx.accounts.owner_lxr_token.amount;
    let effective_base = ctx.accounts.share_adjust.effective_base(user.base_lxr_holdings);
    let (kept, forfeited) = if wallet_lxr < effective_base {
        let kept = u64::try_from(
            (accrued as u128).checked_mul(wallet_lxr as u128).ok_or(ErrorCode::MathOverflow)?
                / (effective_base as u128),
        )
        .map_err(|_| error!(ErrorCode::MathOverflow))?;
        (kept, accrued - kept)
    } else {
        (accrued, 0)
    };
    user.lxr_rewards_pending = user.lxr_rewards_pending.checked_add(kept).ok_or(ErrorCode::MathOverflow)?;
    user.total_lxr_forfeited = user.total_lxr_forfeited.checked_add(forfeited).ok_or(ErrorCode::MathOverflow)?;
    stake_info.total_lxr_forfeited = stake_info.total_lxr_forfeited.checked_add(forfeited).ok_or(ErrorCode::MathOverflow)?;
    user.lxr_reward_per_token_completed = stake_info.reward_per_token_lxr_stored;
    if forfeited > 0 {
        transfer_from_pool_vault_to_user(
            ctx.accounts.authority.to_account_info(),
            ctx.accounts.luxor_reward_vault.to_account_info(),
            ctx.accounts.luxor_vault.to_account_info(),
            ctx.accounts.luxor_mint.to_account_info(),
            ctx.accounts.token_program.to_account_info(),
            forfeited,
            ctx.accounts.luxor_mint.decimals,
            &[&[crate::AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
        )?;
    }

    // --- Sell on Raydium (user signs as payer); measure proceeds by balance delta ---
    let wsol_before = ctx.accounts.owner_wsol_token.amount;
    let mut data = crate::sp::hash::hash(b"global:swap_base_input").to_bytes()[..8].to_vec();
    data.extend(lxr_amount.to_le_bytes());
    data.extend(min_out.to_le_bytes()); // Borsh of two u64 values

    let a = &ctx.accounts;
    let metas = vec![
        AccountMeta::new(a.owner.key(), true),
        AccountMeta::new_readonly(a.raydium_authority.key(), false),
        AccountMeta::new_readonly(a.amm_config.key(), false),
        AccountMeta::new(a.pool_state.key(), false),
        AccountMeta::new(a.owner_lxr_token.key(), false), // input
        AccountMeta::new(a.owner_wsol_token.key(), false), // output
        AccountMeta::new(a.token_1_vault.key(), false), // input vault
        AccountMeta::new(a.token_0_vault.key(), false), // output vault
        AccountMeta::new_readonly(a.token_program.key(), false),
        AccountMeta::new_readonly(a.token_program.key(), false),
        AccountMeta::new_readonly(a.luxor_mint.key(), false),
        AccountMeta::new_readonly(a.wsol_mint.key(), false),
        AccountMeta::new(a.observation_state.key(), false),
    ];
    let infos = vec![
        a.owner.to_account_info(),
        a.raydium_authority.to_account_info(),
        a.amm_config.to_account_info(),
        a.pool_state.to_account_info(),
        a.owner_lxr_token.to_account_info(),
        a.owner_wsol_token.to_account_info(),
        a.token_1_vault.to_account_info(),
        a.token_0_vault.to_account_info(),
        a.token_program.to_account_info(),
        a.token_program.to_account_info(),
        a.luxor_mint.to_account_info(),
        a.wsol_mint.to_account_info(),
        a.observation_state.to_account_info(),
        a.cp_swap_program.to_account_info(),
    ];
    invoke(&Instruction { program_id: crate::raydium_cpmm::id(), accounts: metas, data }, &infos)?;

    ctx.accounts.owner_wsol_token.reload()?;
    let received = ctx
        .accounts
        .owner_wsol_token
        .amount
        .checked_sub(wsol_before)
        .ok_or(ErrorCode::MathOverflow)?;
    require_gte!(received, min_out, ErrorCode::PriceBelowOracleFloor);

    // --- Refund the shortfall from the SOL treasury (capped by its balance) ---
    // What the reserve can pay now (money promised to waiting tickets is not free); the rest waits.
    let q = &mut ctx.accounts.queue_state;
    q.bump = ctx.bumps.queue_state;
    let loss = refund_loss(fair_basis, received);
    // While tickets are waiting for money nothing is paid out of turn: outside money that reached the vault
    // without going through the queue (a plain transfer) must not let a new sale jump the line.
    let free = if q.unreleased() > 0 { 0 } else { q.free_reserve(ctx.accounts.sol_treasury_vault.amount) };
    let (refund, queued_raw) = split_refund(loss, free);
    // A shortfall below 0.001 SOL gets no ticket and is not owed (bounded per sale).
    let queued = if queued_raw >= MIN_TICKET_LAMPORTS { queued_raw } else { 0 };
    transfer_from_pool_vault_to_user(
        ctx.accounts.authority.to_account_info(),
        ctx.accounts.sol_treasury_vault.to_account_info(),
        ctx.accounts.owner_wsol_token.to_account_info(),
        ctx.accounts.wsol_mint.to_account_info(),
        ctx.accounts.token_program.to_account_info(),
        refund,
        ctx.accounts.wsol_mint.decimals,
        &[&[crate::AUTH_SEED.as_bytes(), &[ctx.bumps.authority]]],
    )?;

    // --- Close out the sold share of the position (no reward share on refunded SOL) ---
    // `stake_info.total_staked_sol` is deliberately NOT reduced: it is only the
    // divisor of the buyback reward index. Keeping the exited share in it avoids
    // a windfall for remaining stakers and a division by zero when the last user
    // leaves; rewards of that share stay in the reward vault.
    let user = &mut ctx.accounts.user_stake_info;
    user.total_staked_sol = user.total_staked_sol.checked_sub(paid_basis).ok_or(ErrorCode::MathOverflow)?;
    user.base_lxr_holdings = user.base_lxr_holdings.checked_sub(lxr_amount).ok_or(ErrorCode::MathOverflow)?;
    let sa = &mut ctx.accounts.share_adjust;
    sa.owner = ctx.accounts.owner.key();
    sa.bump = ctx.bumps.share_adjust;
    let consumed = sa.after_sale(paid_basis, lxr_amount);
    let lock = &mut ctx.accounts.position_lock;
    lock.locked_base = user.base_lxr_holdings;
    lock.locked_sol = user.total_staked_sol;
    lock.fair_sol = lock.fair_sol.checked_sub(fair_basis).ok_or(ErrorCode::MathOverflow)?;

    // The paid share stays staked as orphan principal; the refund is debt of the reserve.
    let rs = &mut ctx.accounts.reserve_state;
    rs.bump = ctx.bumps.reserve_state;
    rs.orphan_principal = rs.orphan_principal.checked_add(paid_basis).ok_or(ErrorCode::MathOverflow)?;
    rs.divisor_exempt = rs.divisor_exempt.checked_add(consumed).ok_or(ErrorCode::MathOverflow)?;
    // The debt covers what was paid now and what is queued: both are refilled from orphan principal.
    rs.reserve_debt = rs.reserve_debt.checked_add(refund).ok_or(ErrorCode::MathOverflow)?.checked_add(queued).ok_or(ErrorCode::MathOverflow)?;
    rs.total_refunded = rs.total_refunded.checked_add(refund).ok_or(ErrorCode::MathOverflow)?;

    // --- Ticket for the part the reserve cannot pay yet ---
    if queued > 0 {
        let q = &mut ctx.accounts.queue_state;
        // Cap: what still waits for money (not yet released) can never exceed the orphan principal that
        // will refill it. Money that was already released sits in the vault and needs no cover.
        require!(q.unreleased().checked_add(queued).ok_or(ErrorCode::MathOverflow)? <= rs.queue_cover(), ErrorCode::RefundQueueFull);
        let id = q.ticket_count;
        let owner_key = ctx.accounts.owner.key();
        let nonce_bytes = ticket_nonce.to_le_bytes();
        let (expected, bump) = Pubkey::find_program_address(&[REFUND_TICKET_SEED.as_bytes(), owner_key.as_ref(), &nonce_bytes], ctx.program_id);
        require_keys_eq!(ctx.accounts.ticket.key(), expected, ErrorCode::InvalidTicket);
        // the address must not hold a ticket already (the same wallet reusing a nonce)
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

    emit!(LxrSoldWithRefund {
        user: ctx.accounts.owner.key(),
        lxr_sold: lxr_amount,
        sol_basis: paid_basis,
        sol_fair: fair_basis,
        sol_received: received,
        sol_refunded: refund,
        sol_queued: queued,
    });
    {
        let shares = ctx.accounts.share_adjust.effective_shares(ctx.accounts.user_stake_info.total_staked_sol);
        let u = &ctx.accounts.user_stake_info;
        let weight = bonus_weight(u.total_staked_sol, u.base_lxr_holdings, shares, u.blacklisted_sol);
        ctx.accounts.bonus_state.bump = ctx.bumps.bonus_state;
        ctx.accounts.bonus_position.init(ctx.accounts.owner.key(), ctx.bumps.bonus_position);
        ctx.accounts.bonus_position.set_weight(&mut ctx.accounts.bonus_state, weight)?;
    }
    crate::utils::charge_service_fee(
        &ctx.accounts.owner.to_account_info(),
        &ctx.accounts.fee_wallet.to_account_info(),
        &ctx.accounts.system_program.to_account_info(),
        received.saturating_add(refund), // all SOL the seller gets now: pool proceeds and refund
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs_buffer(pool: &Pubkey, idx: u16, entries: &[(usize, u64, u128)]) -> Vec<u8> {
        let mut d = vec![0u8; OBS_MIN_LEN + 32];
        d[OBS_INITIALIZED_OFFSET] = 1;
        d[OBS_INDEX_OFFSET..OBS_INDEX_OFFSET + 2].copy_from_slice(&idx.to_le_bytes());
        d[OBS_POOL_ID_OFFSET..OBS_POOL_ID_OFFSET + 32].copy_from_slice(pool.as_ref());
        for (i, ts, cum1) in entries {
            let o = OBS_ARRAY_OFFSET + i * OBS_ENTRY_SIZE;
            d[o..o + 8].copy_from_slice(&ts.to_le_bytes());
            d[o + 24..o + 40].copy_from_slice(&cum1.to_le_bytes());
        }
        d
    }

    #[test]
    fn basis_full_and_pro_rata() {
        assert_eq!(pro_rata_basis(1_000, 100, 100).unwrap(), 1_000);
        assert_eq!(pro_rata_basis(1_000, 100, 25).unwrap(), 250);
        assert_eq!(pro_rata_basis(1_001, 100, 1).unwrap(), 10); // rounds down
        assert!(pro_rata_basis(1_000, 100, 0).is_err());
        assert!(pro_rata_basis(1_000, 100, 101).is_err());
        assert!(pro_rata_basis(1_000, 0, 1).is_err());
        // no overflow with u64::MAX inputs
        assert_eq!(pro_rata_basis(u64::MAX, u64::MAX, u64::MAX - 1).unwrap(), u64::MAX - 1);
    }

    #[test]
    fn basis_tranches_never_exceed_total() {
        let (mut total, mut base, mut sum) = (1_234_567_891u64, 987_654_321u64, 0u64);
        for amt in [123_456_789u64, 500_000_000, 364_197_532] {
            let b = pro_rata_basis(total, base, amt).unwrap();
            sum += b;
            total -= b;
            base -= amt;
        }
        assert_eq!(base, 0);
        assert_eq!(sum + total, 1_234_567_891); // nothing created or lost
        assert_eq!(total, 0, "last tranche takes the remainder");
    }

    #[test]
    fn refund_is_difference_capped_and_never_negative() {
        assert_eq!(refund_loss(100, 80), 20);
        assert_eq!(refund_loss(100, 100), 0); // no loss
        assert_eq!(refund_loss(100, 150), 0); // gain: nothing deducted
        assert_eq!(refund_loss(100, 0), 100); // never above the basis
    }

    #[test]
    fn floor_applies_deviation() {
        // 1 LXR unit = 0.5 lamport -> price_x32 = 2^31; 1_000_000 units fair = 500_000
        let p = 1u128 << 31;
        assert_eq!(oracle_floor(1_000_000, p).unwrap(), 485_000); // 3 % below 500_000
        assert!(oracle_floor(1, 0).is_err()); // no price
        assert!(oracle_floor(u64::MAX, u128::MAX).is_err()); // overflow handled
    }

    #[test]
    fn twap_basic_and_window() {
        let pool = Pubkey::new_unique();
        // price 2^32 (1 lamport per unit) for 100 s, then 2^33 for 100 s
        let c0 = 0u128;
        let c1 = c0 + (1u128 << 32) * 100;
        let c2 = c1 + (1u128 << 33) * 100;
        let d = obs_buffer(&pool, 2, &[(0, 1_000, c0), (1, 1_100, c1), (2, 1_200, c2)]);
        // window 150 -> oldest eligible is obs0 (200 s back): average of both halves = 1.5
        let (t, ts) = twap_token1_price_x32(&d, &pool, 150).unwrap();
        assert_eq!(t, ((1u128 << 32) * 3) / 2);
        assert_eq!(ts, 1_200, "returns the newest observation time");
        // window 50 -> closest eligible is obs1 (100 s back): last segment only = 2.0
        assert_eq!(twap_token1_price_x32(&d, &pool, 50).unwrap().0, 1u128 << 33);
        // window 500 -> not enough history
        assert!(twap_token1_price_x32(&d, &pool, 500).is_err());
    }

    #[test]
    fn twap_rejects_bad_accounts() {
        let pool = Pubkey::new_unique();
        let d = obs_buffer(&pool, 1, &[(0, 1_000, 0), (1, 1_200, 100)]);
        assert!(twap_token1_price_x32(&d, &Pubkey::new_unique(), 60).is_err()); // other pool
        assert!(twap_token1_price_x32(&d[..100], &pool, 60).is_err()); // truncated
        let mut u = d.clone();
        u[OBS_INITIALIZED_OFFSET] = 0;
        assert!(twap_token1_price_x32(&u, &pool, 60).is_err()); // uninitialised
        let mut bad = d.clone();
        bad[OBS_INDEX_OFFSET] = 200; // index out of range
        assert!(twap_token1_price_x32(&bad, &pool, 60).is_err());
    }

    #[test]
    fn twap_ring_wraparound() {
        let pool = Pubkey::new_unique();
        // newest at index 0 after wrap, previous at 99
        let d = obs_buffer(&pool, 0, &[(99, 1_000, 0), (0, 1_100, (1u128 << 32) * 100)]);
        assert_eq!(twap_token1_price_x32(&d, &pool, 60).unwrap().0, 1u128 << 32);
    }

    #[test]
    fn spot_floor_and_max_of_floors() {
        // pool 2 SOL / 200_000 LXR (both 9 decimals): 1 LXR = 0.00001 SOL
        let sol = 2_000_000_000u64;
        let lxr = 200_000_000_000_000u64;
        let amount = 5_000_000_000_000u64; // 5_000 LXR -> fair 0.05 SOL
        assert_eq!(spot_floor(amount, sol, lxr).unwrap(), 48_500_000);
        assert!(spot_floor(amount, sol, 0).is_err());
        // stale-low TWAP (price rose): max() picks the spot floor, so the low TWAP cannot be used
        let low_twap = oracle_floor(amount, ((1u128 << 32) * 5) / 1_000_000_000_000_000u128 * 100).unwrap_or(1);
        assert!(low_twap.max(spot_floor(amount, sol, lxr).unwrap()) >= 48_500_000);
    }

    #[test]
    fn lock_period() {
        assert!(!lock_expired(1_000, 1_000, 90));
        assert!(!lock_expired(1_000, 1_089, 90));
        assert!(lock_expired(1_000, 1_090, 90));
        assert!(lock_expired(1_000, 9_999_999, 90));
        assert!(!lock_expired(i64::MAX, 5, 90)); // overflow never unlocks
        assert!(!lock_expired(1_000, 999, 90)); // clock before registration
    }

    #[test]
    fn market_value_takes_the_lower_of_spot_and_twap() {
        let (sol, lxr) = (2_000_000_000u64, 200_000_000_000_000u64); // spot 1e-5 SOL per LXR unit-ratio
        let amount = 10_000_000_000_000u64; // 10_000 LXR -> spot 0.1 SOL
        let twap_same = (1u128 << 32) / 100_000; // 1e-5 per base unit in x32
        let v_same = market_value(amount, sol, lxr, twap_same * 1_000_000_000 / 1_000_000_000).unwrap();
        assert!(v_same <= 100_000_000, "never above spot");
        // TWAP twice as high as spot: spot wins (pumping the TWAP is not possible in one tx)
        assert_eq!(market_value(amount, sol, lxr, twap_same * 2).unwrap(), 100_000_000);
        // TWAP half of spot: TWAP wins (lower)
        let low = market_value(amount, sol, lxr, twap_same / 2).unwrap();
        assert!(low < 100_000_000 && low > 40_000_000);
        assert!(market_value(amount, sol, 0, twap_same).is_err());
    }

}
