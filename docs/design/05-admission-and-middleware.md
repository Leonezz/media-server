# Topic 05 · 鉴权、准入与 Tower 的架构定位

**状态**　在工作分支实现，待评审。[AdmissionService](../../servers/utils/src/auth/admission.rs) 分离身份验证和策略判定。HTTP 使用 Axum 提取器和 Tower 层管理准入与容量，长连接保留各自的状态机。`local-development` 限回环监听，`public-playback` 按名单允许播放和描述，并单独开放 MoQ 播放端点发现。探测 ICE、重启 ICE 和管理操作分别授权。管理策略可将列表、详情和事件限定到单个注册实例，受限授权不能读取全局汇总。独立 TURN 服务要求显式配置凭据。

第 1 节保留重构前基线 `f6c3332` 的问题与复现条件。后文的接口草图和验收计划用于对照实现。延续 [Topic 01 的资源所有权](01-stream-ownership.md)、[Topic 02 的请求边界](02-request-context.md)、[Topic 03 的受检构造](03-construction-and-validation.md) 和 [Topic 04 的取消语义](04-media-delivery.md)。

**决策**　跨协议统一身份、动作、授权结果和资源校验。用 Strategy 表达可替换的认证与授权规则，用 Tower 组合可以独立执行的异步请求。Session 和 Engine 持有协议状态、顺序及提交权。直接迁移应用、嵌入方、客户端与测试，删除被替换的接口和隐式放行路径。

## 1. 现状与风险

| 当前路径 | 需要解决的问题 |
| --- | --- |
| [AuthMiddleware](../../servers/utils/src/auth/mod.rs) 共享一个异步回调，输入含大量可选字段和原始 Query，`Allow` 无主体 | 现有抽象实际承担策略选择。成功后无法据此判断谁能操作既有资源，也无法区分后端故障和拒绝 |
| [应用组装](../../yam_server/src/lib.rs) 给四个协议入口传入同一个 noop，独立的 [STUN](../../servers/stun/src/lib.rs) 和 [TURN](../../servers/turn/src/lib.rs) 另行构造 | 调用方可能遗漏策略仍启动成功。所有入口均需显式选择访问模式 |
| [WHIP](../../servers/http/src/routes/whip.rs) 和 [WHEP](../../servers/http/src/routes/whep.rs) 在 handler 内鉴权，创建时已提取 SDP，资源操作共用 Manage | 拒绝前已付出读请求体的成本。PATCH、重启 ICE、切层与删除需要不同权限 |
| [ICE Link 编码](../../formats/ice/src/lib.rs) 能输出用户名和凭据，HTTP 和服务端 ICE 共用配置 | 直接返回配置可能暴露服务端专用凭据。分离客户端发现与服务端连接配置 |
| [资源路由](../../servers/webrtc/src/server/routes.rs) 按 ID 转发指令，[信令契约](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/servers/utils/src/contracts/webrtc.rs) 缺少主体与授权范围 | 资源定位、访问权、版本检查须分别验证。路由存在不能证明有权修改 |
| [RTMP 重复发布](../../servers/rtmp/src/engine/session_engine/streams.rs)、[RTSP 控制](../../servers/rtsp/src/session/control.rs)、[MoQ 绑定](../../servers/moq/src/session/binding.rs) 各自判断是否复用决策 | 重复命令、跨轨道操作、加入既有请求都必须检查所依附的授权仍有效 |
| [STUN/TURN 默认回调](../../servers/utils/src/auth/mod.rs) 允许普通鉴权成功映射为免完整性校验，挑战拼成字符串 | 开放 Binding、取得校验材料、报文验证成功是三种不同事实 |
| [管理路由](../../servers/http/src/routes/observability/mod.rs) 同时承载查询、持续订阅、指标和性能分析 | 读取单个流、查看全局状态、触发昂贵采样需要独立授权和预算 |

## 2. 统一执行顺序

```mermaid
flowchart TD
    A[协议入口与可信连接信息] --> B[解析目标与短期凭据]
    B --> C[来源与入口容量检查]
    C --> D[Authenticator 确定主体]
    D --> E[AccessPolicy 评价动作与范围]
    E --> F[AuthorizedRequest]
    F --> G[受限读取载荷与协议协商]
    G --> H[必要时细化动作并授权]
    H --> I[所有者核对授权和资源代次]
    I --> J[原子取得配额并提交]
    D -->|认证失败| K[协议原生挑战或错误]
    E -->|拒绝或故障| K
    I -->|失效或过期| K
```

