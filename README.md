# entropy-lighter-arb

**中文** | [English](#english)

<a id="chinese"></a>

## 中文

用 Rust 写的双交易所永续合约套利引擎，一边是 **Entropy**（Hyperliquid 上的 `io` builder dex），另一边是
**Lighter**（主网；加 `--hedge lighter-rh` 则是 Robinhood 链）。自带 [ntfy](https://ntfy.sh) 手机推送通知。

> **用我的邀请链接注册 Entropy（最高返佣档位）：**
> **<https://pro.entropy.io/?r=rxu1007>**
>
> 通过这个链接注册既支持本项目，你也能拿到 Entropy 最高档的手续费返佣。

> **本仓库不含任何策略。** 这里没有交易品种、调好的阈值、仓位大小或收益记录，`config.example.yaml`
> 里的数字全是占位值。哪些品种、什么参数能赚钱，需要你自己去找。本程序用真钱交易，可能亏钱，风险自负。

### 原理

同一个品种在两个交易所的价格常常有细微差别。引擎持续计算溢价：

```
溢价（bps） = (Entropy 价格 / Lighter 价格 − 1) × 10 000
```

并和一条**滚动中线**（最近一段时间溢价的中位数）上下的带宽比较：

```
中线 + 上带宽  ──────────────  溢价高于此线：卖 Entropy + 买 Lighter
中线           ─ ─ ─ ─ ─ ─ ─   溢价平时所在的位置
中线 − 下带宽  ──────────────  溢价低于此线：买 Entropy + 卖 Lighter
```

溢价每次穿过带宽，引擎就在两边同时用吃单开一对方向相反的仓位（总敞口为零）；等溢价回到另一侧再平掉。
所有判断都用真正会成交的那本盘口的可成交价，并且已扣掉两边的手续费。

### 功能

- **实时盘口**：两个交易所官方 websocket（L2 + 最优买卖价），每边都有数据过期检查
- **滚动中线**：每隔几分钟自动更新；带宽也可以设成随行情滚动
- **先 Entropy 后对冲**：Entropy 成交后才发 Lighter 单；对冲没成交时，先在不亏的价格范围内重试，再考虑撤回
- **不亏不平**：每一笔仓位至少赚到 `exit_min_edge_bps` 才平，按订单自己的价格边界检查
- **仓位越大越谨慎**：仓位越接近上限，开新仓要求的溢价越高
- **动态上限**：按两边账户余额自动算仓位上限（`weights.yaml`）；**硬上限**（`hard_limits.yaml`）配置文件无法突破
- **风控循环**：离强平太近不开仓、自动补保证金、定期和链上仓位对账、遇到限频或交易所故障自动暂停、连续出错自动停机
- **内置签名**：Hyperliquid 的 EIP-712 签名用 Rust 实现；Lighter 调用
  [lighter-python](https://github.com/elliottech/lighter-python) 自带的官方 Go 签名库
- **模拟模式**（默认）：用实时盘口模拟成交，绝不下真单
- **ntfy 通知**：停机、风控动作、交易所故障、报错，以及引擎进程停止或反复重启

### 编译

需要 Rust 1.89 或更新版本。

```bash
cargo build --release
cargo test --release
```

Lighter 签名库的测试只有在 `LIGHTER_SIGNER_DIR` 指向 lighter-python 的 `signers/` 目录、并且
`LIGHTER_TEST_KEY` 填了一把临时测试用的 Lighter API key 时才会运行，否则自动跳过。

### 配置

```bash
cp .env.example .env                       # API 密钥，切勿提交到 git
cp config.example.yaml config-TKN.yaml     # 每个品种一份配置
cp weights.example.yaml weights.yaml
sudo mkdir -p /etc/entropy-arb
sudo install -m 0444 hard_limits.example.yaml /etc/entropy-arb/hard_limits.yaml
```

- `.env`：Hyperliquid API（agent）钱包私钥和主账户地址，以及 Lighter 的账户编号、API key 编号和 API 私钥，详见 `.env.example`。
- `config-<品种>.yaml`：阈值、下单大小、执行和风控参数。
- `weights.yaml`：每个品种可以用多少比例的资金，`0` 表示只平不开。
- `hard_limits.yaml`：配置无法超过的上限。建议设成机器人账户只读。

如果某个品种在 Lighter 上叫别的名字，在 `src/config.rs` 的 `lighter_symbol_alias` 里加一行对应关系。

### 运行

**1. 先采集数据**（不需要密钥，不下单）：

```bash
./target/release/entropy-arb-rs --record-only --symbol TKN --hedge lighter --config config-TKN.yaml
```

它把两边盘口和溢价按 1 分钟写进配置里 `recorder.csv` 指定的文件。先看清溢价平时在哪、波动多大，再定
`upper_bps` 和 `lower_bps`。

**2. 检查配置**（检查密钥、签名库、账户和持仓，不下任何单）：

```bash
./target/release/entropy-arb-rs --live --i-understand-real-money --preflight \
  --symbol TKN --hedge lighter --config config-TKN.yaml --signer-dir /path/to/lighter/signers
```

**3. 开始交易**，先用刚好满足交易所最小下单量的小上限跑：

```bash
./target/release/entropy-arb-rs --live --i-understand-real-money \
  --symbol TKN --hedge lighter --config config-TKN.yaml --signer-dir /path/to/lighter/signers
```

不同时加上 `--i-understand-real-money`，`--live` 会拒绝启动。`deploy/` 里有 systemd 示例：每个品种一个引擎
（`entropy-lighter@.service`），外加通知程序。

### 通知（ntfy）

```bash
export NTFY_TOPIC=<一个足够长的随机频道名>
python3 notify/ntfy_alerts.py --test                          # 发一条测试推送
python3 notify/ntfy_alerts.py --symbols TKN --log-dir logs    # 开始监控
```

它会盯 `logs/console-<品种>.log` 日志和每个 `entropy-lighter@<品种>` 进程，只用 Python 标准库。手机装 ntfy
App 并订阅同一个频道即可。知道频道名的人都能看到你的通知，所以频道名要取得长而随机。

### 目录结构

| 路径 | 内容 |
|---|---|
| `src/engine/` | 扫描、阈值、中线、仓位记账与不亏不平规则、下单执行、对冲、风控循环 |
| `src/venue/` | Hyperliquid（含签名）和 Lighter（含 Go 签名库调用） |
| `src/feeds/` | websocket 盘口数据 |
| `src/config.rs`、`limits.rs`、`sizing.rs` | 配置、硬上限、动态上限 |
| `src/shadow.rs` | `--shadow` 模拟模式用的模拟交易所 |
| `notify/ntfy_alerts.py` | ntfy 通知程序 |
| `deploy/` | systemd 示例 |

### 致谢

本项目起步于 [your-quantguy/entropy-arb](https://github.com/your-quantguy/entropy-arb)（MIT 许可，Python 版），
后来发展成这个 Rust 引擎。代码注释里仍标着每段代码对应的原 Python `文件:行号`。

### 许可证

MIT，见 [LICENSE](LICENSE)。

---

<a id="english"></a>

## English

[中文](#chinese) | **English**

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

### How it works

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

### Features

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

### Build

Requires Rust 1.89 or newer.

```bash
cargo build --release
cargo test --release
```

The Lighter FFI tests run only when `LIGHTER_SIGNER_DIR` points at lighter-python's `signers/`
folder and `LIGHTER_TEST_KEY` holds a throwaway Lighter API key. Otherwise they are skipped.

### Configure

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

### Run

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

### Alerts (ntfy)

```bash
export NTFY_TOPIC=<a-long-random-topic>
python3 notify/ntfy_alerts.py --test                          # one test push
python3 notify/ntfy_alerts.py --symbols TKN --log-dir logs    # watch
```

It tails `logs/console-<SYM>.log` and watches each `entropy-lighter@<SYM>` systemd unit. It needs
only the Python standard library. Install the ntfy app and subscribe to the same topic. Anyone who
knows the topic name can read your alerts, so pick a long random one.

### Layout

| path | contents |
|---|---|
| `src/engine/` | scan, thresholds, midline, lots and the no-loss rule, execution, hedge, risk loop |
| `src/venue/` | Hyperliquid (with signing) and Lighter (with the Go signer FFI) |
| `src/feeds/` | websocket book feeds |
| `src/config.rs`, `limits.rs`, `sizing.rs` | config, hard limits, dynamic caps |
| `src/shadow.rs` | the simulated venue used by `--shadow` |
| `notify/ntfy_alerts.py` | ntfy alert monitor |
| `deploy/` | example systemd units |

### Acknowledgements

Started from [your-quantguy/entropy-arb](https://github.com/your-quantguy/entropy-arb) (MIT), a
Python bot, and grew into this Rust engine. Doc comments still cite the `file:line` of the Python
code each item was ported from.

### License

MIT. See [LICENSE](LICENSE).
