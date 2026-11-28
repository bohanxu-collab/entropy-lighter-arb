# entropy-lighter-arb

**[中文文档 → README.zh-CN.md](README.zh-CN.md)**

A Rust engine for two-venue perpetual arbitrage between **Entropy** (the `io` builder dex on
Hyperliquid) and **Lighter** (mainnet, or the Robinhood chain with `--hedge lighter-rh`), with
phone alerts through [ntfy](https://ntfy.sh).

> **Sign up for Entropy with my referral link (highest rebate tier):**
> **<https://pro.entropy.io/?r=rxu1007>**
>
> Using it supports this project and gets you the best fee rebate Entropy offers.

> **No strategy is included.** There are no traded symbols, tuned thresholds, sizes or results in
> this repository. Every number in `config.example.yaml` is a placeholder. Finding pairs and
> parameters that make money is up to you. This software trades real money and can lose it. Use at
> your own risk.

## How it works

The same symbol often trades at slightly different prices on the two venues. The engine tracks the
premium

```
premium_bps = (Entropy price / Lighter price − 1) × 10 000
```

against a band around a **rolling midline** (the premium's median over a recent window):

```
midline + upper  ──────────────  premium above: SELL Entropy + BUY Lighter
midline          ─ ─ ─ ─ ─ ─ ─   where the premium usually sits
midline − lower  ──────────────  premium below: BUY Entropy + SELL Lighter
```

Each crossing opens a delta-neutral pair with taker orders on both venues. The pair is closed when
the premium comes back to the other side. Every decision uses the executable prices of the books
that will fill the order, net of both venues' fees.

## Features

- **Live books** from both venues' official websockets (L2 + BBO), with a staleness gate per venue
- **Rolling midline**, refreshed every few minutes, plus an optional rolling band width
- **Entropy-first execution**: the Lighter leg is only sent after the Entropy fill. If the hedge
  misses, it is retried at the economic bound before the position is unwound
- **No-loss close rule**: a lot is only closed when it makes at least `exit_min_edge_bps`, checked
  at the order's own price bounds
- **Inventory ladder**: adding to a large position needs more edge
- **Dynamic caps** from both venues' equity (`weights.yaml`), and **hard limits** the config cannot
  exceed (`hard_limits.yaml`)
- **Risk loop**: liquidation-distance gate on opening, automatic margin top-up, on-chain reconcile,
  pause on rate limits and outages, halt after repeated errors
- **Signing in-process**: Hyperliquid EIP-712 in Rust. Lighter goes through the official Go signer
  from [lighter-python](https://github.com/elliottech/lighter-python), loaded at runtime
- **Shadow mode** (the default): simulates fills against live books and never sends an order
- **ntfy alerts**: halts, risk actions, venue outages, errors, and stopped or crash-looping engines

## Build

Requires Rust 1.89 or newer.

```bash
cargo build --release
cargo test --release
```

The Lighter FFI tests run only when `LIGHTER_SIGNER_DIR` points at lighter-python's `signers/`
folder and `LIGHTER_TEST_KEY` holds a throwaway Lighter API key. Otherwise they are skipped.

## Configure

```bash
cp .env.example .env                       # API keys: never commit this file
cp config.example.yaml config-TKN.yaml     # one config per symbol
cp weights.example.yaml weights.yaml
sudo mkdir -p /etc/entropy-arb
sudo install -m 0444 hard_limits.example.yaml /etc/entropy-arb/hard_limits.yaml
```

- `.env`: the Hyperliquid agent wallet key and main account address, plus the Lighter account
  index, API key index and API private key. Details are in `.env.example`.
- `config-<SYM>.yaml`: thresholds, sizing, execution and risk settings.
- `weights.yaml`: the share of equity each symbol may use. `0` means close-only.
- `hard_limits.yaml`: ceilings the engine clamps the config to. Keep it read-only for the bot user.

If a symbol has a different name on Lighter, add it to `lighter_symbol_alias` in `src/config.rs`.

## Run

**1. Collect data first** (no keys, no orders):

```bash
./target/release/entropy-arb-rs --record-only --symbol TKN --hedge lighter --config config-TKN.yaml
```

It writes 1-minute bars of both books and the premium to the `recorder.csv` path in the config.
Look at where the premium sits and how far it swings before you choose `upper_bps` and `lower_bps`.

**2. Check your setup** (keys, signer, identities, positions; sends nothing):

```bash
./target/release/entropy-arb-rs --live --i-understand-real-money --preflight \
  --symbol TKN --hedge lighter --config config-TKN.yaml --signer-dir /path/to/lighter/signers
```

**3. Trade**, starting with the smallest caps that clear the venue minimums:

```bash
./target/release/entropy-arb-rs --live --i-understand-real-money \
  --symbol TKN --hedge lighter --config config-TKN.yaml --signer-dir /path/to/lighter/signers
```

`--live` is refused unless `--i-understand-real-money` is also given. `deploy/` has example
systemd units: one engine per symbol (`entropy-lighter@.service`) and the alert monitor.

## Alerts (ntfy)

```bash
export NTFY_TOPIC=<a-long-random-topic>
python3 notify/ntfy_alerts.py --test                          # one test push
python3 notify/ntfy_alerts.py --symbols TKN --log-dir logs    # watch
```

It tails `logs/console-<SYM>.log` and watches each `entropy-lighter@<SYM>` systemd unit. It needs
only the Python standard library. Install the ntfy app and subscribe to the same topic. Anyone who
knows the topic name can read your alerts, so pick a long random one.

## Layout

| path | contents |
|---|---|
| `src/engine/` | scan, thresholds, midline, lots and the no-loss rule, execution, hedge, risk loop |
| `src/venue/` | Hyperliquid (with signing) and Lighter (with the Go signer FFI) |
| `src/feeds/` | websocket book feeds |
| `src/config.rs`, `limits.rs`, `sizing.rs` | config, hard limits, dynamic caps |
| `src/shadow.rs` | the simulated venue used by `--shadow` |
| `notify/ntfy_alerts.py` | ntfy alert monitor |
| `deploy/` | example systemd units |

## Acknowledgements

Started from [your-quantguy/entropy-arb](https://github.com/your-quantguy/entropy-arb) (MIT), a
Python bot, and grew into this Rust engine. Doc comments still cite the `file:line` of the Python
code each item was ported from.

## License

MIT. See [LICENSE](LICENSE).
