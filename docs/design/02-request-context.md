# Topic 02 · 请求上下文、参数模型与凭据隔离

**状态**　02-A 至 02-H 已在工作分支实现，待评审。第 1 节记录重构前的基线 `f6c3332`，链接指向当前实现。资源生命周期遵循 [Topic 01](01-stream-ownership.md)。

**决策**　每个输入只解析一次。协议入口确定目标和参数，鉴权服务消费凭据，媒体中心只接收类型化命令。一个业务概念只提供一种对外写法。没有历史兼容要求，允许直接修改接口、配置、调用方和测试。协议固有的差异在适配器内处理。

## 1. 问题与边界

| 重构前的路径 | 风险与目标 |
| --- | --- |
| [HTTP-FLV 入口](../../servers/http/src/routes/httpflv.rs) 将解析好的布尔值重新写成空字符串，[ParsedContext](../../streamcenter/src/stream_source/subscriber.rs) 再判断键是否存在 | `videoOnly=false` 在不同入口产生不同结果，两个独立开关还能同时排除所有轨道。用单个枚举消除歧义 |
| [WHEP 入口](../../servers/http/src/routes/whep.rs) 和 [ServiceBus 契约](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/servers/utils/src/contracts/webrtc.rs) 传递原始 Query，[建会代码](../../servers/webrtc/src/server/opening.rs) 修改后再次传给中心 | 参数被多次解释，凭据可能随长期订阅保留。传递播放意图和最终计划 |
| [AuthRequest](../../servers/utils/src/auth/mod.rs) 同时携带可选流名、资源 ID、Header、Query 和凭据 | 操作与目标可能不匹配。用带数据的操作枚举和短期鉴权输入 |
| [EndpointInfo](../../stream-types/src/lib.rs) 既能显式创建，又能从普通 Map 恢复 | 可信端点信息只来自连接和本地会话。删除从请求参数推导端点的入口 |
| [RTMP Connect 观测](../../servers/rtmp/src/obs/probe.rs)、[RTSP URI](../../servers/rtsp/src/obs/probes.rs)、[MoQ Path](../../servers/moq/src/obs/probes.rs) 和 [中心事件日志](../../streamcenter/src/stream_center.rs) 可包含原始输入 | 日志、事件和快照按用途投影，禁止直接输出原始请求 |

## 2. 参数从哪里来，到哪里结束

```mermaid
flowchart TD
    A[协议输入] --> B[适配器解析目标和有序参数]
    M[连接与服务端会话] --> C[可信元信息]
    B --> D[凭据与鉴权专用材料]
    B --> E[类型化操作与请求选项]
    C --> F[鉴权策略]
    D --> F
    E --> F
    F -->|拒绝| G[协议错误响应]
    F -->|允许| H[授权操作]
    H --> I[协议协商与输出计划]
    I --> J[中心命令]
    J --> K[发布或订阅]
```

| 数据 | 产生位置 | 所有者与终点 |
| --- | --- | --- |
| `RequestMeta` | 入口生成请求 ID，连接提供协议和实际对端，既有会话提供可选 Session ID | 贯穿一次操作。长期对象只取必要的 `EndpointInfo`。新建 WebRTC 会话时由建会方分配 Session ID |
| `Action` | 路由或协议命令解析出的规范目标与操作范围 | 同一目标用于鉴权、协商和业务执行。更换目标或扩大范围必须重新鉴权 |
| `AuthCredential` 或 `StunCredential` | 对应协议的提取器 | 借给鉴权调用。签名若需要原始字节，单独借用原始请求目标。连接级凭据由协议持有，不进入通用业务对象 |
| `PlaybackOptions` | 协议适配器 | 表示客户端需求，直到形成实际计划。HTTP 参数名到此为止 |
| `Grant` | 准入服务 | 携带主体、期限与明确批准的属性。授权范围由 `AuthorizedRequest<T>` 绑定的协议和意图确定。中心不需要完整主体或授权策略 |
| SDP、RTSP Transport、FLV 输出配置 | 对应协议 | 可随专用信令命令移动，止于协议引擎。不得混入中心的播放参数或普通日志 |

### 2.1 用类型约束操作

```rust
enum Action<'a> {
    Publish(&'a PublishIntent),
    Describe(&'a DescribeIntent),
    Play(&'a PlayIntent),
    Resource(&'a ResourceIntent),
}

struct AuthRequest<'a> {
    meta: &'a RequestMeta,
    action: Action<'a>,
    credential: &'a AuthCredential,
}

struct AuthorizedRequest<T> {
    meta: RequestMeta,
    payload: T,
    grant: Grant,
}
```

