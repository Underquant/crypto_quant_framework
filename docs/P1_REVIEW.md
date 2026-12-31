# P1 代码评审报告 — Rust 核心基础设施与 PyO3 一致性层

- **评审日期**：2026-12-31（Asia/Shanghai）
- **评审分支**：`feature/rust-quant-engine`（评审时未设置 upstream，远端尚无同名分支）
- **被评审范围**：`main`（`4363b3e`）..`7863e1f`，含前置修复提交 `ef74e9c`（Python 3.11 f-string 修复与 README/DELIVERY_NOTES 纠偏）和 P1 主提交 `7863e1f`（Rust workspace 4 crate、PyO3 扩展、golden fixtures、测试与 CI）。合计约 1.17 万行新增/变更，其中 Rust `.rs` 源码与测试 5,472 行。
- **评审方法**：静态代码审查 + 缺陷可复现脚本 + 独立重跑全部门禁 + Criterion 基准实测。不仅核对“门禁是否绿”，还核对测试断言是否真实覆盖目标契约。
- **最终结论**：初版 `7863e1f` **不满足“无问题直接推送”条件**（存在异常体系不同一、反序列化/订单簿校验绕过、默认值与参数顺序漂移、`pu` 缺口字段矛盾及空断言测试等问题）。上述阻塞/中风险问题已在本次评审中**全部修复并补回归测试**，修复后全部门禁实测通过。遗留项均为非阻塞的 P2 前置设计/工程事项（见 §4），**允许提交并推送 `feature/rust-quant-engine`**；按项目约定不推送 `main`。

---

## 1. 初版中确认并已修复的问题

### P1-R01（高 / 契约违背）PyO3 异常并非框架同名异常类，`except` 无法互通

- **证据**：`quant-py/src/lib.rs` 用 `create_exception!` 新建了 `crypto_quant_core.ExchangeError`、`InvalidSymbolError`、`InvalidOrderTransitionError` 等类，仅名称与 Python 类相同。实测初版：
  - `qc.InvalidSymbolError is exchange_interface.errors.InvalidSymbolError == False`
  - `qc.InvalidOrderTransitionError is core.order.InvalidOrderTransitionError == False`
- **影响**：违反 `docs/RUST_MIGRATION_PLAN.md` §4 “映射为同名 Python 异常，禁止原始 Rust panic 穿透到 Python” 以及 `quant-py/README.md` “registered verbatim / preserving legacy except handlers” 的承诺。上层业务用现有 Python 异常类 `except` 时接不住 Rust 绑定抛出的错误。
- **修复**：移除与 Python 重复声明的 12 个异常类；在模块初始化时从 `exchange_interface.errors` 和 `core.order` 导入真实异常类并注册到模块属性（经 `PyOnceLock` 缓存供 `to_py_err` 抛错），`SequenceGapError`/`SnapshotRequiredError` 动态构建为**原生 `ExchangeError` 的子类**。`stubs/crypto_quant_core.pyi` 同步改为从原模块 re-export，mypy 类型与运行时身份一致。
- **回归测试**：`test_python_exception_identity_and_catch_compatibility` 断言类对象 `is` 同一性，并验证现有 `except py_errors.InvalidSymbolError` / `InvalidOrderParamsError` / `InvalidOrderTransitionError` 能捕获 Rust 抛出异常。

### P1-R02（高 / 数据安全）`from_json` 绕过构造校验，非法盘口被标为可用（`is_usable=True`）

- **初版可复现行为**：
  - `PyOrderBookSnapshot.from_json` 直接 `serde_json::from_str` 返回，可接受 `is_snapshot=false`、负价格、未排序/重复档位、零数量、非正时间戳和非法 venue。
  - `L2OrderBook::apply_snapshot` 不检查 `is_snapshot` 和排序/价格合法性，把非正数量静默跳过、重复价格覆盖。实测把 `bids=[{"price":"-5","quantity":"1"}]`、`is_snapshot=false` 的快照送入订单簿后：`book.best_bid == ("-5", "1")` 且 `book.is_usable == True`——负价格卖一/买一被当作可交易信号源，违背 P1 核心安全目标。
  - `PyOrderBookDelta.from_json` 可接受 `U=101 > u=99`、负价格、负数量；负价格在 delta 中若正数量可进入 BTreeMap。
