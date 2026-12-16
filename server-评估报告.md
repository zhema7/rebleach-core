# Rebleach `server/` 性能、稳定性、安全与部署评估报告

- 评估对象：`server/src/main.rs`（2539 行，axum 0.8 信令 + 管理服务）、`server/web/*`（管理页 + 安装脚本）、`client/src/protocol.rs`（协议副本）、`client/src/tls.rs`（TLS 信任根）
- 仓库版本：`0.4.2`，单提交 `3f7bb77`
- 评估方式：静态代码审阅 + 结构与复杂度分析 + 等价的 SQLite/fsync 微基准（本机无 C 工具链，无法执行 `cargo check`，见第 7 节）
- 结论口径：**功能完整度高于工程强度**。协议/授权/安装链路设计是清醒的（grant 校验后才下发 TURN、TOFU、令牌单次消费、路径穿越防护），但"数据面"（SQLite 单连接 + 全局互斥锁）、"身份面"（`/ws` 注册无鉴权）与"可观测/恢复面"（无指标、无优雅停机、无保留策略）是当前三处主要短板。

---

## 1. 关键路径梳理

### 1.1 路由与处理函数总表

| 路径 | 方法 | 处理函数（行号） | 鉴权 | 持久化/状态 | 审计事件 |
|---|---|---|---|---|---|
| `/ws` | GET(Upgrade) | `ws_upgrade`（548）→ `handle_socket`（568） | **无** | 内存 `clients` + `devices` 表 | `register` / `register_conflict` / `connect` / `connect_blocked` / `sdp_blocked` / `session_end` |
| `/health` | GET | `health`（1052） | 无 | — | — |
| `/bootstrap/install.ps1` | GET `?token=` | `bootstrap_install_ps1`（1363） | 安装令牌（可用性检查，不消费） | 读 `enroll_tokens` | — |
| `/bootstrap/claim` | POST | `bootstrap_claim`（1394） | 安装令牌（原子消费） | 写 `enroll_tokens` + `devices` | `enroll_claim` |
| `/bootstrap/agent` | GET `?token=` | `bootstrap_agent`（1447） | 安装令牌（检查） | 读 `packages_dir` | — |
| `/agent/ssh-keys` | GET `?id&ts&sig` | `agent_ssh_keys`（1511） | 设备 ed25519 签名 + ±300s 时窗 | 读 `devices` + `ssh_keys` + `grants` | — |
| `/api/v1/updater/latest.json` | GET | `api_updater_manifest`（1285） | **无** | 读 `packages_dir` | — |
| `/api/v1/updater/download/{name}` | GET | `api_package_download`（1261） | **无** | 读 `packages_dir` | — |
| `/api/v1/devices` | GET | `api_devices`（1057） | Basic Auth | 读 `devices` + `clients`（锁嵌套） | — |
| `/api/v1/devices/{id}/emergency` | POST | `api_devices_emergency`（1108） | Basic Auth | 写 `clients` 通道 | `emergency` |
| `/api/v1/grants` | GET/POST | `api_grants_list`（1161）/ `api_grants_create`（927） | Basic Auth | `grants` | `grant_create` |
| `/api/v1/grants/{id}` | **any()** | `api_grants_revoke`（990） | Basic Auth | `grants` + 双端驱逐 | `grant_revoke` |
| `/api/v1/policy` | GET | `api_policy`（1030） | Basic Auth | 读 `grants` | — |
| `/api/v1/audit` | GET | `api_audit`（1210） | Basic Auth | 读 `audit`（LIMIT ≤1000） | — |
| `/api/v1/packages` `/packages/{name}` | GET | `api_packages_list`（1238）/`api_package_download`（1261） | Basic Auth | 读 `packages_dir` | — |
| `/api/v1/enroll-tokens` `/…/{token}` | GET/POST/DELETE | 1570 / 1604 / 1644 | Basic Auth | `enroll_tokens` | `enroll_token_create` / `_revoke` |
| `/api/v1/ssh-keys` `/…/{id}` | GET/POST/DELETE | 1679 / 1737 / 1777 | Basic Auth | `ssh_keys` | `ssh_key_register` / `_revoke` |
| `/admin/*` | GET | 内嵌 HTML（1803-1807） | Basic Auth | — | — |

共 26 条 route；`--packages-dir` 是运行期必需目录（`main` 启动时 `create_dir_all`，1860）；`--db` 指向 SQLite 单文件。

### 1.2 设备注册与在线状态

1. 客户端 `connect_async_tls_with_config` 建 WS（`client/src/session.rs:865`/`1631`），立即发 `Register{id, role, pubkey, hostname, info}`。
2. 服务端：TOFU **只与"当前在线槽位"比较公钥**（664-680），不一致才拒绝；随后 `INSERT … ON CONFLICT DO UPDATE` 写 `devices`（689-713），把 `pubkey`、`ip`、`region`、硬件信息整体覆盖；再把自己放进 `clients`（715-723）。
3. 在线状态有两份真相：`clients: HashMap`（进程内，掉线即移除）与 `devices.last_seen/busy`（持久化，心跳 15s 刷新，`touch_device` 365）。管理页 `online` 取前者、`busy` 取后者（1079、1087）。
4. 断线清理只在槽位仍归属本连接时移除（624-641），防止重连顶替后误清——这点做对了。但**无服务端心跳/空闲超时**，半开 TCP 连接只能等对端 RST 或内核超时才发现。