协议适配器负责语法、原始签名输入和错误回写。`AdmissionService` 固定校验顺序。认证器验证凭据一次，策略只接收主体、可信元信息与动作，授权结果由受限构造函数产生。来源级限流可在完整解析前执行。只有解析正文才能判定的操作，先校验访问该资源的基本权限，再限定字节和时长解析，最后针对精确动作决策。任何阶段都不能扩大上一步允许的范围。

### 2.1 身份、动作与授权

以下模型描述所有权和边界。具体协议类型留在对应模块，轻量公共类型按依赖方向拆分。

```rust
enum Subject {
    Anonymous,
    Authenticated(Principal),
    Internal(ServiceIdentity),
}

enum Action {
    Media(MediaAction),
    WebRtc(WebRtcAction),
    Management(ManagementAction),
}

struct PolicyInput<'a> {
    meta: &'a RequestMeta,
    subject: &'a Subject,
    action: &'a Action,
}

struct Grant {
    subject: Subject,
    scope: Scope,
    expires_at: Option<Instant>,
    attributes: PublicAttributes,
}

struct AuthorizedRequest<T> {
    meta: RequestMeta,
    payload: T,
    grant: Grant,
}
```

- `Principal` 的稳定身份由签发者和主体 ID 组成，另带已验证声明和有效期。`Internal` 仅由可信组装代码产生。匿名是明确的主体类别，不能用于判断两个请求是否属于同一个人。
- `MediaAction` 含 Publish、Describe、Play。流、请求轨道、方向、回放范围和选层限制在需要时参与决策。MoQ 还需携带原生请求种类、命名空间、轨道与范围。禁止把一个流的允许结果推广到所有轨道和历史。
- `WebRtcAction` 区分按流发现 ICE 服务，以及针对特定资源的 UpdateSession、RestartIce、SelectLayer、ResetLayer、DeleteSession。`ManagementAction` 区分服务信息、概览、列举与读取流或会话、历史与实时事件、抓取指标和启动 CPU Profile。读取[节点快照与实时状态](12-stream-relay-and-clustering.md#65-节点状态与-agent) 分别使用 `ReadNode` 与 `WatchNode`，要求已认证或内部主体和整节点授权。单流权限或观测事件订阅权不能替代这两项授权。
- 从载荷生成鉴权目标。成功时移动同一个载荷，禁止外部拼装 `Grant`、替换目标或扩大选项。凭据临时借给认证器。策略只能批准已登记的公开业务属性，不能把任意声明复制进中心或日志。
- 授权有效期取认证、策略和父级授权允许的最早期限。外部绝对时间经校验转换为本地单调期限。长期对象保留完成工作所需的主体标识、范围和期限。中心只取资源键、端点、获准选项与必要属性。

### 2.2 策略组合与部署

用少量类型化规则组合 `Allow(scope)`、`Deny`、`NotApplicable`，后端错误独立返回。先执行强制限制，命中拒绝立即结束。`AllOf` 要求所有必需项允许，取范围交集。`AnyOf` 只在明确的备选授权内选择完整覆盖当前请求的一项，不能拼接不完整权限。明确拒绝优先，必需后端超时或失败时停止，全部不适用时拒绝。空组合在准备期报错。暂不引入表达式语言或全局授权缓存。

| 显式模式 | 行为 |
| --- | --- |
| `LocalDevelopment` | 本地开发与测试显式启用，限制监听范围与开放动作。外部监听不得隐式沿用 |
| `PublicPlayback` | 只对列入范围的流和播放选项允许匿名。发布、管理和需要凭据的资源控制另行授权 |
| `Authenticated` | 必须配置认证器和访问策略，缺少依赖时在准备期失败 |
| `Custom` | 注入具名策略和认证器，遵守同一失败、期限和资源校验语义 |

无匹配规则默认拒绝。提供了非法或冲突凭据时禁止退回匿名或另一来源。应用组装决定准入模式，各协议构造器不再安装 noop。独立 STUN 的开放 Binding 另行配置。原则参考 [OWASP 授权指南](https://cheatsheetseries.owasp.org/cheatsheets/Authorization_Cheat_Sheet.html)。

## 3. Tower 的架构位置

按一次调用的语义选型。同一协议可以同时有请求服务、状态机、长流和观察者。

| 边界 | 采用的模式 | 所有权 |
| --- | --- | --- |
| HTTP 路由、管理查询、请求级限流、超时和错误映射 | Axum、Tower `Service` / `Layer`、按需使用 tower-http | 路由选择服务，长响应移交 Body |
| 跨协议认证后端、可独立执行的准入查询、类型化信令句柄 | 需要叠加执行策略时用 Tower。单一纯规则保留普通函数或 Strategy | 调用方持有请求和期限，后端只返回决定或结果 |
| RTSP DESCRIBE、RTMP Publish、MoQ SUBSCRIBE 等带状态命令 | Session 暂存事务，可将独立查询委托给 Service | Session 管顺序、取消和晚到结果，Engine 提交协议状态 |
| STUN/TURN 接收、验证、重传及分配 | 协议引擎和独立凭据提供者。远端查询可包装为 Service | 每个事务或分配拥有校验与提交责任 |
| 逐帧分发、逐包处理、长期播放与订阅 | [Topic 04](04-media-delivery.md) 的 Stream 与 Sink、[Topic 06](06-observability.md) 的只读观察、[Topic 07](07-protocol-engine-and-driver.md) 的会话驱动 | 所有者维护预算与结束条件，不为每帧构建服务调用 |

### 3.1 服务的就绪、容量和期限

1. [Tower Service](https://docs.rs/tower/0.5.3/tower/trait.Service.html) 的 `poll_ready` 没有请求参数，可在当前服务实例上预留容量。先克隆再 `oneshot(req)`，或在同一实例上 `ready().await?.call(req)`。禁止就绪后换一个克隆执行。按主体、流或资源的限制在解析后执行。
2. 返回的 Future 不能继续借用本次 `call` 的 `&mut self`。可移动句柄和请求，也可借用拥有独立生命周期的输入。仅在跨任务或确需擦除类型时施加相应约束。普通组合保留具体类型，动态装配边界按需用 `BoxCloneSyncService`，避免把整个 Session 放进共享异步锁。
3. 请求进入时生成绝对期限。内部调用用 `timeout_at(deadline, svc.clone().oneshot(req))` 覆盖等待就绪和执行。普通 [Timeout 的实现](https://docs.rs/tower/latest/src/tower/timeout/mod.rs.html#57-68) 在 `call` 开始计时。解析、排队、后端与提交共享剩余预算，避免逐层重置。
4. `service_fn` 自身始终就绪，外层 LoadShed 看不到函数内部已满的通道。默认用 `try_send` 明确返回 Busy。确实要暴露通道就绪时，用 [PollSender](https://docs.rs/tokio-util/latest/tokio_util/sync/struct.PollSender.html) 预留一次并在 `call` 同步 `send_item`，取消释放预留。不能在持有预留时等待无关认证。
5. 超时会丢弃当前 Future，已投递的命令仍可能执行。所有者提交前复核取消、期限、授权与代次，提交后由唯一资源所有者收尾。禁止通用 Buffer 叠加隐式队列。重试仅用于已证明可重放的独立操作，共享期限。禁止通用重试创建、删除、挑战流程及协议自身的重传。

### 3.2 HTTP 装配

按 [ServiceBuilder 的层顺序](https://docs.rs/tower/0.5.3/tower/struct.ServiceBuilder.html)，外层到内层的示意如下。请求标识、脱敏及最终响应观测包住整条链。协议错误在适配器内形成响应。

```text
HandleErrorLayer
  LoadShed
    GlobalConcurrencyLimitLayer(group)
      Timeout(phase limit)
        route extractors → handler
```

遵循 [Axum 对路由与背压的说明](https://docs.rs/axum/latest/axum/middleware/index.html#routing-to-servicesmiddleware-and-backpressure)。对已匹配路由施加策略，保留未匹配路由的 404。建会组共享同一个 [GlobalConcurrencyLimitLayer](https://docs.rs/tower/0.5.3/tower/limit/concurrency/struct.GlobalConcurrencyLimitLayer.html) 或同一 `Arc<Semaphore>`。PATCH 与切层使用控制预算，删除和内部清理有保留能力。不同组不互相耗尽。

固定 Timeout 限制单个阶段的最长耗时，入口的绝对期限同时生效，以先到者为准。普通请求超时只覆盖取得响应的阶段，HTTP-FLV 和 SSE 把独立申请的长连接许可移入 Body，直至 EOF、错误、取消或 Drop。Tower 的请求并发许可仍在响应就绪时释放。

使用 [现有锁定版本](../../Cargo.lock) 对应的 Tower 0.5.3，实施时在 workspace 显式声明直接依赖，按需启用 `util`、`limit`、`load-shed`、`timeout`。需要暴露轻量契约时再选 tower-service 或 tower-layer。Axum 已具备服务入口。直接对接 Hyper 1 时用 [TowerToHyperService](https://docs.rs/hyper-util/latest/hyper_util/service/struct.TowerToHyperService.html) 适配两种 Service。核心媒体类型、协议解析、格式与编解码不引入 HTTP 依赖。

[客户端 HTTP 执行器](../../clients/utils/src/http/mod.rs) 可在需要执行策略时提供 `Service<ScopedHttpRequest>`。保留 [单一来源策略](../../clients/utils/src/http/policy.rs) 管理重定向、401、连接和凭据作用域。Native 与 Hyper 共用逻辑，维持可独立选择的传输功能。

## 4. 协议适配与提交点

### 4.1 HTTP 媒体与 ICE 发现

[HTTP 服务](../../servers/http/src/server.rs) 统一处理请求标识、脱敏、取消和容量。用 Axum `FromRequestParts` 提取类型化意图并完成准入，例如 `Authorized<WhipPublishIntent>` 位于有界 `SdpBody` 之前。前者拥有 `AuthorizedRequest<WhipPublishIntent>`，后者只能补充协商信息。禁止重复读取路径、Query 和 Authorization。HTTP-FLV 按有效轨道、回放及选层范围订阅。建会和消费阶段分别结算。

把服务端私有 `server_ice` 与面向客户端的 `IceProvider` 分开。只有后者能生成 Link。允许输出公开 STUN 地址或按授权签发的短期 TURN 凭据。凭据不得进入访问日志、观测事件或共享缓存。

| 请求 | 行为 |
| --- | --- |
| CORS 预检 OPTIONS | 校验允许的来源、方法和请求头，返回协商信息，不发凭据，不调用签发服务 |
| 客户端主动 OPTIONS | 面向必须在创建 Offer 前取得 ICE 配置的客户端。按原始目标执行 DiscoverIceServers 授权，独立限制调用频率。普通匿名探测不获得私有配置 |
| POST 成功创建 | 按已批准的发布或播放范围，在 201 中提供可公开给该客户端的配置。能够使用此路径的客户端优先采用它 |

WHIP 的依据见 [RFC 9725 §4.6](https://www.rfc-editor.org/rfc/rfc9725.html#section-4.6) 和 [§4.7](https://www.rfc-editor.org/rfc/rfc9725.html#section-4.7)。WHEP 采用相同的项目策略。保留 [客户端](../../clients/webrtc/src/client/signaling.rs) RelayOnly 的提前发现能力，遵守 Topic 02 的凭据来源约束。将 [原 OPTIONS 测试](../../yam_server/tests/whip_whep_e2e/signaling.rs) 拆成预检、无权限发现、获准发现与 201 四组，保留 [TURN 端到端验证](../../yam_server/tests/whip_whep_e2e/turn.rs)。

### 4.2 WebRTC 资源授权

在 `public-playback` 模式下，匿名 WHEP 建会成功时，201 响应通过 `WHEP-Resource-Token` 返回每个资源独立的随机凭证，并禁止缓存。客户端对已验证的同源资源地址和选层地址使用 `Authorization: Bearer <token>`。服务端只在资源所有者中保存凭证摘要。凭证随会话失效，可用于提交 Answer、补充 ICE 候选、选层、恢复自动选层或删除该会话，不能用于重启 ICE、推流或访问管理接口。

1. 建会成功时，资源所有者登记不可混用的资源实例、稳定主体、发布或播放方向、目标、实际 `PublicationKey`、控制范围和截止时间。资源 ID 只负责定位，ETag 只负责版本控制。确需匿名控制时签发资源专属证明，仅凭 Anonymous 无权重用其他访问者的会话。
2. PATCH、DELETE、指定层和恢复自动选层分别验证当前请求。凭据校验与策略判断使用可信资源描述，外部调用不能指定所有者。跨任务传递类型化授权命令。期间发生替换、删除、范围收窄或过期时，执行者拒绝过时结果。
3. [信令引擎](../../servers/webrtc/src/engine/signaling.rs) 根据解析结果和当前会话区分补充候选、提交 Answer 与重启 ICE。分离生成计划和提交。涉及重启时需要 RestartIce 权限。策略等待期间原状态保持不变，提交前重新核对版本。
4. [选层](../../servers/webrtc/src/session/selection.rs) 等已发送操作可能晚到。只接受当前资源和当前操作对应的结果。调用侧超时后由所有者完成对账，禁止直接重放。外部 DELETE 必须授权。服务端清理、停服和过期回收不经过可能被拒绝的业务策略。

### 4.3 RTMP、RTSP、MoQ

Studio 通过 `GET /rest/v1/moq-endpoint` 获取启用状态、端口、WebTransport 路径和当前证书指纹。公开播放允许匿名读取这一组字段。使用自定义策略时需单独允许 `ManagementAction::MoqEndpoint`。完整的 `/rest/v1/server-info` 仍需独立授权。

| 协议 | 授权与状态机的分工 |
| --- | --- |
| RTMP | [Session 绑定](../../servers/rtmp/src/session/binding.rs) 保存 PendingPublish / PendingPlay、事务与回复信息。Engine 不再仅凭同名确认发布。仅当主体、完整目标、范围、发布代次与有效期一致时才确认同一操作。显式目标凭据先验证。等待时暂停依赖该结果的命令，继续推进有界网络输出、时钟与停止 |
| RTSP | DESCRIBE 和 ANNOUNCE 必须先得到有效聚合目标，固定轨道控制地址与方向。[SETUP](../../servers/rtsp/src/engine/setup.rs) 校验实际轨道属于该目标，RECORD 复核发布许可，PLAY 按当前请求授权。Digest 使用真实请求输入。外部操作遵循会话所有权，TEARDOWN 和断开共用幂等释放 |
| MoQ | 原生令牌保留类型和字节，授权别名与轨道别名分开管理。按请求种类、命名空间、轨道及范围授权，不回退到传输路径。独立 FETCH、TRACK_STATUS 和订阅中的 Fill 分别鉴权。[REQUEST_UPDATE](../../servers/moq/src/session/binding/admission.rs) 复核原轨道、代次和最早的授权到期时间。正常 FIN 表示该方向不再发送消息。收到[请求重置](../../proto/moq/src/moqt_engine/data_streams.rs) 后撤销待处理请求，晚到结果不得安装别名或绑定订阅 |

移除 [RTSP 通用回调链](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/servers/rtsp/src/middleware/mod.rs)。把 [响应头生成](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/servers/rtsp/src/middleware/response_header_appender.rs) 放在最终响应构造处，[探针](../../servers/rtsp/src/obs/probes.rs) 只读取已提交状态及实际响应。业务拒绝统一进入准入流程。

### 4.4 STUN、TURN 与 ICE

独立的 `CredentialProvider` 返回 `OpenBinding`、`Verify(material)`、`Challenge { realm, nonce }` 或 `Deny`，后端故障独立报告。只有显式开放的独立 STUN Binding 能使用 OpenBinding。TURN 根据方法和既有分配执行原生认证及权限检查。WebRTC ICE 使用自身短期凭据。

[STUN 服务](../../servers/stun/src/server.rs)、[报文校验](../../proto/stun/src/validation.rs) 与 [TURN 引擎](../../servers/turn/src/session_engine.rs) 保留原始字节并在协议边界验证完整性，验证后比较已绑定用户名、分配和权限，再提交状态或签署响应。材料查询成功、请求声称的用户名都不能替代完整性校验。共享 UDP 接收循环不能等待单次远端查询。限制全局和单来源并发，按事务归还结果，超时或失效后丢弃。维持 [STUN 依赖隔离检查](../../.github/workflows/ci.yml)。

### 4.5 管理与 Studio

- 公开发现只包含显式批准的最小信息。[概览、指标和性能分析](../../servers/http/src/routes/observability/system.rs) 分权。全局聚合结果须有全局权限，不能从未经授权的全量数据推测其他流的活动。CPU Profile 另需显式启用和独立并发预算。
- [列表和详情](../../servers/http/src/routes/observability/entities.rs)、[事件查询和订阅](../../servers/http/src/routes/observability/events.rs) 共用授权范围与字段投影。先将请求过滤条件与授权范围取交集，再分页、汇总和序列化。历史、内嵌事件和实时推送遵循同一规则。权限过期时关闭订阅。
- [Studio](../../studio/src/core/telemetry-poller.ts) 以可携带 Authorization 的 fetch 流消费 SSE。切换目标、主体或权限范围时取消旧请求，清除旧数据和游标。401、403 和离线状态分开处理。凭据不进入 URL、持久化配置或外部监控链接。CORS 按允许来源配置。

## 5. 长期授权、错误与内部命令

长期会话用单调时钟推进过期和取消，无数据时也能结束。只有协议支持重新认证时才允许刷新，刷新结果不能替换主体或越权。需要提前撤销时按授权关联通知所有者。逐帧处理无需访问远端策略。创建配额由资源所有者在提交时原子取得，成功后把唯一 Permit 转给实际所有者，初始化失败或退出时释放。鉴权阶段的数量快照不能预留名额。

| 领域结果 | HTTP 映射 | 其他协议 |
| --- | --- | --- |
| 语法错误、凭据来源冲突 | 400 | 请求格式错误 |
| 缺少所需凭据、无效或过期 | 401 与相应挑战 | RTSP、STUN、TURN 等使用原生挑战。其余协议返回可识别的拒绝结果 |
| 身份有效但权限不足 | 403 | 原生拒绝，必要时隐藏资源存在性 |
| 主体或来源超限 | 429 | 明确限流结果，按协议决定是否回复 |
| 容量不足、必要后端不可用、准入超时 | 503 | 暂时失败，禁止转为放行或凭据错误 |

错误内部保留类型与来源，对外只输出协议允许的安全摘要。资源不存在、ETag 不匹配、协商冲突与媒体错误由各领域单独映射。

[现有 ServiceBus](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/servers/utils/src/service_bus/mod.rs) 用动态类型注册和无界发送转发 WebRTC 信令。[Topic 08](08-typed-command-services.md) 建议由 `PreparedWebRtcServer` 暴露类型化的 `WebRtcSignaling` 句柄，分离建会、控制和删除的有界容量。保留单一调度者的资源状态。[建会逻辑](../../servers/webrtc/src/server/opening.rs) 目前限制出队后的并发和时间，还需覆盖入队前等待，以及结果已发送但接收方未取走时的资源释放。中心的[有序请求处理](../../streamcenter/src/stream_center/requests.rs) 保留自己的顺序与清理约束。

## 6. 实施与验收

| 阶段 | 优先级 | 验收条件 |
| --- | --- | --- |
| 05-A | P0 | 定义主体、动作、范围、授权、失败类型。禁止目标替换、权限扩展和原始凭据进入长期对象 |
| 05-B | P0 | 实现固定准入顺序与可替换策略。覆盖显式拒绝、全部不适用、匿名、非法凭据和后端故障。用 HTTP 与 RTSP DESCRIBE 验证复用 |
| 05-C | P0 | 应用和独立服务显式注入依赖。缺失配置准备失败，开发模式和公开播放边界均有测试 |
| 05-D | P0 | HTTP 拒绝时不消费 SDP。区分预检和授权发现，验证服务端私有 ICE 配置不外发，RelayOnly 仍可建会 |
| 05-E | P0 | 覆盖不同主体持有同一 ID、错误方向、匿名隔离、ICE 重启越权、过期、同名重发、版本变化及晚到结果 |
| 05-F | P0 | 覆盖 RTMP 重复同名但凭据变化、RTSP 跨流 SETUP、MoQ 越界 FETCH 和授权中途取消 |
| 05-G | P0 | STUN/TURN 分离开放与验证材料。覆盖挑战、错误完整性、用户名不一致、UDP 慢后端隔离和依赖检查 |
| 05-H | P0 | 管理操作分别授权。历史与实时投影一致，换身份不残留数据，过期关闭 SSE，未启用时无法触发 Profile |
| 05-I | P1 | 容量设为 1 验证跨路由共享、WHEP 等待与取消、超时后未读结果、建会饱和时仍可删除、长 Body 释放和空闲过期 |
| 05-J | P1 | 随调用方迁移删除旧回调、默认 noop、Manage、字符串挑战、重复头解析与 RTSP 可变观测钩子。与 [Topic 08](08-typed-command-services.md) 同步清除动态总线，回归各协议互通 |