由请求载荷生成鉴权目标。每个媒体意图含规范流标识和与该动作有关的选项。鉴权通过后，受限构造函数将同一载荷移入授权对象，禁止调用方再附加一个不同的流名。当前 [应用组装](../../yam_server/src/lib.rs) 使用允许匿名访问的默认实现。[Topic 05](05-admission-and-middleware.md) 定义显式准入策略，并将媒体、WebRTC 资源控制和管理操作分成三类动作。

例如，请求 `GET /live_stream/v1/live/cam.flv?tracks=video&replayGops=0`，通过 Authorization 提交凭据。适配器产生 `Play(live/cam)`、仅视频、仅直播和自动选层。鉴权成功后，中心只收到规范流名、可信端点、播放选项、订阅条件及获准属性。FLV 封装模式留在 HTTP 服务端。拒绝时不提交命令。

## 3. 播放模型

```rust
enum TrackSelection { Auto, AudioOnly, VideoOnly }
enum ReplayPolicy { LiveOnly, LatestGops(NonZeroUsize) }
enum LayerSelection { Auto, Fixed(LayerId) }

struct PlaybackOptions {
    tracks: TrackSelection,
    replay: ReplayPolicy,
    layer: LayerSelection,
}

enum EffectiveTracks { Audio, Video, AudioVideo }

struct PlaybackPlan {
    tracks: EffectiveTracks,
    replay: ReplayPolicy,
    layer: LayerSelection,
}
```

- 参数对象通过受检构造函数创建。选择仅音频时不得同时指定视频 RID。固定 RID 必须保留原始大小写，由源确认是否存在。
- 协商型播放取请求意图、源可用轨道和协议协商结果的交集。交集为空则拒绝。以同一结果生成 `PlaybackPlan` 和 Topic 01 的 `NegotiationSnapshot`。只有实际采用的轨道参与版本校验。若用户明确指定视频层，协商结果必须含该层的视频。
- 直接播放可携带 `PlaybackOptions` 订阅当前发布，允许尚未到达的轨道仍为 `Unknown`。禁止为了填满计划而猜测能力或强制多一次 Describe。
- 订阅请求按模式建模。`Current` 和 `SamePublication` 携带播放意图，`Negotiated` 携带已校验的计划及其版本条件。将构造限制在对应方法内，避免条件和轨道相互矛盾。
- [回放](../../streamcenter/src/stream_source/replay.rs) 和 [实时转发](../../streamcenter/src/stream_source/simulcast.rs) 读取同一份轨道选择。运行中的动态切层由订阅状态持有，保留关键帧切换约束。

### 3.1 唯一的应用参数格式

[协议参数解析](../../servers/utils/src/params.rs) 统一处理 YAMS 的自定义参数。各协议只开放其能兑现的选项。协议标准字段、SDP 和 MoQ 原生参数由相应协议解析。

| 参数 | 允许值与默认行为 | 约束 |
| --- | --- | --- |
| `tracks` | `auto`（默认）、`audio`、`video` | 删除 `audioOnly`、`videoOnly` 及所有拼写变体 |
| `replayGops` | 未指定取 1。0 表示仅直播，1 至 100 表示请求最近 N 个 GOP，实际数量取决于源缓存 | 只接受十进制无符号整数，拒绝溢出和超过服务端上限的请求。仅直播仍发送解码所需配置并等待合适的关键帧 |
| `layer` | 省略表示自动选择，提供值表示精确 RID | 拒绝空值。RID 按原值匹配，不保留有特殊含义的字符串。运行时切层用 PATCH 和单个 `layer` 字段，DELETE 恢复自动选择 |
| `flv` | 仅 HTTP-FLV，`enhanced`（默认）、`standard`、`enhanced-modex` | 用一个输出模式表示实际封装能力。标准模式限制可封装轨道，不发 ModEx。没有可输出的轨道时，在提交成功响应前拒绝 |

应用自定义键区分大小写。先保留有序键值对，按协议规则解码一次，再检查格式、重复和互斥关系。禁止先收集为 Map 再判断重复。缺省才应用默认值，拒绝空值、裸键、重复键、未知键及未声明的扩展。错误只带字段名和原因，不能回显敏感值。

HTTP 只使用路径定位流。WHIP/WHEP 使用 `/webrtc/v1/{whip|whep}/{app}/{stream}`，HTTP-FLV 使用 `/live_stream/v1/{app}/{stream}.flv`，只去除一次路由后缀。拒绝空目标和重复的 Query 目标。目标按路径段解码，避免二次解码和在鉴权之后重新拼接目标。旧 Query 路由、拼写别名、存在即真的开关及错误拼写的 GOP 参数一起移除。

