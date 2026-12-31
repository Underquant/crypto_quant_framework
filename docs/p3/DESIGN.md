# P3 共享内存 IPC 设计说明

> 范围：P3「共享内存 IPC」交付——Transport trait、进程内 SPSC ring、跨进程共享内存、UDS fallback、Gap Event 与信号抑制。
> 本轮不做 P4 落盘、不接真实交易；`market-gateway` 仍只发布公开行情。
> 实测记录见 `docs/RUST_MIGRATION_PLAN.md` §9.3 与 `docs/p3/BENCH.md`，待确认事项见 `docs/p3/TODO.md`。

## 1. 交付物

| 路径 | 说明 |
| --- | --- |
| `rust/crates/quant-ipc` | 本轮新增 crate：wire frame 编解码、`Transport` / `TransportPublisher` / `TransportSubscriber` trait、三种 backend、`SignalGate`、`TransportMetrics` |
| `rust/apps/ipc-bench` | 基准 CLI：`run`（ring 进程内 / shm、uds 双进程）、`producer`、`consumer`；输出吞吐、P50/P95/P99/P99.9 延迟、RSS、丢事件与 gap 观测 JSON |
| `rust/crates/quant-ipc/benches/ipc_bench.rs` | Criterion 基准：ring 往返、MessagePack 编解码、`SignalGate` 周期 |
| `rust/crates/quant-ipc/tests/{shm_transport,uds_transport}.rs` | 传输层集成测试（shm 7 项、uds 6 项） |
| `rust/apps/ipc-bench/tests/two_process.rs` | 双进程集成测试：ring/shm/uds 往返、SHM 丢弃可观测、snapshot payload |

无 `unsafe`：workspace 与各 crate 均 `#![forbid(unsafe_code)]`；跨进程共享内存由 `iceoryx2` 的安全 API 提供。

## 2. 分层与 trait

```
quant-events (EventEnvelope / MarketEvent / GapEvent / ConnectionStateEvent)
        │
        ▼
quant-ipc::frame        28B wire header + MessagePack(EventEnvelope)，发送前/接收后 validate()
        │
        ├── RingTransport      rtrb 有界 SPSC，进程内零拷贝
        ├── ShmTransport       iceoryx2 0.11 publish_subscribe::<[u8]>，跨进程共享内存
        └── UdsTransport       Unix domain socket（bind=订阅端，connect=发布端），跨进程 fallback
        │
        ▼
quant-ipc::gate         SignalGate：GapEvent / ConnectionState / TransportGap → 信号抑制
```

核心接口（`src/transport.rs`）：

```rust
pub trait Transport {
    type Publisher: TransportPublisher;
    type Subscriber: TransportSubscriber;
    fn kind(&self) -> TransportKind;      // Ring | SharedMemory | Uds
    fn name(&self) -> &str;               // "ring" / iceoryx2 service name / socket path
    fn publisher(&mut self) -> Result<Self::Publisher>;   // 每个 transport 只可领取一次
    fn subscriber(&mut self) -> Result<Self::Subscriber>;
}

pub trait TransportPublisher: Send {
    fn publish(&mut self, envelope: EventEnvelope) -> Result<PublishOutcome>;
    fn flush(&mut self, timeout: Duration) -> Result<()>;   // ring/shm 无操作；UDS 等待 writer 排空
    fn metrics(&self) -> TransportMetrics;
    fn kind(&self) -> TransportKind;
}

pub trait TransportSubscriber: Send {
    fn try_recv(&mut self) -> Result<Option<ReceivedEvent>>;
    fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<ReceivedEvent>>;
    fn metrics(&self) -> TransportMetrics;
    fn kind(&self) -> TransportKind;
}
```

