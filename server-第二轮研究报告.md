# Rebleach `server/` 第二轮研究报告：规模化、可运维性与企业能力

- 输入基线：《server-评估报告.md》（第一轮）+ 第一轮 P0 加固已落地的代码现状（`server/src/main.rs` 4268 行 / 28 条路由 / 40 个测试，分支 `server/p0-hardening`）
- 本文定位：**增量研究**。第一轮已给出的结论（WAL/批量落库/CSRF/有界队列/默认口令/优雅停机/审计失败可见等）不再重复论证，仅在 §1 作为"起点"一句话带过；全文内容均为第一轮未覆盖的规模化与产品化议题。
- 成本口径：**不以人日/工期估算**，改用四个可核对的维度——`复杂度`（S/M/L/XL）、`改动面`（受影响文件与行数量级）、`新增依赖`（是否引入新 crate/中间件）、`运行成本`（带宽/CPU/存储）。`停机窗口`单列，属于可验证的运维事实而非工期。
- 范围：只做研究与方案设计，未修改任何仓库代码，未提交。

---

## 1. 第二轮起点（只列与本轮相关的事实）

| 维度 | 现状事实 | 对本轮的影响 |
|---|---|---|
| 进程模型 | 单进程 axum；`AppState` 内含 `Arc<Mutex<Connection>>`、`RwLock<HashMap>` 在线表、`Presence` 内存队列、计数器 | 一切水平扩展都要先处理"状态在进程内"这件事 |
| 数据层 | SQLite 单文件、WAL、单写连接；表 `devices/grants/audit/enroll_tokens/ssh_keys/ai_audit` | 已到单机天花板的设计，但**尚未到容量天花板**（见 §4 容量模型） |
| 实时通道 | 1:1 单跳转发（`Sdp`/`Ice`/`SessionEnd` 都是点对点改写 `to`），无广播、无订阅 | 尚无"扇出"实现，扇出能力要靠新增抽象 |
| 在线状态 | 进程内 `HashMap` = 权威；DB 仅 5s 批量落库；心跳 15s（客户端） | 多实例下在线状态必须外置为"租约" |
| TURN | 单个 `--turn-url`，凭据 `username=<expiry>`、TTL 600s | 容量与多区域受限于"单 URL"这个接口形态 |
| 可观测性 | 文本日志 + `/api/v1/status` 计数器（本轮新增）、`/health` DB 探针；无 `/metrics`、无 trace、无直方图 | 需要补指标/追踪，并为压测提供判定依据 |
| 管理台 | 5 个静态页（devices/grants/packages/audit/access）+ 单一 Basic Auth，无分组/标签/地址簿/批量操作 | 运维功能几乎全是新增 |
| 更新 | `updater-manifest.json` 单文件、全局唯一、无渠道/灰度概念 | 灰度需要"按请求生成 manifest" |
| 依赖储备 | `sqlx`/`tokio-postgres`/`redis`/`opentelemetry`/`prometheus` 均**不在** `Cargo.lock` | 每个方向都要引入新依赖树，是成本与供应链风险的主要来源 |

---

## 2. 主题一：SQLite 单实例 → Postgres / 多实例

### 2.1 结论先行

当前 SQLite 方案的真实上限**不是吞吐，而是"不可多副本 + 不可按租户隔离 + 备份粒度只有整库"**。因此迁移的触发条件应写成可观测的判据，而不是"以后要上云"：

- 触发条件 A：单进程写路径成为 P99 瓶颈（`db_write_wait_ms` 持续 > 20ms，或心跳批量落库耗时 > 200ms）；
- 触发条件 B：需要 ≥2 个信令实例（机房/区域冗余、滚动发布不停机）；
- 触发条件 C：需要按租户/团队做数据隔离与备份恢复（RPO/RTO 分级）；
- 触发条件 D：需要在线分析（会话历史、审计检索）而不影响写路径。

**只满足 A 时不需要 Postgres**（先做 §2.2 的 A 阶段）；满足 B 或 C 才进入 Postgres。

### 2.2 三阶段演进路径

| 阶段 | 目标形态 | 关键动作 | 停机窗口 |
|---|---|---|---|
| **A. 单实例内解耦**（不含 PG） | 写路径与读路径分离，仍用 SQLite | ① 单写线程 + 有界写队列（所有写走 channel，读走独立只读连接 + `query_only=ON`）② 审计/`ai_audit` 改为追加式批提交（按 N 条或 T ms 触发）③ `PRAGMA mmap_size`/`cache_size` 调优 ④ 在线状态只落 `devices.last_seen` 一列（已批量） | 无 |
| **B. 状态外置 + 无状态实例** | N 个信令实例 + Postgres + Redis（或 NATS） | ① 存储抽象层（trait `Store`，SQLite/PG 双实现，测试跑 SQLite、生产跑 PG）② 在线状态迁移到 Redis 租约（§3.3），SQLite 版仍可用进程内表 ③ `grants`/`devices`/`ssh_keys`/`enroll_tokens` 读走 PG ④ 审计先双写（PG + 本地文件）再切主 | 单实例：分钟级；多实例：0（滚动） |
| **C. 多区域** | 每区域一套信令 + 全局控制面 | ① 设备归属用 `home_region` 字段 + 边缘重定向（`Connect` 返回 `redirect` 消息，需要协议加字段）② grants 复制到各区域（异步、最终一致）③ 审计按区域落库 + 汇总导出 | 0 |

**建议：现在只做 A 阶段**。A 阶段不改变任何对外行为，也不需要新依赖，且能把"是否真的需要 PG"这个判断推迟到有数据支撑之后。

### 2.3 表结构迁移映射（PG）