- **修复**：
  1. 在 `InstrumentId`、`OrderBookSnapshot`、`OrderBookDelta`、`MarketEvent` 上新增公开 `validate()`（检查 `is_snapshot == true`、symbol 字段合法、时间戳正数、价格严格大于 0、快照数量严格大于 0 且严格递减/递增无重复、delta 数量 `>= 0` 且 `U >= 1, u >= U`）。价格正数判断统一用 `Price::is_positive()`（规避 `rust_decimal` `is_sign_positive()` 对 `0` 返回 `true` 的已知陷阱，评审修复过程中专门单测捕获了这一点）。
  2. `L2OrderBook::apply_snapshot` / `apply_delta` 在修改 BTreeMap 或推进 `last_update_id` **之前**调用 `snapshot.validate()` / `delta.validate()`（防御直接结构体字面量或裸 serde 反序列化绕过 `new`）。移除原先静默丢弃非正数量的分支——无效输入直接报错。
  3. PyO3 所有 `from_json` 方法补齐与构造器一致的校验；`TradeTick`/`FundingEvent`/`ConnectionStateEvent` 补 symbol+timestamp 校验，`Candle` 补 symbol 和 `open_time <= close_time` 校验。
  4. `EventEnvelope::new` 与 `EventEnvelope::validate` 增加 `payload.validate()`，IPC 信封不能携带非法事件载荷绕过校验。
- **回归测试**：Rust 单测直接构造非法结构体验证 apply 拒绝且 `last_update_id`/最优买价不变；Python `test_json_and_orderbook_validation_cannot_be_bypassed` 覆盖 6 类快照篡改、4 类 delta 篡改及无序列号快照保持不可用。

### P1-R03（中 / 跨语言一致性）默认值与构造参数顺序和 Python 模型不一致

- **初版问题**：
  - `PyFundingEvent` 默认 `is_settled=False`，而 Python `core.market_data.FundingEvent.is_settled` 默认是 `True`。
  - `PyCandle` 默认 `is_closed=False`，而 Python `Candle.is_closed` 默认是 `True`。
  - `PyOrder` 把 `created_at` 插在位置参数第 7 位，而 Python `Order` 第 7 位是 `time_in_force`（`created_at` 是第 13 位）；`.pyi` 又在 `created_at` 后写了 `*`，与 Rust 实际签名（允许位置传参）不符。原有测试把 `created` 当第 7 个位置参数传入，恰好掩盖了顺序不一致。
  - golden 数据中包含 `purge=True` 的 `OrderBookDelta`，但 Rust `OrderBookDelta::new` 和 PyO3 构造器都硬编码 `purge=false`，Python/Rust 正常构造路径无法表达该字段（`.pyi` 同样缺参数）。
- **修复**：两个默认值改为 `true` 并同步 `.pyi`；`PyOrder` 参数顺序与 `core.order.Order` 的 15 个字段逐一相同并同步 `.pyi`（去掉多余的 `*`）；Rust `OrderBookDelta` 增加链式 `with_purge(bool)`，PyO3 `PyOrderBookDelta` 增加尾参 `purge=false`。
- **回归测试**：用 `dataclasses.fields` 校验 Python 默认值一致；用完整 15 个位置参数对照构造 `Order` 与 `PyOrder`；覆盖 `purge=True` 的构造与 JSON round-trip。

### P1-R04（中 / 序列校验语义）`pu` 不匹配时产生自相矛盾的 `GapEvent`

- **初版证据**：当 `last=100`、收到 `U=101, u=101, pu=99` 时，代码用 `(last+1, delta.first_update_id)` 构造缺口事件，产出 `(expected_sequence=101, received_sequence=101, missing_count=0)`——既报缺口又声称 expected == received、无缺失数量。此外若先查 `pu` 再查 `U`，普通丢消息（`U=105, pu=104, last=100`）会混入链尾比较口径。
- **修复**：校验顺序定为：过期/重复（`u <= last`）→ 向前缺口（`U > last+1`，报 `expected=last+1, received=U, missing_count=U-(last+1)`）→ `pu` 链接不一致（`pu != 0 && pu != last`，报 `expected=last` 上一已应用 `u`、`received=pu` 实收链尾、`missing_count=|last - pu|`）。字段口径写入 `quant-events` rustdoc 与 README。
- **回归测试**：Rust 与 PyO3 双侧验证 `pu` mismatch 得到 `(100, 99, 1)`（或后续基线下的 `(101, 100, 1)`），书籍随即失效且需快照恢复；补 `sequence=u64::MAX` 基线无溢出 panic 测试。

