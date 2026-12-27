# Topic 06 · Observer、Probe 与可观测性架构

**状态**　在工作分支实现，待评审。观测树按实例登记和关闭，历史与实时事件共享游标。Studio 在切换服务器或访问范围时重置订阅。[OTLP](../../observability/src/otlp/mod.rs) 使用 OpenTelemetry SDK 和 HTTP Protobuf 导出，发布与订阅通过 Span Link 关联。本地收集器测试检查数据、拒绝、超时、队列饱和及关停尾批。

第 1 节保留重构前基线 `f6c3332` 的问题与复现条件。后文的接口草图和验收计划用于对照实现。

**决策**　Engine 和资源所有者产生事实，领域 Probe 将事实投影到指标、快照、事件与 Trace。Observer 只用于有独立消费者的局部同步通知。原始诊断保留独立 WireTap。关闭观测后，协议状态、身份、定时器、资源清理与媒体交付仍须正确。

资源键与关闭权遵循 [Topic 01](01-stream-ownership.md)，敏感输入遵循 [Topic 02](02-request-context.md)，交付结果遵循 [Topic 04](04-media-delivery.md)，管理端鉴权遵循 [Topic 05](05-admission-and-middleware.md)。[Topic 07](07-protocol-engine-and-driver.md) 定义驱动确认写入及提交状态的具体时点。

| 评审重点 | 推荐方案 | 取舍 |
| --- | --- | --- |
| 活跃指标和归档由谁负责 | 资源持有唯一 Guard，其他模块只持有 Probe | 取消也能结算。异常退出只保证保留最后一次有效采样 |
| 事件如何恢复 | 单一有界内存环，按实例与游标恢复，允许重投并去重 | 慢读者不会阻塞媒体。超出保留范围时显式报告缺口 |
| 观测应付出多少成本 | 热路径直接计数，按需构造快照，关键变化才产生事件 | 快照有采样延迟，必须显示采样时间 |

## 1. 已验证的问题

在当前库上启动独立的 `ObservabilityHub` 与本机 HTTP Server，向同一个 Hub 写入结构化事件，再对照存储查询、订阅者和 HTTP SSE 字节流。每组验收都应固定输入和游标，不依赖真实流量。

| 输入 | 基线实际结果 | 失效原因 |
| --- | --- | --- |
| 已提交 11、12、13，从 10 恢复 | 存储按 11、12、13 返回，SSE 实发 13、12、11。若收到 13 后断开，后两条会跳过 | [事件路由](../../servers/http/src/routes/observability/events.rs) 对升序结果再次反转 |
| 在 10 个节点写入 250 条，确认全局环中有 16 至 265，从 15 恢复 | 默认查询只给 66 至 265，SSE 从 265 发到 66。最早 50 条仍在存储中 | [查询](../../observability/src/event_layer.rs) 对带游标和首次加载都取最后 200 条 |
| 同一秒，流 A 和 B 的 `signaling.rejected` 分别携带 403 和 503，均无 node | 存储为一条 A、503、出现两次。实时订阅只收到 A、403、一次 | [拒绝事件](../../servers/http/src/routes/observability/signaling.rs) 有流名，[合并键](../../observability/src/event_layer.rs) 未纳入流名，且直接覆盖已发布的字段 |
| 同名注册 A、B，B 产生一条事件后 A 才关闭 | B 仍活跃，其最近事件从 1 条变成 0 条 | [归档](../../observability/src/introspect.rs) 删除活跃项时检查注册 ID，取走事件时只用名称 |

另外，[事件接收器](../../observability/src/event_layer.rs) 遇到 Lagged 会直接继续。节点私有环默认保留 64 条，全局环 512 条，节点存在与否改变查询来源。[Studio 初始加载](../../studio/src/core/telemetry-poller.ts) 与实时订阅并发，[状态仓库](../../studio/src/core/store.ts) 可能用晚到的历史替换实时记录，同时保留更大的游标。仅修复一次 reverse 无法解决这些问题。

## 2. 模式与数据流