| SQLite | Postgres | 注意点 |
|---|---|---|
| `id TEXT PRIMARY KEY`（设备） | `id text PRIMARY KEY` | 不变；`alloc_device_id` 需改为 `INSERT … ON CONFLICT DO NOTHING` 重试或 `SEQUENCE` + 固定位宽 |
| `grants.id INTEGER PRIMARY KEY AUTOINCREMENT` | `id bigint GENERATED ALWAYS AS IDENTITY` | `last_insert_rowid()` → `RETURNING id` |
| `start_at/end_at/created_at/last_seen`（秒整数） | `timestamptz` | 应用层仍可用 i64，但建议存 `timestamptz` 以便分区/索引与人类可读；迁移时按 UTC 解释 |
| `revoked INTEGER` | `revoked boolean` | 索引 `(revoked, end_at)` 改为部分索引 `WHERE NOT revoked` |
| `devices.busy` | 删除该列；改为 `presence(device_id, lease_until, conn_count)` 或 Redis key | 这是**唯一需要改语义**的列，管理端读接口要保持 `busy` 字段兼容 |
| `audit(id, ts, event, actor, peer, detail)` | 同上 + `PARTITION BY RANGE (ts)` 按月分区 | 便于保留策略 `DROP PARTITION`，比 `DELETE` 便宜两个数量级 |
| `ai_audit(stream_id, seq, …)` | 同上，分区键 `received_at`，但 `PRIMARY KEY (stream_id, seq)` 必须含分区键 → 改为 `PRIMARY KEY (stream_id, seq, received_at)` + 唯一索引 | **这是最容易踩的坑**：PG 分区表的主键必须包含分区列 |
| `enroll_tokens.token TEXT` | 同 + `CHECK (length(token)=64)` | 仍建议存 sha256 而非明文（见 §6.2） |

### 2.4 SQL 方言改写点（按出现频率排序）

1. `?1` 占位符 → `$1`（`rusqlite` → `sqlx` 全量替换；建议直接引入 `sqlx::query!` 编译期校验，但会让构建依赖数据库或用 `offline` 模式缓存的 `.sqlx/`）。
2. `INSERT OR IGNORE` / `ON CONFLICT(id) DO UPDATE SET … excluded.…` → PG 语法基本兼容，但 `excluded` 大小写与 `COALESCE` 行为需逐条测。
3. `last_insert_rowid()` → `RETURNING id`。
4. `prepare` + `exists()`（`grant_active` 热路径）→ `SELECT EXISTS(...)` 单次往返。
5. `PRAGMA journal_mode/wal_checkpoint` 全部删除；改为连接池参数。
6. `conn.transaction()`（同步）→ `sqlx::Transaction`（异步），`db_op` 的 `spawn_blocking` 包裹层可以整体退场——**这是迁移的隐性收益**：异步驱动让 `spawn_blocking` 与阻塞池调优都变成历史。

### 2.5 迁移成本拆解（按工作包，成本=复杂度+改动面+依赖）

| 工作包 | 复杂度 | 改动面 | 新增依赖 | 说明 |
|---|---|---|---|---|
| W1 存储抽象 `Store` trait | M | 新增 1 文件 ~400 行；`main.rs` 内约 30 个 handler 改签名 | 0 | 先做这层，后续 PG 迁移才是"加实现"而不是"改业务" |
| W2 SQLite 实现适配 | S | 现有代码平移 | 0 | 保持测试全绿是这层的验收标准 |
| W3 PG 实现 | L | 新增 ~600–800 行；方言改写 ~60 处 SQL | `sqlx`（含 `runtime-tokio-rustls`、`postgres`、`migrate`）+ `dotenvy` | 需要 CI 起 PG 服务；`sqlx::query!` 需 `DATABASE_URL` 或 offline 缓存 |
| W4 迁移工具与双跑 | M | 新增 `server/src/bin/migrate.rs` | 复用 `sqlx` | 行数+内容哈希校验；支持幂等重跑 |
| W5 在线状态外置 | M | `Presence`/`clients` 抽象为 `PresenceStore` | `redis`（或复用 PG 租约表，0 新依赖） | **可先用 PG 租约表**，避免引入 Redis |
| W6 审计分区与保留 | M | 建表 DDL + 归档任务 | 0（PG 原生分区） | 见 §6.3 |
| W7 切换与回滚演练 | M | 运维脚本 | 0 | 必须演练"切回 SQLite"路径 |

运行成本变化：PG 需要常驻 ~0.5–1 GB 内存与备份空间；SQLite 是零运维。**小规模部署（<500 设备）迁移到 PG 是净成本增加**，这一点要在决策文档里写明，避免"为了架构而架构"。

### 2.6 主要风险

| 风险 | 触发场景 | 缓解 |
|---|---|---|
| 双写不一致 | W4 双跑期间 | 以 SQLite 为准单向写 PG；对账任务按 `id + updated_at` 比对；不一致只告警不自动修 |
| `grant_active` 语义漂移 | 部分索引/布尔列改写 | 用现有 40 个测试 + 新增"授权边界"参数化测试（start/end 前后 1s、revoked）作为回归门 |
| `alloc_device_id` 并发唯一 | 多实例同时 claim | `INSERT … ON CONFLICT DO NOTHING` 循环 + 最多 5 次重试，失败返回 503 |
| 事务隔离假设 | 现在依赖"单连接 = 串行" | PG 下 `READ COMMITTED` 足够，但"先查后写"的 claim 逻辑必须显式 `SELECT … FOR UPDATE` 或 `ON CONFLICT` |
| 迁移期间审计缺口 | 切换瞬间 | 审计双写到本地文件（JSONL）作为兜底，切换后回灌 |

### 2.7 验证方法

1. **等价性回归**：同一批 200 条 HTTP 请求序列分别打到 SQLite 版与 PG 版，比对响应体（忽略时间戳）与最终表内容哈希 → 通过标准：100% 一致。
2. **迁移校验**：`SELECT count(*), md5(string_agg(...))` 逐表比对；`ai_audit` 需按 `(stream_id, seq)` 逐条比对，不允许只比总数。
3. **故障注入**：PG 主库 kill → 期望 `db_op` 返回 503（而非 panic）、`/health` 变 503、WS 信令降级为"只读拒绝"并记 `db_errors`。
4. **回滚演练**：切到 PG 运行 24h 后切回 SQLite，要求在线状态与授权窗口无丢失（允许 `last_seen` 精度损失 ≤ 5s）。

