# Topic 09 · 服务装配、依赖注入与资源生命周期

**状态**　在工作分支实现，待评审。[应用装配](../../yam_server/src/lib.rs) 在任务接管监听器后发布就绪信息，退出时撤回。应用可注入 TCP 监听器，WebRTC 按地址族记录实际可用的 ICE TCP 端口，MoQ 管理证书轮换。客户端复用 [TCP 和 TLS 拨号](../../transport/net/src/dial.rs)。

第 1 节保留重构前基线 `f6c3332` 的问题与复现条件。后文的接口草图和验收计划用于对照实现。

**决策**　每个应用入口集中组装依赖（Composition Root），各协议拥有自己的资源准备和会话工厂。使用 Rust 构造函数显式注入必需能力，使用消耗式接口移交资源。监督者在全体必需服务就绪后统一开放入口，并对启动失败、运行故障和正常停服负责。

| 评审重点 | 建议选择 | 直接影响 |
| --- | --- | --- |
| 哪一层决定启用什么 | `yam_server` 决定应用组合，独立 STUN、TURN 和嵌入方各自装配。协议只接收所需能力 | 新增协议只增加自己的构造、准备和装配分支，不引入全局 DI 容器 |
| 什么叫已就绪 | 已取得资源、所有必需任务已接管、依赖可用，最后一次性开放对外服务 | 绑定成功和提交任务都不能单独触发 Ready。启动途中失败不公布部分服务 |
| 对外地址以什么为准 | 从真实监听结果生成端点，再按明确配置映射对外地址 | 端口 0、双栈部分成功、ICE-TCP 换端口和证书轮换有一致的对外视图 |
| 什么叫已停止 | 入口失效、会话及派生任务结束、中心完成清理、观测完成有限排空 | 慢会话不能占完其他阶段的退出时间。超时和异常回收有独立结果 |

[Topic 03](03-construction-and-validation.md) 负责配置变成合法值，[Topic 05](05-admission-and-middleware.md) 负责授权与请求组合，[Topic 06](06-observability.md) 负责观测运行时，[Topic 07](07-protocol-engine-and-driver.md) 负责会话推进，[Topic 08](08-typed-command-services.md) 定义服务句柄、命令与确认。本篇回答这些对象由谁创建、何时可以使用、何时必须失效。

## 1. 现状与复现

[应用启动](../../yam_server/src/lib.rs) 已经把 RTMP、RTSP、HTTP 的监听器保留在局部变量里，随后准备 MoQ 和 WebRTC。后续绑定失败会释放此前取得的监听器。HTTP 先绑定也让 ICE-TCP 能处理实际端口冲突。退出时先协议、后中心，保留这些约束。

问题集中在三个时刻。应用创建任务后立即打印 `YAMS ready`，部分服务还在运行入口里构建 Router 或 Endpoint。协议各自推导可以对外公布的地址。正常关停以外的退出路径可能跳过发现状态更新。

### 1.1 本地实测

用当前库、真实回环套接字和 [WHIP 测试 Offer](../../yam_server/tests/whip_whep_e2e/peer.rs) 验证。每次只改变表中条件。这里的 WHIP 实验直接调用信令服务，检查返回的 SDP，未进行远端媒体互通测试。

| 设置 | 当前观察 | 目标契约 |
| --- | --- | --- |
| 预先用测试监听器占用 `[::1]:p` 的 TCP。WebRTC 绑定 `127.0.0.1:p`，启用 TCP，候选含两个回环地址，UDP 双栈均成功 | WHIP 回答仍包含 `::1 p typ host tcptype passive`。向该地址发起的验证连接由测试监听器收到 | 禁止生成没有匹配监听器的 TCP 候选。若该族是必需项，整次准备失败 |
| WebRTC Lite 只在 `::1` 绑定 UDP，候选仅有 `127.0.0.1`，关闭 TCP | 准备成功，WHIP 返回成功，回答中没有任何候选 | 在准备期报告可用候选为空，释放套接字 |
| 独立 `HttpServer` 配置端口 0，注入已绑定监听器，不额外设置发现信息，未接入 WebRTC | HTTP 可以访问，`/rest/v1/server-info` 报告端口 0。WHEP 的 OPTIONS 返回 204，空 POST 返回 503 | 使用监听器的实际端口。没有信令能力时不挂载这组路由 |
| 使用 `yam_server` 配置关闭全部入口，或只开 WebRTC、关闭 HTTP | 两种配置都通过校验，分别打印 `YAMS ready ()` 与仅有 WebRTC UDP 的 Ready | 当前应用拒绝两种无可用业务入口的组合。独立嵌入 WebRTC 可以显式提供其他信令调用者 |
| 单线程 Runtime 仅开 HTTP，保留发现接收端，访问成功后直接丢弃 Application | `start` 一次轮询即返回。端口已可重新绑定，watch 发送端已关闭，最后的 HTTP 记录仍为 `enabled=true` | 启动等待任务确认，异常丢弃使旧代立即失效。读者遇到发布者消失也必须撤下旧地址 |