```mermaid
flowchart TD
    A[Engine 或资源所有者] -->|已确认的结果| B[领域 Probe]
    A -->|局部同步回调| O[可选 Observer]
    B --> M[Metrics]
    B --> N[Snapshot Node]
    B --> E[类型化领域事件]
    B --> S[Tracing]
    M --> P[Prometheus]
    N --> R[实例注册表]
    E --> J[有界事件日志]
    E -->|安全摘要| S
    S --> T[OpenTelemetry]
    J --> Q[授权查询与 SSE]
    R --> Q
    Q --> U[Studio]
    W[客户端原始收发] --> X[WireTap]
    X --> Y[Analyzer]
```

| 问题 | 模式 | 调用约束 |
| --- | --- | --- |
| 其他本地组件确实需要同步知道一个事实吗 | 小型 Observer | 借用只读输入，不能否决、改写、等待 I/O 或决定协议错误 |
| 业务代码需要报告什么 | 领域 Probe，作为 Facade | 一个方法表达一个事实，在内部按成本投影。允许只更新一个计数器 |
| 整体频率、规模、耗时是多少 | Counter、Gauge、Histogram | 固定名称和有限标签，绑定后复用句柄 |
| 特定资源现在怎样 | 类型化 Snapshot 与 Registry | 按实例读取，带版本和采样时间 |
| 之前发生过什么 | 仅追加的有界事件日志与发布订阅 | 按提交序号回放，报告缺口 |
| 一次操作经过哪些步骤 | Span、Event、Link | 真实开始和结束时间，明确因果关系 |
| 原始字节是什么 | 静态分派 WireTap | 独立显式启用，单独限制保留量和访问权限 |

### 2.1 先划清协议逻辑和观察逻辑

[RtcpContext](../../servers/rtp/src/rtcp_context.rs) 和 [RtpParticipant](../../servers/rtp/src/participant.rs) 用 Observer 方法参与成员管理与收发统计。RTCP 报告依赖的状态直接由协议方法更新，明确本地收发方向与对端视角。用固定 RTP 序列验证生成的报告，不用可选观测是否安装决定协议行为。

外部观察只接收已完成的结果。当前工作区未找到 `with_observer` 的实际注册调用。迁移时检查 [SimpleStatistics](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/servers/rtp/src/simple_statistics.rs) 的有效统计能否归入领域 Probe，随后删除无消费者的动态列表和空钩子。将来有多个独立观察者时，按具体领域引入小接口，避免一个跨协议的巨型 trait。

[RTSP pre_response](../../servers/rtsp/src/obs/probes.rs) 按方法和响应状态推断会话状态，还可返回另一份响应。改为 Engine 提交后报告状态变化，最终响应生成后报告状态码。重复 SETUP、失败回滚、TEARDOWN 和轨道删除均读取真实状态。WebRTC 同样只报告引擎确认的 consent 时间，不能因又收到一个 ICE 报文就更新它。

### 2.2 一次业务操作只报告一次

以下是领域方法的接口示意。协议代码传递已有值，Probe 决定具体投影。逐包和逐帧统计不构造通用事件，不进入异步广播队列。

```rust
impl RtmpSessionProbe {
    fn on_publish_started(&self, key: &PublicationKey, now: Instant) {
        self.metrics.publish_started.increment(1);
        self.node.set_publication(key, now);
        self.events.emit(RtmpEvent::PublishStarted { key: key.clone() });
    }
}
```

| 事实 | 报告者与时点 | 投影 |
| --- | --- | --- |
| 发布成功 | 中心安装实际发布后 | 活跃数、发布节点、发布事件。协议侧的 Publish 确认只统计协议结果 |
| 帧进入队列 | 队列成功接收后 | 入队计数、队列深度、字节、最老年龄 |
| 消费预算耗尽 | 交付策略确定裁剪、恢复或终止时 | 按原因计丢弃，记录恢复起止。单帧不逐条发事件 |
| 协议处理完成 | Engine 接受或拒绝当前输入后 | 封装、解析及状态变化 |
| 传输接受字节 | Driver 收到写入结果时 | 按实际长度和方向计量，部分写只计成功部分 |
| HTTP 状态确定 | 最外层观察最终响应 | 每个请求一次。Body 单独统计首块、EOF、失败和提前释放 |
| 资源结束 | 唯一 Guard 完成结算时 | 终止原因、活跃数、持续时间、最后快照与结束事件 |

