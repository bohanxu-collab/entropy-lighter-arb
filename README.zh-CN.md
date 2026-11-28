# entropy-lighter-arb

**[English → README.md](README.md)**

用 Rust 写的双交易所永续合约套利引擎，一边是 **Entropy**（Hyperliquid 上的 `io` builder dex），另一边是
**Lighter**（主网；加 `--hedge lighter-rh` 则是 Robinhood 链）。自带 [ntfy](https://ntfy.sh) 手机推送通知。

> **用我的邀请链接注册 Entropy（最高返佣档位）：**
> **<https://pro.entropy.io/?r=rxu1007>**
>
> 通过这个链接注册既支持本项目，你也能拿到 Entropy 最高档的手续费返佣。

> **本仓库不含任何策略。** 这里没有交易品种、调好的阈值、仓位大小或收益记录，`config.example.yaml`
> 里的数字全是占位值。哪些品种、什么参数能赚钱，需要你自己去找。本程序用真钱交易，可能亏钱，风险自负。

## 原理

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

## 功能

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

## 编译

需要 Rust 1.89 或更新版本。

```bash
cargo build --release
cargo test --release
```

Lighter 签名库的测试只有在 `LIGHTER_SIGNER_DIR` 指向 lighter-python 的 `signers/` 目录、并且
`LIGHTER_TEST_KEY` 填了一把临时测试用的 Lighter API key 时才会运行，否则自动跳过。

## 配置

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

## 运行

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

## 通知（ntfy）

```bash
export NTFY_TOPIC=<一个足够长的随机频道名>
python3 notify/ntfy_alerts.py --test                          # 发一条测试推送
python3 notify/ntfy_alerts.py --symbols TKN --log-dir logs    # 开始监控
```

它会盯 `logs/console-<品种>.log` 日志和每个 `entropy-lighter@<品种>` 进程，只用 Python 标准库。手机装 ntfy
App 并订阅同一个频道即可。知道频道名的人都能看到你的通知，所以频道名要取得长而随机。

## 目录结构

| 路径 | 内容 |
|---|---|
| `src/engine/` | 扫描、阈值、中线、仓位记账与不亏不平规则、下单执行、对冲、风控循环 |
| `src/venue/` | Hyperliquid（含签名）和 Lighter（含 Go 签名库调用） |
| `src/feeds/` | websocket 盘口数据 |
| `src/config.rs`、`limits.rs`、`sizing.rs` | 配置、硬上限、动态上限 |
| `src/shadow.rs` | `--shadow` 模拟模式用的模拟交易所 |
| `notify/ntfy_alerts.py` | ntfy 通知程序 |
| `deploy/` | systemd 示例 |

## 致谢

本项目起步于 [your-quantguy/entropy-arb](https://github.com/your-quantguy/entropy-arb)（MIT 许可，Python 版），
后来发展成这个 Rust 引擎。代码注释里仍标着每段代码对应的原 Python `文件:行号`。

## 许可证

MIT，见 [LICENSE](LICENSE)。