### 1.3 grants 授权

- 表 `grants(controller_id, controlled_id, start_at, end_at, revoked)`，索引 `idx_grants_pair(controller_id, controlled_id)`（296-308）。
- 判定：`grant_active`（398）单条 `EXISTS`，**精确匹配、无通配**。
- 生效点：`Connect`（741）、`Sdp`（794-803，按对端角色决定方向）、`Ice`（831-835）、`/api/v1/policy`（1038）、`/agent/ssh-keys` 的 JOIN（1536-1541）。
- 撤销：`UPDATE revoked=1` + 双端 `Evict`（990-1021）；到期：1s 轮询任务把 `end_at <= now` 的 grant 也标 `revoked=1` 并驱逐（1871-1921）。
- 注意：`SessionEnd`（853-859）**不做任何 grant 校验**就转发给任意在线 peer。

### 1.4 审计

- 单函数 `audit()`（389-395）：`INSERT INTO audit(ts,event,actor,peer,detail)`，**返回值被 `let _ =` 丢弃**，无失败计数、无落盘保障、无保留/归档策略。
- `actor` 由调用方自由填写：WS 侧是客户端自报的 `id`（`Register`）或 `"admin"`/`"bootstrap"` 常量；无真实操作员身份（单一 Basic Auth 账号）。
- `client_ip()`（491-499）直接信任 `X-Forwarded-For` 首个值 → 审计里的 IP 可被请求方伪造。

### 1.5 SQLite

- 单连接 `Arc<Mutex<Connection>>`（`parking_lot::Mutex`，235-236），所有 handler 与 WS 任务共用。
- 无任何 `PRAGMA`：默认 `journal_mode=DELETE`、`synchronous=FULL`，无 `busy_timeout`、无 `foreign_keys`、无 `wal`。
- 表：`devices`、`grants`、`audit`、`enroll_tokens`、`ssh_keys`；仅 `idx_grants_pair`、`idx_audit_ts`、`idx_ssh_keys_ctrl`。
- 无清理任务：`audit`、`enroll_tokens`、`grants`、`ssh_keys` 单调增长。

### 1.6 TURN 临时凭据

- `turn_credentials()`（248-261）按 TURN REST 规范：`username = now + ttl`（纯过期时间戳），`credential = base64(HMAC-SHA1(secret, username))`。
- 触发点只有一处：`Connect` 校验 grant 通过后，双端各发一份（779-783）。设计正确——注册阶段不发，避免绕过授权窗白嫖中继带宽（注释 725-726 明确写了这条）。
- 缺失：username 不含设备/会话标识；无签发速率限制；无 coturn 侧配额/网段限制配置样例。

### 1.7 `/bootstrap/*` 与 `/admin`

- 安装令牌 32 字节随机 hex（`random_hex(32)`），默认 TTL 900s、`max_uses=1`，明文入库（注释自认的取舍，318-319）。
- `claim` 用条件 UPDATE 原子消费（1405-1411），但**消费与设备插入不在同一事务**（1418-1428）：ID 分配失败或 INSERT 失败时令牌已烧掉、设备未创建。
- 安装脚本 `web/install.ps1` 由 `include_str!` 内嵌，运行时替换 `__BASE__`/`__TOKEN__`；基址来自 `--public-url` 或 `Host`/`X-Forwarded-Proto`（466-488）。
- `/admin/*` 与 `/api/v1/*` 共用一个 Basic Auth 中间件（1814-1842），比较为普通 `==`（非恒定时间），无失败计数/锁定/限速；`--admin-user/--admin-pass` 默认 `admin/admin`。

---

## 2. 性能与稳定性

### 2.1 并发模型

- 每连接一个 tokio task，`select!` 同时收 `socket.recv()` 与业务通道 `rx_back.recv()`（580-622）。**收发在同一 task 内串行**：`socket.send().await` 一旦因对端滑动窗口满而阻塞，该连接的收方向也被阻塞（连接内 HOL）。正常场景影响小（SDP/ICE 报文都很小），但慢客户端会占住一个 task。
- 反向通道 `mpsc::unbounded_channel`（575）：发送端永不阻塞 → 慢消费者会导致**无界内存增长**。多主控端并发接入同一被控端（`client/src/session.rs` 明确支持多路）时，峰值放大。
- 无连接数上限、无每 IP 速率限制、未设置 `WebSocketUpgrade` 的 `max_message_size/max_frame_size`（axum 默认 64 MiB/16 MiB）。`Binary` 帧先 `to_vec()` 再 JSON 解析（588-593）：单连接可稳定占用数十 MB 峰值内存，且解析成本计在 async worker 上。
- `clients` 用 `parking_lot::RwLock<HashMap>`：读多写少合适；但 `parking_lot` 不做公平调度，注册/掉线风暴下写者可能被持续读饿死（实际风险低）。