---

## 3. 主题二：WebSocket 扇出、在线状态、心跳与水平扩展

### 3.1 现状与"扇出"的真实含义

当前信令是**严格 1:1 单跳**：`Sdp` 只转发给 `to`，`Ice` 同理，没有任何"一条消息发给一组连接"的路径。因此本主题要区分三种不同的"扇出"，它们的扩展手段完全不同：

| 扇出类型 | 是否已存在 | 规模上限来源 | 扩展手段 |
|---|---|---|---|
| F1 一对多会话（一个 agent 被 N 个 controller 同时连接） | 客户端已支持多路，服务端天然支持（N 个独立会话） | agent 侧解码/带宽（不在 server 范围） | 与 server 无关，但 server 需要"会话计数"以便运维观测 |
| F2 广播（presence 变更、授权撤销、强制下线、配置下发） | ❌ 不存在 | 单实例内 `HashMap` 遍历 O(N)，10k 连接下每次广播 ~ms 级（可接受） | 多实例下必须走消息总线 |
| F3 管理面批量操作（批量断开、批量紧急指令、批量下发） | 部分存在（`/devices/{id}/emergency` 单发） | 串行 `try_send`，队列满即丢 | 需要"批量 API + 进度/结果查询"，见 §7.3 |

**判断**：F1 不需要新架构；F2 是水平扩展的真正约束；F3 是产品需求而非架构需求。三者不要混为一谈，否则容易在"上消息队列"上过度投入。

### 3.2 水平扩展的三种方案

| 方案 | 机制 | 优点 | 代价 | 适用判据 |
|---|---|---|---|---|
| **S1 粘性路由** | 反代按设备 ID（cookie/路径/`?node=`）粘到固定实例；跨实例信令走"内部转发"HTTP | 改动最小：加一个内部端点 `/internal/relay` + 服务发现；会话仍单实例内存 | 需要一致性哈希 + 实例宕机时会话重连（可接受，客户端本来就会重连）；内部转发增加一跳延迟 | 实例数 ≤ 4、跨实例会话比例低（<10%） |
| **S2 发布订阅路由** | Redis PubSub 频道 `sig:{device_id}`；任何实例都可把消息投递到目标频道，目标实例订阅本机连接的设备 | 无需一致性哈希，实例可任意漂移 | 需要订阅管理（每连接一个订阅代价高 → 改为每实例一个 `sig:*` 通配频道 + 本地过滤，会放大全网流量） | 实例数 4–32、需要滚动发布不停机 |
| **S3 消息总线** | NATS/JetStream 按设备 subject 路由 + 请求-应答 | 有持久化、可回放、天然可观测 | 引入新中间件；运维面扩大 | 需要"离线消息补投"（如 SessionEnd 不丢）或实例 > 32 |

**推荐路径**：先 S1（1 周内可验证形态），把跨实例路径跑通并把指标埋好；只有当跨实例流量占比 > 20% 或需要离线补投时再上 S3。**不建议直接上 S2**——Redis 通配订阅在 10k 设备规模下的放大比（每实例收全量消息）会让带宽成本超过收益。

### 3.3 在线状态：从"进程内表"到"租约"

现状是"连接在 = 在线"，多实例下会出现同一设备在两个实例各有一条连接（重连期间），因此必须引入**租约**语义：

```
presence(device_id PK, node_id, lease_until, conn_count, busy, updated_at)
```

规则（建议写成不变量并加测试）：
1. 注册时 `INSERT … ON CONFLICT(device_id) DO UPDATE SET node_id=excluded.node_id, lease_until=now()+30s, conn_count=conn_count+1`，但若 `lease_until < now()` 则视为抢占（旧实例已死）。
2. 每 10s 续租（`UPDATE … WHERE device_id=? AND node_id=?`），续租失败说明被抢占 → 主动关闭本实例上的旧连接（避免"双活"导致 SDP 双投）。
3. 读取在线状态时以 `lease_until > now()` 为准，**不再依赖** `devices.busy`。
4. 崩溃回收：租约 30s 自动过期，无需清理任务；`/api/v1/devices` 的 `online` 字段语义从"本进程有连接"改为"租约有效"。

这一步是 §2 阶段 B 的**前置条件**，也是水平扩展里唯一必须改语义的地方。风险是"双活窗口"内的消息错投：缓解办法是 `Connect` 时校验目标 `node_id`，不一致则返回 `Error{code:"retry"}` 让主控端重试一次。

### 3.4 心跳与重连风暴

| 参数 | 现状 | 建议 | 理由 |
|---|---|---|---|
| 客户端心跳 | 15s | 15s 不变，但**服务端加 ping/看门狗**：30s 未收到任何帧即断开 | 半开 TCP 现在只能等内核超时，长 NAT 下会残留连接（§3.3 的租约也需要真实断开才能回收） |
| presence 落库 | 5s 批量 | 保留；多实例下改为租约续期（不再写 `last_seen` 列，改为 `presence.updated_at`） | 减少一次热点行写 |
| 重连退避 | 2→60s + ±20% 抖动 | 增加"服务端下发重连建议"（`Error{code:"rate_limited", retry_after_ms}`），客户端遵守 | 发布重启/实例故障时避免同步雪崩 |
| 发布会话排空 | 无 | 停机前广播 `Evict{reason:"server_drain"}`，给客户端 3s 主动重连到新实例 | 优雅停机已实现，但**会话排空**（drain）还没做，滚动发布时会出现"客户端 30s 后才重连" |

