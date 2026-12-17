# LXR Protocol – Solana program (devnet test version)

This repository holds the source code of the LXR Protocol smart contract that runs on **Solana devnet**
for the public test. It is published so that anyone can read it and check that the program on devnet was
built from exactly this code.

| | |
|---|---|
| Program ID (devnet) | `5WosqYXzooY9mtUYohfCYwW7T1SAoPikhSDAyMc95QvD` |
| Program data | `8yPUkTSKzrz1yV8rbfL2qrjaTGAgkdVzjgKxbWMMApAQ` |
| SHA-256 of the program | `b0090ff3dc52c020e7c92c9e77159013ce87cc2d1d58dc939454cbdfa1d4ff80` |
| Size | 1,741,632 bytes |
| Built with | Anchor 1.2.2, Agave 4.4.2 (`cargo-build-sbf` 4.5.0, platform-tools v1.57, Rust 1.95.0), sBPF v3 |
| Test website | https://devnet.lxr-network.com |

> **Status: test version on devnet, not independently audited.** Devnet SOL and LXR have no value.
> On devnet the program can still be upgraded by the test admin wallet
> `7h46oPWPJbQypNmaQ765zyQkFsWA6PifTtQQGeerXzDv`, so the team can fix bugs found in the test.
> Every upgrade can be checked again with the steps below.
> The mainnet program (`LuxnEkqEwYi9VGxGd5oyc7ddHHYCEhnq42ZrGeYfzgg`) is built from the same code
> without the `devnet` feature and is not yet updated to this version.

## What the program does

You swap SOL for LXR through the protocol. The SOL is staked with Solana validators and stays staked;
its staking rewards buy LXR back from the market (Raydium CPMM pool), and that LXR is paid out to holders.
There is no admin who can move user funds: every maintenance step can be triggered by anyone.

- **Swap with auto-staking** (`purchase`, `stake_deposits`): SOL in, LXR out of the treasury.
  The SOL joins the protocol stake; pending deposits are delegated as soon as they reach 1 SOL.
  The swap does not move the pool price.
- **Buybacks** (`buyback`): staking rewards buy LXR in the pool in small steps, limited by a
  time-weighted price check and a share of the pool depth, and the LXR is distributed to reward shares.
- **Collect rewards** (`redeem`): your share of every buyback. The claim only counts for the LXR
  you still hold from what you bought (your basis). The same holding rule applies whenever open rewards
  are booked for later (a further swap, an executed takeover); the cut part goes to the treasury.
- **Exit through the treasury** (`exit_to_treasury`, `exit_buyback`, `drain_treasury_queue`): you give your
  LXR back to the treasury and receive the fair basis of your purchase in SOL. The reserve pays what it can
  right away, the rest is queued as a refund ticket and paid in order. Half of the purchase premium is booked
  for an LXR buyback into the treasury, which anyone can trigger in small steps. This is the sale the test
  website uses; it does not sell into the pool.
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
- **One-time setup and handover** (`initialise_configs`, `claim_admin_stake`, `register_position`).
- **Devnet test helpers** (`dev_close_legacy`, `dev_seed_admin_stake`): work only in the devnet build.

Thresholds and time limits differ between devnet (short) and mainnet (long); see
`programs/luxor-swap/src/constants.rs`.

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

## Build it yourself and compare with devnet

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

Both hashes must be `b0090ff3dc52c020e7c92c9e77159013ce87cc2d1d58dc939454cbdfa1d4ff80`.
We checked this on macOS (Apple Silicon) from a clean copy of this repository. Builds on other systems
can differ in a few bytes because of the toolchain; a Docker-based verified build is planned.

## Tests

```bash
cargo test --features devnet
```

runs the 71 unit tests (share accounting, bonus distribution, curve math, governance rules, partner docking, exit and reserve refill, treasury contribution queue, holding rule).
The end-to-end tests run against a local validator with the team's test setup and are not part of
this repository.

## Security

Please report vulnerabilities privately; see [SECURITY.md](SECURITY.md). The program also carries a
`security.txt` with the contact.

## License

Business Source License 1.1, see [LICENSE](LICENSE). You may read, build, test, audit and verify the code
and use the programs deployed by the Luxor Foundation. Other production use needs a separate license until
the Change Date (2030-12-11); from then on the code is available under GPL-2.0-or-later.
