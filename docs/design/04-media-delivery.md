# Topic 04 · MediaSink、媒体交付、背压与取消

**状态**　在工作分支实现，待评审。[实时队列](../../media-core/src/delivery.rs) 按帧数、字节数与时间限制积压，在可解码边界恢复。[有序交付](../../clients/utils/src/sink/driver.rs) 保留完整前缀并显式报告过载。

本机调试构建的[混合测试](../../streamcenter/tests/timeline.rs)中，4 个正常订阅收到全部 3,840 个合成样本。8 个停读订阅的积压峰值为 168 帧、8,373,641 字节、617 ms。正常读延迟 p99 为 19.8 ms，双源查询 p99 为 13.4 ms，峰值 RSS 约 40 MiB。并行编译会影响结果，生产预算需结合实际网络与码率复测。

第 1 节保留重构前基线 `f6c3332` 的问题与复现条件。后文的接口草图和验收计划用于对照实现。发布与订阅的所有权遵循 [Topic 01](01-stream-ownership.md)，有效轨道和回放意图来自 [Topic 02](02-request-context.md)，预算按 [Topic 03](03-construction-and-validation.md) 受检构造。

**决策**　用 Stream 和 Sink 表达消费边界，用交付策略决定等待、裁剪或终止，用状态机保证视频可以重新解码。每个队列有明确的容量、恢复责任人和退出原因。慢消费者只影响自己的订阅。替换接口时同步迁移使用者和测试，直接删除旧包装与重复算法。

## 1. 现状与风险

| 基线实现 | 需要解决的问题 |
| --- | --- |
| [发布队列](../../streamcenter/src/stream_center.rs) 上限为 256 帧，[每个订阅](../../streamcenter/src/stream_center/requests.rs) 上限为 100000 帧 | 上限只计帧数。每秒 80 帧时，后者允许约 21 分钟的积压。这个上限不代表已预先分配相应内存 |
| [订阅分发](../../streamcenter/src/stream_source/subscriber.rs) 将 `try_send` 失败合并，[源](../../streamcenter/src/stream_source.rs) 移除对应订阅 | 满队列与接收端关闭无法区分。消费者可能在读完大量旧数据后只得到 EOF |
| [注册时回放](../../streamcenter/src/stream_source/replay.rs) 先将快照内容写入实时队列，之后才交付接收端 | 单独缩小容量会使超过队列长度的回放在注册时失败 |
| [WHEP](../../servers/webrtc/src/session.rs) 和 [MoQ](../../servers/moq/src/session/egress.rs) 都在积压超过 180 帧后额外扫描至多 2048 帧 | 两份追帧逻辑逐渐分化。MoQ 同源共享订阅时，视频关键帧可能裁掉音频别名仍需要的数据 |
| [客户端接口](../../clients/utils/src/sink.rs) 只提供异步 `send_frame` | 四条拉流路径会在协议循环内等待消费。部分路径将任意写入失败作为正常退出 |
| [GOP 缓存](../../streamcenter/src/gop.rs) 依据视频 DTS 和帧数淘汰 | 纯音频没有有效的视频时间跨度，长 GOP、大帧、多个 RID 也需要字节预算 |

## 2. 所有权与数据流

```mermaid
flowchart LR
    A[协议发布端] --> B[Publication]
    B --> C[StreamSource]
    C --> D[Timeline 与 GOP 缓存]
    D --> E[注册时冻结 ReplayCursor]
    C --> F[每订阅有界实时队列]
    E --> G[Subscription]
    F --> G
    G --> H[协议封装与传输]
    I[协议拉流客户端] --> J[DeliveryDriver]
    J --> K[Sink]
    K --> L[播放器或采集器]
    K --> M[PublicationSink]
    M --> B
```

中心负责从同一发布向各订阅分发。接收端拥有回放游标、实时读取权和唯一注销责任。客户端 Driver 负责解封装后到最终消费者的交付。一个积压点只执行一份恢复策略。已封装的协议字节、RTP 包和 MoQ Group 由传输层处理，不能在通用帧队列中随意截断。