### P1-R05（中 / 测试可信度）并行开发脚手架遗留，多处测试为空断言或测替身

- **初版问题**：
  - `test_golden_market_events_pyo3_parity` 名为“PyO3 市场事件一致性”，实际只断言 golden JSON 数组长度等于 1，完全没有实例化 `PyTradeTick`/`PyFundingEvent`/`PyCandle`；docstring 和注释仍写“bindings are pending in parallel”。这正是默认值错误和 `purge` 无法构造未被发现的原因。
  - `require_rust_class` 在绑定缺失时 `pytest.skip`，`test_golden_contract_specs_field_parity` 在 getter 缺失时 `pytest.skip`——不符合 P1 必交付契约（应直接失败而非跳过），CI 上可能出现“全绿但大面积 skip”。
  - 多处 `rust_attr(obj, name)`（属性不存在返回 `None`）配合 `if rs_price is not None:` 包住断言，getter 缺失时静默不检查。
  - Rust `quant-core/tests/golden_parity.rs` 的市场事件测试定义了一套本地 `GoldenOrderBookSnapshot` 等镜像 DTO 做 serde 序列化对比，**从未测试 `quant-events` 的真实结构体**，`quant-events` 也没有 `tests/` 集成测试目录。
- **修复**：删除 `rust_attr`、`require_rust_class` 和全部条件跳过逻辑，直接调用有 `.pyi` 类型约束的真实属性/方法并逐字段断言；将市场事件 golden 测试迁入新建的 `rust/crates/quant-events/tests/golden_events.rs`，直接构造真实 `quant-events` 类型（从 golden 读取完整 symbol 含 `native_symbol`），与 Python 生成的 JSON 逐字段对比，并补 `EventEnvelope`/`MarketEvent` 序列化 round-trip 与 schema/payload 校验测试。

### P1-R06（低 / 代码与文档整洁）构造绕过写法、误导性注释与过期状态说明

- `venue_from_python` 原先用 `serde_json::from_value` 绕过 `VenueId::new` 的小写限制，注释却写“without weakening the Rust core invariant”。改为显式的 `VenueId::from_boundary`（允许大写以保留 Python `Symbol` 拼写，但拒绝空串、`:`/`/` 和控制字符），并让 `InstrumentId::validate()` 统一校验。
- 为 `InstrumentId::from_str` 补 rustdoc：canonical 字符串不携带 `native_symbol`，解析后只能按 `{base}{quote}` 合成，非默认原生拼写（如 `BTC-USD-PERP`）必须走 `InstrumentId::new` 或 `from_symbol`/`serde`。此前单测 `canonical_roundtrip` 只用 `BTCUSDT` 才恰好全等。
- 根 `README.md` 把 P1 写成 “in progress”（与迁移计划“已完成”冲突）以及文末 CI 安装方式仍是旧的 `pip .[dev]`，已同步为当前实际状态。`quant-py`/`quant-events`/`quant-orderbook`/`quant-core`/`rust` README 中关于异常映射、`from_json` 校验、时间基和 benchmark 粒度的描述均已校正。
- 迁移计划 §9 的数字更新为修复后真实复测值（见 §3），并重跑更新 `docs/p1/` 下证据日志。注：评审过程中一度疑似 README 有 `2mIf` 乱码，经核对 `git show HEAD:README.md` 确认是带颜色 diff 控制字符的终端显示伪影，仓库原文无误。

---

## 2. 独立复核中确认**无问题**或符合预期的点

