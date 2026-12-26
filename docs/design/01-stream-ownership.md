# Topic 01 · 资源所有权、发布订阅与协商版本

**状态**　01-A 至 01-F 已在工作分支实现，待评审。第 1 节记录合并提交 `f6c3332` 的问题。媒体队列预算和回放游标归 [Topic 04](04-media-delivery.md)，命令容量和 WebRTC 建会结果的领取确认归 [Topic 08](08-typed-command-services.md)。

**核心约束**　流名可以复用。一次发布、一次订阅和一份协商结果都只属于特定的发布代次。旧会话的迟到请求不能关闭、控制或订阅同名的新发布。

**设计原则**　不承担历史 API、参数或实现的兼容义务。以领域约束、协议语义和当前使用场景决定接口。替换接口时一起改调用方和测试，不增设过渡包装。协议规定的行为和仍有实际用途的能力各自说明理由。

本文覆盖 Stream Center 和 RTMP、RTSP、HTTP-FLV、WHIP/WHEP、MoQ 的接入边界。请求参数和凭据见 [Topic 02](02-request-context.md)，媒体交付、背压与取消见 [Topic 04](04-media-delivery.md)，内部请求排队、容量与任务监督见 [Topic 08](08-typed-command-services.md)。

## 1. 为什么需要这个契约

以 `live/test` 为例。A 发布 H.264，播放器按 A 的配置完成 DESCRIBE 和 SETUP。A 退出后，B 以同名发布。此时有两个互相独立的风险。

1. A 的 TEARDOWN 晚到。基线的显式 Unpublish 仅凭流名删除注册，可能关闭 B。即便 B 也发布 H.264，这条命令仍属于 A。
2. 播放器按旧 SDP 发起 PLAY。若只按流名订阅，它会收到 B 的媒体。即便 A 从未退出，同一轨道更换解码配置也可能使旧 SDP 失效。

| 基线实现 | 已有保障 | 缺口 |
| --- | --- | --- |
| [中心注册与结束通知](../../streamcenter/src/stream_center.rs) | `SourceEnded` 校验 `publication_id`，停源时等待任务结束 | 显式 Unpublish 只按名称删除，发布者只得到两条通道 |
| [订阅请求与清理](../../streamcenter/src/stream_center/requests.rs) 和 [MediaReceiver](../../streamcenter/src/events.rs) | 回复在途取消可自动退订，拥塞时保留清理通道 | 订阅身份、版本、反向控制和接收端可以拆开 |
| [媒体视图与回放](../../streamcenter/src/stream_source/replay.rs) | 同一视图提供配置、回放和快照 | Describe 取主层却未返回实际 RID，Subscribe 可重新选层 |
| [RTSP 控制](../../servers/rtsp/src/session/control.rs) | 可建立逐轨传输和 SDP | PLAY 未绑定描述代次，首轨 SETUP 可能在 UDP 绑定或建轨失败前已发布 |
| [WHEP 建会](../../servers/webrtc/src/server/opening.rs) | 比较代次、已协商轨道和首个配置 | 比较发生在注册和回放之后 |

## 2. 谁拥有资源

采用 Rust 所有权与 RAII 管理释放责任。用发布代次区分同名资源，用乐观并发控制校验协商结果。初始化分为准备和提交两步。

| 对象 | 所有者与有效范围 | 可否复制或克隆 |
| --- | --- | --- |
| `StreamIdentifier` | 由 app 和流名组成，用于查找逻辑流 | 可以 |
| `PublicationId(Uuid)` | 每次发布由中心生成，重发必须换 ID | 可以 |
| `PublicationKey` | `StreamIdentifier` 与 `PublicationId` 的组合，精确定位一次发布 | 可以 |
| `SubscriptionId(Uuid)` | 在所属发布下标识一次订阅，操作时同时携带 `PublicationKey` | 可以 |
| `TrackRevision(u64)` | 仅在同一发布、轨道和 RID 内可比较 | 可以 |
| `SessionId` | 协议层维护，可跨多个先后发生的发布或订阅 | 由协议决定 |
| `StreamCenterHandle` | 访问服务，隐藏内部事件、队列和应答通道 | 可以 |
| `Publication`、`Subscription` | 协议角色或响应体持有，移动对象即转移清理责任 | 禁止 |

