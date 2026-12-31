# Dependency Review — crypto_quant_framework (P0)

> 审计基线：`c282d335ad82968293d2a4a1c90088645ea9cf58`，2026-12-31。
> 本文件覆盖现有 Python 依赖盘点、方案拟引入 Rust/开源组件评估、许可证、macOS ARM64 兼容性与复用策略。
> 许可证与版本信息来自本机已安装发行版元数据、crates.io API 与 GitHub API 的实际查询结果；未实测项明确标注。

## 1. 当前 Python 依赖盘点

依赖由 `pyproject.toml` 声明、由 `uv.lock` 锁定；本机 `.venv` 使用 Python 3.12.13。下表是 `importlib.metadata` 读取的已安装版本与许可证字段：

| 包 | 已安装版本 | 许可证（发行版元数据） | 用途 |
| --- | --- | --- | --- |
| `aiohttp` | 3.14.5 | Apache-2.0 AND MIT | Binance/Bybit REST + WS 传输 |
| `httpx` | 0.29.0 | BSD-3-Clause | Hyperliquid HTTP 传输、FastAPI TestClient |
| `websockets` | 17.4 | BSD-3-Clause | WS 传输 |
| `numpy` | 2.5.5 | BSD-3-Clause AND 0BSD AND MIT AND Zlib AND CC0-1.0 | 组合优化线性代数 |
| `pydantic` | 2.14.4 | MIT | 数据校验/模型 |
| `sqlalchemy` | 2.1.10 | MIT | SQLite ORM 模型 |
| `alembic` | 1.20.1 | MIT | SQLite 迁移 |
| `duckdb` | 2.0.1 | 元数据 `License` 为空；PyPI classifier 与项目说明均为 MIT | 本地 Parquet 查询 |
| `pyarrow` | 27.0.0 | Apache-2.0 | Parquet 读写 |
| `fastapi` | 0.168.4 | MIT | Web Dashboard API |
| `uvicorn[standard]` | 0.58.0 | BSD-3-Clause | ASGI 服务 |
| `requests` | 2.34.2 | Apache-2.0 | 通知 webhook 同步 POST |
| `pytest` | 9.2.0 | MIT | 测试（dev） |
| `pytest-asyncio` | 1.5.0 | Apache-2.0 | 异步测试（dev） |
| `hypothesis` | 6.177.3 | MPL-2.0 | 精度属性测试（dev，仅测试用途） |
| `pytest-cov` | 7.1.0 | MIT | 覆盖率（dev） |
| `mypy` | 2.5.0 | MIT | 类型检查（dev） |
| `ruff` | 0.17.8 | MIT | Lint（dev） |
| `scipy` | **未安装** | — | 可选 `portfolio-optimization-scipy` extra；未安装时 numpy 回退 |

**结论**：现有直接依赖均为宽松许可证（MIT / Apache-2.0 / BSD / CC0 等）或仅用于开发的 MPL-2.0（hypothesis），无 GPL/AGPL 类强传染性依赖；三套交易所适配器没有引入任何交易所 SDK，复用同一套传输栈。无版本冲突。

## 2. 方案拟引入的 Rust / 开源组件评估

版本与许可证查询时间：2026-12-31；来源：`crates.io/api/v1/crates/<name>` 与 `api.github.com/repos/<owner>/<repo>`。

### 2.1 基础运行时与桥接