### 2.2 数据面：单连接 + 全局互斥锁是结构瓶颈

三个可直接量化的点（实测见 7.2）：

1. **每次心跳 = 一次 fsync 提交**。15s/设备（`client/src/session.rs:910`/`1668`）→ `touch_device` 单行 UPDATE。默认 `journal_mode=DELETE` + `synchronous=FULL` 下实测 **408 次提交/秒**（2.45 ms/次）。因为锁是全局单连接，**吞吐与核数无关**：约 400 写/秒封顶 ⇒ 仅心跳即可支撑约 6,000 台设备；再加上注册、`Connect`、`SessionEnd`、`grant_expire`、审计写入，实际上限更低。
2. **每写阻塞一个 async worker 2.45 ms**。`parking_lot::Mutex::lock()` 在 async 上下文里同步阻塞，没有 `spawn_blocking`。若 1,000 个写请求排队，队尾延迟 ≈ 2.4 s——这正是"信令延迟抖动"的典型来源；极端情况下所有 worker 都卡在 DB 锁上，连 `/health` 都会超时（误判宕机）。
3. **热路径上的 DB 查询**。每条 `Sdp`/`Ice` 都做 `grant_active`（`Sdp` 1 次、`Ice` 2 次或运算）。查询本身便宜（实测 2.5 µs，2 万条 grant），但要走同一把锁；ICE trickle 一次会话几十条消息，多会话并发时排队成本远超查询成本。

另外，到期扫描每 1 s 做一次 `WHERE revoked=0 AND end_at <= ?`（1880-1881），**无 `end_at` 索引 → 全表扫描**（实测 2 万条 grant 1.06 ms/次），且全程持有同一把全局锁；grant 表增长到 20 万条时，每秒会引入约 10 ms 的全局停顿。

### 2.3 内存占用

- 常驻：`clients` 每设备一个 `Arc<ClientSlot>`（tx + pubkey + role），量级 ~百字节，可忽略。
- 风险点集中在三处：无界反向通道、无 WS 帧上限、无审计/令牌清理。`Register` 的 `id`/`pubkey` 在 WS 侧**没有长度校验**（HTTP 侧有 `validate_device_id`），可被用来往 `HashMap` 与 `devices`/`audit` 表灌入超长字符串。

### 2.4 故障恢复

- 无优雅停机：`axum::serve(listener, app).await?`（1931），SIGTERM 直接终止，所有 WS 立刻 RST。客户端有指数退避重连（`app/src-tauri/src/agent.rs:502-527`，2→60s + ±20% 抖动），可自愈，但服务端重启期间全量设备会在同一窗口重连，形成**注册风暴**，恰好打在 2.2 的瓶颈上。
- **启动不重置 `busy`**：`devices.busy` 是持久化列，崩溃/重启后残留 `busy=1`，管理页会长期显示"连接中"（只有下一次断线清理或心跳才纠正）。
- 单文件 SQLite 无 WAL、无备份/迁移脚本、无 `busy_timeout`；放 NFS/SMB 上是明确的损坏风险链。
- 进程内 `Mutex` 用 `parking_lot`，不会中毒（panic 后锁可继续用），这点对可用性有利；但 `grant_active`/`current_peers`/`api_devices` 里多处 `.unwrap()`（404-405、419、1068、1090），DB 一旦报错（IO 错误、schema 损坏）就是 handler panic 而非 500。

### 2.5 可观测性

- 仅 `tracing_subscriber::fmt` 文本日志（1849-1853），默认 `info`；无结构化字段、无请求 ID、无延迟记录。
- 无指标端点（无 `/metrics`、无连接数/消息计数/DB 锁等待暴露），无 `/health` 深度检查（只返回字符串 `"ok"`，1052）。
- 排障依赖日志字符串匹配；审计表是唯一可查的事件流，但它本身不可靠（2.4/3.4）。

---

## 3. 安全

### 3.1 设备身份：`/ws` 注册无鉴权（最严重）

`Register` 只做"同 ID 在线且公钥不同则拒绝"（664-680）。这意味着：

- **离线设备的 ID 可被任意冒用**。任何人连上 `/ws`，用受害者 ID + 自己的公钥注册即可占用槽位，并**把 `devices.pubkey` 覆写掉**（694-697 的 upsert 含 `pubkey=excluded.pubkey`）。攻击链：知道 9 位数字设备 ID（安装脚本、SSH 别名 `rbl-<id>`、管理页都会出现）→ 冒名注册 → 有有效 grant 的主控端发起 `Connect` → `Incoming` 与 SDP 全部路由到攻击者 → 主控端 TOFU **首次固定**的正是攻击者公钥，随后看到的是攻击者的"被控端"。同时真实设备的 `/agent/ssh-keys` 签名校验会因库中公钥被改而失败（可用性破坏）。
- **`SessionEnd` 无授权校验**（853-859）：任意已注册（实际是任意能连上的）客户端可向任意在线 ID 反复发送 `SessionEnd`，客户端收到即 `teardown()`（`client/src/session.rs:1073-1079`、`1788-1793`），构成定向会话打断。
- HTTP 侧有设备签名（`/agent/ssh-keys`），但信令侧完全没有——身份信任等级不一致。