重连风暴的定量模型：N 台设备同时重连，每台一次注册 + 一次 DB upsert。以 10k 设备、单实例 400–2000 写/秒能力计算，风暴会在 5–25s 内排队完成；**风险不在完成时间，而在排队期间 SDP 延迟**（所有信令共享 DB 锁）。缓解：注册写库改为"批量 upsert + 去抖 200ms 窗口"（把 10k 次单写变成 50 次批量写）。

### 3.5 成本、风险、验证

| 项 | 内容 |
|---|---|
| 复杂度 | S1：M；租约：M；drain：S；S3：XL |
| 改动面 | `main.rs` 在线表/注册/心跳/停机路径 ~300 行；新增 `presence` 模块；`/api/v1/devices` 语义调整 |
| 新增依赖 | S1：0（axum 内部端点 + 手写一致性哈希）；S3：`async-nats` |
| 风险 | ① 双活窗口消息错投（用 node 校验 + retry 兜底）② 租约时钟漂移（统一用 DB/Redis 时间，不用实例本地时钟）③ 粘性路由与反代配置耦合（Caddy 需 `lb_policy cookie`） |
| 验证 | ① 两实例 + 一台设备，kill 掉其所在实例 → 期望 ≤35s 内在另一实例重新在线且会话可重建；② 100 台设备同时在两个实例注册（模拟双活）→ 期望最终 `conn_count` 归零、`/devices` 只显示一条在线记录；③ 滚动发布：持续 SDP 压测下发布，统计会话中断率 → 通过标准 <1% |

---

## 4. 主题三：TURN/coturn 容量与部署

### 4.1 容量模型（中继带宽是主要成本项）

中继流量 ≈ `并发中继会话数 × 码率 × 2 × (1 + 协议开销)`，其中 ×2 是上下行双向，开销取 8–12%（RTP + TURN channel）。

| 场景 | 单会话码率 | 并发中继会话 | 出口带宽需求 | 月度流量（每天 2h、20 天） |
|---|---|---|---|---|
| 办公/文档 | 2 Mbps | 50 | 200 Mbps | ~3.6 TB |
| 1080p30 编码 | 6 Mbps | 100 | 1.2 Gbps | ~21.6 TB |
| 1440p30 | 12 Mbps | 200 | 4.8 Gbps | ~86 TB |
| 4K/多屏 | 25 Mbps | 50 | 2.5 Gbps | ~45 TB |

中继占比是关键假设：P2P 打洞成功率通常 70–90%，因此"并发中继会话"建议按 `并发总会话 × 25%` 预留，并按 §4.4 的指标持续校准。

### 4.2 coturn 的容量与端口约束

- 单实例 relay 端口的实际瓶颈通常是 **conntrack / 文件描述符 / 端口范围**，而不是 CPU：每个 relay 会话占 2 个端口（`min-port`–`max-port` 默认 49152–65535，约 16k 端口 ≈ 8k 并发 relay）。
- Linux 需要同步调优：`net.netfilter.nf_conntrack_max`（≥ relay 会话 × 4）、`fs.file-max`、`ulimit -n`（coturn 通常要 65535）、`net.core.rmem_max`。
- 单实例 8k 并发 relay 时，出口网卡与中断分布（RSS/RPS）通常先于 CPU 成为瓶颈；建议单机不超过 **4–6 Gbps 中继出口**，超过就水平切分。

### 4.3 部署拓扑演进

| 阶段 | 形态 | server 侧改动 |
|---|---|---|
| T0（现状） | 单 coturn + 单 `--turn-url` | 无 |
| T1 多实例 + 客户端轮转 | `--turn-url` 支持**多次传入**（`Vec<String>`），`Connect` 时随机/轮转下发 | 小：`turn: Arc<(String,String,u64)>` → `Vec`，`turn_credentials()` 返回多条或随机取一条；**注意这是对外行为变化**（客户端当前只处理单条 `Turn` 消息，多条会互相覆盖 → 需要协议支持数组，属双端改动） |
| T2 就近接入 | 按设备 `region`/边缘 IP 下发最近 TURN；或者下发多条让客户端并行探测（ICE server list 原生支持） | 中：需要 region 字段与探测结果的回传（可复用 `DeviceInfo.region`） |
| T3 自建 relay 集群 + 共享凭据 | 所有 coturn 共享同一 `static-auth-secret`，任意实例都能校验 | 小：secret 统一，无状态 |

**关键约束**：T1 看似只是"支持多个 URL"，但 `WsMsg::Turn` 当前是单对象；改成数组需要 `client/src/protocol.rs` 与 `app`/`client` 同步（与第一轮 §5 的协议约束一致）。在不改协议的前提下，只能做**服务端随机取一个**（客户端无感），这已经能实现"多实例分摊"，但不能实现"客户端并行探测"，是性价比最高的一步。

### 4.4 成本、风险、验证

| 项 | 内容 |
|---|---|
| 复杂度 | T1 服务端随机：S；T2/T3：M |
| 新增依赖 | 0 |
| 运行成本 | 中继带宽是**唯一随使用量线性增长的成本**；建议在 `/api/v1/status` 增加 `turn_issued_total`，并从中继侧取字节数做对账 |
| 风险 | ① 误配 `denied-peer-ip` → relay 成为打内网的跳板（第一轮已列，此处补充"必须覆盖 IPv6 与 169.254.0.0/16、100.64.0.0/10"）② 共享 secret 泄露 → 任意人可签发凭据（缓解：secret 轮转 + 凭据 TTL ≤ 600s + coturn 侧 `user-quota`）③ 单 URL 场景下实例故障 = 中继全挂（T1 直接消除） |
| 验证 | ① 用 `turnutils_uclient` 或自建 WebRTC 客户端做 N 并发 relay，记录失败率与建立时延 → 通过标准：8k 并发失败率 < 1%，建连 P95 < 300ms；② 断开一台 coturn，验证 T1 轮转后新会话仍可用；③ 从 relay 侧发起对内网地址的请求，确认被 `denied-peer-ip` 拒绝 |