ID 使用不同的 Rust 新类型。身份可以用于查询和校验，关闭权只随资源对象转移。若以后需要管理端踢流，使用单独授权的操作，并提供预期发布代次。

## 3. 对外接口

协议通过 `StreamCenter::handle()` 获取 [StreamCenterHandle](../../streamcenter/src/stream_center/handle.rs)。[发布与订阅对象](../../streamcenter/src/events/ownership.rs) 持有通道和清理责任。内部仍沿用注册表与每个 `StreamSource` 独占状态的模型。下面是两个独立会话的调用示例。

发布会话持有写入能力，正常结束时等待中心确认。

```rust
let publication = center.publish(publish_request).await?;
publication.send(frame).await?;
publication.close().await?;
```

需要协商的播放会话从描述中生成订阅条件。以下以 RTSP 为例，`audio` 和 `video` 来自已成功 SETUP 的轨道，`options` 是 [Topic 02](02-request-context.md) 的播放选项。订阅跟随播放会话释放。

```rust
let description = center.describe_layer(&stream_id, options.preferred_layer()).await?;
let snapshot = NegotiationSnapshot::from_description(&description, RevisionPolicy::Exact);
let request = SubscribeRequest::negotiated(PlayProtocol::RTSP, snapshot, options, audio, video)?;
let mut subscription = center.subscribe(request).await?;
while let Some(frame) = subscription.recv().await? {
    consume(frame).await?;
}
```

| 接口 | 契约 |
| --- | --- |
| `publish(PublishRequest) → Publication` | 同名活动发布存在时返回 `DuplicateStream`，成功时交付唯一所有者 |
| `describe(&StreamIdentifier)` 和 `describe_layer(&StreamIdentifier, Option<&str>)` | 返回同一视图的发布身份、实际 RID、配置、轨道状态和版本。默认取主层，指定 RID 缺失时返回 `InvalidLayer`。查询不占用订阅 |
| `subscribe(SubscribeRequest) → Subscription` | 检查订阅条件，成功时返回与回放视图一致的快照及选中层 |
| `Publication` | 提供 `key`、`id`、`send`、`try_send`、`recv_control`、`close(self)`。`try_send` 区分 `Full` 与 `Closed`，两者都退回原帧。单帧上限留给 Topic 04 |
| `Subscription` | 提供 `id`、`publication`、`snapshot`、`selected_layer`、`recv`、`recv_many`、`try_recv`、`poll_recv`、`request_keyframe`、`try_control`、`select_layer`、`close(self)`。实现 `Stream<Item = Result<MediaFrame, StreamCenterError>>` |

资源类型标记 `#[must_use]`，内部保留弱引用用于清理。`snapshot()` 和 `selected_layer()` 记录订阅建立时的视图，后续切层结果通过 `select_layer` 返回。保留批量读取和按需轮询。协议不再持有可任意克隆并延长发布寿命的裸发送端。RTMP 可明确放弃接收反向控制。若今后需要多任务写入，写入句柄必须可撤销，且不能关闭发布。

## 4. 生命周期和取消

### 4.1 发布