[HTTP 初始视图](../../servers/http/src/config.rs) 在监听前从配置端口生成，主程序通过显式注入覆盖了这个值。WebRTC 的[准备逻辑](../../servers/webrtc/src/server.rs)按 UDP 地址族筛选 IP，[绑定函数](../../proto/webrtc/src/transport.rs)允许附属 TCP 族失败，[SDP](../../proto/webrtc/src/negotiate.rs) 和 [ICE Agent](../../proto/webrtc/src/ice/agent/gathering.rs) 再把同一个 TCP 端口应用到每个 IP。两个问题都源于资源使用者需要重新猜测准备阶段发生了什么。

## 2. 装配根、工厂与依赖注入

### 2.1 谁创建什么

| 范围 | 创建者和模式 | 拥有的对象 | 结束时机 |
| --- | --- | --- | --- |
| 进程或宿主 | [二进制入口](../../src/media_server.rs) 直接构造 | Runtime、信号源、日志输出、进程级 Recorder 和 `TelemetryRuntime` | 所有应用退出后，宿主负责最终排空 |
| 一次应用运行 | `yam_server` 装配根 | 本代监督者、发现发布权、准入策略、应用观测 Hub、中心及启用的服务 | 正常停止或该代必需服务失败 |
| 一个服务实例 | 协议自己的 `new → prepare` | 监听器、证书管理器、协议配置、路由、命令接收端、会话工厂 | 入口和派生任务完成回收后 |
| 一条连接或会话 | 闭包或领域工厂 | 独占传输、会话身份、子停止信号、容量许可、观测 Guard、Engine | 会话退出并归还所属资源后 |
| 一次业务操作 | Handler 或状态所有者 | 授权请求、操作期限、临时准备结果 | 请求完成、撤销或交付给长期对象 |

[当前主程序](../../src/media_server.rs) 和 [库入口](../../yam_server/src/lib.rs) 都有初始化观测的路径。目标由宿主安装一次进程级组件并保留清理权。库接收已有的能力，不改全局日志、不安装信号处理器、不隐式创建 Runtime。配置及依赖组合检查先于网络资源获取。业务错误返回宿主，清理完成后由宿主决定退出码。

`yam_server` 中按职责分开配置转换、服务组装、任务监督和发现投影。保持具体的 Rust 调用关系。应用不需要运行时依赖图解析器，协议库不反向依赖 `yam_server`。独立 STUN 和 TURN 沿用各自的入口，遵守 [CI 的依赖隔离](../../.github/workflows/ci.yml)。

### 2.2 依赖随使用范围传递

- **构造函数注入**　例如 `RtmpServer::new(config, RtmpDeps { center, admission, observability })`。配置只含策略值，依赖只含该服务需要的句柄。删除 [RTMP](../../servers/rtmp/src/server.rs)、[RTSP](../../servers/rtsp/src/server.rs) 和 [MoQ](../../servers/moq/src/server.rs) 先默认放行、再由上层补装鉴权的路径。公开访问和关闭观测都必须是显式选择。
- **可选能力按组注入**　HTTP 装配时可选 `WebRtcRoutes { signaling, ice_provider }`，挂载后两项都必需。HTTP-FLV 只拿中心及准入能力，管理路由只拿授权查询、发现和观测能力。拆分[当前整包 Context](../../servers/http/src/server.rs)，路由无需遍历应用查找服务。私有 ICE 配置和证书私钥留在拥有者内部。
- **重复创建才引入工厂**　[共享 TCP 循环](../../servers/utils/src/tcp.rs) 继续接收闭包。RTMP 和 RTSP 各自把新连接构造成 Session。WebRTC 建会共享多个步骤和资源，保留具名 [SessionFactory](../../servers/webrtc/src/server/opening.rs)。依赖随实例固定，连接信息、授权结果、会话 Guard 按次创建。
- **替换点局部化**　固定实现用具体类型。只有需要替换的认证、证书来源、解析器或连接策略才引入小接口。测试优先注入真实预绑定资源和可控时钟。不要引入覆盖所有协议的 `ServerFactory`、`Box<dyn Any>` 容器或可任意取依赖的 `AppContext`。