---

## 5. 主题四：可观测性、容量模型与压测

### 5.1 现状缺口（与第一轮的区别）

第一轮补的是"计数器可见"，本轮要补的是**可聚合、可告警、可回溯**：

| 能力 | 现状 | 缺口 |
|---|---|---|
| 指标 | `/api/v1/status` JSON（拉取式、需鉴权、无历史） | 无 Prometheus 端点、无直方图、无 label 维度 |
| 追踪 | 无 | 无 trace 上下文（信令链路跨 WS/HTTP/媒体，最需要 trace） |
| 日志 | 文本 `tracing` 输出 | 非 JSON、无 request id、无脱敏规范、无采样 |
| 告警 | 无 | 无阈值定义与 runbook |
| 压测 | 无 | 无压测脚本、无基准数据 |

### 5.2 指标清单（建议一次定义到位，避免反复改）

**RED（请求面）**：`http_requests_total{route,method,status}`、`http_request_duration_seconds{route}`（直方图，桶 5ms/25ms/100ms/500ms/2s）。
**USE（资源面）**：`db_pool_in_use`、`db_write_wait_seconds`、`sqlite_wal_bytes`、`process_open_fds`、`process_resident_memory_bytes`。
**WS/信令（业务核心）**：`ws_connections{role}`（gauge）、`ws_accepted_total`、`ws_rejected_total{reason}`、`ws_outbound_dropped_total`、`ws_send_queue_depth`（直方图）、`signal_relay_duration_seconds{kind=sdp|ice}`、`register_total{result}`、`grant_denied_total{event}`。
**TURN**：`turn_credentials_issued_total`、`turn_credential_ttl_seconds`。
**审计**：`audit_write_failures_total`、`audit_throttled_total`、`ai_audit_accepted_total`、`ai_audit_chain_rejects_total{reason}`。
**在线状态**：`presence_flush_duration_seconds`、`presence_pending_rows`、`presence_stale_devices`。

实现代价：`axum-prometheus` + `tracing` layer，约 150 行埋点；**任何新增指标都必须同时给出"告警阈值"**，否则不进代码（防止指标膨胀）。

### 5.3 追踪

- 信令链路天然是"单跳"，trace 的价值集中在三处：① 主控端 `Connect` → 服务端 → 被控端 `Incoming` 的时序（找出"谁慢"）② SDP relay 的服务端处理时长 ③ 反代→服务端→DB 的耗时分解。
- 落地方式：**先做服务端内 span + OTLP 导出**（`tracing-opentelemetry` + `opentelemetry-otlp`），跨度用 `ws.session`（属性 `device_id`、`role`）与 `signal.relay`（属性 `kind`、`peer`）。不要求客户端注入 trace 头（那需要改协议）。
- 采样：100% 采样在 10k 连接下会产生可观的 span 量（每会话每分钟约 4 个 span → 10k 设备 ≈ 40k span/min），建议 `tail sampling` 只保留"错误 + P99 慢请求"，或按设备 ID 哈希 1% 常采样 + 错误全采样。

### 5.4 日志规范

- 输出 JSON（`tracing_subscriber::fmt().json()`），字段固定：`ts, level, target, event, device_id, peer, trace_id, msg`。
- 脱敏白名单：**禁止**打印 `pubkey` 全量（只留前 8 位）、`token`、`sig`、`X-Forwarded-For` 全量（保留 /24 或前 3 段）、`payload`。建议加一个 `redact()` 辅助函数并在 CI 里加 grep 检查（`token=`、`sig=` 出现在日志宏中即失败）。
- 分级：`info` 保留业务事件（register/connect/grant/evict），`debug` 保留信令明细（默认关闭），`warn/error` 保留异常。

### 5.5 容量模型（可计算的推算表）

单连接内存与写入成本可用两类实测替代估算：`process_resident_memory_bytes / ws_connections`（实测比值）与 `presence_flush_duration_seconds`（每批耗时）。下面的表格给出**推算模板**，数字需用 §5.6 的压测填入：

| 规模 | WS 连接 | 心跳写/秒（15s） | 注册写/秒（按 1% 重连率） | 信令消息/秒（每会话 20 条 ICE） | 主要瓶颈预判 |
|---|---|---|---|---|---|
| 1k 设备 | ~1.3k | ~87 | ~0.7 | ~10 | 无（单核余量充足） |
| 10k 设备 | ~13k | ~870 | ~7 | ~100 | DB 写锁 + 单连接内存 |
| 50k 设备 | ~65k | ~4.3k | ~35 | ~500 | 写路径（批量落库已把写放大降到 1/批）、FD、GC 无关（Rust）、单实例 CPU 上限 |

关键换算：**批量落库后，写入次数 = 设备数 / (flush 间隔 × 心跳数)**，10k 设备 5s 批量 → 约 4 次/秒事务，这是第一轮改造带来的数量级差异；50k 设备仍在个位数事务/秒，因此**真正的天花板从"写"转移到"连接内存 + 单实例 CPU + FD"**。

### 5.6 压测方案（4 个场景 + 判定阈值）

| 场景 | 脚本行为 | 观测 | 通过标准 |
|---|---|---|---|
| P1 注册风暴 | 2k 个 WS 同时 `Register`，持续 3 轮 | `register_total`、`db_write_wait_seconds`、P99 注册耗时 | 全部成功；P99 < 2s；无 `outbound_dropped` |
| P2 稳态心跳 | 10k 连接，15s 心跳，跑 30min | RSS 曲线、`presence_flush_duration` | RSS 无单调增长（斜率 ≈ 0）；flush P99 < 200ms |
| P3 信令突发 | 1k 会话同时 `Connect` + 20 条 ICE + SDP | `signal_relay_duration_seconds`、`ws_send_queue_depth` | SDP relay P99 < 50ms；`outbound_dropped` = 0 |
| P4 慢客户端 | 10% 连接不读（模拟卡死），其余正常 | `ws_outbound_dropped`、RSS | 慢连接被丢弃/断开，其余连接 P99 不受影响 |