### 3.2 管理端

- `grants` 撤销注册为 `any()`（1941），**GET 也会执行撤销**，测试甚至固化了这一行为（`grants_revoke_then_status_revoked` 注释"revoke 路由是 any()，GET 也会触发撤销"）。配合浏览器自动回发 Basic Auth 凭据，构成**CSRF**：一个 `<img src="https://signal/api/v1/grants/1">` 即可撤销授权。
- 无失败限速/锁定，无多账号、无操作员身份；默认 `admin/admin` 且文档只写"务必修改"。
- 直连（不经 TLS）时 Basic Auth 为明文；`--addr` 默认 `0.0.0.0:8088`。
- 管理页内联 HTML 的 XSS 防护到位（统一 `esc()`，`server/web/devices.html:54` 等），这块没问题。

### 3.3 公开面与限流

公开（无鉴权）端点：`/ws`、`/health`、`/bootstrap/*`、`/agent/ssh-keys`、`/api/v1/updater/*`。全站**无速率限制、无连接数上限、无请求体/帧上限设置**，可被用来：注册/心跳风暴打满 DB 写锁、`/agent/ssh-keys` 的 ed25519 验签做 CPU 消耗、`/api/v1/updater/download/*` 白嫖安装包带宽并做版本侦察（安装包对公网可下载，`packages` 列表却要鉴权，语义不一致）。

令牌在 URL 查询串里（`/bootstrap/install.ps1?token=`、`/agent/ssh-keys?sig=`），必然出现在 Caddy access log、代理与终端历史里；单次消费 + 15 min TTL 缓解了影响面，但日志留存即长期风险。

### 3.4 审计完整性

- 写入失败被静默丢弃（`let _ =`，391-394）→ 磁盘满/DB 忙时审计可静默缺失，且无人知道。
- 无防篡改（无哈希链、无外部 sink）、无保留策略、无归档；`limit` 上限 1000 且无翻页（1211）。
- `actor` 不是可信身份：WS 侧即客户端自报 ID；管理侧统一 `"admin"`。
- IP 取自可伪造的 `X-Forwarded-For`（491-499），未校验来源是否为已知反向代理。
- 放大面：`Sdp` 被拦时每条消息写一行 audit（804-806）→ 攻击者可用无效 `Sdp` 制造无界审计写入（既是 DoS 也是"淹没证据"）。

### 3.5 TURN / coturn

- 凭据签发时机正确（grant 通过后），TTL 默认 600s，仅覆盖单次建连。
- `username` 只有过期时间戳，**同一秒签发的所有客户端 username 相同**，无法在 coturn 日志里区分设备/会话，无法做按用户配额与滥用追责。
- 仓库没有 coturn 配置样例。生产必须自带：`use-auth-secret` + 同一 `static-auth-secret`、`no-loopback-peers`、`no-multicast-peers`、`denied-peer-ip` 覆盖内网段（否则中继可成为打内网的跳板）、`user-quota`/`total-quota`、`fingerprint`、以及 3478/5349 与 relay 端口的防火墙范围。这些缺项属于部署风险而非代码缺陷，但对"自托管"产品是硬需求。
- `--turn-secret` 走命令行参数，会出现在 `ps`、systemd unit、shell history 中；建议改为环境变量/文件。

### 3.6 一键安装与自动更新

- 安装链路：令牌单次 + 15 min + 管理员签发，`claim` 原子消费，目录穿越已拦（1263），脚本模板替换无注入点（只替换 `__BASE__`/`__TOKEN__`，且 token 来自 DB 校验过的值）。**但**：`claim` 无事务（3.1 节 1.7）、`id` 分配失败即烧令牌；脚本以管理员权限 `irm | iex` 执行远程内容，脚本本身无签名校验（信任完全建立在 TLS + 服务端完整性上）。
- 更新链路：Tauri updater + minisign，公钥硬编码在 `tauri.conf.json`（两个 conf 用同一把 key）；私钥由 `TAURI_SIGNING_PRIVATE_KEY` 构建注入、不入库——这点是对的。
- 风险：`updater-manifest.json` 从 `packages_dir` 明文读取并公开分发（1285-1295），无独立签名、无防降级（依赖客户端版本比较）、无审计；任何能写 `packages_dir` 的主体可造成全量客户端更新失败或错误分发；`packages_dir` 同时是"下载目录"，权限边界要单独收紧。
- 供应链一致性：minisign 只保护"包→客户端"这一段，`server` 二进制自身、`install.ps1`、`updater-manifest.json` 均无签名链。

### 3.7 TLS / 反向代理（部署侧最大陷阱）