- `PublishOutcome::{Delivered, Dropped(DropReason::QueueFull)}`：**丢弃是显式返回值**，不会静默发生；`Err` 仅用于配置/校验/编码/连接关闭等失败。
- `ReceivedEvent { transport_seq, sent_unix_ns, receive_unix_ns, missing_before, envelope }`；`latency_ns()` = 接收时刻 − 发送时刻（同一主机 wall clock，纳秒）。
- `recv_timeout(..) -> Ok(None)` 表示超时且当前无事件；`Err(IpcError::Closed)` 表示对端已关闭且已缓冲事件排空（ring、UDS 可检测；shm 无法检测对端关闭，见 §4.2）。
- 端点在 `Transport` 被 drop 后仍可用（`ShmTransport`/端点持有 `Arc`、UDS 端点持有通道与线程），但 UDS 在 drop bound transport 时会 unlink 路径，新连接不可再建立。

## 3. Wire frame 与编解码

固定 28 字节小端 header，后跟 MessagePack 载荷（`rmp-serde`，named map 编码）：

| offset | size | 字段 |
| --- | --- | --- |
| 0 | 4 | magic `QIPC` |
| 4 | 1 | version `1` |
| 5 | 1 | frame kind `0`（event） |
| 6 | 2 | flags（v1 必须为 0） |
| 8 | 8 | transport sequence（每个 producer 从 1 递增） |
| 16 | 8 | producer 发送时刻 Unix epoch ns |
| 24 | 4 | payload 长度 |
| 28 | N | MessagePack(`EventEnvelope`) |

- **为什么不是 postcard**：`rust_decimal` 的 `Deserialize` 使用 `deserialize_any`，postcard 不支持（实测 decode 报 “feature that PostCard will never implement”）。改用 `rmp-serde` 后小数/快照/全部事件往返正常。
- 编码大小实测（`quant-ipc` 测试辅助测量）：
  - `ConnectionStateEvent` 约 370 B，`TradeTick` 约 485 B；
  - `OrderBookSnapshot` 20 档/侧约 1.75 KiB，200 档约 13.3 KiB，500 档约 32.5 KiB，1000 档约 64.5 KiB；
  - 默认 `max_frame_bytes = 128 KiB` 可容纳 1000 档快照并留约 2 倍余量；上限硬限制 16 MiB。
- `encode_envelope` 与 `decode_envelope` 均调用 `EventEnvelope::validate()`（schema_version、sequence>0、四时基时间戳、事件载荷合法性），不可信字节在 IPC 入口即被拒绝。
- 校验/编码失败发生在序列号分配之前：**不消耗序列号**；发送阶段的丢弃则消耗序列号（见 §5）。

## 4. 三种 backend

### 4.1 Ring（进程内 SPSC，`src/ring.rs`）

- 基于 `rtrb` 有界 SPSC ring，事件按值移动、零拷贝；`bytes_published`/`bytes_received` 恒为 0。
- `publish` 非阻塞：满则 `Dropped(QueueFull)`、`dropped += 1`、序列号跳过。
- 两端共享同一 `MetricsHandle`（`RingTransport::metrics()` 可见全量计数）。
- `try_recv`：先 pop；为空且 producer 已 drop（`is_abandoned`）→ `Err(Closed)`。
- 适用于同进程内网关 → 策略/落盘线程解耦；Criterion `ring_roundtrip_trade` 实测约 3.47 Melem/s（见 `BENCH.md`）。

### 4.2 Shared memory（`src/shm.rs`，iceoryx2 0.11）