工具选择：**自写 Rust 压测端**（复用 `tokio-tungstenite`，已在 dev-dependencies）优于 k6/locust——可精确控制帧大小、不读行为与时间线；压测端与被测机分离部署，避免 CPU 争抢。判定数据必须落在 Prometheus 里（而不是看日志），否则无法做趋势对比。

---

## 6. 主题五：鉴权/RBAC/SSO、审计保留与合规

### 6.1 现状与差距

现状：单一 Basic Auth（`--admin-user/--admin-pass`）、`actor` 固定为 `"admin"`、无角色、无会话、无 API Token、设备侧只有 ed25519 签名（`/agent/ssh-keys`）。这与"企业多团队共用一套信令"的目标差距最大，也最容易在采购评审中被卡。

### 6.2 认证演进（三级阶梯）

| 级别 | 能力 | 实现要点 | 复杂度 |
|---|---|---|---|
| A1 本地账号 + 会话 | 多用户、密码 `argon2id`、登录页 + `HttpOnly; SameSite=Strict` Cookie + CSRF token、登出、失败锁定 | 表 `users(id, username, pwd_hash, role, disabled, created_at)`；`sessions(id, user_id, expires_at)`；Basic Auth 保留为"兼容模式"开关 | M |
| A2 API Token | 机器对机器调用（CI/自动化），scope + 过期 + 可轮转 | 表 `api_tokens(id, user_id, name, sha256, scopes, expires_at, last_used_at)`；**只存哈希**；UI 显示一次明文；支持 `Authorization: Bearer`（与 AI 审计端点共用中间件思路） | S |
| A3 OIDC / SSO | 企业 IdP 登录、群组映射角色、MFA 交给 IdP | `openidconnect` crate + PKCE；claim 映射 `groups → role`；保留本地 `break-glass` 管理员账号 | L |

**关键设计约束**：AI 审计端点已经用 Bearer；A1/A2 落地时**不要**把 Basic Auth 中间件推广到新端点，而是引入统一的 `AuthContext`（`user_id/role/scopes/source`），让 Basic/会话/Bearer 三种来源都归一到同一结构——现在正是重构的最佳时机，越晚成本越高。

### 6.3 RBAC 模型（建议最小可用集）

| 角色 | 权限点（示例） | 典型使用者 |
|---|---|---|
| `owner` | 全部 + 用户/令牌/SSO 配置 | 部署所有者 |
| `admin` | 设备/授权/公钥/出包/更新渠道 全部读写 | 运维负责人 |
| `operator` | 设备只读、授权创建/撤销、紧急指令、批量操作 | 一线运维 |
| `helpdesk` | 设备只读、会话历史只读、发起连接（不建授权） | 服务台 |
| `auditor` | 审计/会话历史只读、导出 | 合规 |
| `readonly` | 全部只读 | 观察者 |
| `device`（非人类） | 仅 `/agent/*` 与 `/ws`，凭 ed25519 | 被控端 |

范围（scope）维度：`all` / `group:<id>` / `self`。落地时先做"角色 + 全量范围"，分组范围等 §7.1 的分组模型就绪后再叠加——**避免一次性引入两级授权矩阵导致 UI 与测试爆炸**。

### 6.4 审计保留与合规

| 数据类 | 建议保留 | 存储策略 | 合规映射 |
|---|---|---|---|
| 安全事件（登录、授权变更、紧急指令、令牌操作） | 180–365 天 | PG 分区表 + 月度 `DROP PARTITION`；同时导出 WORM（S3 Object Lock / 磁带） | 等保 2.0 三级"审计记录留存不少于 6 个月"；SOC2 CC7 |
| 运维操作（设备注册、公钥、出包） | 90–180 天 | 同上 | — |
| 调试日志 | 7–30 天 | 日志系统，不落 DB | — |
| AI 审计链（`ai_audit`） | 与业务策略一致（建议 ≥180 天） | 分区 + 链哈希可验证导出 | 可作为"AI 行为可追溯"证据 |

**完整性**：第一轮已做"写入失败可见"，本轮建议补**可验证性**——每小时对 `audit` 生成 `(period, count, chained_hash)` 的锚点记录（内部哈希链即可，成本 S），导出时附带锚点，使"删改单条记录"可被发现。这比引入外部 WORM 更便宜，且与 `ai_audit` 的链思路一致，可复用同一段校验代码。

**隐私**：设备 `ip`、`hostname`、`os` 属个人信息/资产信息；需支持"按设备删除"（GDPR 擦除）与"导出"（数据可携）。当前没有删除路径，建议加 `DELETE /api/v1/devices/{id}`（软删 + 审计），这会牵动外键与历史会话，建议与 §2 的 PG 迁移同批做。

### 6.5 成本、风险、验证

| 项 | 内容 |
|---|---|
| 复杂度 | A1：M；A2：S；A3：L；RBAC：M；审计保留：M；锚点哈希链：S |
| 新增依赖 | `argon2`、`openidconnect`（含 `oauth2`/`reqwest`）、`time`（JWT 视情况） |
| 风险 | ① 三种认证来源并存导致"权限绕过"（必须用统一 `AuthContext` + 默认拒绝）② OIDC 群组名不稳定 → 角色漂移（映射表要可配置并审计变更）③ 保留策略误删证据（`DROP PARTITION` 需先 dry-run 并保留导出校验） |
| 验证 | ① **越权矩阵测试**：7 角色 × 12 端点，期望 84 个断言（403/200），作为 CI 门禁；② 审计完整性：篡改一行后运行校验工具，期望定位到具体时间段；③ SSO：IdP 侧改群组后，下一次登录角色变化且产生审计；④ 会话固定/CSRF：`SameSite=Strict` + 双提交 token 的自动化测试 |

---

