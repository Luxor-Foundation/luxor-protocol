# LXR Protocol – Solana program (devnet test version)

This repository holds the source code of the LXR Protocol smart contract that runs on **Solana devnet**
for the public test. It is published so that anyone can read it and check that the program on devnet was
built from exactly this code.

| | |
|---|---|
| Program ID (devnet) | `5WosqYXzooY9mtUYohfCYwW7T1SAoPikhSDAyMc95QvD` |
| Program data | `8yPUkTSKzrz1yV8rbfL2qrjaTGAgkdVzjgKxbWMMApAQ` |
| SHA-256 of the program | `e5d1eb1c89cc9c3a3053de413ba7ca52ddab7f56971346d3cbdddfc0e61b075c` |
| Size | 1,257,896 bytes |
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
  you still hold from what you bought (your basis).
- **Sell with refund** (`sell_with_refund`, `claim_refund_ticket`, `refill_reserve`, `top_up_reserve`,
  `sync_reserve`): sell LXR into the pool; if you receive less than the pool value at your purchase,
  a reserve pays the difference. What the reserve cannot pay right away is queued as a ticket and paid
  in order. Each sale must reach at least 97 % of the time-weighted and of the current pool price.
- **Treasury contributions** (`contribute_treasury`, `claim_provider_rewards`): holders can add LXR to
  the treasury and earn SOL from a fee stake.
- **Reward Claim Takeover** (`propose_blacklist`, `vote_blacklist`, `finalize_blacklist`,
  `execute_blacklist`, `claim_blacklist_shares`): a community vote can hand the reward claim of LXR a
  holder already sold (10 % or more of the basis) to the voters. It never touches SOL.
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

Both hashes must be `e5d1eb1c89cc9c3a3053de413ba7ca52ddab7f56971346d3cbdddfc0e61b075c`.
We checked this on macOS (Apple Silicon) from a clean copy of this repository. Builds on other systems
can differ in a few bytes because of the toolchain; a Docker-based verified build is planned.

## Tests

```bash
cargo test --features devnet
```

runs the 50 unit tests (share accounting, bonus distribution, curve math, governance rules).
The end-to-end tests run against a local validator with the team's test setup and are not part of
this repository.

## Security

Please report vulnerabilities privately; see [SECURITY.md](SECURITY.md). The program also carries a
`security.txt` with the contact.

## License

Business Source License 1.1, see [LICENSE](LICENSE). You may read, build, test, audit and verify the code
and use the programs deployed by the Luxor Foundation. Other production use needs a separate license until
the Change Date (2030-12-11); from then on the code is available under GPL-2.0-or-later.
