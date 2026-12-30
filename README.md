# LXR Protocol – Solana program

This repository holds the source code of the LXR Protocol smart contract. The same code runs on **Solana
mainnet** and, built with the `devnet` feature, on **Solana devnet** for the public test. It is published so
that anyone can read it and check that both programs were built from exactly this code.

## Mainnet

| | |
|---|---|
| Program ID (mainnet) | `LuxnEkqEwYi9VGxGd5oyc7ddHHYCEhnq42ZrGeYfzgg` |
| Program data | `uikXErSNB9Rxzzonk4B55esTXXd6o2V47CyV7PNyMbh` |
| SHA-256 of the program file | `e90c107fd32533643cdfed34f4e88a73c7d97976ed6d871cb9d8acba1079db0b` |
| Code hash (`solana-verify`) | `5221e14a77648276847910ade700a1207cb6bc7eaff7dac0a8c492c513edb811` |
| Size | 2,009,480 bytes |
| Upgrade authority | `FeyEDwdDYQvPoQyKztU9N2rtub2gkGMDZV55E6PVL9df` (the program's own address, staker veto) |
| Program admin | `A9KvLgB1RTybNgW5ptDtpZ95HFHfzUkwQqfSG1BJnaUH` (vault of a Squads multisig, 2 of 3 signatures): can only propose upgrades and pause new purchases |
| Built with | same toolchain as devnet (see below), without the `devnet` feature |
| Website | https://lxr-network.com |

> **Status: live on mainnet since 2026-12-30, not independently audited.** The mainnet program was updated
> to this code with a Squads multisig upgrade (transaction #15) on 2026-12-30. Since 2026-12-31 (Squads transaction #16)
> the upgrade authority lies with the program itself: an upgrade must be proposed with its code hash and a 1 SOL
> bond, and eligible stakers can veto it for 7 days (see "Upgrades with staker veto" below). Nobody can change the
> program directly any more.
> Only use money you can afford to lose.

## Devnet

| | |
|---|---|
| Program ID (devnet) | `5WosqYXzooY9mtUYohfCYwW7T1SAoPikhSDAyMc95QvD` |
| Program data | `8yPUkTSKzrz1yV8rbfL2qrjaTGAgkdVzjgKxbWMMApAQ` |
| SHA-256 of the program file | `0663d0955ea29ed0312beebb855ae0351bd320e3b054851164a0f080757a0966` |
| Code hash (`solana-verify`) | `64572e2a247fe463775a9961fc17d3842aec5a96d5f26d8f624be2e9fd1a5536` |
| Size | 2,014,800 bytes |
| Upgrade authority | `3F2Kg5gkoaXdgEep1eQKjKwKomkX8QrZ6VTF15dyr66B` (the program's own address, staker veto) |
| Built with | Anchor 1.2.2, Agave 4.4.2 (`cargo-build-sbf` 4.5.0, platform-tools v1.57, Rust 1.95.0), sBPF v3 |
| Test website | https://devnet.lxr-network.com |

> **Status: test version on devnet, not independently audited.** Devnet SOL and LXR have no value.
> On devnet the upgrade authority already lies with the program itself: the test admin wallet
> `7h46oPWPJbQypNmaQ765zyQkFsWA6PifTtQQGeerXzDv` can only propose an upgrade, and the stakers can veto it
> (see "Upgrades with staker veto" below). Every upgrade can be checked again with the steps below.
> This version runs on devnet since upgrade #8 (2026-12-29); the previously published version had code hash
> `0f363306…8a0a` (commit `37e21fc`). Upgrade #7 (2026-12-28, code hash `a5c3d91c…`) added the service fee
> alone and is contained in this version.
> Changes in this version:
> - **Service fee in the program:** 0.25 % of the SOL moved (purchase price, SOL paid out by an exit, a sale
>   or a claim), or a flat 0.0005 SOL for actions that move no SOL, sent to the fixed fee wallet
>   `493Ju8uvemdtWUTE9ab4myCRimgMonAfjNtNCBihmXPh`. The fee never makes an action fail: it is capped at the
>   SOL the caller has left above rent.
> - **Price floor for purchases:** `purchase`, `purchase_with_stable` and `partner_deposit` were priced on the
>   current pool reserves only, so pushing the pool down in the same transaction made the treasury's LXR
>   cheaper (reported in our own review). If the pool price is more than 3 % below the time-weighted price
>   (10 minutes, devnet 60 s), they are now priced at that price minus 3 %. New account `observation_state`.
> The mainnet program (`LuxnEkqEwYi9VGxGd5oyc7ddHHYCEhnq42ZrGeYfzgg`) is built from the same code
> without the `devnet` feature and runs this version since 2026-12-30 (see "Mainnet" above).

## What the program does

You swap SOL for LXR through the protocol. The SOL is staked with Solana validators and stays staked;
its staking rewards buy LXR back from the market (Raydium CPMM pool), and that LXR is paid out to holders.
There is no admin who can move user funds: every maintenance step can be triggered by anyone.

- **Swap with auto-staking** (`purchase`, `stake_deposits`): SOL in, LXR out of the treasury.
  The SOL joins the protocol stake; pending deposits are delegated as soon as they reach 1 SOL.
  The swap does not move the pool price. Its price is never more than 3 % below the time-weighted pool price.
- **Buybacks** (`buyback`): staking rewards buy LXR in the pool in small steps, limited by a
  time-weighted price check and a share of the pool depth, and the LXR is distributed to reward shares.
- **Collect rewards** (`redeem`): your share of every buyback. The claim only counts for the LXR
  you still hold from what you bought (your basis). The same holding rule applies whenever open rewards
  are booked for later (a further swap, an executed takeover); the cut part goes to the treasury.
- **Exit through the treasury** (`exit_to_treasury`, `exit_buyback`, `drain_treasury_queue`): you give your
  LXR back to the treasury and receive the fair basis of your purchase in SOL. The reserve pays what it can
  right away, the rest is queued as a refund ticket and paid in order. Positions bought before the refund
  rules existed need no registration: on first use the program books 99.01 % of the SOL paid for them as their
  fair basis (paid / 1.01, as if bought with a full treasury, where the premium is 1 %), with no waiting time. Half of the purchase premium is booked
  for an LXR buyback into the treasury, which anyone can trigger in small steps. This is the sale the test
  website uses; it does not sell into the pool.
- **Swap with USDC or USDT** (`purchase_with_stable`): the stablecoin is swapped for exactly the SOL
  price in the Raydium CPMM pool (stablecoin/WSOL) within the same transaction, then the purchase runs as with
  SOL. Only USDC and USDT are accepted; the program itself only works with SOL.
- **Sell with refund** (`sell_with_refund`): the older variant that sells LXR into the pool and pays the
  shortfall from the reserve. Each sale must reach at least 97 % of the time-weighted and of the current
  pool price. It stays in the program but is no longer used by the website.
- **Reserve and refund queue** (`claim_refund_ticket`, `refill_reserve`, `top_up_reserve`, `sync_reserve`,
  `grow_reserve_state`): stake that no longer has an owner refills the reserve in three steps (split,
  deactivate, withdraw). Swaps and exits run the due step automatically when the caller adds the refill
  accounts; the rent for the split comes from a refill fund, and the step never makes a swap or exit fail.
  A piece in transit still counts as cover for waiting tickets. `grow_reserve_state` is a one-time
  migration that grows an older reserve account to the current layout.
- **Treasury contributions** (`contribute_treasury`, `claim_provider_rewards`, `drain_contribution_queue`,
  `activate_contribution`): holders can add LXR to the treasury and earn SOL from a fee stake. When the
  treasury is full, the LXR wait in a line behind the exit queue and move in as room appears (first come,
  first served). LXR in the line cannot be taken back and earn from the moment they arrive. A contribution
  must be worth at least 0.01 SOL at the current pool price.
- **Reward Claim Takeover** (`propose_blacklist`, `vote_blacklist`, `finalize_blacklist`,
  `execute_blacklist`, `claim_blacklist_shares`): a community vote can hand the reward claim of LXR a
  holder already sold (10 % or more of the basis) to the voters. It never touches SOL. Votes pass unless
  objected (no turnout quorum): at least 5 wallets must say yes, and the proposal stops when no-votes reach
  10 % of the stake, a third of the votes cast or 15 % of the voting wallets. Partner votes use the same rule.
- **Partner docking** (`partner_register`, `partner_vote`, `partner_finalize`, `partner_deposit`,
  `partner_route_rewards`, `partner_claim_sol`, `partner_set_paused`, `partner_propose_beneficiary`,
  `partner_accept_beneficiary`, `partner_exit`): another project can send part of its fees to the protocol.
  Stakers must approve each partner in a vote. The fees collect in an inbox that anyone can sweep into the
  protocol stake; LXR for the position is bought at the pool price and held by the protocol. The position's
  rewards go to the treasury as its contribution, and the partner's beneficiary collects the SOL income.
  The beneficiary can only be changed after a waiting period (7 days on mainnet). On exit the partner gets
  back 100 % of the deposited SOL: from the reserve right away, the rest as a refund ticket.
- **Bonus from sold stakes** (`sync_bonus`): the rewards of stake that no longer has an owner go to
  positions above a threshold (5 SOL on devnet, 10 SOL on mainnet).
- **Upgrades with staker veto** (`upgrade_propose`, `upgrade_vote`, `upgrade_execute`, `upgrade_close`,
  `set_purchase_pause`): see the section below.
- **One-time setup and handover** (`initialise_configs`, `claim_admin_stake`, `register_position`).
  `claim_admin_stake` hands the shares of the old admin stake account over once: a fixed part goes to the
  refund reserve, the rest stays staked for the owner and is booked as an admin deposit in SOL (no LXR is
  moved). After a holding period (7 days on mainnet) `withdraw_admin_deposit` returns it in full or in parts:
  paid at once from the free reserve, the rest as a refund ticket; the withdrawn SOL stop earning rewards. `register_position` is only kept for older clients.
- **Service fee** (all user actions): 0.25 % of the SOL moved, or 0.0005 SOL flat, to the fixed fee wallet;
  capped so that it never blocks an action. Partner deposits pay none.
- **Devnet test helpers** (`dev_close_legacy`, `dev_seed_admin_stake`): work only in the devnet build.

Thresholds and time limits differ between devnet (short) and mainnet (long); see
`programs/luxor-swap/src/constants.rs`.

## Upgrades with staker veto

The program's upgrade authority is its own address `upgrade_auth`. Nobody holds a key for it; the program
signs an upgrade only through `upgrade_execute`.

1. The team writes the new program to a buffer and hands the buffer authority to `upgrade_auth`.
   From then on nobody can change the buffer.
2. The team proposes it with `upgrade_propose` and must declare the **code hash** of the new program
   (SHA-256 as `solana-verify` computes it) and the **git commit** of this repository it was built from.
3. During the veto period (7 days on mainnet, 1 hour on devnet) eligible stakers can object
   (same eligibility as for takeover votes). The upgrade is stopped when no-votes reach 10 % of the stake,
   or when at least 5 wallets object and they carry more than a third of the votes cast.
4. Without a veto anyone can carry it out within 7 days (1 day on devnet). A vetoed, withdrawn or expired
   proposal is closed by `upgrade_close`; the buffer rent goes back to the proposer.

The team can also pause new purchases in an emergency (`set_purchase_pause`); exits, rewards and votes
keep working. To make room for a larger program anyone can send the loader's `ExtendProgram` directly.

### Check an open upgrade proposal

The test website (Protocol page) shows the declared hash and commit and recomputes the buffer hash in
your browser. To check it fully yourself:

```bash
solana-verify get-buffer-hash <buffer> --url devnet          # hash of the proposed program
git checkout <commit>                                       # the declared source
cd programs/luxor-swap && cargo build-sbf --features devnet --sbf-out-dir ../../target/deploy && cd ../..
solana-verify get-executable-hash target/deploy/luxor_swap.so
```

All three hashes (declared, buffer, your build) must be equal. If they differ, vote veto.
After an upgrade, `solana-verify get-program-hash 5WosqYXzooY9mtUYohfCYwW7T1SAoPikhSDAyMc95QvD --url devnet`
gives the hash of the running program.

## Layout

```
programs/luxor-swap/src/
  lib.rs            entry points and fixed addresses (mainnet and devnet)
  constants.rs      thresholds, limits, time windows
  instructions/     one file per instruction group
  states/           accounts and their logic (incl. unit tests)
  curve/            Raydium CPMM swap math (mirrors the pool's own calculation)
  utils/            token, stake-account and math helpers
idl/luxor_swap.json Anchor IDL of the devnet program (interface for clients)
```

## Build it yourself and compare with devnet and mainnet

You need the Agave 4.4.2 release (it contains `cargo-build-sbf` 4.5.0 and downloads platform-tools v1.57
on first use) and the `solana` CLI.

```bash
# 1. build the devnet variant
cd programs/luxor-swap
cargo build-sbf --features devnet --sbf-out-dir ../../target/deploy
cd ../..
shasum -a 256 target/deploy/luxor_swap.so

# 2. download the program that runs on devnet
solana program dump -u devnet 5WosqYXzooY9mtUYohfCYwW7T1SAoPikhSDAyMc95QvD onchain.so

# 3. compare (the on-chain account may be longer than the program; the rest is zero bytes)
head -c $(wc -c < target/deploy/luxor_swap.so) onchain.so | shasum -a 256
```

Both hashes must be `0663d0955ea29ed0312beebb855ae0351bd320e3b054851164a0f080757a0966`.
(`solana-verify get-executable-hash` and `get-program-hash` ignore trailing zero bytes and give `64572e2a247fe463775a9961fc17d3842aec5a96d5f26d8f624be2e9fd1a5536`.)
For **mainnet**, build without the feature and compare with the mainnet program:

```bash
cd programs/luxor-swap
cargo build-sbf --sbf-out-dir ../../target/deploy-mainnet
cd ../..
solana-verify get-executable-hash target/deploy-mainnet/luxor_swap.so
solana-verify get-program-hash LuxnEkqEwYi9VGxGd5oyc7ddHHYCEhnq42ZrGeYfzgg --url mainnet-beta
```

Both must give `5221e14a77648276847910ade700a1207cb6bc7eaff7dac0a8c492c513edb811`
(SHA-256 of the file: `e90c107fd32533643cdfed34f4e88a73c7d97976ed6d871cb9d8acba1079db0b`).

We checked this on macOS (Apple Silicon) from a clean copy of this repository. Builds on other systems
can differ in a few bytes because of the toolchain; a Docker-based verified build is planned.

## Tests

```bash
cargo test --features devnet
```

runs the 75 unit tests (share accounting, bonus distribution, curve math, governance rules, partner docking, exit and reserve refill, treasury contribution queue, holding rule, upgrade veto).
The end-to-end tests run against a local validator with the team's test setup and are not part of
this repository.

## Security

Please report vulnerabilities privately; see [SECURITY.md](SECURITY.md). The program also carries a
`security.txt` with the contact.

## License

Business Source License 1.1, see [LICENSE](LICENSE). You may read, build, test, audit and verify the code
and use the programs deployed by the Luxor Foundation. Other production use needs a separate license until
the Change Date (2030-12-11); from then on the code is available under GPL-2.0-or-later.