### 2.1 订阅读端

```rust
struct Subscription {
    replay: ReplayCursor,
    live: LiveReceiver,
    registration: SubscriptionGuard,
}

impl Stream for Subscription {
    type Item = Result<MediaFrame, SubscriptionError>;
    // poll_next 与 recv、recv_many、try_recv 共享读取状态
}
```

`recv().await` 返回 `Result<Option<MediaFrame>, SubscriptionError>`。正常排空后返回 `Ok(None)`。异常结束报告一次错误，后续读取结束。批量读取已经取得帧时先返回这批帧，下一次读取再报告终止原因。`try_recv` 还要区分暂时无数据和结束。终止状态独立保存，队列满时仍能通知接收端。取消一次等待读取不得消耗尚未交付的帧。

### 2.2 客户端写端

拉流使用 [futures::Sink](https://docs.rs/futures/latest/futures/sink/trait.Sink.html) 接受 `SequencedMediaFrame`，保留会话帧序号、接收时间及与 WireTap 的关联。删除平行的 `MediaSink::send_frame` 契约。Driver 可以固定持有 Sink 或其借用，只有跨任务时才需要相应的生命周期约束。

| 消费方 | 接入方式 |
| --- | --- |
| Tokio 有界通道 | [PollSender](https://docs.rs/tokio-util/latest/tokio_util/sync/struct.PollSender.html) 加显式帧转换 |
| Futures 有界通道 | 原生 Sink，保留完整帧信封 |
| 转推到中心 | 应用组装层提供 `PublicationSink`，持有发布写入能力。客户端工具不依赖 Stream Center |
| 采集与录制 | 显式选用 Ordered。达到限制保留完整前缀并报告截断。原始采集继续走 WireTap，尊重 [CaptureWriter](../../analyzer/live/src/capture.rs) 现有的 FLV 关联语义 |
| 自定义异步回调 | 用 `sink::unfold` 保存一次在途操作，适配器负责定义完成和取消的含义 |

## 3. 预算与策略

```rust
struct QueueLimits {
    max_frames: NonZeroUsize,
    max_bytes: NonZeroUsize,
    max_age: Duration,
}

enum DeliveryPolicy {
    Ordered { limits: QueueLimits, stall_timeout: Duration },
    Live { limits: QueueLimits, recovery_timeout: Duration },
}
```

所有时限必须为正。帧数和字节是硬上限，最老排队年龄到期必须唤醒处理，即使没有新帧。每一阶段用本地单调时钟记录 `queued_at`，不能依赖 DTS、PTS 或回放时重置的媒体接收时间。重试和移动队列内部条目不能延长原期限。

[MediaFrame::payload_bytes_len](../../media-core/src/lib.rs) 当前只统计音视频载荷。增加统一的 `retained_bytes` 估算，覆盖配置、元数据和分片开销。各消费者按持有的逻辑数据计费，共享的底层内存另行统计。计入保留的头部、待提交批次和在途帧，Sink 已接管的缓冲拥有独立上限。单帧或必需的恢复批次本身超过硬上限时立即返回明确错误，避免永远等待空间。

| 策略 | 使用场景 | 达到限制后的行为 |
| --- | --- | --- |
| Ordered | 采集、录制、要求完整回放的转发 | 可暂停的生产者等待容量，仍推进控制和超时。在不能阻塞的共享源上，超出可保留范围只终止该消费者，报告过载与最后保留位置。不得静默跳帧 |
| Live | 以播放时效为目标的拉流和订阅 | 丢弃过时的可替换数据，按有效轨道寻找可解码位置。无法在期限内恢复时结束该消费者 |

有序交付保证本地接受的数据不被静默裁剪，网络本身的丢失另行记录。发布入口、GOP 缓存、回放引用、实时队列、探测暂存和协议写缓冲分别设预算。全局及每个发布还要限制所有 RID 与订阅合计持有的缓存。默认值通过码率、帧率、GOP 长度和并发订阅压测确定。

## 4. 回放与直播交接

1. 源在混流排序后为每个发布代次内的输出分配单调序号。与客户端的 `frame_seq` 分开。相同 DTS 也能明确区分前后。
2. 在源串行执行的一次注册中检查 Topic 01 的代次和协商版本，固定有效轨道、RID、配置、元数据、回放范围和截止序号 N。冻结不可变 GOP 切片，当前未结束的 GOP 只取截至 N 的前缀。登记接收 N 之后匹配帧的实时队列。期间不等待消费者。
3. `ReplayCursor` 按需生成头部与回放，沿用选中 RID 的关键帧起点与共享音频的 DTS 交织规则。实时端接续游标结束时的解码状态。`LiveOnly` 也提供必要配置并等待可解码的视频起点。
4. 回放不占实时队列容量，引用仍计入预算并在读完、取消或失败后释放。完整回放无法兑现时返回 `ReplayTooLarge`，不留下注册。回放期间实时积压超限时，Ordered 明确报错，允许追帧的 Live 可放弃剩余历史并从有效边界恢复，记录跳过范围。
5. 源与接收端共享本次订阅的交付状态。Live 裁剪时同步标记旧游标失效，发布新的恢复位置并唤醒读端。每次提交回放帧前核对该标记，检查和取帧与裁剪操作串行化。失效时释放剩余引用，转到恢复位置或报告异常。已经交给下游的帧不撤回，正常 EOF 不使游标失效。
6. 回放淘汰与活跃解码状态分离。纯音频按自身媒体时间、帧数和字节滚动淘汰。缓存中的历史关键帧被移除不能打断正在正常播放的订阅。
7. VVC 画面可以引用早先访问单元末尾的参数集（suffix APS）。仅更新 APS 时保留已有 GOP，回放按画面当时的配置交付。若起始画面引用的参数已被淘汰，Ordered 在登记前返回 `MissingVideoDependency`，Live 从仍可独立解码的 GOP 开始，或等待新的随机访问点。保留的参数集计入字节预算，切层和基础配置变更时重建依赖状态。

源向每位订阅者执行同步 `offer`，区分已接受、恢复中、接收端关闭和过载终止。源绝不等待某一位订阅者释放空间。Ordered 可使用有界通道，Live 需要支持整体裁剪的有界队列和读端唤醒。队列访问只做有限的数据操作，禁止在锁内执行协议代码、回调或异步等待。关闭、注册唤醒和检查队列之间不能丢失通知。

## 5. 直播恢复与反馈

在 `media-core` 设同步的 `LiveBacklog`，用调用方提供的时间、轨道、RID 和配置版本做决策。返回保留、丢弃、等待关键帧、请求反馈或终止等结果。I/O 与订阅关系由上层处理。

```mermaid
stateDiagram-v2
    [*] --> WaitingForKeyframe
    WaitingForKeyframe --> Streaming: 配置和关键帧同批就绪
    Streaming --> CatchingUp: 超出预算
    CatchingUp --> Streaming: 找到有效恢复点
    CatchingUp --> WaitingForKeyframe: 缺少恢复点
    Streaming --> WaitingForKeyframe: 解码配置改变
    WaitingForKeyframe --> Closed: 恢复超时
    Streaming --> Closed: 结束
    CatchingUp --> Closed: 取消
```

- 视频恢复按发布代次、RID 和解码配置版本隔离。选择最新且仍有完整依赖的关键帧，保留匹配的配置和有效元数据。找不到恢复点时跳过依赖帧，等待下一关键帧。收到新配置时淘汰旧版本的候选帧。
- [切层](../../streamcenter/src/stream_source/simulcast.rs) 在原层仍有效时保持原层播放。新配置和关键帧整体检查容量、整体入队后才提交活跃 RID 和切换指标。队列内部的原子入队不等于网络原子送达。
- 音频有独立的保留窗口。音视频同时播放时按恢复点对齐，避免破坏交织顺序。纯音频不等待视频，也不请求视频关键帧。MoQ 按实际活跃别名判断消费需求，共享打包前不得用视频恢复规则裁掉独立音频所需数据。历史 FETCH 的范围单独处理。
- 源按发布和 RID 合并关键帧请求。`Idle → Pending → CoolingDown` 只在控制请求成功投递后开始冷却。队列满时保留一条待发请求，容量恢复或期限到达时再处理。收到匹配关键帧即清除过时请求。不支持反馈的协议不重复投递，旧代请求不得迁移到新发布。

## 6. 发布与协议驱动

`Publication::try_send` 成功表示进入本地队列。失败时区分 `Full(frame)`、`Closed(frame)` 和 `FrameTooLarge(frame)`，把未接收的帧还给调用方。可以等待的路径先保有帧，等待 [发送许可](https://docs.rs/tokio/latest/tokio/sync/mpsc/struct.Sender.html#method.reserve) 后同步提交，避免取消等待时丢帧。等待仍受期限和会话取消约束。

发送许可只在驱动内部短暂持有，拿到后必须同步提交或释放，不能跨下一次等待。停源先关闭入口，阻止新增许可。已有许可提交的帧仍属于该代，必须一起排空。使用 [Receiver::recv](https://docs.rs/tokio/latest/tokio/sync/mpsc/struct.Receiver.html#method.recv) 直到返回 `None`，再刷新 MixQueue 并确认关闭。当前 `try_recv` 读到暂时为空时还不能证明所有许可均已归还。

| 协议 | 入口与出口的目标行为 |
| --- | --- |
| [RTMP 发布](../../servers/rtmp/src/session/binding.rs) 与 [会话](../../servers/rtmp/src/session.rs) | 等待容量时暂停继续积累媒体，仍响应取消、超时和写入。按帧数、字节和写水位限制每轮工作，正常结束限时刷新 |
| [RTSP](../../servers/rtsp/src/session.rs) | TCP 交织媒体与控制共用连接，受控读取并限制暂存。UDP 无法反压发送者，超限按媒体策略处理。保留 RTP/RTCP 与逐轨语义 |
| [WHIP / WHEP](../../servers/webrtc/src/session.rs) | 初始 Opus 配置和后续帧都必须处理投递结果。实时入口保护配置和恢复点。移除重复追帧，保留 [WebRTC 写队列](../../proto/webrtc/src/transport/outbound.rs) 的控制容量和截止时间 |
| [MoQ 发布](../../servers/moq/src/session/ingest.rs) 与 [播放](../../servers/moq/src/session/egress.rs) | 等待媒体容量不能停掉 QUIC 驱动，发布关闭结束对应绑定。保留 Track、Group、别名、FETCH、FIN 与 Reset。会话路由区分过载和关闭 |
| [HTTP-FLV](../../servers/http/src/sessions/httpflv/session.rs) | 继续由 Body 按需轮询并拥有订阅。限制每轮工作。首个有效媒体和最老未刷新数据的期限都应唤醒[封装输出](../../servers/http/src/sessions/httpflv/engine.rs)。封装错误通过 Body 报告，正常 EOF 刷新尾部 |

## 7. 客户端驱动与取消

用 [WHEP Playback](../../clients/webrtc/src/client/playback.rs) 中独立保存的在途写入作为起点，替换 [HTTP-FLV](../../clients/httpflv/src/client.rs)、[RTMP](../../clients/rtmp/src/client.rs)、[RTSP](../../clients/rtsp/src/client/session.rs) 和 [MoQ](../../clients/moq/src/client.rs) 到处直接等待 Sink 的调用。

1. `DeliveryDriver<S>` 持有固定的 Sink、预算、积压状态、终止原因和计数。短期的 `progress()` 只轮询进度。等待就绪时帧留在队列，`poll_ready` 成功后才取出并立即调用一次 `start_send`。转移所有权后不重试该帧。
2. 即使暂时没有下一帧，也要推进 `poll_flush`。每轮交付有上限，网络、控制、定时器和取消并行推进。取消不会撤回已经提交的外部操作。正常结束限时刷新，拥有 Sink 时再关闭它，借用的 Sink 只刷新。
3. 会话拥有 [CancellationToken](https://docs.rs/tokio-util/latest/tokio_util/sync/struct.CancellationToken.html) 与清理责任。上层停服向下取消，单个会话退出不影响同级。显式停止和所有者释放不需要反馈队列空位。普通反馈通道关闭只停止反馈。删除只为转发停止命令而启动的任务。
4. 从 DNS、握手、鉴权、初始探测到排空都响应取消。[RTSP](../../clients/rtsp/src/client/publication.rs) 和 [WHIP](../../clients/webrtc/src/client/publication.rs) 从开始探测即限制总时长、帧数和字节数。首条轨道出现后的伴随轨道等待窗口不能重置总期限。

| 原因 | 结果及清理 |
| --- | --- |
| 正常 EOF | 停止接收新数据，排空保留内容，完成协议收尾，返回 `EndOfStream` |
| 显式停止、所有者释放 | 终止尚未提交的媒体等待。驱动仍可运行时限时执行 TEARDOWN、DELETE 等清理。Drop 只负责非阻塞释放，正常停止报告 `Stopped` |
| 消费者正常关闭 | 停止上游工作并释放订阅，报告 `ConsumerClosed` |
| Sink 失败、过载、恢复或排空超时 | 保留具体错误与来源，执行同一清理路径。不得把超时或采集截断当成成功。清理失败不能覆盖原始错误 |

## 8. 归属与验收

`media-core` 保持无运行时依赖。客户端交付驱动与适配器放在 `client-utils` 的媒体功能内。中心拥有回放、实时队列和反馈合并。协议保留独有的传输行为。[Topic 06](06-observability.md) 细化队列深度、最老年龄、丢弃原因、恢复耗时与终止原因，[Topic 07](07-protocol-engine-and-driver.md) 负责网络驱动与写入调度，[Topic 08](08-typed-command-services.md) 负责内部命令容量。

| 阶段 | 优先级 | 验收条件 |
| --- | --- | --- |
| 04-A | P0 | 预算覆盖帧、字节、单调时间、超大帧、配置和元数据。用可控时钟验证无新帧时仍触发期限 |
| 04-B | P0 | 所有发布入口区分队列满、超限与关闭。WHIP 配置投递失败可见。用屏障覆盖持有许可时停源，分别验证提交和放弃许可后正确排空 |
| 04-C | P0 | 将 [WHEP 阻塞写测试](../../clients/webrtc/tests/webrtc_server_e2e/backpressure.rs) 推广到五种客户端。多次唤醒不重复交付，Stop 不等 Sink，失败不被吞掉 |
| 04-D | P0 | 扩展[时间线测试](../../streamcenter/tests/timeline.rs)。回放大于实时容量、同 DTS 跨边界、回放中追帧使旧游标失效、静默源取消、新旧发布交替、快慢订阅并存均正确 |
| 04-E | P0 | 验证无关键帧、配置替换、跨批切层、纯音频、多 RID 和 MoQ 独立音频别名。裁剪后首个输出视频可解码 |
| 04-F | P1 | 多订阅者同时请求同一 RID 时合并。队列满后可重试，成功后才限频，关键帧到达取消旧请求 |
| 04-G | P1 | 无首帧、连续无效探测输入、控制队列满、建会取消、尾部排空超时均有限退出，资源只释放一次 |
| 04-H | P1 | HTTP-FLV 低频音频可及时刷新。RTMP/RTSP 慢写期间控制和超时仍有进展。MoQ 过载与停服可区分，观测区分入队和真实传输 |
| 04-I | P1 | 删除旧接口和重复裁剪。用并发与慢消费者压测确定默认预算，记录峰值内存、排队年龄、正常订阅延迟和恢复耗时。不得牺牲采集前缀完整性 |
