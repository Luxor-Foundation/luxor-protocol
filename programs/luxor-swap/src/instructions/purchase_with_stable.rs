//! Buy LXR with USDC or USDT.
//!
//! The stablecoin is swapped to exactly the SOL the purchase costs, in a Raydium CPMM pool
//! stablecoin/WSOL, and the WSOL is unwrapped into the buyer's wallet. Then the ordinary
//! `purchase` runs with that SOL. The protocol itself only ever receives SOL: stake, reserve,
//! fair value and exits stay in SOL.
//!
//! Safety: the protocol receives exactly the SOL price of the purchase whatever the pool does, so
//! the pool choice only affects the buyer. Any Raydium CPMM pool of the accepted stablecoin and WSOL
//! is allowed (the client picks the deepest); the buyer caps what they pay with `max_stable_in`.
use crate::error::ErrorCode;
use crate::instructions::purchase::*;
use crate::states::{PoolState, StableSwappedForPurchase};
use anchor_lang::prelude::*;
use anchor_lang::solana_program::instruction::{AccountMeta, Instruction};
use anchor_lang::solana_program::program::invoke;
use anchor_spl::token::{self, CloseAccount, Mint, Token, TokenAccount};

pub const WSOL_MINT: Pubkey = Pubkey::from_str_const("So11111111111111111111111111111111111111112");

#[derive(Accounts)]
pub struct PurchaseWithStable<'info> {
    /// All accounts of the ordinary SOL purchase (same order, same checks).
    pub purchase: Purchase<'info>,

    /// USDC or USDT.
    #[account(constraint = stable_mint.key() == crate::usdc_mint::id() || stable_mint.key() == crate::usdt_mint::id() @ ErrorCode::StableNotAccepted)]
    pub stable_mint: Box<Account<'info, Mint>>,

    /// Buyer's stablecoin account (pays the swap).
    #[account(mut, token::mint = stable_mint, token::authority = purchase.owner)]
    pub owner_stable_token: Box<Account<'info, TokenAccount>>,

    /// Buyer's WSOL account: receives the swap output and is closed into the buyer's wallet right after.
    #[account(mut, token::mint = wsol_mint, token::authority = purchase.owner)]
    pub owner_wsol_token: Box<Account<'info, TokenAccount>>,

    #[account(address = WSOL_MINT)]
    pub wsol_mint: Box<Account<'info, Mint>>,

    /// CHECK: Raydium CPMM pool stablecoin/WSOL; owner pinned, mints and vaults checked in the handler.
    #[account(mut, owner = crate::raydium_cpmm::id() @ ErrorCode::InvalidPoolAccount)]
    pub stable_pool_state: UncheckedAccount<'info>,

    /// Pool vault of the stablecoin (swap input).
    #[account(mut)]
    pub stable_pool_vault_in: Box<Account<'info, TokenAccount>>,

    /// Pool vault of WSOL (swap output).
    #[account(mut)]
    pub stable_pool_vault_out: Box<Account<'info, TokenAccount>>,

    /// CHECK: pinned to `pool.amm_config` in the handler.
    pub stable_amm_config: UncheckedAccount<'info>,

    /// CHECK: pinned to `pool.observation_key` in the handler.
    #[account(mut, owner = crate::raydium_cpmm::id() @ ErrorCode::InvalidPoolAccount)]
    pub stable_observation: UncheckedAccount<'info>,

    /// CHECK: Raydium vault authority PDA, address pinned.
    #[account(address = crate::vault_and_lp_mint_auth::id())]
    pub raydium_authority: UncheckedAccount<'info>,

    /// CHECK: Raydium CPMM program, address pinned.
    #[account(address = crate::raydium_cpmm::id())]
    pub raydium_cpmm_program: UncheckedAccount<'info>,

    /// Classic SPL Token program (USDC, USDT and WSOL).
    pub spl_token_program: Program<'info, Token>,
}