- 服务端自身**不做 TLS**，wss/https 完全由前置代理提供；代码不区分可信代理，`public_bases()`（466-488）无条件采信 `Host` 与 `X-Forwarded-Proto`。若 8088 直接暴露公网，任何人都能构造 `Host: evil.example` 让安装脚本/接口回包里的地址变成攻击者域名（管理端自己访问时受影响面小，但对"复制粘贴给别人执行"的场景是真实风险）。
- 客户端 TLS 信任根是**硬编码的单一自签 CA**：`client/src/tls.rs:9` `include_bytes!("../certs/rebleach-root.crt")`，`RootCertStore` 只装这一张，**不加载系统根**。实测证书：`CN=Caddy Local Authority - 2026 ECC Root`，`notBefore=2026-10-27`，`notAfter=2036-09-04`。推论：
  - 用 Let's Encrypt / 公网证书部署 → 客户端全部握手失败（必须重新签发并打包）。
  - 用 Caddy `tls internal` 重新部署 → CA 名称相同但**私钥/公钥不同**，同样失败；换部署就必须重新构建客户端。
  - CA 私钥在服务器上（Caddy 数据目录），泄露即可对全量客户端做中间人；无 CT、无吊销、无 SPKI pin、无告警。
  - 有效期/轮换无监控；根证书到期或客户端时钟偏差过大 → 全量掉线，且"连不上就没法自动更新"形成闭环死锁。
  - 客户端允许 `ws://`（`Connector::Rustls` + 明文 URL），LAN 直连/调试路径无加密，误配置即明文信令。

### 3.8 其他一致性瑕疵

- `/api/v1/policy` 无任何调用方（`client/` 只用 devices/grants/ssh-keys/enroll-tokens）；`poll_seconds: 1` 暗示曾设计 1s 轮询，属遗留接口。
- `devices.html` 里遗留 `allow()`（`controller_id:'*'` 一键开放），而 `validate_device_id` 会拒绝 `*`（898-904），`grant_active` 也不支持通配 → 通配授权是"半拆除"特性；`current_peers` 注释仍写着"通配授权以 '*' 出现在结果里"（415）。
- `compute_duration_secs`（907-925）对 `duration_value` 无上界：`v as i64 * 2592000` 在极大输入下溢出（debug 构建 panic，release 回绕），最终被 `CHECK(start_at < end_at)` 拦成 400，但属未校验输入。
- 服务端 `Cargo.toml` 的 `tokio-tungstenite`、`thiserror` 在 `main.rs` 中零引用（死依赖；`tokio-tungstenite` 其实正是补 WS 集成测试该用的东西）。

---

## 4. 优化建议清单（按 收益/成本/风险 排序）

> 排序原则：先做"低成本、高收益、低风险"的确定性改进，把结构性改动（身份、数据面）排在第二阶段，最后才是架构演进。表中"成本"指改动量级与回归面，"风险"指引入新故障/兼容性风险。

### P0 —— 低风险、立即收益（建议同一批次）

| # | 建议 | 收益 | 成本 | 风险 |
|---|---|---|---|---|
| 1 | `db_init` 后设置 `PRAGMA journal_mode=WAL; synchronous=NORMAL; busy_timeout=5000; foreign_keys=ON;` | 写吞吐实测 **408 → 11,928 次/秒（≈29×）**；降低锁持有时间带来的尾延迟 | 1 处、约 5 行 | 低。需同步更新备份/运维说明（WAL 需 `-wal/-shm`，备份改用 `sqlite3 .backup`）；网络盘不适用 |
| 2 | 心跳/`last_seen` 内存化 + 后台每 5–10s 批量提交 | 把"每设备每 15s 一次 fsync"变成"每批一次事务"，写入量可降 2–3 个数量级 | 中：dirty set + 定时 flush 任务 | 低。崩溃最多丢 N 秒 `last_seen`；`busy` 语义保持不变 |
| 3 | 所有 DB 调用移出 async worker（`spawn_blocking` 或独立 DB 线程 + 有界队列） | 消除"一次写阻塞 worker 2.45 ms"；`/health` 与信令不再相互拖死 | 中：改动面涉及全部 handler | 中。需定义队列满语义（建议 503 + 审计） |
| 4 | 出站通道改有界（如 1024），满则断开慢客户端；`WebSocketUpgrade` 设 `max_message_size(256 KiB)`；全局连接数上限与每 IP 注册速率限制 | 消除无界内存增长与单连接 64 MiB 峰值；挡掉注册/审计灌库攻击 | 低 | 低。需确认 SDP 上限（典型 < 16 KiB），阈值给足余量 |
| 5 | `/api/v1/grants/{id}` 只允许 `DELETE`（去掉 `any()`）；Basic Auth 加失败计数/限速；`admin_pass` 为默认值时拒绝启动（或强制告警） | 修 CSRF；挡住暴力破解；消除默认口令上线 | 低 | 低（`any()`→`DELETE` 属对外行为收紧：`server/web/grants.html:153` 已用 DELETE，`client/src/cli.rs` 未调用撤销接口，现状无破坏） |
| 6 | 启动时 `UPDATE devices SET busy=0`；`/health` 增加 DB `SELECT 1` 与活跃连接数；加 `with_graceful_shutdown`（SIGTERM） | 修"重启后长期显示连接中"；健康检查可信；停机不打断会话 | 低 | 低 |
| 7 | **`Register` 强身份校验**：签名覆盖 `id + role + pubkey + ts`，服务端与 `devices.pubkey` 比对（首次由安装令牌绑定），不一致即拒绝 + 审计；`SessionEnd` 增加 grant 或"对方确为本会话对端"校验 | 关闭"离线设备 ID 冒用 / 会话打断"两条攻击链 | 中高：**协议两端同步改动**（见第 5 节） | 中。旧客户端需兼容期：可先"只告警不拒绝"，一个版本后再强制 |
| 8 | 审计写入失败必须记录（tracing + 计数），`Sdp` 拦截类事件改为采样或合并计数 | 审计不再静默丢失；消除审计放大攻击 | 低 | 低 |