例如新增一种基于 TCP 的拉流协议时，应用只需要把受检配置和依赖交给新服务，并把准备结果加入监督与发现。TCP 循环继续负责接受连接、容量和任务回收，协议工厂只构造自己的 Driver。无需修改其他协议的构造函数。

## 3. 启动分成准备、接管和开放

```mermaid
flowchart TD
    A[校验配置与服务组合] --> B[创建本代依赖与停止信号]
    B --> C[绑定 TCP 入口并取得实际地址]
    C --> D[准备 MoQ 和 WebRTC 资源]
    D --> E[装配 HTTP 路由和候选发现信息]
    E --> F[PreparedApplication]
    F --> G[启动中心及协议任务并等待接管确认]
    G --> H[一次提交 Running 并允许接入]
    C -->|失败| R[释放尚未移交的资源]
    D -->|失败| R
    E -->|失败| R
    G -->|失败或取消| S[撤销入口并回收已启动任务]
    H -->|停止或故障| S
    S --> R
```

### 3.1 准备只取得资源

```rust
let app = Application::new(config, deps);
let prepared = app.prepare(&startup).await?;
let handle = prepared.handle();
let (exit, startup_result) = tokio::join!(
    prepared.run_until(stop),
    async {
        let endpoints = handle.wait_ready().await?;
        report_ready(&endpoints);
        Ok::<_, StartupError>(())
    },
);
exit?;
startup_result?;
```

示例把运行与就绪通知并发推进，启动失败也先收取监督者的退出结果。只需运行的宿主可以直接等待 `run_until`。`startup` 与 `stop` 使用同一持久停止源，覆盖从准备到运行的全过程。准备失败或取消直接结束 `prepare`，此时尚未交付状态句柄。

准备成功后，`PreparedApplication` 携带原启动期限与终态 Guard，按值移交给运行 Future。一直未运行、运行前已经过期、首次轮询前被取消或接管期间退出时，`wait_ready` 必须能通过终态、发布端关闭或原启动期限结束。等待者没有服务所有权，单独取消等待不影响服务。

1. [应用配置](../../yam_server/src/config.rs) 在入口把启用条件转换为有或无的受检服务配置。校验显式启用的服务、信令依赖、认证策略和必要提供者。删除无执行效果的 [HTTP workers](../../config/config.example.ini) 以及协议内部重复的 `enable`，线程数由宿主 Runtime 决定。
2. 创建本代中心、类型化句柄、服务身份与空的发现状态。接收端还未运行，准备过程不能向它发送需要等待的命令。先占用配置指定的监听端口，再分配允许系统选端口的入口。HTTP 只提前绑定，取得实际地址后再准备 ICE-TCP。
3. MoQ 准备证书、QUIC 配置和 UDP 套接字。WebRTC 准备 DTLS 证书、需要的 [ICE 地址解析](../../transport/webrtc/src/resolver.rs)、传输与候选集，提供 Topic 08 的信令句柄。最后用已取得的能力创建 HTTP 子路由和 Router，无需重新绑定 HTTP。
4. 资源全部存入 `PreparedApplication`，各服务的 `Prepared*` 独占运行必需对象。端口查询只在已绑定类型上开放。允许宿主查看本地绑定结果供测试或后续装配，不向客户端公布。准备中不启动常驻任务，任何失败或取消按依赖逆序释放局部资源。
5. 阻塞读文件或生成证书的工作限制并发和输入大小。[已经执行的 spawn_blocking](https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html) 不能靠 abort 强停。这类工作只能返回候选数据，不能持有监听器、发布权或修改运行状态。取消后丢弃晚到结果，由宿主跟踪尚未结束的工作。

### 3.2 接管确认与对外就绪