| 组件 | 最新版本 | 许可证 | 维护与兼容性判断 | 阶段建议 |
| --- | --- | --- | --- | --- |
| Tokio | 1.55.1 | MIT | Rust 异步事实标准；macOS ARM64 原生支持 | P2 必选 |
| tokio-tungstenite | 0.30.0 | MIT | Tokio 生态 WS 客户端 | P2 必选 |
| reqwest | 0.13.6 | MIT OR Apache-2.0 | Tokio 生态 HTTP 客户端，REST snapshot / metadata | P2 必选 |
| PyO3 | 0.30.1 | MIT OR Apache-2.0 | Python 绑定主流方案；需固定 ABI 策略并与 Python 3.11/3.12 矩阵联测 | P1 必选 |
| maturin | 1.17.3 | MIT OR Apache-2.0 | PyO3 构建与 `maturin develop` 标准工具 | P1 必选 |
| rust_decimal | 1.43.0 | MIT | 十进制精确数值；用于价格/金额边界，或改用定点 `i128` + tick | P1 候选（二选一，不与自研定点并行） |
| serde / postcard | 未在 P0 锁定 | 待 P1 锁定并核验 | 序列化与固定布局二进制事件 | P1/P3 |

### 2.2 数据结构、IPC 与性能

| 组件 | 最新版本 | 许可证 | 维护与兼容性判断 | 阶段建议 |
| --- | --- | --- | --- | --- |
| Apache Arrow (`arrow`) | 60.3.0 | Apache-2.0 | Arrow/Parquet Rust 实现，与现有 `pyarrow` 27.0.0 需做版本/格式互操作验证 | P4 必选 |
| crossbeam | 0.8.5 | MIT OR Apache-2.0 | 进程内 channel/并发原语 | P1/P3 候选 |
| rtrb | 0.4.1 | MIT OR Apache-2.0 | 有界 SPSC ring buffer，适合进程内热路径 | P3 候选（与 crossbeam 不重复引入） |
| iceoryx2 | 0.11.0 | crates.io: `MIT OR Apache-2.0`；GitHub API: `Apache-2.0` | Eclipse 基金会项目，2026-12-24 有推送、未归档、2791 stars；**macOS ARM64 跨进程共享内存必须实测验证**，不能假定与 Linux 等价 | P3 优先评估 + UDS fallback |
| Criterion | 0.8.2 | Apache-2.0 OR MIT | Rust 基准测试标准工具 | P1 起用于真实性能测量 |

### 2.3 大型交易/回测框架复用评估

| 组件 | 状态 / 许可证 | 维护活跃度（2026-12-31 查询） | 评估结论 |
| --- | --- | --- | --- |
| **NautilusTrader** | `LGPL-3.0`（GitHub API `LGPL-3.0`，LICENSE 为 GNU LGPL v3） | `develop` 分支 2026-12-31 推送，未归档，33,015 stars，150 open issues，语言 Rust | **许可证可用但必须履行 LGPL 义务**（动态链接/对应源码提供/修改告知等），与 MIT/Apache 栈不同；适合作为架构参考与成熟组件来源，**不建议直接整体嵌入替代现有 Python 框架**。P6/P9 若引入具体 crate，先做法务合规与 ABI/版本稳定性验证 |
| **HftBacktest** | 0.9.4，`MIT` | `master` 分支最后推送 2025-12-23，未归档，5,300 stars，31 open issues，语言 Rust | L2/L3 盘口、队列位置、延迟建模与本方案 P6 高度吻合；许可证宽松。维护节奏相对 NautilusTrader 较慢，需在 P6 用真实 fixture 验证 API 稳定性与 macOS ARM64 构建 |

**复用原则（避免同时引入功能重复框架）**：

- P6 开始时做一个受控 spike：分别评估「HftBacktest 成交仿真 + 自研事件循环」与「NautilusTrader 相关组件」，用**同一组 Binance/Hyperliquid 录制数据**比较接入成本、可测试性、许可证义务与可重复性；结论写入 P6 设计文档后再决定依赖。
- 在此之前，P1–P5 不引入 NautilusTrader 或 HftBacktest，避免过早锁定架构。

### 2.4 研究/ML 组件（P8，暂不安装）

LightGBM（MIT）、Polars（MIT）、PyTorch（BSD-3-Clause）、ONNX Runtime（MIT）均在方案中提及；本轮未安装、未实测 MPS 加速与 ONNX 跨语言推理一致性，留待 P8 做许可证与 Apple MPS 兼容性复核。