## 7. 主题六：管理台与运维功能

### 7.1 设备分组 / 标签 / 地址簿

**数据模型（PG 推荐形态）**：

```
groups(id, name, parent_id, path, created_at)          -- 树，path 便于范围查询
device_groups(device_id, group_id)                     -- 多对多
tags(device_id, key, value)                            -- kv，便于"按 tag 批量操作"
address_book(id, owner_user_id, alias, device_id, note) -- 个人/团队地址簿
```

改动面：新增 4 张表 + 分组 CRUD（~6 个端点）+ 设备列表 filter（`?group=&tag=`）+ 前端 devices.html 增加分组树/筛选与批量选择。**注意**：当前 `/api/v1/devices` 一次返回全部设备（无分页），分组/筛选上线前必须先补分页（`limit/offset` 或游标），否则 10k 设备下管理页会卡死——这是一个隐藏的前置依赖。

### 7.2 批量部署

| 能力 | 现状 | 增量设计 |
|---|---|---|
| 批量邀请 | 一次一个令牌 | `POST /api/v1/enroll-tokens` 支持 `count` + `note` 模板，返回 N 个令牌（一次性展示/导出 CSV）；令牌按"批次"分组便于回收 |
| 静默安装 | `install.ps1` 支持 `-Server`/`-Token` | 增加 `-Tags`/`-Group` 参数，claim 时随设备落库；增加 `-Quiet` 与退出码规范（便于 Intune/GPO 判定成功） |
| 大规模分发 | 手动 `irm \| iex` | 提供 MSI/MSIX 或 `IntuneWin` 打包说明；关键是**不要在脚本里放长期令牌**，改为"一次性令牌 + 首启换长期凭据" |

### 7.3 灰度更新（当前架构的最大产品缺口）

现状：`updater-manifest.json` 是 `packages_dir` 里的**单个静态文件**，全局唯一。灰度需要：

1. **渠道（channel）**：`stable/beta/pinned`，设备记录 `channel` 与 `pinned_version`。
2. **按请求生成 manifest**：`/api/v1/updater/latest.json` 从"读文件"改为"按 `X-Device-Id`/`?channel=` 动态组装"（数据来自 PG 的 `releases` 表：版本、平台、URL、签名、灰度比例）。
3. **灰度决策**：`hash(device_id) % 100 < rollout_percent` 或按分组；**必须可一键回滚**（把 `rollout_percent` 调回 0 只是停止新增，已升级设备需靠"降级包"或版本钉住）。
4. **观测**：更新成功率、升级后 7 日崩溃率（需要客户端上报，属协议增量）。

**协议约束提醒**：设备 ID 传给更新端点需要客户端在请求头带上（`X-Device-Id`），这是**新增字段但向后兼容**（服务端缺省按 stable 处理），应作为双端约定写进 `client/src/protocol.rs` 的文档块，避免成为又一处"只有服务端知道"的隐式契约。

### 7.4 运维台功能清单（按价值/成本排序）

| 功能 | 价值 | 复杂度 | 前置依赖 |
|---|---|---|---|
| 设备列表分页 + 搜索 + 筛选 | 高（当前先崩） | S | 无 |
| 设备详情页（会话历史、最近审计、公钥、SSH 指纹） | 高 | M | 会话历史表 |
| 在线趋势图（24h/7d，来自 presence 采样） | 中 | S | 指标或采样表 |
| 批量操作（批量断开/批量紧急指令/批量授权） | 高 | M | 分组（可选）+ 异步任务与进度查询 |
| 健康页（DB/队列/审计/更新通道状态） | 高 | S | `/metrics` |
| 授权模板（常用窗口一键生成） | 中 | S | 无 |
| 审计检索（按设备/事件/时间/操作员） | 高 | M | PG 分区 + 索引 |
| 个人地址簿 | 中 | S | A1 多用户 |

---

## 8. 路线图（优先级、依赖、里程碑判据）

> 优先级定义：P0 = 阻塞规模化或存在安全/合规硬缺口；P1 = 显著降低运维成本；P2 = 产品体验/差异化。**阶段内可并行，阶段间有依赖。**

### 阶段 0：可度量（先做，因为后续所有决策都依赖它）

| 项 | 优先级 | 依赖 | 里程碑判据 |
|---|---|---|---|
| Prometheus `/metrics` + 直方图（§5.2） | P0 | 无 | 四类指标上线；P1/P2/P3 压测场景能出曲线 |
| JSON 日志 + 脱敏检查（§5.4） | P0 | 无 | CI 中日志脱敏 grep 检查通过；生产日志可被 `jq` 解析 |
| 压测脚本 P1–P4（§5.6） | P0 | 指标 | 形成基线数据表（RSS/连接、写等待、relay P99） |
| 会话排空 drain + 服务端 ping（§3.4） | P1 | 无 | 滚动发布中断率 < 1% |

### 阶段 1：单实例内的规模化（不引入新中间件）

| 项 | 优先级 | 依赖 | 里程碑判据 |
|---|---|---|---|
| 存储抽象 `Store` trait（§2.5 W1） | P0 | 无 | SQLite 实现下 40 个测试全绿；handler 不再直接拿 `Connection` |
| 单写线程 + 只读连接（§2.2 A） | P1 | W1 | 写等待 P99 < 20ms @ 10k 设备 |
| 注册批量 upsert 去抖（§3.4） | P0 | 无 | 2k 注册风暴 P99 < 2s |
| 分页/搜索（§7.1 前置） | P0 | 无 | 10k 设备列表首屏 < 500ms |
| 设备分组/标签（§7.1） | P1 | 分页 | 分组筛选可用，批量操作可按组执行 |
| 审计锚点哈希链（§6.4） | P1 | 无 | 篡改检测工具可定位时间段 |

### 阶段 2：多实例与状态外置