[Tokio spawn](https://docs.rs/tokio/latest/tokio/task/fn.spawn.html) 不会在调用点同步轮询新任务。现有 [应用测试](../../yam_server/src/lib.rs) 第一次异步连接已经让出执行权，可以验证请求最终成功，还需覆盖任务从未开始接管的情况。

| 阶段 | 必须满足的条件 | 允许的工作 |
| --- | --- | --- |
| `Prepared` | 资源归属明确，配置、路由和绑定结果已验证 | 检查绑定信息，整体取消 |
| `Starting` | 监督者登记任务 ID、服务身份与本次运行 ID，再等待所有者的接管确认 | 中心接收内部控制，协议构造运行循环。外部接入保持关闭 |
| `Running` | 所有必需服务已确认，且本代没有失效、取消或超过启动期限 | 开放接入，公布发现信息，通知等待者并输出一次 Ready |
| `Draining` | 已停止接收新工作，发现项失效 | 既有会话收尾、命令清理、回收任务 |
| `Stopped` | 本代任务和资源均已确认结束 | 读取正常或故障退出结果。重新启动创建新代次 |
| `Incomplete` | 超过回收期限或失去监督，仍有未确认的工作 | 暴露最后确认的进度和未结项，不再授予接入能力 |

- 中心先确认注册表和命令接收端就位。各服务在 Router、路由表、命令接收端、计时器与必要的子任务就绪后各确认一次。WebRTC 在此时具备内部信令处理能力。HTTP 持有句柄即可完成装配，不能用真实 HTTP 请求互相探测，避免循环等待。
- 每个服务有一个带代次的存活 Guard，任务首次执行前即随 Future 持有。监督者同时等待接管回执、任务退出、停止请求和启动期限。回执发送端消失、任务提前返回 Ok、错误、panic 都算启动失败。任一任务失败时，已确认的其他任务也要退出。
- 在同一短同步操作内检查本代存活状态与取消标记，提交 `Running` 和不可变端点快照。入口用同一状态决定是否允许新业务，通知只唤醒读者。退出 Guard 与提交共享失效检查。若退出先发生则无法发布，若发布先发生则转入运行故障处理。旧任务无权撤销或更新新实例。
- 监听器在准备期已存在，系统可能缓存连接或数据报。开放前不调度用户请求、不创建会话、不产生业务副作用。内部的就绪承诺不包括外网可达性、对端握手成功或未来永不故障。
- 启动后监督者持续观察任务。必需入口失效时立即撤下发现并通知监督者，随后才等待本地会话收尾。若先等待卡住的会话再上报，应用层的停服计时可能始终无法开始。单个会话失败只回收该会话，除非已经破坏共享资源的一致性。

### 3.3 故障演练

| 故障注入 | 应观察到的行为 |
| --- | --- |
| 第三个 TCP 监听器绑定失败，或最后一步 WebRTC 准备失败 | 没有启动常驻任务。较早取得的监听器可以重新绑定，宿主未移交的资源仍可用 |
| 中心已经确认，HTTP 还未确认，WebRTC 先退出 | 不输出 Ready，不开放其他业务。唤醒启动等待者，取消并回收已运行的任务 |
| 最后一份确认与停服同时到达 | 从同一状态决定先后，停止一旦生效不能返回 Running。没有只唤醒一部分等待者的情况 |
| 已经运行，某协议的入口发生永久错误，清理又超时 | 首因保留所属协议及入口错误，附加未清理资源与超时阶段。其他协议按同一退出流程回收 |

## 4. 从绑定结果生成对外能力

### 4.1 自行绑定和接管已有资源

服务接受一种明确的资源来源。以 TCP 为例，`Bind(SocketAddr)` 由准备过程创建监听器，`Adopt(TcpListener)` 接管宿主已创建的监听器。两条路径只在取得资源时不同，之后都从 `local_addr()` 取得事实，产生同一个已准备类型。地址、传输和协议要求冲突时报告准备错误。接管按值转移，失败后释放已移交的资源。测试不要先绑定一个临时端口、释放，再要求被测服务抢回该端口。

[MoQ](../../servers/moq/src/server.rs) 当前有可选套接字、显式 bind 和 run 内再次绑定三个相关分支。[TURN](../../servers/turn/src/server.rs) 的 UDP 注入入口还可以与构造时选择的传输不一致。目标用 TCP、UDP 各自的资源类型约束入口。共享同端口双栈绑定、取得真实地址和失败归因等小函数，保留协议自己的地址族策略。不能将 WebRTC 的回环双栈行为隐式扩展到所有服务。

### 4.2 WebRTC 的候选集合

每个实际绑定记录分别保存传输标识、地址族、实际本地地址及端口。每个候选另存本地收集基址 `base_addr` 和对外地址 `advertised_addr`，外部映射不能覆盖收集基址。按记录生成受检候选，同一份结果用于 ICE 和 SDP。发现服务只取得允许公开的投影。已绑定的通配地址允许匹配该族的接口，禁止直接把通配地址当作客户端目的地。显式公布的外部地址可以不同于绑定地址，必须有对应的本地传输依据。

| 条件 | 建议规则 |
| --- | --- |
| 主 UDP 监听失败 | 准备失败。显式要求的地址族缺失同样失败 |
| 通配或回环附带的第二地址族不可用 | 只在允许部分成功时保留可用族，记录原因并移除失败族的候选 |
| ICE-TCP 禁用、尽力提供、必须提供 | 显式区分三种策略。选择尽力提供时，可在端口冲突后按策略尝试临时端口。其他绑定错误不能盲目换端口 |
| TCP 和 UDP 的可用族不同 | 每个候选只引用该传输实际拥有的地址族和端口。禁止对 `candidate_ips × tcp_port` 做无条件展开 |
| 可用候选为空 | Lite 拒绝启动。Full 按声明的收集方式验证可用的本地基础传输和必要提供者，不能把后续动态收集的候选提前算成已获得 |

`Disabled / BestEffort / Required` 决定能否缺席，端口策略单独决定能否换端口。例如必须提供 TCP 但允许临时端口，与必须监听指定 TCP 端口是两种部署要求。若同一传输要求双栈同端口，换端口时整组重试并释放上一组部分结果。

Full 模式的[会话专用 TURN 套接字](../../servers/webrtc/src/session.rs)由会话工厂取得，应用就绪不代表已经完成任何一次分配。专用套接字为必需项时，绑定失败应在 Topic 08 的领取点前拒绝建会。只有明确允许共享且响应可正确分流时才降级，记录实际使用的路径。

### 4.3 发现和证书轮换

[现有应用](../../yam_server/src/lib.rs) 将初始证书摘要写入 watch，[HTTP 查询](../../servers/http/src/routes/observability/system.rs) 又调用 getter 覆盖摘要。目标由本代监督者发布一个不可变快照，包含实例身份、修订号、阶段和可公开的端点。协议只能上报自己持有的能力变化，HTTP、日志与嵌入方读取同一版本。

1. 发现只列已开放且允许访问的能力。区分本地绑定、实际服务端口和部署方指定的外部地址。默认同主机解析必须由服务明确声明，反向代理映射由部署配置提供。禁止从未校验的 Host 生成公开地址。管理视图可另报禁用、故障或降级原因。
2. 用 watch 分发最新快照，读者取得快照引用的副本后马上释放 [watch 借用](https://docs.rs/tokio/latest/tokio/sync/watch/struct.Sender.html#method.borrow)。通知通道关闭、实例切换或进入 Draining 时旧快照不再表示可连接。无论正常停止还是异常 Drop，先使该代失效。持久快照的读取接口同时校验代次和有效性，避免在 Drop 中等待 watch 借用释放。历史快照本身不能赋予调用权。
3. [MoQ 证书管理器](../../servers/moq/src/cert.rs) 独占密钥与解析器。临时证书只发布公开摘要及版本，PEM 模式保留常规信任路径。当前临时证书从生成起约 13 天后到期，[轮换循环](../../servers/moq/src/server.rs) 每 7 天尝试一次，失败没有单独处理。一次失败就可能让下一次尝试晚于到期时间。
4. 启动前复核证书有效期，按实际到期时间提前轮换。新证书先生成并验证，先公布包含当前及下一份摘要的过渡视图。如果承诺旧缓存仍然可用，切换前至少等待公布的最大缓存期和传播余量，再切换解析器并撤下旧摘要。失败时保留仍有效的证书、记录原因、退避重试。到期仍无替代则停止新握手并报告必需服务失败。无法约束旧缓存寿命时不承诺无缝切换。握手失败且尚未提交业务时，客户端可在剩余期限内重新发现一次，不能跳过证书校验。
5. 同步迁移 [Studio 类型](../../studio/src/types/common.ts)、[端点解析](../../studio/src/core/api-client.ts) 和 [WebTransport 连接](../../studio/src/core/media/moq-wire.ts)。未知状态不推断为全部启用。服务缺席不猜默认端口。单次连接使用同一份地址、路径和摘要。显式的手动目标与服务发现分开处理。

## 5. 会话工厂与任务监督

### 5.1 共享 TCP 接受循环

[现有 serve_tcp](../../servers/utils/src/tcp.rs) 的闭包与 JoinSet 是合适的起点。保留协议创建逻辑在调用侧，循环只处理以下工作。

1. 取得连接名额，等待 accept 时仍能响应停止、故障和子任务退出。名额耗尽时暂停接受或按部署策略拒绝，禁止为每个等待者创建任务。暂态错误有限退避，永久错误先上报再清理。
2. 接受后再次检查本代是否允许接入。把 socket、实际两端地址、唯一许可和独立的 [child_token](https://docs.rs/tokio-util/latest/tokio_util/sync/struct.CancellationToken.html#method.child_token) 交给本次连接。当前闭包收到同一个服务令牌的克隆。只需观察停止时暴露只读信号，单个会话不能取消同级和监听器。
3. 在受监督的连接任务内执行可能失败的工厂逻辑。创建失败、首次轮询前取消、正常退出和 panic 都释放本次许可。观测按 [Topic 06](06-observability.md) 的激活 Guard 结算，消除 [RTMP](../../servers/rtmp/src/obs/probe.rs) 与 [RTSP](../../servers/rtsp/src/obs/probes.rs) 分散在构造、首次运行及显式关闭中的计数差异。
4. `session.run(stop)` 统一负责正常结束与取消后的收尾，返回主要结果和清理结果。删除服务层和会话层重复的释放分支。父级按任务 ID 和连接代次核对退出，子任务没有权限直接改动父级的路由表。

### 5.2 各协议保留的边界

| 入口 | 由协议负责 | 监督者需要确认 |
| --- | --- | --- |
| [RTMP](../../servers/rtmp/src/server.rs)、[RTSP](../../servers/rtsp/src/session.rs) | 连接配置、Engine、媒体角色和传输绑定 | 新连接停止，发布订阅已归还，取消不会重复清理 |
| [HTTP](../../servers/http/src/server.rs) | Axum Router 与 Tower 层，Hyper 驱动 HTTP。FLV 和 SSE 在创建 Body 时接入停止信号，删除按 URL 前缀判定长响应的分支 | 连接任务、请求和长期 Body 分别结束，订阅和许可只归还一次 |
| [WebRTC](../../servers/webrtc/src/server.rs) | 调度者持有套接字、TCP 接入、信令队列与会话路由，按 Topic 08 撤销未领取建会 | 会话任务异常退出也移除该代路由，确认媒体资源释放 |
| [MoQ](../../servers/moq/src/server.rs) | 关闭新 QUIC 接入后继续处理既有连接的报文、定时器和 EndpointFeedback | [会话任务](../../servers/moq/src/session.rs)退出、QUIC 状态回收和媒体清理分别确认。队列 Full 不删除活跃路由，连接限额不能仅靠路由表长度判断 |
| [STUN](../../servers/stun/src/server.rs) | UDP 保留轻量请求处理，TCP 复用受监督的接受循环 | 慢认证有并发上限，停止时回收已有请求和连接，不依赖 Stream Center |
| [TURN](../../servers/turn/src/server.rs) | TCP/UDP 入口、五元组分流、Session 与 [Allocation](../../servers/turn/src/session.rs) 分层管理 | writer、Session、Allocation 均有上级负责取消和回收。区分监听地址与用于分配的 relay 地址 |

**HTTP 的具体选择**　[axum::serve](https://docs.rs/axum/latest/axum/fn.serve.html) 内部处理 accept 错误，外层也无法逐一持有其连接任务。为使应用能报告入口失效、限制连接数并回收超时连接，建议 HTTP 服务采用共享 TCP 接受循环，保留 Axum Router，用 [TowerToHyperService](https://docs.rs/hyper-util/latest/hyper_util/service/struct.TowerToHyperService.html) 适配，每条连接由 [hyper-util Connection](https://docs.rs/hyper-util/latest/hyper_util/server/conn/auto/struct.Connection.html#method.graceful_shutdown) 推进。收到停止信号后先请求优雅关闭，继续轮询到完成或本阶段截止。启用多路复用时，执行器派生的请求任务同样必须受管。独立嵌入 Router 的宿主负责连接监督，路由和 Body 自身的取消契约保持一致。

**MoQ 连接回收**　给 `EndpointFeedback` 和任务完成结果关联连接代次，在交给 Endpoint 之前丢弃旧代事件。路由暂时拥塞不归还名额。发生上游 EOF、panic 或 abort 时，监督者检查连接是否仍存活。确认原连接已销毁且缺少正常终结事件时，按 QUIC 的释放契约完成一次清理。迟到的 Drained 与任务回收按同一代次去重，防止复用的连接句柄被误删。

**独立二进制**　[STUN 包装层](../../stun_server/src/lib.rs)、[TURN 包装层](../../turn_server/src/lib.rs)、Agent 和 Scheduler 共用[服务入口](../../src/service.rs)。入口先监听停止信号，再轮询服务。收到停止请求后取消 `CancellationToken`，等待服务完成清理并根据结果决定退出码。信号监听失败也会触发清理，清理期间的附加错误单独记录。

### 5.3 客户端工厂只复用拨号部分

[HTTP](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/clients/utils/src/http/transport.rs)、[RTMP](../../clients/rtmp/src/client.rs) 和 [RTSP](../../clients/rtsp/src/client/transport.rs) 都有 TCP 连接、nodelay、两端地址、Tap 和可选 TLS 的处理，TCP 与 TLS 各自重新开始计时。建议在 `client-utils` 共享小型 `Dialer`，返回拥有传输与地址的 `ConnectedStream`。解析、连接和 TLS 共享一次拨号的剩余期限，错误注明发生阶段。遵守现有 feature 隔离，保留 Tap 的泛型优化。

HTTP 后端选择、RTSP 传输回退、RTMP 握手和 ICE 候选选择留给调用方。客户端的一次拨号无需参与服务发现和整组启动确认。

## 6. 退出、失败回滚与超时

Media Server、Agent、Scheduler、STUN 和 TURN 共用[宿主信号源](../../src/shutdown.rs)。Unix 监听 `SIGINT` 和 `SIGTERM`，其他平台监听 Ctrl+C。嵌入式宿主调用 [`app_run(config, shutdown)` 或 `app_run_with_observability(config, hub, shutdown)`](../../yam_server/src/lib.rs) 时自行传入 `Future<Output = std::io::Result<()>>`。启动与运行期间持续轮询同一个停止请求，库不安装进程信号处理器。

媒体服务在 5 秒总预算内给协议分配最多 4 秒，至少为中心保留最后 1 秒。提前结束的阶段把剩余时间留给后续清理。启动失败与运行退出都只清理本代实际取得的资源。

| 顺序 | 必须执行的操作 | 此时仍需保留的依赖 |
| --- | --- | --- |
| 1. 撤销接入 | 标记 Draining，撤下发现，停止接受连接、创建业务和领取待交付结果 | 已有传输、内部控制和退出通知 |
| 2. 结束会话 | 并发停止各协议。唤醒静默连接、FLV、SSE，完成必要的协议收尾，继续处理派生任务的反馈 | WebRTC 清理路径、QUIC Endpoint、中心和观测 |
| 3. 停止中心 | 处理截止前已受理的清理，停止剩余源，排空媒体并确认各代退出 | 观测、任务监督 |
| 4. 完成观测 | 结算最后一批资源，排空本实例输出，宿主决定是否关闭共享导出器 | 宿主 Runtime 和日志 |
| 5. 报告结果 | 返回主要终止原因、附加清理错误与尚未确认的资源 | 宿主决定退出码或是否创建新实例 |

- 协议和中心各自从本阶段预算中预留 100 毫秒，用于中止并回收超时任务。重复触发停服不能延长期限。
- `JoinSet` 由直接拥有任务的上级持有。超时后调用 [abort_all](https://docs.rs/tokio/latest/tokio/task/struct.JoinSet.html#method.abort_all) 并继续收取退出结果。先让下级有机会回收自己的任务，上级最后才中止失去响应的下级。上层持有跨阶段的派生任务完成记录。父任务退出不能证明子任务已结束。到阶段截止时仍未确认的子任务留在记录里，继续中心收尾，最终截止仍未确认则报告 `Incomplete`。仅丢弃 [JoinHandle](https://docs.rs/tokio/latest/tokio/task/struct.JoinHandle.html) 会让任务继续运行。不能在 Drop 里派生无人管理的清理任务。
- 显式停服并等待完成，才能确认资源回收。宿主直接丢弃运行 Future 时，Guard 同步使发现失效并触发子级停止，无法在 Drop 内承诺排空。任务长期不让出执行权、阻塞工作未返回或中心已故障时，报告未确认的部分，禁止输出正常停服。宿主未确认资源回收前不能推断原端口已可复用。
- 扩展 [AppError](../../yam_server/src/errors.rs)，保留服务身份、代次、失败阶段、错误来源和清理报告。服务提前正常返回、panic、入口永久故障、明确停服和截止时间到达分别记录。保持第一项致命故障，后续关闭错误追加。禁止在诊断中输出凭据、私钥或原始请求。

## 7. 迁移与验收

按使用路径迁移，随调用方删除旧构造与运行入口。下表中的测试使用控制信号、可控时钟或真实回环监听器确定顺序，不依赖固定睡眠。

| 阶段 | 优先级 | 验收条件 |
| --- | --- | --- |
| 09-A | P0 | 固化第 1.1 节实测。验证全关、WebRTC 缺少信令入口、显式嵌入、禁用路由、缺少准入策略。清除空总线、隐式放行和无效 workers 配置 |
| 09-B | P0 | 统一 Bind 与 Adopt。端口 0、注入监听器、地址族不匹配、UDP 与 TCP 类型冲突、第三个入口失败、最后一步证书或候选检查失败都验证资源归属与重新绑定 |
| 09-C | P0 | WebRTC 占用次族 TCP、主端口冲突换端口、双栈必需或尽力提供、候选为空。逐个比对真实监听器、ICE 注册与 SDP，测试程序占用的地址不得出现在候选中 |
| 09-D | P0 | [应用测试](../../yam_server/src/lib.rs) 加入任务接管屏障。人为挂起最后一个服务，断言无公开端点和业务提交。覆盖启动取消、接管后 panic、已就绪任务提前返回、旧代迟到和直接 Drop |
| 09-E | P0 | TCP 工厂失败、首次轮询前取消、单连接自停、应用停服、永久 accept 错误与中心无应答组合。验证立即撤销发现，其他连接不因单会话退出被取消，任务、许可和活跃计数归零 |
| 09-F | P0 | 保留 [HTTP SSE 退出测试](../../servers/http/src/server.rs)，补 FLV、慢写、空闲连接、请求取消和并发请求。验证连接监督、Body 释放、HTTP 状态映射及同级服务隔离 |
| 09-G | P0 | [MoQ 集成测试](../../yam_server/tests/moq_e2e.rs) 将会话限额设为 1，覆盖路由 Full、上游 EOF、迟到 Drained、强制退出。模拟轮换失败、临近过期、摘要切换、PEM 与 Studio 重新发现 |
| 09-H | P0 | [TURN 集成测试](../../yam_server/tests/whip_whep_e2e/turn.rs) 与独立 STUN、TURN 覆盖绑定失败非零退出、活动会话停服、分配子任务退出、端口复用及依赖隔离 |
| 09-I | P1 | [WHIP/WHEP 夹具](../../yam_server/tests/whip_whep_e2e/services.rs) 和 [协议矩阵](../../yam_server/tests/protocol_matrix.rs) 复用正式装配与监督路径，保留故障注入点。多次启动、停服不遗留任务，旧句柄和快照不能影响新实例 |
| 09-J | P1 | 客户端共享 TCP/TLS 拨号验证单一期限、失败阶段、Tap 顺序、取消和后端选择。删除被替换的拨号包装、重复绑定、旧 getter、分散的清理分支，回归独立 feature 构建 |

[Topic 10](10-wire-codec-and-adapters.md) 接续 Wire、Codec 与 Adapter，讨论二进制读写、编解码和跨格式转换的抽象边界。