pub fn purchase_with_stable<'info>(
    ctx: Context<'info, PurchaseWithStable<'info>>,
    lxr_to_purchase: u64,
    max_stable_in: u64,
) -> Result<()> {
    require_gt!(lxr_to_purchase, 0);
    let program_id = ctx.program_id;
    let rem = ctx.remaining_accounts;
    let bumps = ctx.bumps.purchase;
    let a = ctx.accounts;

    // SOL price of the purchase, exactly as `purchase` will compute it below
    let (sol_needed, _) = quote_purchase(&a.purchase, lxr_to_purchase)?;

    // --- the pool must be stablecoin/WSOL with the vaults and config passed in ---
    {
        let pool = PoolState::try_deserialize(&mut &a.stable_pool_state.data.borrow()[..])?;
        let stable = a.stable_mint.key();
        let (vin, vout) = if pool.token_0_mint == stable && pool.token_1_mint == WSOL_MINT {
            (pool.token_0_vault, pool.token_1_vault)
        } else if pool.token_1_mint == stable && pool.token_0_mint == WSOL_MINT {
            (pool.token_1_vault, pool.token_0_vault)
        } else {
            return err!(ErrorCode::InvalidPoolAccount);
        };
        require_keys_eq!(vin, a.stable_pool_vault_in.key(), ErrorCode::InvalidPoolAccount);
        require_keys_eq!(vout, a.stable_pool_vault_out.key(), ErrorCode::InvalidPoolAccount);
        require_keys_eq!(pool.amm_config, a.stable_amm_config.key(), ErrorCode::InvalidPoolAccount);
        require_keys_eq!(pool.observation_key, a.stable_observation.key(), ErrorCode::InvalidPoolAccount);
    }

    // --- swap: exactly `sol_needed` WSOL out, at most `max_stable_in` stablecoin in (buyer signs) ---
    let stable_before = a.owner_stable_token.amount;
    let wsol_before = a.owner_wsol_token.amount;
    let mut data = crate::sp::hash::hash(b"global:swap_base_output").to_bytes()[..8].to_vec();
    data.extend(max_stable_in.to_le_bytes());
    data.extend(sol_needed.to_le_bytes());
    let owner = a.purchase.owner.to_account_info();
    let tp = a.spl_token_program.to_account_info();
    let metas = vec![
        AccountMeta::new(owner.key(), true),
        AccountMeta::new_readonly(a.raydium_authority.key(), false),
        AccountMeta::new_readonly(a.stable_amm_config.key(), false),
        AccountMeta::new(a.stable_pool_state.key(), false),
        AccountMeta::new(a.owner_stable_token.key(), false),
        AccountMeta::new(a.owner_wsol_token.key(), false),
        AccountMeta::new(a.stable_pool_vault_in.key(), false),
        AccountMeta::new(a.stable_pool_vault_out.key(), false),
        AccountMeta::new_readonly(tp.key(), false),
        AccountMeta::new_readonly(tp.key(), false),
        AccountMeta::new_readonly(a.stable_mint.key(), false),
        AccountMeta::new_readonly(a.wsol_mint.key(), false),
        AccountMeta::new(a.stable_observation.key(), false),
    ];
    let infos = vec![
        owner.clone(),
        a.raydium_authority.to_account_info(),
        a.stable_amm_config.to_account_info(),
        a.stable_pool_state.to_account_info(),
        a.owner_stable_token.to_account_info(),
        a.owner_wsol_token.to_account_info(),
        a.stable_pool_vault_in.to_account_info(),
        a.stable_pool_vault_out.to_account_info(),
        tp.clone(),
        tp.clone(),
        a.stable_mint.to_account_info(),
        a.wsol_mint.to_account_info(),
        a.stable_observation.to_account_info(),
        a.raydium_cpmm_program.to_account_info(),
    ];
    invoke(&Instruction { program_id: crate::raydium_cpmm::id(), accounts: metas, data }, &infos)?;

    a.owner_stable_token.reload()?;
    a.owner_wsol_token.reload()?;
    let received = a.owner_wsol_token.amount.checked_sub(wsol_before).ok_or(ErrorCode::MathOverflow)?;
    require_gte!(received, sol_needed, ErrorCode::StableSwapShort);
    let stable_paid = stable_before.checked_sub(a.owner_stable_token.amount).ok_or(ErrorCode::MathOverflow)?;

    // --- unwrap: close the WSOL account into the buyer's wallet (its rent comes back too) ---
    token::close_account(CpiContext::new(
        tp.key(),
        CloseAccount { account: a.owner_wsol_token.to_account_info(), destination: owner.clone(), authority: owner.clone() },
    ))?;

    emit!(StableSwappedForPurchase {
        purchaser: owner.key(),
        stable_mint: a.stable_mint.key(),
        stable_amount: stable_paid,
        sol_amount: sol_needed,
    });

    // --- the ordinary purchase, paid with the SOL just received ---
    purchase(Context::new(program_id, &mut a.purchase, rem, bumps), lxr_to_purchase, sol_needed)
}