1. 中心分配代次、创建源并登记。若发布回复交付失败，回收本次创建的源和观测资源。回复已入队但调用方消失时，队列中的资源对象也会被释放。
2. 正常关闭消费 `Publication`。中心在同一次注册表操作中比较完整键并将匹配项标为 Closing，保留流名直到源任务退出。中心通过 `JoinSet` 监督源任务，核对任务 ID 与发布键后完成移除。旧代次或已结束的清理视为幂等完成，不影响当前发布。
3. 沿用 [StreamSource 的停源顺序](../../streamcenter/src/stream_source.rs)。停止接受新输入，排空已接收帧，刷新 MixQueue，结束分发，等待源任务，关闭一次观测记录，再确认完成。完成前不得让同名新发布与旧源的收尾相互干扰。
4. `close().await` 成功表示该代已退出中心，可以尝试同名重发。它不保证所有远端播放器已消费完本地缓存。中心失联时返回 `Closed`，不能伪造完成确认。
5. 取消、断连、任务中止或初始化失败时，释放唯一写入端，由 EOF 驱动源退出。任务监督者统一回收正常和异常退出的源。Drop 不阻塞、不启动额外任务、不保证立即可重发。已接收的关闭操作由中心继续完成，即使应答方被取消。

### 4.2 订阅

每个 `Subscription` 持有唯一的 `Registration`。显式关闭只投递一次退订，Drop 不重复注销。源端 [SubscribeHandler](../../streamcenter/src/stream_source/subscriber.rs) 释放时通过 `DropGuard` 唤醒等待者。即使停流先于排队的退订完成，确认也以实际释放为准。

- 注册时即建立清理保障，覆盖内部回复和外部回复在途的取消。安静流上的退订不能依赖下一帧。
- `close(self)` 等待源确认移除。Drop 仅投递清理。退订、选层等操作都校验发布键和订阅 ID。过期清理幂等成功，过期的主动控制返回明确错误。
- 保留每个源的 FIFO 和拥塞时的清理保障。已受理的退订不能被后续 Describe 越过，普通请求过载不能挤掉最后的清理容量。
- 源正常结束后，接收端可按交付策略读完保留的数据再得到 EOF。`recv()` 返回 `Result<Option<MediaFrame>, StreamCenterError>`。异常终止只报告一次错误，随后结束。旧订阅不会自动跟随同名新发布。

### 4.3 进程内事件