| 项 | 优先级 | 依赖 | 里程碑判据 |
|---|---|---|---|
| presence 租约（§3.3） | P0 | W1 | 双活测试通过；租约过期自动回收 |
| S1 粘性路由 + 内部转发（§3.2） | P0 | 租约 | 两实例下 kill 实例后 ≤35s 恢复；跨实例 SDP 正常 |
| Postgres 实现 + 迁移工具（§2.5 W3/W4） | P1 | W1 | 等价性回归 100%；迁移校验哈希一致 |
| 审计分区与保留（§6.4） | P1 | PG | `DROP PARTITION` dry-run 通过；导出含锚点 |
| TURN 多实例轮转（§4.3 T1） | P1 | 无（服务端随机） | 断开一台 coturn 新会话仍可用 |

### 阶段 3：企业能力

| 项 | 优先级 | 依赖 | 里程碑判据 |
|---|---|---|---|
| 多用户 + 会话 + 统一 `AuthContext`（§6.2 A1） | P0 | 无 | 越权矩阵 84 断言通过 |
| RBAC 角色（§6.3） | P0 | A1 | 同上 + 审计含真实操作员 |
| API Token（A2） | P1 | A1 | 令牌只存哈希；轮转可用 |
| 灰度更新渠道（§7.3） | P1 | 多用户（审计 actor）+ 分页 | 按 10% 灰度可回滚；manifest 动态生成 |
| OIDC/SSO（A3） | P2 | A1 | IdP 群组→角色映射生效并审计 |
| 批量部署物料（§7.2） | P1 | 分组 | MSI/Intune 文档 + 一次性令牌换长期凭据 |

### 阶段 4：多区域 / 总线（按需，不急）

只有当"跨区域延迟"成为业务投诉，或实例数 > 32 时才启动。提前投入的收益极低，且会把 §2/§3 的复杂度乘上网络分区问题。

---

## 9. 成本与风险汇总

| 方向 | 复杂度 | 新增依赖 | 运行成本变化 | 主要风险 | 回滚难度 |
|---|---|---|---|---|---|
| 可观测性（指标/日志/追踪） | S–M | `axum-prometheus`、`opentelemetry*` | CPU +2–5%；存储取决于保留 | 指标基数爆炸（label 用 device_id） | 低（关掉即可） |
| 存储抽象 + PG | L | `sqlx` | 需常驻 PG（内存/备份） | 方言/事务假设/迁移缺口 | 中（需回滚演练） |
| presence 租约 + 多实例 | M | 0（PG 租约）或 `redis` | 少量额外往返（每设备 10s 一次续租） | 双活错投、时钟漂移 | 中（改回进程内表） |
| S1 粘性路由 | M | 0 | 跨实例一跳延迟 | 反代配置耦合、哈希倾斜 | 低 |
| TURN 多实例 | S（随机）/M（数组协议） | 0 | 带宽随用量线性 | 内网横向、secret 泄露 | 低 |
| 多用户/RBAC/SSO | M–L | `argon2`、`openidconnect` | 可忽略 | 权限绕过、群组映射漂移 | 中（权限模型一旦上线难收回） |
| 审计保留/锚点 | S–M | 0 | 存储 +（导出到对象存储） | 误删证据 | 低 |
| 分组/地址簿/批量/灰度 | M | 0 | 可忽略 | 分页缺失导致前端卡死、灰度回滚不彻底 | 低 |

**总原则**：先做"可度量"与"单实例内可解"的部分（阶段 0/1），把外部依赖（PG/Redis/NATS/IdP）推迟到有可观测判据时再引入。本报告的所有"阶段"都设有可验证的进入判据，避免架构升级变成目标本身。

---

## 10. 验证方法总表

| 主题 | 最小可验证实验 | 通过标准 |
|---|---|---|
| PG 迁移 | 200 条请求序列 A/B 对比 + 逐表哈希校验 | 响应与表内容 100% 一致；kill 主库返回 503 不 panic |
| 多实例 | 两实例 + kill 一台 + 100 设备双活注册 | ≤35s 恢复；`/devices` 无重复在线；滚动发布中断率 < 1% |
| 心跳/重连 | 2k 同时注册 ×3 轮 | P99 < 2s；`outbound_dropped` = 0；RSS 无单调增长 |
| TURN | 8k 并发 relay + 断开一台 coturn | 失败率 < 1%；P95 建连 < 300ms；内网地址被拒 |
| 可观测性 | P1–P4 压测 + 曲线核对 | 四类指标齐全；能定位"哪一层慢" |
| 鉴权 | 7 角色 × 12 端点越权矩阵 | 84 断言全通过；审计含真实 actor |
| 审计完整性 | 手工篡改一行后跑校验工具 | 定位到具体时间段；导出含锚点 |
| 管理台 | 10k 设备列表 + 分组筛选 + 批量操作 | 首屏 < 500ms；批量操作有进度与结果 |
| 灰度更新 | 10% 灰度 + 回滚 | 仅目标设备升级；回滚后不再新增；已升级设备可查 |

---

## 11. 决策建议

1. **立刻做**：`/metrics` + JSON 日志 + 压测脚本 + 会话排空（阶段 0）。它们不引入新依赖，却决定了后面每一个决策是否有数据支撑。
2. **接着做**：存储抽象 + 注册批量去抖 + 分页（阶段 1 的 P0）。这三项让"是否需要 PG"变成一个可测量的判断，而不是架构辩论。
3. **然后做**：多用户与 RBAC（阶段 3 的 P0 提前到阶段 2 之前）。原因是它是**唯一"越晚做越贵"**的项——一旦 Basic Auth 的调用风格扩散到更多端点，统一 `AuthContext` 的重构成本会线性上升；而 PG 迁移反而可以等。
4. **可以等**：NATS/消息总线、多区域、OIDC、地址簿、在线趋势图。
5. **不建议做**：把信令层改造成"设备订阅树"或引入完整事件溯源（ES）——当前没有跨设备广播的业务需求，投入产出比最低。