## 4. 凭据、授权和扩展

**单一来源。** HTTP 媒体访问统一使用 Authorization。RTSP 在当前请求的 Authorization 中传递 Digest 等认证材料。默认不从 URL 猜测或回退读取令牌。重复授权头、来源冲突和非法显式凭据必须失败。无凭据时是否准入由策略决定。签名 URL 如有明确业务需要，应作为独立鉴权方案设计，不能把普通 Query 自动提升为凭据。

**按作用域保存。** 凭据类型不实现输出原文的 Debug、Display 或通用序列化。可用敏感字符串包装，并将读取原文的入口限制在授权与协议编码路径。将凭据销毁与普通请求结束解耦的唯一理由是后续协议操作仍需它，例如 RTMP 连接凭据或客户端认证重试。凭据不会进入 `PublicAttributes`。

**扩展由可信侧生成。** 鉴权专用属性只供策略使用。目前 `PublicAttributes` 只接受一个由策略批准的公开标签，长度为 1 到 64 字节，允许 ASCII 字母、数字、点、下划线和连字符。禁止覆盖目标、会话身份、对端、轨道选项或凭据。是否可记录还需单独批准。[WHEP 测试](../../servers/webrtc/tests/subscription.rs) 验证明确批准的业务属性可达、原始未授权参数不可达。

**错误按责任分类。** 无效目标、重复字段、参数不完整等在边界报错。HTTP 中，语法错误用 400，需要认证用 401 并提供对应挑战，已认证但禁止访问用 403。协商过期沿用 Topic 01 的领域错误。错误信息不得嵌入完整 URI、原始凭据或请求体。

### 4.1 协议适配

| 场景 | 输入与授权范围 | 允许进入下一层的数据 |
| --- | --- | --- |
| HTTP-FLV | Axum `FromRequestParts` 解析规范路径、查询参数和授权头。封装能力在 [HTTP-FLV 会话](../../servers/http/src/sessions/httpflv/session.rs) 内处理 | 播放意图、可信端点和批准属性。首帧探测仅在输出头必须先确定轨道时使用 |
| WHIP / WHEP | [WHIP](../../servers/http/src/routes/whip.rs) 与 [WHEP](../../servers/http/src/routes/whep.rs) 创建时按流授权，再有界读取 SDP。PATCH、DELETE 和切层按主体、资源与动作逐次授权 | 类型化信令命令携带目标、端点、授权、必要的信令和播放意图。发布不携带播放参数，中心不接收 SDP |
| RTMP | [Connect 与目标解析](../../servers/rtmp/src/engine/session_engine/commands.rs) 分离连接默认值和当前目标。连接级认证只从 Connect 的 app 参数读取专用 `token`，目标级认证只从当前流参数读取 `token`。tcUrl 只描述连接。显式目标凭据整体覆盖连接默认值，非法值不得回退 | 每次换目标重新生成并授权。目标凭据不得继承到下一条流。重复操作仅可在同一授权范围和同一发布上幂等完成 |
| RTSP | [请求处理](../../servers/rtsp/src/session/control.rs) 先解析合法聚合流。DESCRIBE、ANNOUNCE、PLAY 按动作分别授权。SETUP 的轨道控制地址必须属于已绑定的流和方向 | Session 持有授权目标与协商结果，TEARDOWN 清除。向鉴权器提供所需的 Digest 原文，向日志仅提供安全摘要 |
| MoQ | [会话绑定](../../servers/moq/src/session/binding.rs) 以 Track Namespace 确定流，使用协议原生 Token 并处理其类型和别名作用域。传输路径只用于连接路由，禁止隐式切换流或从路径取令牌 | 请求按作用域授权，加入已有 FETCH 时遵守其依附关系。已有绑定校验发布代次，共享订阅使用明确的回放策略 |
| STUN / TURN | 独立的身份材料与结果类型。策略返回开放、要求验证、挑战或拒绝，完整性和已分配用户名一致性由 [TURN 引擎](../../servers/turn/src/session_engine.rs) 等对应协议验证 | 仅共享可信元信息和服务注入。声明的 USERNAME 或查到的密钥都不能单独证明已认证 |

### 4.2 客户端资源访问

[HTTP 请求策略](../../clients/utils/src/http/policy.rs) 当前在单次执行内约束初始来源。[WebRTC 客户端](../../clients/webrtc/src/client/signaling.rs) 根据响应解析 Location 和选层 Link，随后会为控制请求启动新的执行。