[共享身份](../../stream-types/src/identity.rs) 只描述资源，关闭权仍由唯一资源所有者持有。宿主以 `StreamCenter::with_media_events` 注入 [Reporter](../../media-event-dispatch/src/reporter.rs)，默认关闭。投递和缺口处理见 [Topic 06](06-observability.md#业务事件的交付边界)。

| 事件 | 唯一提交点 | 消费语义 |
| --- | --- | --- |
| `Published` | 中心登记代次和源任务后、唤醒等待者及答复前 | 只表示发布成立。宣告编码与可播放状态分别表达 |
| `Closing` | 中心第一次关闭该代次的准入 | 已接受的帧与订阅操作仍可能提交，后续轨道更新不能重新开放准入 |
| `Unpublished` | 中心回收源任务并核对任务 ID、发布代次，移除目录项后 | 正常 EOF 或异常退出可以没有 `Closing`。一并使该代次剩余订阅和轨道失效，不为每个子资源合成退订 |
| `TracksChanged` | 时间线成功应用帧后轨道状态改变，或主层活跃期限到达导致选层改变 | 包含主轨和各 RID 的当前状态。主层切换即使版本号相同也触发。状态未变的普通帧、重复配置和被拒绝的帧不触发 |
| `Subscribed` / `Unsubscribed` | 源实际插入或移除订阅后 | 计数为变更后的本地订阅数。共享打包、Relay 转推与普通播放分别识别 |

默认选层与 `describe()` 和自动订阅共用同一规则。`Published`、`TracksChanged` 和 `PublicationTracks` 上的 `primary_rid` 标明视频版本的作用域。只有该 RID 的当前配置已接收关键帧，`video_key` 才有值。比较版本时必须同时核对发布代次和 RID，不能把前一层的就绪状态沿用到新层。该状态不表示某个既有订阅已经完成切层。

同名重推、迟到清理和跨模块绑定均核对完整发布键。Relay 携带类型化的协议和尝试 ID，受监督的拉流和转推还携带[任务版本](12-stream-relay-and-clustering.md)，以便关联取消期间才完成的发布或订阅。自定义协议只投影为 `Other`。事件不携带地址、原始会话标签或凭据。

### 4.4 从中心读取已提交状态

通过 `StreamCenterHandle::reader()` 取得 [StreamCenterReader](../../streamcenter/src/stream_center/state.rs)。读取方没有发布、订阅、切层或关闭权限。查询不会触发按需回源，不经过协议适配器，也不从观测事件重建状态。

| 读取 | 数据由谁提交 | 版本和时序 |
| --- | --- | --- |
| `publications()` | 中心登记的代次、发布来源、开始时间和准入阶段，附各源的最新视图 | 整个目录共享一次中心读取位置。仅登记、进入关闭和移除推进目录版本。每一行的源版本独立推进 |
| `publication(&key)` | 中心核对完整发布键，读取该代次的同一份视图 | 同名替换返回 `PublicationChanged`，已移除返回 `StreamNotFound`。排空期间仍可读到 `Closing` 和尾帧产生的轨道变化 |
| `subscriptions(&key)` | 对应源在自己的命令队列中读取订阅 ID 与消费方分类 | 与该代次的轨道和人数共用源版本。执行时已处理先前转发的退订。关闭后不再向源转发新查询 |
| `capacity()` | 发布、订阅、缓存和交付各自的信号量 | 返回限额与当前可用量。准备中的注册和待处理的清理票据仍占名额。容量采样不产生事件，也不保证下一次申请成功 |

中心只持有源的只读句柄。目录查询不会逐个唤醒源，也不等待所有源到达同一时刻。源在轨道状态真正变化时替换不可变的分层信息，先提交主轨、各 RID 和就绪状态，再唤醒关心主轨的等待者并上报事件。普通帧不构建快照。增减订阅只更新人数，明细从原订阅表按需读取。

需要确认资源释放时等待 `close().await`。仅执行 Drop 后，目录可能暂时仍显示上一个已提交人数。需要同时展示订阅明细和源状态时，核对完整发布键和源版本，发生变化时重新读取。列表顺序没有稳定性保证。

## 5. 协商条件与提交点

```rust
enum SubscribeCondition {
    Current(StreamIdentifier, PlaybackOptions),
    SamePublication(PublicationKey, PlaybackOptions),
    Negotiated(Box<NegotiationSnapshot>, PlaybackPlan),
}

enum RevisionPolicy {
    Exact,
    ConfirmAnnouncedCodec,
}
```

- **Current** 在注册时绑定当前发布。适合 RTMP、HTTP-FLV、MoQ 初次播放，无需预先 Describe。
- **SamePublication** 要求发布身份相同，允许同代内的合法配置演进。适合已绑定的 MoQ 会话获取相关资源。
- **Negotiated** 要求发布身份和实际采用的轨道满足先前协商结果。适合 RTSP 和 WHEP。

[NegotiationSnapshot](../../streamcenter/src/events/negotiation.rs) 保存发布键、可选音频和视频约束。每个参与协商的轨道携带 codec、revision 和版本校验策略。视频另带 RID 或明确的自动选层规则。中心不解析 SDP、RTP Payload Type、ICE 或 DTLS。ICE ETag 不能代替媒体版本。

### 5.1 版本规则

| 变化 | 处理 |
| --- | --- |
| 同名重发，包括完全相同的编解码配置 | 拒绝，返回 `PublicationChanged` |
| 已选轨道 codec 改变，或有效配置从版本 3 变为 4 | 拒绝，返回 `NegotiationStale` |
| 重复收到等价配置 | 不增加版本，允许 |
| 信令已声明同一 codec，首个有效配置使版本从 0 变为 1 | 仅 `ConfirmAnnouncedCodec` 允许首次确认。依赖具体解码配置生成的描述使用 `Exact`，后续替换需重新协商 |
| 请求的轨道为 `Unknown` 或明确 `Absent` | 不能承诺可用，保留两者差异，按协议等待、缩减计划或返回 `TrackUnavailable` |
| 未协商的音轨或未选中的其他层变化 | 允许 |
| 固定 RID 消失或被换成另一层 | 拒绝，不回退到主层 |
| 自动选层发生变化 | 用最终 RID 在描述快照中的对应记录和当前视图比较，且必须满足已协商 codec。缺少可靠依据时重新协商 |

版本只在有效解码配置变化时递增。始终独立比较 codec。沿用 [Timeline](../../streamcenter/src/stream_source/timeline.rs) 和 [GOP 配置比较](../../streamcenter/src/gop.rs) 的语义。禁止横向比较不同 RID 的版本号。

### 5.2 校验与注册必须连续执行

```mermaid
flowchart TD
    A[中心按流名定位发布并检查代次] --> R[准备接收端和清理保障]
    R --> B[源按请求选择媒体视图]
    B --> C{发布和已协商轨道仍兼容}
    C -->|否| D[返回领域错误]
    C -->|是| F[从同一视图排入配置和 GOP 回放]
    F --> G[登记订阅并按需请求关键帧]
    G --> H[交付 Subscription]
```

最终校验放在 [StreamSource::subscribe](../../streamcenter/src/stream_source.rs) 内，选层后、准备回放前完成。利用源本身串行处理输入和控制消息的性质，校验到注册之间不等待外部工作。当前实现先将配置和回放排入订阅队列，再开始实时分发。Topic 04 将改用回放游标与实时分界序号。拒绝过期条件时不得回放、登记、发送 PLI 或改变活跃订阅指标。准备回放失败或接收方取消时清理尚未交付的资源。

这些检查约束接入和协商提交。接入后的合法配置变化继续走各协议的媒体更新机制，无需逐帧查询注册表。

## 6. 协议接入

### RTSP

- [Session](../../servers/rtsp/src/session/control.rs) 按 DESCRIBE 请求选择 RID 和轨道，用所选层的配置生成 SDP，成功后保存流身份、快照与实际 RID。SETUP 校验控制 URI、方向、聚合流身份并记录成功安装的轨道。已有轨道时不可用新 SDP 覆盖旧计划。
- PLAY 使用已 SETUP 的轨道子集构造 `Negotiated`。只播放音频时，即使 SETUP 已安装视频轨也无需等待视频关键帧。与原 SDP 冲突的选层请求在订阅前返回 455，允许更正参数重试。只有订阅成功后才安装 Playing 角色。流不存在返回 404，协商过期返回 455，撤销旧轨道、UDP 资源、待发 UDP 数据和旧 Session ID，回到可重新 DESCRIBE 的状态。繁忙返回 503，允许保留有效 SETUP 后重试。用协议测试分别验证重新协商和原请求重试。
- ANNOUNCE 绑定授权目标。首次录制 SETUP 先准备传输、UDP 端口、RTP 轨道和响应，再获取发布，最后同步安装。参考 [现有 setup 逻辑](../../servers/rtsp/src/engine/setup.rs)。首轨失败不占流名，后续轨道失败只回收新增资源。RECORD 仅可从已建立的发布状态进入。
- Engine 保留 SDP、RTP 轨道、通道与协议状态。Session 持有资源对象和协商快照。TEARDOWN、断连与停服共用清理路径。

### WHIP / WHEP

WHIP 先协商并声明轨道，再获取 Publication。目前建会回复发送失败会释放资源。回复已发送、HTTP 尚未领取时的取消窗口由 [Topic 08](08-typed-command-services.md) 补齐。[WHEP](../../servers/webrtc/src/server/opening.rs) 和 RTSP 复用源内的选层逻辑，在注册前校验条件，保留同 codec 首个配置确认规则。服务端先发 Offer 时，在 [PATCH Answer 提交](../../servers/webrtc/src/engine/signaling.rs) 前，通过原订阅校验最终接受的轨道子集。拒绝过期结果时不重复注册，也不提交部分远端状态。[Answer 校验](../../servers/webrtc/src/session/answer.rs) 期间保持原会话运行，Answer 提交前拒绝切层。以 409 表达协商过期，保留 400 表达无效 SDP。

### RTMP、HTTP-FLV 和 MoQ

| 协议 | 资源归属与行为约束 |
| --- | --- |
| [RTMP](../../servers/rtmp/src/session/binding.rs) | 角色持有 Publication 或 Subscription。相同授权范围内重复确认同一发布不得创建第二个发布。切换目标须重新授权并等待旧发布关闭。批量读取结束后刷新剩余输出 |
| [HTTP-FLV](../../servers/http/src/sessions/httpflv/session.rs) | 将 Subscription 移入响应体，Body Drop 即退订。保留按需读取、首帧探测和不可变 FLV 头的轨道选择 |
| [MoQ](../../servers/moq/src/session/binding.rs) | BoundStream 固定发布代次，多个别名和 FETCH 共享订阅。允许同代 Catalog 演进及旧数据排空。取消一个别名不撤销其他别名。禁止把旧缓存或别名接入同名新发布 |

## 7. 错误与恢复

| 领域错误 | 调用方行为 |
| --- | --- |
| `StreamNotFound`、`DuplicateStream` | 返回未找到或发布冲突，绝不覆盖活动发布 |
| `PublicationChanged`、`NegotiationStale` | 获取新描述并重新协商，禁止静默改成 Current |
| `TrackUnavailable`、`InvalidLayer` | 等待配置、调整轨道计划或拒绝请求 |
| `SubscriberNotFound` | 主动控制失败，清理操作幂等完成 |
| `Busy`、`Closed` | 区分暂时容量不足与资源已结束，只有前者可能适合在原截止时间内重试 |

## 8. 迁移与验收

每个阶段直接替换涉及的接口、调用者和测试，并独立编译、验证。若两个步骤必须同时更新才能编译，就在同一变更中完成。旧入口随最后一个调用方一起删除。

| 阶段 | 改动 | 验收重点 |
| --- | --- | --- |
| 01-A | 强类型 ID、完整发布键、统一比较和移除 | A 结束后 B 同名发布，A 的迟到 close、Drop 和任务完成通知均不影响 B。重复清理只记一次结束 |
| 01-B | Publication 与发布端迁移 | 发布回复取消、任务中止、首次初始化失败均可回收。正常 close 排空已接受输入，确认后同名重发成功 |
| 01-C | Subscription 与唯一退订责任 | 回复前后取消、静默源、HTTP Body Drop、清理队列拥塞、已关闭源的迟到选层均正确 |
| 01-D | StreamCenterHandle 封装事件 | 生产协议不再自行拼装中心事件或等待内部 oneshot，完整停服后无遗留资源 |
| 01-E | 协商条件与 WHEP 迁移 | 覆盖同编码重发、首个配置、后续替换、无关轨变化、固定及自动 RID、Offer 到 Answer 期间变化。冲突无注册、回放或 PLI |
| 01-F | RTSP 状态与分阶段提交 | 首轨失败、后续轨失败、过期 PLAY、同连接重新协商、临时繁忙重试及正常播放均符合契约 |

回归测试应使用可控的消息屏障，精确停在描述完成与订阅提交之间。可以复用 [WHEP 竞态测试](../../servers/webrtc/tests/subscription.rs)、[时间线与取消测试](../../streamcenter/tests/timeline.rs)、[源队列隔离测试](../../streamcenter/src/stream_center/tests.rs)、[RTSP 端到端测试](../../servers/rtsp/src/session/tests.rs)、[RTSP 单轨与分层测试](../../servers/rtsp/src/session/tests/preferences.rs) 和 [MoQ 排空测试](../../servers/moq/src/session/tests.rs)。时间线测试分别覆盖自动选层与固定 RID。中心测试控制退订与停流的两种顺序，以及源登记前的取消。

本次迁移已删除裸 `PublishResponse`、`SubscribeResponse`、按名称注销的公开方法、重复的协议层清理与 WHEP 后验检查。保留源 FIFO、Timeline、GOP、Simulcast、MixQueue 和已接受数据的排空顺序。仅在协议测试中通过 `test-support` 控制事件的交付顺序。