- 服务类型：`publish_subscribe::<[u8]>()`，`enable_safe_overflow(false)`（有界队列），`subscriber_max_buffer_size(capacity)`，`max_subscribers(1)`、`max_publishers(1)`；publisher 使用 `BackpressureStrategy::DiscardData`、`max_loaned_samples(1)`、`initial_max_slice_len(frame_slot_bytes)`。
- 使用 `iceoryx2::prelude::ipc_threadsafe::Service` 而非 `ipc::Service`：后者基于 `Rc` 的单线程策略使端口 `!Send`，不满足 `TransportPublisher/Subscriber: Send`；两者跨进程协议一致（双进程测试验证）。
- `NodeBuilder::new().config(&Config::default())` 显式传默认配置，避免 iceoryx2 把 “No config file was loaded” 打到 stdout（CLI 的 stdout 必须只有 JSON）；crate 以 `default-features = false, features = ["std"]` 关闭 console logger。
- 服务属性指纹：创建/打开服务时写入并校验 `transport=quant-ipc-shm-v1`、`capacity`、`max_frame_bytes`；同名不同配置在 `open_or_create_with_attributes` 即失败（映射为 `IpcError::Config`），避免两端对缓冲/帧上限理解不一致。
- **关键实测行为**：`BackpressureStrategy::DiscardData` 下缓冲区满（或尚无订阅者）时 `sample.send()` 返回 `Ok(0 receivers)` 而非 `Err(UnableToDeliver)`。实现把 `Ok(0)`、`UnableToDeliver`、`LoanError::{OutOfMemory, ExceedsMaxLoans}` 均计为 `Dropped(QueueFull)`，保证丢弃必被计数、序列号跳过、消费端可观测 gap。
- 订阅端必须先于发布端创建（iceoryx2 只向已存在 subscriber 投递）；双进程基准由 `--ready-file` 保证。
- **无法检测对端关闭**：队列为空时 `recv_timeout` 返回 `Ok(None)`，从不伪造 `Closed`；消费端用显式 done-file + 空队列或超时退出（`ipc-bench` 即如此）。
- 内存：publisher 预分配约 `(capacity + 3) × (max_frame_bytes + 28)` 字节共享内存（`subscriber_max_borrowed_samples` 默认 2）；默认配置 `256 × (128 KiB + 28 B)` 约 34 MiB，bench 用 `1024 × 64 KiB` 约 67 MiB。实测进程 RSS 增量见 `BENCH.md`（共享内存页按需计入）。
- macOS ARM64：`ShmTransport` 双进程收发、丢弃/gap、配置不匹配、坏帧跳过均通过（`tests/shm_transport.rs`，`ipc-bench` 双进程测试）。崩溃恢复（`kill -9` 后陈旧服务清理）未做长测，列入 `docs/p3/TODO.md`。

### 4.3 UDS fallback（`src/uds.rs`）

- 订阅端 `UdsTransport::bind(path, config)` 监听；发布端 `UdsTransport::connect(path, config)` 连接（带 `connect_timeout` 重试，默认 5s）。单连接、v1 不支持重连。
- 发布端：`publish` 在本线程校验/编码后用 `try_send` 写入有界 channel（容量 `capacity`），永不阻塞；满则 `Dropped(QueueFull)`。独立 writer 线程写 socket；`flush(timeout)` 丢弃 sender 并等待 writer 排空已接受帧、关闭 socket，然后返回——生产者进程退出前必须调用 `flush`，否则已接受未写出的帧可能随进程退出丢失。
- 订阅端：独立 reader 线程在 `accept()` 后按 `28B header || payload` 读取、校验/解码、按 `transport_seq` 计 gap，再 `send` 进有界 channel；channel 满时 reader 阻塞 → socket 缓冲反压 → writer 阻塞 → 发布端 channel 满 → 发布端显式丢弃（端到端有界背压）。解码失败计 `decode_errors` 并跳过该帧（下一有效帧的 `missing_before` 覆盖被跳过的序列号）。帧头非法或截断则记错误并关闭连接（framing 不可信）。
- `bind` 若路径已存在直接返回 `Config` 错误（不做 probe connect，避免误消耗在用 listener 的 `accept()`）；`UdsTransport` drop 时 unlink 自己创建的 socket。socket 路径在 macOS 上限约 104 字节（测试/基准用 `/tmp/qipc_*` 短路径）。
- EOF 异步：publisher drop/flush 后 reader 需片刻才读到 EOF；已缓冲事件先完整投递，随后 `Err(Closed)`。测试/基准用有界轮询等待 `Closed`，不假设立即关闭。
- 注意：`bind` 的 accept 循环使用非阻塞 listener + 2ms 轮询 + `stop` 标志，drop bound transport 后 reader 线程会退出（避免 drop 早于 connect 时线程永久阻塞）。