## 3. macOS ARM64 / M1 Pro 32GB 兼容性

### 3.1 已实测环境

- `uname -m` = `arm64`；`hw.memsize` = 32.0 GB；macOS 26.5.2。
- `uv 0.11.3 (aarch64-apple-darwin)`；Python 3.12.13（测试 venv）。
- **`cargo`、`rustc`、`rustup` 均不存在**，因此本轮未执行任何 Rust 编译、测试或基准；方案 §2 的目标内存预算是建议值，**不是实测值**。

### 3.2 平台适配注意项

1. Rust 工具链应安装 `aarch64-apple-darwin` 原生 stable，避免 Rosetta 转译。
2. 方案 Phase 3 提到的 `eventfd` 与 `sched_setaffinity` 是 **Linux 专有机制**，macOS 不提供：
   - 跨进程/跨线程唤醒需使用 kqueue、pipe/UDS 或 iceoryx2 的等待机制；
   - CPU 亲和性需改用 macOS 线程策略或不做硬绑定；
   - 这不影响 IPC Transport trait 抽象，但必须在 P3 设计阶段明确条件编译与 fallback。
3. `iceoryx2` 的 macOS 共享内存权限、命名、崩溃恢复语义需通过双进程集成测试实测；不得把 Linux 行为外推到 macOS。
4. PyO3 扩展需同时通过 Python 3.11 与 3.12 构建测试；注意当前仓库 `risk_service.py:70` 在 3.11 下语法错误（见 `ARCHITECTURE_AUDIT.md` §2.3）。
5. Arrow/Parquet 的 Rust `arrow` crate 与 Python `pyarrow` 27.0.0 之间需做 schema/版本互操作测试，确保 P4 写出的文件能被现有 `storage/duckdb_query.py` 正常查询。

## 4. 许可合规与安全策略

- 建议建立依赖白名单：`MIT`、`Apache-2.0`、`BSD-*`、`ISC`、`0BSD`、`CC0-1.0`、`Zlib`、`MPL-2.0`（仅 dev/test）；`LGPL-3.0` 需逐项人工审批与合规记录。
- P1 起引入 `cargo-deny` + `cargo-audit`，在 CI 中检查许可证、重复依赖与已知漏洞；`uv.lock` 持续提交。
- 不得提交 API Key、私钥或助记词。已确认本地 `.env` 与 `.env.bybit` 被 `.gitignore` 第 7–8 行忽略且未进入 Git 跟踪；保持该规则。
- 现有 Hyperliquid 手写加密模块 `adapters/hyperliquid/crypto_minimal.py` 未经安全审计且 wire 格式未验证，不得用于真实账户；若未来需要 Rust 侧签名，应采用审计过的实现（如 `k256`/`sha3` 并与官方 SDK 做字节级交叉验证）。

## 5. P0 依赖审查结论

1. **当前 Python 依赖健康**：无版本冲突、无强传染性许可证；三套适配器共享传输栈。
2. **Rust 候选许可证清晰**：Tokio/WS/Reqwest/PyO3/maturin/Arrow/rust_decimal/crossbeam/rtrb/Criterion 均为 MIT/Apache/BSD 系；iceoryx2 需在锁定版本时确认所用 crate 的 SPDX 双许可声明。
3. **两处需人工决策**：
   - NautilusTrader 的 `LGPL-3.0` 义务是否接受，以及是否仅作为参考/局部组件；
   - P6 在 HftBacktest 与 NautilusTrader 之间的复用边界（以实测 spike 为准，不凭主观偏好）。
4. **当前无法验证的部分**：所有 Rust 构建、基准、macOS IPC 行为、真实交易所 API 协议兼容性——因 Rust 工具链未安装且未做真实网络回放，均推迟到对应阶段实测，不提前给出性能数字或兼容性承诺。