- **精度与舍入**：`Price`/`Quantity`/`Money` 用 `rust_decimal::Decimal`，无 `From<f64>`；PyO3 `py_to_decimal` 显式拒绝 `float`；`round_down/up/half_up` 分别对应 `ToZero` / 正负分支实现的 `ROUND_CEILING` / `MidpointAwayFromZero`，与 Python `ROUND_DOWN`/`ROUND_CEILING`/`ROUND_HALF_UP` 语义一致（含负数测试）。`Decimal` 字符串保留 scale（如 `"60000.00"`）round-trip 正常。
- **时间基保护**：`TimestampNs` ms→ns 精确放大，`epoch_ms()` 对 sub-ms 值报 `SubMillisecondPrecisionError` 而非截断；PyO3 `PyEventTimestamps` 四个基分别捕获（不把 `processing` 别名到 `receive`）且构造即校验正数时基。
- **订单状态机**：`OrderStatus::can_transition_to` 与 Python `_ALLOWED_TRANSITIONS` 一致；同状态迁移幂等返回；非法迁移不改状态。
- **整数溢出疑点复核**：曾静态怀疑 `SequenceValidator` 的 `last + 1` 在 `last == u64::MAX` 时溢出，实测确认由于前置 `u <= last` 过期判定和 `U > last+1` 条件保护，该加法在 `last == u64::MAX` 时不可达；并补了单测固化不 panic 行为。
- **离线边界与安全范围**：P1 无网络连接、无下单路径、无凭证读取；CI 不推 `main`。`uv lock --check` / `--frozen` 锁文件一致。

---

## 3. 修复后质量门禁与基准实测（本机独立重跑）

环境：macOS arm64，`rustc 1.101.0 (4fe83d837 2026-12-22)`（`aarch64-apple-darwin`），`cargo 1.101.0`，`cargo-audit 0.23.0`，Python `3.12.13`（CPython，PyO3 0.30.1，maturin 1.17.3）。Python 3.11 本地未另建解释器环境，由 GitHub Actions `python` job 的 3.11/3.12 矩阵覆盖（本次已修复唯一已知的 3.11 f-string 语法阻塞）。

| 门禁 | 复测命令 | 结果 | 日志 |
| --- | --- | --- | --- |
| Rust 格式 | `cargo fmt --manifest-path rust/Cargo.toml --all -- --check` | 通过 | `docs/p1/fmt.log` |
| Rust Clippy | `cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings` | 通过（0 warning） | `docs/p1/clippy.log` |
| Rust 测试 | `cargo test --manifest-path rust/Cargo.toml --workspace` | **38 passed, 0 failed** | `docs/p1/cargo_test.log` |
| RustSec 审计 | `cargo audit --file rust/Cargo.lock` | **0 漏洞**，退出码 0；1 条允许告警（`chrono 0.4.46` unmaintained，RUSTSEC-2026-0543，官方暂无修复版本） | `docs/p1/cargo_audit.log` |
| 全量离线 pytest | `uv run --no-sync pytest tests/ -v`（默认 `-m "not live"`） | **631 passed, 8 deselected, 0 skipped**（P0 613 + 18 项真实 PyO3/一致性测试） | `docs/p1/pytest.log` |
| 存量 mypy 基线 | `uv run --no-sync mypy .` | 883 errors in 94 files（与 P0 基线**持平未回退**，checked 220 source files） | `docs/p1/mypy.log` |
| 新增文件 strict mypy | `mypy --strict stubs/crypto_quant_core.pyi scripts/generate_p1_golden_fixtures.py tests/test_rust_core_parity.py` | 通过 | `docs/p1/mypy_new_strict.log` |
| 新增 Python ruff | `ruff check scripts/generate_p1_golden_fixtures.py tests/test_rust_core_parity.py` | All checks passed | `docs/p1/ruff_new.log` |
| Golden 可重现性 | 重跑 `python scripts/generate_p1_golden_fixtures.py` | 输出无 diff（确定性生成） | — |
| Criterion 基准 | `cargo bench --manifest-path rust/Cargo.toml -p quant-orderbook` | 真实运行完成，结果见下 | `docs/p1/cargo_bench.log` |

**Criterion 实测说明**（`cargo bench` release 构建，100 samples；不与其他语言跨机对比）：

- `l2_orderbook/apply_delta_4_levels`：`[32.330 µs, 32.350 µs, 32.377 µs]`。注意其闭包每次迭代对预生成的 **200 个 delta** 循环调用 `apply_delta`（snapshot 初始化在 `iter_batched` setup 中不计时），因此该时间是**每批 200 次更新**耗时（算术折算约 0.162 µs/次，仅供同机参考），bench 标签不代表单次迭代只更新 1 个 delta。已在 `quant-orderbook/README.md` 注明。
- `apply_snapshot_500_levels`：`[87.034 µs, 87.152 µs, 87.292 µs]`（每次重建 500 档买卖盘快照）。