### 4.4 Backend 选择建议

| 场景 | 推荐 |
| --- | --- |
| 同进程线程间（网关 → 策略/落盘） | `RingTransport`（最低延迟、零拷贝、无序列化） |
| 跨进程、macOS ARM64（本机） | `ShmTransport`（无 socket 拷贝，需注意预分配内存与订阅端先启动） |
| 跨进程、需要可靠排空/EOF 检测或 shm 不可用 | `UdsTransport`（有界背压、flush/Closed 语义明确；v1 单连接） |

## 5. 丢弃 / 缺口语义（不得静默丢事件）

1. producer 在编码成功之后分配 `transport_seq`（从 1 开始），再尝试入队。
2. 入队失败（ring/shm/uds 的缓冲满）：`metrics.dropped += 1`，返回 `Ok(PublishOutcome::Dropped(QueueFull))`，**该序列号仍被跳过**。
3. consumer 维护 `SequenceTracker`：首个收到的帧作为基线（`missing_before = 0`，避免迟到接入时把历史误报为缺口）；之后若 `seq > last + 1`，`missing_before = seq - last - 1`，并累加 `transport_gaps` 与 `missing_events`。
4. 因此：生产端 `dropped` 必被计数；只要丢弃后还有后续帧送达，消费端就能看到 `missing_before > 0` 与累计缺口。**尾部丢弃**（最后一次成功投递之后发生的丢弃）消费端无法看到，但生产端 `dropped` 仍如实计数。
5. 校验/编码失败（`InvalidEvent`、`FrameTooLarge` 等）返回 `Err`，不消耗序列号，不计入 `dropped`。

`ipc-bench` 的 SHM 丢弃实测：`events=2000, capacity=16, consumer-delay-us=50` → `delivered=45, dropped=1955, received=45, missing_events=1952, transport_gaps=28, publish_errors=0`（差 3 为尾部丢弃）。

## 6. SignalGate：Gap Event 与信号抑制

`quant-ipc::gate::SignalGate` 是消费端纯状态机，与 `L2OrderBook` 的 `is_usable()` 语义一致（缺口作废本地簿、快照恢复后才可继续），但独立于订单簿实现，可直接用于策略/OMS 前置门控（P7/P9 接入）。

| 输入 | 作用域 | 状态变化 | 产生 `GateTransition` |
| --- | --- | --- | --- |
| `MarketEvent::Gap` | 该 symbol | 标记 `BookGap` | 首次抑制时 `Suppressed{Some(symbol), BookGap}` |
| `MarketEvent::OrderBookSnapshot`（`is_snapshot=true`） | 该 symbol | 清除 `BookGap` | 清除时 `Resumed{Some(symbol), BookGap}` |
| `ConnectionStateEvent` `Disconnected/Reconnecting/Degraded/Stale` | `symbol=None` 全局；`Some` 单 symbol | 记录连接状态抑制（替换旧状态，不重复 Resume） | 状态变化时 `Suppressed{scope, reason}` |
| `ConnectionStateEvent` `Connected` | 同上 | 清除连接状态抑制 | 清除时 `Resumed{scope, cleared}`；fail-closed 首次 Connected 清 `NoConnectionYet` |
| `ReceivedEvent.missing_before > 0` | 全局 | 标记 `TransportGap` | `TransportGap{missing, expected_seq, received_seq}` |
| `SignalGate::resume_after_resync()` | 全局 | 清除 `TransportGap` | `Resumed{None, TransportGap}` |
| `TradeTick` / `FundingEvent` / `Delta` / `Candle` 等 | — | 无 | — |