例如 [HTTP-FLV](../../servers/http/src/routes/httpflv.rs) 当前将订阅错误统一计为 404，[实际映射](../../servers/http/src/errors.rs) 还包含 400 和 500。[中心投递](../../streamcenter/src/stream_source/subscriber.rs) 的 `try_send` 只证明入队，须区分 Full 与 Closed。[TURN 转发](../../servers/turn/src/allocation.rs) 必须读取 send_to 的结果。[MoQ 接收](../../servers/moq/src/session/binding.rs) 和 [发送](../../servers/moq/src/session/egress.rs) 分方向维护速率、停顿和计数。传输层成功不能推导远端已解码或播放。

## 3. 实例身份与唯一结算

```rust
struct NodeInstanceId {
    runtime: RuntimeId,
    sequence: u64,
}

struct SessionTelemetry {
    guard: SessionGuard,
    probe: SessionProbe,
}
```

身份由业务所有者生成。`SessionId` 标识一次会话，`PublicationKey` 标识一次发布，`SubscriptionId` 在所属发布下标识一次订阅。`NodeInstanceId` 标识一次观测注册，运行实例变化时重新生成 RuntimeId。流名只作检索索引。将 [中心已有的 publication_id](../../streamcenter/src/stream_center.rs) 传给 [注册路径](../../streamcenter/src/obs/probes.rs)。节点和事件均携带精确关联，禁用观测时业务 ID 仍有效。

| 转换 | 所有者动作 | 必须保持 |
| --- | --- | --- |
| 创建 → Registered | 注册实例并初始化节点 | 可记录初始化失败，尚未增加活跃数 |
| Registered → Active | 业务资源建立后激活，登记起始时刻 | 活跃数只增加一次。连接已接受与媒体已开始分别定义 |
| Registered → Closed | 初始化失败或取消 | 不扣活跃数，不伪造成功开始 |
| Active → Closed | 消费 `finish(reason)` 或由 Drop 兜底 | 恰好一次扣减、冻结终态和尝试提交结束事件。后端失败不影响释放 |

`SessionGuard` 唯一且不可克隆。可克隆的 Probe 只有报告能力，不能关闭或重新激活资源。生命周期内部用一次性取走的状态统一显式关闭与 Drop。关闭时先封住新更新，迟到的 Probe 调用不得重新注册、修改归档或污染新实例。正常关闭允许冻结最终快照，异常 Drop 只保留最近一次有效快照、标记非正常结束并同步完成必要结算，不遍历全量拓扑、不等待 I/O。

当前 [RTMP](../../servers/rtmp/src/obs/probe.rs)、[WebRTC](../../servers/webrtc/src/obs/probes.rs) 在取走 Guard 前就扣减活跃数并发送事件，[基础 Guard](../../observability/src/introspect.rs) 的 Drop 只处理归档。可借鉴 [STUN](../../servers/stun/src/obs/probe.rs) 与 [TURN](../../servers/turn/src/obs/probe.rs) 的 Probe 和 Guard 分离，以及 [HTTP-FLV Body](../../servers/http/src/sessions/httpflv/session.rs) 的 Drop。应用于发布、订阅、各协议会话、长响应和 TURN Allocation，按独立资源分别定义激活点。

## 4. 指标、采样与查询成本

### 4.1 统一指标契约

保留 `metrics` 和 Prometheus exporter。公共指标集中定义，各 Probe 在建立时绑定句柄和有限标签，协议私有指标在各自模块登记。统一 [MoQ 直接调用 metrics 的路径](../../servers/moq/src/obs/probes.rs) 和其他协议的启用开关。表中名称为目标 Prometheus 暴露名，验收以实际抓取结果为准，避免 exporter 重复添加单位或后缀。