### P1 —— 结构性改进（下一阶段）

| # | 建议 | 收益 | 成本 | 风险 |
|---|---|---|---|---|
| 9 | grants 内存缓存（TTL + 创建/撤销/到期时失效），把 `grant_active` 从 `Sdp`/`Ice` 热路径移出 | 去掉每消息一次 DB 查询与全局锁；信令尾延迟显著下降 | 中 | 中。缓存与到期扫描需一致；多副本部署时需外置（Redis/PG），当前单进程语义简单 |
| 10 | 到期扫描加 `grants(end_at)` 或 `(revoked, end_at)` 索引，或改为"最近到期时间堆" | 2 万条 grant 下每秒省掉 1.06 ms 全局锁占用（20 万条约 10 ms） | 低 | 低 |
| 11 | 审计体系化：真实操作员身份（多账号/Token）、保留策略（按日归档/删除）、外部 sink（syslog/对象存储）、必要时哈希链 | 审计才具备"事后可追责"价值 | 中 | 低。需定数据保留合规口径 |
| 12 | `X-Forwarded-*` 只在来源 IP 属于配置的可信代理网段时采信；`--public-url` 改成强烈推荐/生产必填 | 消除审计 IP 伪造与 Host 头注入 | 低 | 低（需新增 `--trusted-proxies` 参数） |
| 13 | 可观测性：结构化日志 + 每类 WS 消息计数/延迟直方图 + `/metrics`；对 SDP relay 做采样轨迹日志 | 把"信令延迟瓶颈"从传闻变成可测指标 | 中 | 低 |
| 14 | `bootstrap_claim` 用 `BEGIN IMMEDIATE` 包住"消费令牌 + 分配 ID + 插入设备" | 不再出现"令牌烧掉但设备没建" | 低 | 低 |
| 15 | 参数上界：`duration_value` 上限（如 365d）、WS 侧 `id`/`pubkey`/`hostname` 长度与字符集校验（与 HTTP 侧 `validate_device_id` 对齐） | 消除溢出与灌库 | 低 | 低。注意与旧客户端兼容（拒绝非法输入不影响合法客户端） |
| 16 | 清理死代码/死接口：`/api/v1/policy`、`devices.html` 的 `allow()` 通配、`tokio-tungstenite`/`thiserror` 死依赖 | 减少误用与误读 | 低 | 低（`/api/v1/policy` 若对外承诺过需先确认） |
| 17 | 补测试：WS 状态机（注册/冲突/Connect/Sdp/Ice/SessionEnd/驱逐/断线清理）、TURN 签发时机、重启恢复；用 `tokio-tungstenite`（已在依赖里）搭真实 listener | 当前 22 个测试全是 HTTP oneshot，WS 与并发路径 0 覆盖 | 中 | 低 |
| 18 | 慢客户端治理：发送侧独立 task + 有界队列 + 丢弃策略（而不是和收方向抢同一 task） | 消除连接内 HOL；突发下更稳 | 中 | 中。需保证 SDP/ICE 不丢（只对可丢消息生效） |

### P2 —— 部署与供应链（与代码并行推进）

| # | 建议 | 收益 | 成本 | 风险 |
|---|---|---|---|---|
| 19 | 提供 coturn 配置样例（`use-auth-secret`、`denied-peer-ip` 内网段、quota、TLS 5349）；`--turn-secret` 改环境变量/文件 | 消除中继被当内网跳板与被白嫖 | 低 | 低 |
| 20 | TURN `username` 编码设备标识（如 `<device_id>:<expiry>`，coturn 只校验 HMAC 值，前缀可用于审计/配额） | 中继流量可归因、可配额 | 低 | 中。需与 coturn 的 username 校验规则核对；属对外协议字段语义变化 |
| 21 | 安装包下载加短期签名 URL 或按 IP 限速；`packages_dir` 只读挂载、独立于数据目录 | 减少供应链侦察与带宽滥用 | 中 | 低 |
| 22 | Caddyfile / systemd unit / 备份恢复 / CA 轮换 runbook 入仓；根证书到期与 CA 私钥托管纳入运维 | 直接消除 3.7 的整套部署陷阱 | 中 | 低 |
| 23 | 中期：SQLite → PostgreSQL（`Cargo.toml` 注释已提），或至少"只读连接池 + 单写线程"；在线状态外置以支持多副本 | 突破单进程单连接硬边界 | 高 | 高。属架构演进，需与产品阶段匹配 |