- `decision(symbol) -> SignalDecision { allowed, reasons }`：汇总全局 `TransportGap`、全局连接状态、该 symbol 的 `BookGap` 与连接状态；`fail_closed = true` 时在未见 `Connected` 前追加 `NoConnectionYet`（默认 `false`，只对已观测到的不良事件抑制；需要严格门控时使用 `SignalGateConfig::strict()`）。
- 快照只清除 `BookGap`，**不会自动清除** `TransportGap`：传输层丢事件时无法知道丢了哪些 symbol 的哪些帧，必须由消费端显式确认重同步（`resume_after_resync()`）后恢复，避免静默恢复在陈旧数据上。
- `observe_received(&ReceivedEvent)` 便捷方法按“先传输 gap、后市场事件”顺序处理；`observe(&MarketEvent)` 处理不带传输信息的回放事件。
- 推荐消费循环（P3 示例）：

```rust
let transitions = gate.observe_received(&event);
for t in transitions { tracing::warn!(?t, "signal gate transition"); }
if gate.is_allowed(&symbol) {
    // 只有此时才允许策略/OMS 使用该 symbol 的信号
}
```

## 7. 指标

`TransportMetrics`（`Serialize/Deserialize`）：`capacity, published, dropped, received, decode_errors, transport_gaps, missing_events, bytes_published, bytes_received, high_water, errors, closed`。

- Ring：两端共享一份计数；`bytes_* = 0`。
- SHM/UDS：两端各自计数（跨进程不能共享原子计数）；生产者看 `published/dropped/errors`，消费者看 `received/decode_errors/transport_gaps/missing_events/errors/closed`。
- UDS：`bytes_published` 计整帧（28B header + payload），`bytes_received` 计 payload；`ipc-bench` 文档已注明。

## 8. macOS ARM64 与依赖说明

- 本机：macOS 26.5.2、`aarch64-apple-darwin`、`rustc 1.101.0`；全部测试与基准在本机执行。
- macOS 无 `eventfd` / `sched_setaffinity`：本实现不使用任何 Linux 专有机制；同步使用 `std::thread` + 有界 `mpsc` channel，共享内存使用 iceoryx2 的跨平台实现（macOS 上经 POSIX 共享内存/命名信号量路径，双进程实测通过）。
- 新增依赖（均已在 `rust/Cargo.lock`）：
  - `iceoryx2 0.11.0`（`default-features = false, features = ["std"]`）：MIT OR Apache-2.0（crates.io 声明）；传递 100+ crate，已过 `cargo audit`（0 漏洞，仅既有 `chrono` unmaintained 告警）；
  - `rmp-serde 1.x`：MIT，MessagePack 编解码；
  - `rtrb 0.4.1`：MIT OR Apache-2.0，进程内 SPSC ring；
  - `memory-stats 1.2.0`：MIT/Apache-2.0（仅 `ipc-bench`，安全读取 RSS，避免 `libc`/`unsafe`）。
- MSRV：workspace 仍声明 `rust-version = "1.85"`，尚未在 1.85 实测（既有 P2-TODO-04）；`iceoryx2` 及其传递依赖可能要求更高版本，已在 `docs/p3/TODO.md` 登记。

## 9. 已知限制

- `quant-ipc` 目前为**同步阻塞 API**（`recv_timeout`），未提供 tokio 异步适配；`market-gateway` 尚未接入 IPC 输出（P3 交付为 IPC crate/工具/测试，迁移计划中网关到策略的联动随 P7/P9 接入）。
- SHM：单 publisher/单 subscriber；对端关闭不可检测；服务配置不可热改；崩溃后残留服务清理依赖 iceoryx2 自身机制（未做 `kill -9` 专项验证）。
- UDS：单连接、无重连；路径存在时不自动清理陈旧 socket；EOF 异步；高突发下若无足够 channel/socket 缓冲会显式丢弃（可观测）。
- SignalGate 只处理单 symbol/全局粒度；跨所同一资产的联动抑制未涉及（P7 策略层再定义）。
- 基准结果仅代表本机 macOS ARM64 单次/少量样本，不是跨平台承诺。