| 指标 | 类型 | 统计口径 |
| --- | --- | --- |
| `yams_sessions_active` | Gauge | 已激活且未结束的会话 |
| `yams_sessions_opened_total`、`yams_sessions_closed_total` | Counter | 成功激活和这些会话的结束。初始化失败独立统计 |
| `yams_session_duration_seconds` | Histogram | 激活至关闭的单调时长 |
| `yams_media_frames_received_total`、`yams_media_frames_enqueued_total` | Counter | 入口收帧与成功入队分开。一次接收可以对应多次订阅入队 |
| `yams_media_frames_dropped_total` | Counter | 按阶段与有限原因分类，避免同一层重复结算 |
| `yams_transport_bytes_written_total` | Counter | 按协议、方向和明确的传输边界统计 |
| `yams_delivery_queue_age_seconds`、`yams_delivery_recovery_seconds` | Histogram | 按周期采样最老积压年龄，按恢复完成记录耗时。失败恢复单独计结果 |

标签只使用受限枚举，例如协议、角色、方向、媒体类型、操作和原因。流名、会话 ID、发布 ID、地址、用户、请求 ID 进入经过批准的快照或事件，禁止作为指标标签。遵循 [Prometheus 命名与标签建议](https://prometheus.io/docs/practices/naming/)。告警依赖的累计计数独立于有损的事件保留和 Trace 采样。

[现有 LatencyWindow](../../observability/src/window.rs) 启用直方图时取累计分位数，关闭时取最近样本。分别定义累计、滚动窗口和相邻采样区间，在字段中明确时间或样本范围、单位、空闲衰减、误差和丢样。功能开关不能改变同名统计的定义。换桶由单一写者完成，确需多写者时验证并发切换不覆盖增量。

### 4.2 先判断是否采样

[中心](../../streamcenter/src/stream_source.rs) 先遍历所有订阅者取最大积压，随后再分发。[WebRTC](../../servers/webrtc/src/engine/mod.rs) 先构造 [simulcast 样本](../../servers/webrtc/src/engine/ingress.rs)，[MoQ](../../servers/moq/src/session.rs) 在部分事件批次强制采样。把检查放在遍历、分配、克隆和序列化之前，沿用 [ThrottledCell 的闭包方式](../../observability/src/cell.rs)。

```rust
probe.sample_if_due(now, || build_track_snapshot(&engine));
```

首次激活、单调周期到期、重要拓扑变化和正常关闭前触发采样。连续拓扑变化可标记脏状态，在同一轮合并。每轨一次读取，多项投影复用。静默连接靠定时器推进，不能依赖下一帧。禁用时跳过昂贵闭包，未到期时不增加一次全表扫描。CPU 和 RSS 在启用后由运行时周期采样，抓取指标无需 Studio 先访问 [系统查询接口](../../servers/http/src/routes/observability/system.rs)。

### 4.3 注册表和快照

保留 [Introspectable](../../observability/src/introspect.rs) 的关联快照类型。注册表以实例为主键，按资源键维护二级索引。活跃到归档在一次短临界区内完成。同一查询视图中每个实例只出现一次。归档有条数与字节上限，不搬走同名节点的事件桶。

列表只返回分页摘要。锁内选择授权范围内的一页轻量引用和版本，锁外构造详细快照、排序及序列化。详情按实例取，附 `sampled_at`、版本和可用状态。读取期间对象关闭时返回带版本的已取视图或明确的失效结果，不按名称改读后继实例。分离 [拓扑详情](../../streamcenter/src/obs/models.rs) 与事件查询，序列化失败须可区分于空结果。

## 5. 事件、回放和 Studio

### 业务事件的交付边界

[media-events](../../media-events/src/lib.rs) 定义纯数据契约，包含当前值、版本和已提交的变化。状态由实际资源所有者更新。关闭观测、关闭某个消费者或其队列满载均不改变版本推进、注册、交付、释放与错误结果。

已有串行目录在修改成功后通过 [Reporter::commit](../../media-event-dispatch/src/reporter.rs) 推进局部版本。需要跨任务读取的最新值使用 [StateWriter](../../media-event-dispatch/src/state.rs)。写方在同一次同步操作中更新值和版本，释放写锁后用提交结果投递事件，再处理下一次变化。读方取得自有的 `Versioned<T>`，不能持有写方的锁或调用业务控制。Relay 私有计数更新可以唤醒本地等待者，只有公开投影变化才推进事件版本。

- 宿主在启动时使用 [Dispatch](../../media-event-dispatch/src/lib.rs) 注册各消费者自备的有界队列和感兴趣的事件类别，完成装配后分发表只读。生产者无需判定开关或等待订阅方。只有存在可接收的队列时才构建事件，多方接收时共享同一份不可变事件。
- 每个消费者独立处理缓存、重试、持久化和游标。`Dispatch::register` 的单接收方队列满时仅该注册丢失当前事件，独立的 `DeliveryLoss` 唤醒消费者并累计未确认的丢失数。即使最后一条下线事件丢失也能感知。接收端关闭后该路停止投递。
- [节点 HTTP 接口](12-stream-relay-and-clustering.md#65-节点状态与-agent) 通过 `Reporter::attach_live` 注册自己创建的有界广播发送端，接收所有业务事件。已有 Reporter 副本的路由不变。每个 watch 只读订阅后的事实，收到 `Lagged` 即终止本次同步。缓存大小、慢读者处理和恢复都由 HTTP 负责，关闭运行观测不影响该接口。
- 消费者按资源所有者的提交顺序接收。跨所有者没有全局顺序，使用完整发布代次、Relay 版本与尝试身份关联。状态型消费者检测到缺口后应丢弃过期增量、与权威状态重新对账并检查期间是否再次丢失。精确的快照与增量衔接、断线恢复和外部传输契约由对应消费者实现。
- 首次同步时先注册队列，再读取[发布目录和单流状态](01-stream-ownership.md#44-从中心读取已提交状态)、[任务目录和宿主状态](12-stream-relay-and-clustering.md#进程内的任务事件)。按服务实例、目录或资源代次分别记录读取位置，忽略同一作用域内已被快照覆盖的事件。完整发布键失效后丢弃对应的所有子状态。局部版本只适用于该作用域。订阅部分事件类别时，跳号也可能来自未订阅的类别。
- 检测到 `DeliveryLoss` 时先确认已有丢失，保留登记并重读权威状态，再检查读取期间是否发生新丢失。查询过载或恢复期间再次丢失时继续标记视图不完整。版本饱和时不再按相等判重，重新读取。整个过程只能恢复当前状态，不能还原期间出现又消失的资源。
- 以下事件日志、保留窗口和 SSE 游标属于可观测性对外投影。进程内分发没有共享日志、重放、游标或后台任务。

### 5.1 一个提交顺序

当前 [obs_event!](../../observability/src/macros.rs) 经全局 tracing Layer 回收事件。[二进制入口](../../src/media_server.rs) 安装了 Layer，[嵌入入口](../../yam_server/src/lib.rs) 的 `app_run` 丢弃了它。改为领域 Probe 直接向所属 Hub 的 EventSink 提交脱敏事件，日志和 Trace 只接收单向投影。多个应用实例的事件互相隔离。

各领域拥有自己的事件类型，例如 Published、SubscriberJoined、SubscriberLeft 和 Unpublished。跨边界前映射成经过审查的事件种类和有限字段。统一信封包含运行实例、提交序号、显示时间、级别、领域、种类、可选节点实例和资源关联。时长用单调时间，墙钟只负责展示。字段显式选择，限制单条字节数。禁止把原始 URL、令牌、SDP、密钥或任意 Debug 字符串带入管理 API、归档和外部导出。

1. 每个 Hub 维护一份按条数和字节限制的内存环。分配序号与追加在同一次提交中完成，记录提交后不可变。节点索引只引用仍在环中的实例记录，历史保留期对所有查询一致。需要持久化审计时另设可靠存储。
2. 提交后发布最新游标，保证通知水位单调递增。用 [Tokio watch](https://docs.rs/tokio/latest/tokio/sync/watch/index.html) 合并唤醒。读者先订阅，标记当前通知已读，再查日志。只在读完本轮可见记录后等待新的通知。提交发生在检查与等待之间时，未读通知必须让等待立即完成。不得持有 watch 借用跨越网络写入。
3. 突发聚合按事件种类、级别、资源实例、动作、结果和安全分类分组。尚无节点时使用已验证的目标范围，不能安全区分则不合并。首条立即提交，窗口关闭后有重复才追加一条独立汇总。窗口与分组数均有界，安静时也能结算。
4. 分别统计源事实、聚合抑制、限流丢弃、存储淘汰和订阅缺口。过载时允许丢诊断数据，不能阻塞业务。观测自身的故障统计不再递归产生同一事件。

### 5.2 回放契约

游标在服务内包含 `(RuntimeId, seq)`，对外编码为字符串，避免 JavaScript 精度损失。按目标、身份、授权范围与过滤条件隔离。受限视图使用不透露全局活动量的游标，外部提交的游标不能充当授权证明。先授权并固定有效过滤范围，再分页和选择字段。

| 操作 | 语义 | 已提交 1 至 500 时，无过滤示例 |
| --- | --- | --- |
| `tail(200)` | 首次取最近 N 条，按升序输出，连同一致的扫描水位交付 | 301 至 500 |
| `after(100, 200)` | 从游标之后取最早 N 条，返回下一扫描位置和是否仍有后续 | 101 至 300 |
| `after(300, 200)` | 继续追赶，直到水位 | 301 至 500 |
| `Gap` | 所需区间已被淘汰，不能证明完整性 | 告知缺口，显式重新取 tail |
| `Reset` | 实例变更或查询范围变化使原游标失效 | 清空旧视图，按新范围初始化 |

分页游标只越过已经交付或已确定被过滤的记录。受限查询可以跳号，空批次也可带扫描进度。SSE 首选用同一条连接交付首批、后续批次和新游标。只有整个批次成功应用后客户端才持久推进该视图的游标。传输中断允许重复交付，按实例和事件 ID 去重。若逐条发送，首条不得提前携带整页末尾的确认位置。慢客户端只保留有限在途数据，落后时重新查环，超过保留范围明确报告缺口。

[REST 和 SSE](../../servers/http/src/routes/observability/events.rs) 共用一套读取实现。使用带 Authorization 的 fetch 流，401、403、离线与重置分别处理。长响应持有 Topic 05 的独立许可和授权期限。权限失效立即结束。目标修改、删除、切换身份或查询时取消旧请求，用视图代次拒绝晚到结果。重连失败不能用空历史覆盖已经应用的记录。[Studio 里程碑](../../studio/src/components/shared/milestones/builders.ts) 使用精确的资源关联，删除字符串包含匹配。显示层可倒序排列，消费顺序始终按提交序号。

## 6. Trace、导出和原始采集

[OTLP Layer](../../observability/src/otlp/layer.rs) 用流名和两秒窗口推测代次，生成固定 500 微秒的根 Span，缺少时长的事件默认 350 微秒。[Exporter](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/observability/src/otlp/exporter.rs) 手写 HTTP，未完整处理 TLS、响应状态和写入失败。替换为 `tracing`、[tracing-opentelemetry](https://docs.rs/tracing-opentelemetry/latest/tracing_opentelemetry/)、OpenTelemetry SDK 和 OTLP 导出器，保留按功能启用。

| 场景 | 表达 |
| --- | --- |
| WHIP POST、鉴权、协商、中心注册 | 实际开始与结束的 Span，存在调用关系时用父子层级 |
| ICE 状态变化、瞬时拒绝 | 当前 Span 的 Event，或独立结构化日志。需要进入 Studio 的事件单独提交 |
| 多次订阅关联同一发布 | 通过 PublicationKey 检索，存在真实 SpanContext 时用 Link 表示跨请求因果 |
| 长期媒体传输 | 窗口统计和指标，必要时跟踪一个有起止的采样操作 |

遵循 [OpenTelemetry Trace API](https://opentelemetry.io/docs/specs/otel/trace/api/)。删除按名称生成追踪 ID、虚构时长和手写 OTLP 模型。运行时拥有[批处理与关闭](https://docs.rs/opentelemetry_sdk/latest/opentelemetry_sdk/trace/struct.BatchSpanProcessor.html)，配置队列、批次、导出期限和有限排空，记录超时、拒绝和丢弃。阻塞式关闭移出异步执行线程。

[WireTap](../../clients/utils/src/tap.rs) 保留泛型和 `T::ENABLED`。普通会话使用 NoopTap，原始报文采集需显式选择，密钥导出另行授权。事件保留精确字节及帧关联，禁止流入公共事件或 OTLP。MemoryTap 限于测试。迁移 FuturesChannelTap 的使用者到有条数与字节上限的实现，再删除无界入口。完整采集遵循 [CaptureWriter](../../analyzer/live/src/capture.rs) 的前缀语义，到达限制时停止、保留已采前缀、报告截断。不能静默缺包后仍报告完整成功。

## 7. 模块归属与实施顺序

在 [observability](../../observability/src/lib.rs) 内分离运行时、指标、快照、事件、Trace、CPU 模块。`TelemetryRuntime` 由应用或宿主拥有，负责初始化、进程 Recorder、定时器、导出与关停。`ObservabilityHub` 按应用实例提供注册、提交和读取能力。进程指标聚合范围显式说明，禁止给只获实例权限的调用方返回进程总量。能力状态区分编译支持、配置启用、正在运行和故障。[当前 render_prometheus](../../observability/src/hub.rs) 的安装副作用移回启动阶段。noop 和查询不得安装全局组件。协议拥有自己的 Probe、事件类型、状态投影和专有指标，按实际规模组织文件。

| 阶段 | 优先级 | 验收条件 |
| --- | --- | --- |
| 06-A | P0 | 同名快速重发、不同 kind 同名、旧 Guard 晚关、新旧实例并发查询均不串数据。禁用观测不改变业务 ID |
| 06-B | P0 | 初始化失败、显式结束、双重调用、abort、Body 提前释放、Probe 晚到，活跃数与终止事件都只结算一次 |
| 06-C | P0 | 复跑第 1 节四组输入。增加中途断线、窗口汇总、过滤空页、写入与订阅交错、慢读者、驱逐和重启，保证有序恢复或明确缺口 |
| 06-D | P0 | Studio 验证历史晚到、换服务器、权限缩小、过期和重连。REST、SSE、详情与里程碑投影一致，敏感字段不可见 |
| 06-E | P0 | 对照部分写、发送失败、队列满与关闭、HTTP 多种结果、双向流和恢复失败，验证实际指标与终态。两种直方图配置统计范围相同 |
| 06-F | P1 | 移除 RTSP 推断状态的钩子，校验轨道清理与已提交状态一致。关闭外部观察后 RTP 和 RTCP 协议输出相同 |
| 06-G | P1 | 未采样帧额外全表扫描为零。慢快照不阻塞注册，分页有上限。覆盖静默源、最后状态及多订阅压测 |
| 06-H | P1 | 二进制与嵌入入口行为一致，两 Hub 事件隔离，noop 无副作用。仅抓取指标也能看到周期更新的 CPU 和 RSS |
| 06-I | P1 | 用本地收集端验证真实耗时、跨请求关联、导出拒绝、超时、队列饱和与关停尾批。移除旧导出实现 |
| 06-J | P1 | 验证 NoopTap 不构造报文、密钥单独启用、字节准确、慢消费者容量上限和前缀截断报告 |

扩展 [观测单测](../../observability/src/tests.rs)、[SSE 测试](../../servers/http/src/routes/observability/mod.rs)、[HTTP 停服测试](../../servers/http/src/server.rs) 和 [WebRTC 拓扑端到端测试](../../yam_server/tests/whip_whep_e2e.rs)。验收以业务输出、真实 HTTP 流和独立消费端为准。