**不建议现在做的**：把信令层换成 gRPC/消息队列、给 `/ws` 引入完整 OAuth、多租户隔离。这些在"单部署、自托管、数千设备"的当前阶段收益远低于 P0/P1。

---

## 5. 与 `client/src/protocol.rs` 双副本一致性的约束

### 5.1 当前状态：已经存在漂移

| 项 | `client/src/protocol.rs` | `server/src/main.rs` | 影响 |
|---|---|---|---|
| `Connect` 字段 | `{ target, auth: Option<String> }`（21-26，LAN 直连验证码） | `{ target }`（80-82） | 当前**无害**：serde 默认忽略未知字段，server 能解析 client 的消息；但 server 无法中继/回显该字段，任何"经服务器转发 LAN 认证"的演进都会静默丢字段 |
| `Role` 解析 | `role_from_str`：未知值 → `Controlled`（146-151） | `Role::from_str_lossy`：未知值 → `None`（174-179） | 同一输入两端语义相反，易在联调时误判 |
| `DeviceInfo` derive | 含 `PartialEq`（91） | 无 `PartialEq`（146） | 仅影响测试/比较能力，不影响线格式 |

其余变体、变体名、字段名、`rename_all`（`snake_case`/`lowercase`）、`serde_sdp` 的 base64 编码方式两侧一致。

### 5.2 变更时必须遵守的硬约束

1. **两份副本必须同 PR 双改**，且以"线上 JSON 形状"为唯一契约（不是以 Rust 类型为准）。
2. **新增字段一律 `#[serde(default)]` + `Option`/有默认值**：旧端解析必须成功。已有先例（`Register.info`、`Heartbeat.busy`、`Emergency.delay_secs`）。
3. **不得重命名或删除已发布变体/字段**；枚举变体名即线上 `"type"` 值。废弃只能"保留解析 + 停止发送"。
4. **不得给结构体加 `deny_unknown_fields`**：会立刻打断所有旧/新组合的兼容性。
5. **字节字段（SDP）只能沿用 `serde_sdp` 的 base64 字符串**；改编码即破坏兼容。
6. **方向性字段（`to`/`from`/`peer`）语义不可调整**：server 在转发 `Sdp` 时把 `to` 改写为发送方（820-825），客户端依赖该改写做验签绑定（`client/src/session.rs` TOFU 流程）。
7. **任何影响授权判定的字段（如 `Register` 增加签名/`proto` 版本）属于协议级变更**：必须给一个"兼容期"，服务端先接受"无签名字段"的旧注册（只告警 + 审计），下一个版本再强制。

### 5.3 建议的一致性保障机制（低成本、高价值）

- 抽 `rebleach-protocol` 共享 crate（workspace 已在同一 `Cargo.toml`，`client`/`server` 直接依赖即可），把两份副本收敛成一份。这是根治方案；若暂不做，则至少：
- 加**黄金样本测试**：把每个变体的代表性 JSON 放进 `tests/fixtures/`，两个 crate 各自解析并比对 `Debug` 输出；任何单侧改动都会在 CI 报错。
- 在 CI 增加"两份 `enum WsMsg` 变体名/字段名集合相等"的检查脚本（可用 `cargo expand` 或简单的文本比对），防止只改一侧。
- `Role` 解析统一为一份实现（放在 protocol 副本里），server 直接复用。

---

## 6. 部署现状小结（风险清单）

| 部署项 | 现状 | 风险等级 | 关键缺口 |
|---|---|---|---|
| 进程托管 | 裸 `cargo run` / 手写 unit（仓库无样例） | 中 | 无 systemd unit、无优雅停机、无自动重启策略样例 |
| 端口暴露 | `--addr 0.0.0.0:8088` 默认；服务端无 TLS | 高 | 依赖人工保证"只让 Caddy 访问"；无绑定 127.0.0.1 的建议 |
| 反向代理/TLS | 由 Caddy 终止；`public_bases` 无条件采信 `Host`/`X-Forwarded-*` | 高 | 无 Caddyfile 样例、无可信代理解析、无 `--public-url` 强校验 |
| 客户端信任根 | 硬编码单一 Caddy 内部 CA（`client/src/tls.rs:9`） | 高 | 换部署/换 CA 必须重新发客户端；无轮换、无到期监控、无吊销 |
| coturn | 仅 `--turn-url/--turn-secret`，无配置样例 | 中高 | 缺 `denied-peer-ip`/quota/指纹/TLS 配置；凭据不含设备标识 |
| minisign 更新 | 公钥内置、私钥构建注入、manifest 明文公开 | 中 | manifest 无签名/无防降级/无审计；`packages_dir` 同时是信任边界与下载目录 |
| 数据持久化 | 单文件 SQLite，默认 journal，无备份脚本 | 中高 | 无 WAL、无备份/恢复、无 schema 迁移、无清理策略 |
| 密钥/口令 | `--admin-pass`、`--turn-secret` 走命令行；默认 `admin/admin` | 高 | 进程列表/unit 文件泄露；默认口令无强制拦截 |