- 客户端握有 `CredentialScope`，由初始授权配置确定，至少区分 scheme、host 和有效端口。有效响应 URL 只负责相对地址解析，不能扩大凭据作用域。
- 从 OPTIONS、POST 到每次重定向、401 重试、PATCH、选层以及正常和取消时的 DELETE，共用同一授权范围。默认拒绝未授权的跨源资源操作和传输降级。即使不带凭据，也要单独判断目标是否可接收 SDP、条件头和有副作用的操作。
- 验证资源地址后立即登记唯一清理责任，再读取可能失败的响应体。清理必须有界且最多发送一次。相同规则用于 Hyper 与 Native 两条传输路径。

### 4.3 观测边界

Metrics 只使用协议、操作和结果等低基数字段。日志、Trace、错误、事件、Describe 和诊断快照各自显式选取安全字段。禁止输出完整事件、请求、Authorization、原始 URL、SDP 或凭据。改变日志投影不能改变真正发送的协议字段。

[WireTap](../../transport/net/src/tap.rs) 的原始报文采集单独显式启用，保持字节准确性。密钥导出另行授权，不能由开启普通观测或原始报文采集隐式开启。

## 5. 模块归属

| 模块 | 责任 |
| --- | --- |
| [stream-types](../../stream-types/src/lib.rs) | 两侧共同使用的流身份、端点、轨道选择、回放、选层和批准属性。仅放有跨模块消费者的值类型，不依赖运行时、HTTP、编解码或中心 |
| [server-utils](../../servers/utils/Cargo.toml) | 可信请求元信息、授权操作、鉴权输入和参数规范化函数。协议输入解析在各自入口完成 |
| [信令契约](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/servers/utils/src/contracts/webrtc.rs)（Topic 08 再提取 `webrtc-signaling`） | HTTP 与 WebRTC 共用的类型化信令句柄、请求、结果和交付契约，见 [Topic 08](08-typed-command-services.md) |
| [stream-center](../../streamcenter/Cargo.toml) | 发布与订阅对象、源状态、回放与转发、协商版本检查。私有的版本和生命周期类型留在此处 |
| 协议服务和客户端 | 协议适配器、协商、封装和本协议的凭据作用域。使用各自的原生寻址和认证机制 |

当前依赖方向为 `server-utils → stream-types ← stream-center`。信令契约也可直接使用 `stream-types`。保持 [CI 中的依赖隔离](../../.github/workflows/ci.yml)，尤其不能通过通用鉴权代码将媒体中心或 codec 引入独立 STUN 服务。

## 6. 实施顺序与验收

接口变更连同所有仓库内调用方、示例和测试一起提交。旧 API、别名、适配包装和只证明旧拼写可用的断言随之删除。下表列出各阶段的验收范围。

| 阶段 | 变更与验收 |
| --- | --- |
| 02-A | 提取共享值类型。中心和服务使用同一流身份，端点不能由用户参数覆盖，独立 STUN 依赖检查通过 |
| 02-B | 实现唯一的参数语法。表驱动覆盖缺省、重复、空值、负数、溢出、非法组合、精确 RID 和拒绝旧键。验证直播模式仍发送解码配置 |
| 02-C | 用带目标的操作替换可选字段组合。覆盖匿名、授权成功、挑战、拒绝、凭据冲突、目标切换及批准属性。保留 RTSP Digest 和 STUN/TURN 原生行为测试 |
| 02-D | 同步修改 HTTP、WebRTC、[Studio 拉流](../../studio/src/core/media/httpflv-client.ts)、[WHEP 客户端](../../studio/src/core/media/whep-client.ts)、[地址生成](../../studio/src/components/drawer/StreamDrawer.tsx)、[命令示例](../../studio/src/components/drawer/CliCommandsTab.tsx) 与 [README](../../README.md)。验证各入口生成相同播放意图，协商只下发选中的轨道 |
| 02-E | 迁移 RTMP、RTSP、MoQ。验证目标级令牌不串流、未授权轨道不能提交、MoQ 别名按作用域隔离 |
| 02-F | 删除原始 Query 在 WebRTC 信令、Stream Center 和 SubscriberInfo 中的透传，移除 `ParsedContext`、字符串开关回写、`EndpointInfo::from_context` 和重复默认值 |
| 02-G | 用唯一测试标记检查成功、拒绝、解析失败和取消路径。日志、指标、事件、快照和 Describe 均不可出现原始凭据。单独验证显式开启的原始采集 |
| 02-H | 扩展 [HTTP 重定向测试](../../clients/utils/src/http/tests/redirects.rs) 和 [WebRTC 资源测试](../../clients/webrtc/src/client/tests.rs)。覆盖相对地址、跨源 Location 和 Link、降级、401、重定向后的资源解析以及取消时仅清理一次 |