---

## 4. 非阻塞遗留项与 P2 前建议（不阻碍本次 P1 推送）

1. **序列校验器目前是 Binance USD-M 风格的单一策略**：
   - `prev_update_id == 0` 被当作“无 `pu`”哨兵；当 `U <= last` 但 `u > last`（跨重叠区间事件）且 `pu` 匹配或为 0 时会整体重放该 delta 档位。
   - P2 接 Binance Spot、Binance USD-M 与 Hyperliquid 时，应拆分为**按交易所区分的序列策略**（Spot 的 `U/u` 与 Futures 的 `pu` 规则不同；Hyperliquid 规则另核），并将 `prev_update_id` 改为显式 `Option<u64>` 语义，在官方录制的真实 WS 乱序/重连 fixture 上验证。另外当前对重叠 `U < last+1` 的处理选择须在策略文档中写死（避免用旧档位覆盖新快照状态）。
2. **Rust 裸 serde `Deserialize` 不自动执行领域构造器**：`PrecisionRule`（负 step）、`ContractSpec`（spot/perp 互斥）、`VenueId`（透明 `String`）等类型直接 `serde_json::from_str` 后字段可能不满足 `new` 约束。本次已在 **P1 实际消费入口**（PyO3 `from_json`、订单簿 apply、`EventEnvelope::validate`）强制 `validate()`；P2 网络/IPC 反序列化必须在入口处先 `validate()` 再分发，或为配置类类型补公开 `validate()`/`TryFrom`。
3. **跨语言暴露面与事件时间字段差异**：
   - `MarketEvent` 枚举与 `EventEnvelope` 目前仅在 Rust 侧实现和测试，尚未提供 PyO3 绑定（P1 契约表要求的是 `core/` 同名模型映射，未阻塞；P2/P3 做回放与 IPC 时需补）。
   - `Candle` 使用领域 `open_time`/`close_time`（`TimestampNs`），`GapEvent` 用 `detected_at`，二者在 `MarketEvent::timestamps()` 返回 `None`，四时基由 `EventEnvelope.timestamps` 提供。这一约定已写入 rustdoc/README，后续 P4 落盘 schema 需保持显式映射。
4. **计划通用 crate 清单与实际精简实现的差距**：迁移计划 §1 曾写“每个 crate 均需结构化日志、性能测试”。实际热路径 `quant-orderbook` 有 `tracing` 和 Criterion bench，`quant-py` 有日志初始化；`quant-core`、`quant-events` 暂无独立 Criterion bench/tracing（P1 基础数据结构阶段可接受，P2/P3 热路径扩展时补齐）。
5. **工具链与依赖告警**：
   - `Cargo.toml` 声明 `rust-version = "1.85"`，但本地和 CI 均使用 stable（当前 1.101），MSRV 1.85 未单独编译验证；建议后续要么在 CI 加 MSRV job，要么改为实测最低版本。
   - `chrono 0.4.46` 的 RUSTSEC-2026-0543 unmaintained 告警暂无修复版本（不影响 P1 当前仅 UTC 转换/解析的用途）；后续若改用维护中的时间库或官方继任方案再消除。`cargo-nextest`/`cargo-deny`/`cargo-watch` 按迁移计划 §7 记录未安装（非 P1 阻塞项）。
   - CI 中 `python` job 的 `uv sync` 会通过 PEP 517 构建一次本地 `crypto-quant-core`，随后 `maturin develop` 再构建一次（多约几秒编译开销，结果正确；后续可优化流程）。GitHub Actions 尚未在远端跑过（分支本次才首次推送），推送后需关注远端 CI 结果。

---

## 5. Git 提交与推送决策

- 初版本地提交：`ef74e9c`（P1 前置修复）与 `7863e1f`（P1 主体）保持不变（不做破坏性 rebase/amend）。
- 本次评审产生的代码修复、测试补强、文档校正、更新后的 `docs/p1/` 实测日志与本报告，作为一个新的 review 修复提交追加到 `feature/rust-quant-engine`。
- 推送目标：`origin/feature/rust-quant-engine`（使用 `-u` 建立跟踪）。**不推送 `main`**：本地 `main` 仍停留在 `4363b3e`（相对 `origin/main` 的 1 个 P0 文档提交也未由本次任务代推）。