---

## 7. 验证证据与限制

### 7.1 环境限制（必须说明）

- 本评估环境**没有 C 工具链**（无 `gcc`/`cc`/`clang`，非 root，无法安装），因此 `rusqlite` 的 `bundled`（需要编译 `sqlite3.c`）与任何 Rust 链接都无法完成 → **未能执行 `cargo check -p rebleach-server` 与 `cargo test -p rebleach-server`**。已按预期流程安装 rustup（`cargo 1.96.0`）后确认卡在链接器缺失。所有性能结论均来自静态分析 + 等价 SQLite 微基准，不是本仓库二进制的实测。
- 建议在具备 `build-essential` 的 Linux 上补一次 `cargo check -p rebleach-server` + `cargo test -p rebleach-server`，作为本次评估的收尾证据。

### 7.2 SQLite 微基准（等价参数，Python `sqlite3`，同一文件系统）

| 场景 | 配置 | 实测 |
|---|---|---|
| 单行 UPDATE 提交吞吐 | `journal_mode=DELETE`、`synchronous=FULL`（= 本服务端当前默认） | **408 次/秒**（2.45 ms/次） |
| 同上 | `journal_mode=WAL`、`synchronous=NORMAL` | **11,928 次/秒**（≈29×） |
| `grant_active` 精确查询 | 2 万条 grant，`idx_grants_pair` 可用 | **2.5 µs/次** |
| 到期扫描（1880 行 SQL） | 2 万条 grant，无 `end_at` 索引 → 全表扫 | **1.06 ms/次**（每秒执行一次，持全局锁） |

推论（用于 2.2 节的估算，量级而非精确值）：默认配置下写路径受单连接 + 全局互斥锁串行化，聚合写上限 ≈ 400/s，与 CPU 核数无关；15s 心跳下约 6,000 台设备即打满；排队 1,000 个写请求 → 队尾延迟约 2.4 s。

### 7.3 代码级证据索引

- 全局 DB 锁：`server/src/main.rs:235-236`、`368`、`689`、`742`、`795`、`1880`
- 无界反向通道 / 无帧上限：`server/src/main.rs:575`、`548-566`
- 注册无鉴权 + pubkey 覆写：`server/src/main.rs:664-680`、`689-713`
- `SessionEnd` 无校验：`server/src/main.rs:853-859`；客户端 teardown：`client/src/session.rs:1073-1079`、`1788-1793`
- TURN 签发时机：`server/src/main.rs:248-261`、`779-783`
- 审计静默失败：`server/src/main.rs:389-395`
- CSRF（`any()` 撤销）：`server/src/main.rs:1941`；测试固化：`server/src/main.rs:2174-2176`
- 无优雅停机：`server/src/main.rs:1931`
- 无 PRAGMA / 无清理：`server/src/main.rs:278-362`、`1858`
- TLS 单信任根：`client/src/tls.rs:9-24`；证书有效期 `notAfter=2036-09-04`
- 协议漂移：`client/src/protocol.rs:21-26` vs `server/src/main.rs:80-82`；`client/src/protocol.rs:146-151` vs `server/src/main.rs:174-179`
- 测试覆盖：`server/src/main.rs:1995-2539`，共 **22 个 `#[tokio::test]`，全部为 HTTP oneshot**，`/ws` 与并发路径 0 覆盖

### 7.4 未验证项

- 未做真实压测（并发 WS 连接数、信令 P99、长稳内存曲线）——需要可编译环境与压测客户端（`tokio-tungstenite` 已在依赖里，可直接复用）。
- 未验证 Caddy 实际配置与 CA 轮换流程（仓库未含配置）。
- 未验证 coturn 互通（无实例）。

---

## 8. 建议的落地顺序

1. **一批次（P0 #1–#6、#8）**：PRAGMA、心跳批量化、DB 移出 async、通道/帧上限、CSRF 与默认口令、`/health` + 优雅停机 + `busy` 重置、审计失败可见。全部是服务端内部改动，**不触碰协议**，可独立发布。
2. **二批次（P0 #7）**：`Register` 签名 + pubkey pin + `SessionEnd` 校验。**必须与核心工程师同步 `client/src/protocol.rs`/`app` 侧**，并预留一个"只告警"的兼容版本。
3. **三批次（P1 #9–#18）**：grant 缓存、索引、可观测性、WS 测试补齐。
4. **并行（P2 #19–#22）**：coturn/Caddy/systemd/备份的部署物料与 runbook —— 这部分对"自托管产品的实际可交付性"影响最大，且与代码改动解耦。
