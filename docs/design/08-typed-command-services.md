# Topic 08 · 类型化命令服务、ServiceBus 与内部通信

**状态**　在工作分支实现，待评审。[WebRtcSignaling](../../servers/signaling/src/lib.rs) 已替换动态总线。建会、控制和删除共享有序通道，分别保留数量和字节配额。[OpenHandoff](../../servers/signaling/src/handoff.rs) 负责领取与撤销，响应字节许可跟随正文释放。控制提交后未收到确认时返回结果未知，删除等待目标媒体资源释放。中心普通命令与清理票据独立计费。

第 1 节保留重构前基线 `f6c3332` 的问题与复现条件。后文的接口草图和验收计划用于对照实现。

**决策**　跨任务修改状态时，调用方使用类型化句柄，状态所有者串行决定能否提交。按所有者设置有界命令队列，每次调用携带自己的类型化回复。删除动态 ServiceBus。统一的是命令何时生效、谁负责清理和过载时如何失败，队列数量和顺序由具体资源决定。

| 评审重点 | 建议选择 | 直接影响 |
| --- | --- | --- |
| HTTP 如何调用 WebRTC | 显式注入 `WebRtcSignaling`，五种操作共用一个调度入口，建会、控制、删除分别限额 | 编译期可见依赖，建会洪泛仍留有删除容量。禁用 WebRTC 时不挂载相关路由 |
| 建会什么时候交付 | 用不可克隆的 `OpenHandoff` 托管待交付会话。HTTP 构造好响应后同步领取 | 回复已发送但无人读取、响应头生成失败、领取超时都能回收发布和订阅 |
| 同一条流如何排队 | 中心和每个源各用一条有界 FIFO。注册资源时为将来的清理预留容量 | 普通请求满载仍可退订、停源。每个存活资源有明确的内存成本 |
| 删除什么时候成功 | 先禁止新提交，再等待会话任务和对应媒体资源完成清理 | DELETE 成功后可立即尝试同名重发。清理慢时可能超时，其他流仍可推进 |

## 1. 现状与可复现的问题

| 路径 | 已有保障 | 缺口 |
| --- | --- | --- |
| [ServiceBus](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/servers/utils/src/service_bus/mod.rs) 与 [WebRTC 契约](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/servers/utils/src/contracts/webrtc.rs) | 调用方已有类型化请求和回复。注册表只在短临界区加锁，注册守卫按通道身份注销 | 生产环境只有五类固定请求。每类靠 `TypeId`、`Any` 和向下转型查找独立无界队列，缺失依赖推迟到运行时，跨类型没有接收顺序 |
| [准备与运行](../../servers/webrtc/src/server.rs) 和 [应用装配](../../yam_server/src/lib.rs) | 先绑定 HTTP，再准备 WebRTC 套接字并注册服务，之后启动 HTTP。准备失败可回滚 | [HTTP 路由](../../servers/http/src/server.rs) 独立挂载，禁用 WebRTC 仍存在信令入口和 [OPTIONS](../../servers/http/src/routes/whip.rs)。持有总线无法证明调度者已就绪 |
| [建会](../../servers/webrtc/src/server/opening.rs) | `FuturesUnordered` 限制同时准备的数量为 64，处理接收方提前关闭和发送失败 | 10 秒计时从出队后开始。发送普通回复成功即保留 `ReadySession`，回复里只有数据，没有清理责任 |
| [会话路由](../../servers/webrtc/src/server/routes.rs) 与 [会话循环](../../servers/webrtc/src/session.rs) | 每会话 512 个槽，包流量给控制预留 8 个，普通控制还为 Close 留一个 | DELETE 移除路由后尝试发送 Close 即可返回。已排队的 PATCH 可能随后执行，资源回收另靠会话通知，异常退出也需要归属 |
| [中心](../../streamcenter/src/stream_center.rs) 与 [转发](../../streamcenter/src/stream_center/requests.rs) | 每源独立媒体和信令队列，常规请求同步预留，退订积压时阻止后来请求越过 | 中心入口无界。256 个回复任务的上限只覆盖部分请求。隐式退订另入 `VecDeque`，Stop 绕过该队列，中心还会逐个等待源退出 |

### 1.1 回复成功后取消

用当前 [端到端测试的 SDP](../../yam_server/tests/whip_whep_e2e/peer.rs)、真实 `PreparedWebRtcServer` 和 Stream Center 在本机复现。使用单线程运行时，关闭 ICE-TCP。手动轮询建会 Future 一次至 Pending，等回复唤醒调用方，**不再轮询，直接丢弃 Future**。此时服务端已经把回复放进 oneshot。调度者在读取下一条命令前安装会话，这个顺序本身没有阻止问题。

| 操作 | 200 毫秒后实测 |
| --- | --- |
| WHIP 发布 `live/unread`，放弃未读回复 | Describe 仍能找到发布，同名再发布返回 `Conflict` |
| 对该流发起 WHEP 服务端 Offer，放弃未读回复 | 订阅数仍为 1 |
| 用测试中查得的两个会话 ID 分别 DELETE | 两次均返回 `deleted=true`，随后确认发布已消失 |

这证明无人领取的资源可以继续占用，并未测量后续 ICE 超时多久会回收。[Tokio oneshot 发送成功](https://docs.rs/tokio/latest/tokio/sync/oneshot/struct.Sender.html#method.send)只说明发送时接收端尚未关闭。再增加一次普通应答仍会把同样的窗口留在最后一次交付上。回归测试应锁定唤醒点，等待明确的回收通知，避免依赖睡眠时长。

## 2. 按通信语义选模式

| 需要表达的关系 | 采用的机制 | 在项目中的位置 |
| --- | --- | --- |
| 同一所有者内的同步计算 | 普通函数、方法或 Strategy | 协商、ETag 比较、配置校验、错误映射 |
| 独立的异步请求处理 | [Topic 05](05-admission-and-middleware.md) 的 Tower Service 与 Layer | HTTP、鉴权、独立查询。调用方可包装句柄方法，队列容量仍由所有者控制 |
| 对共享状态发命令并等待结果 | Actor 模式。可克隆句柄、私有命令枚举、有界 mpsc、每次请求一个 oneshot | WebRTC 调度者、会话、Stream Center 和 StreamSource |
| 持续交付媒体 | [Topic 04](04-media-delivery.md) 的媒体队列与 Sink | 按帧、字节、延迟和恢复点处理背压。帧和网络包不走应用命令入口 |
| 请求关键帧 | 按发布代次、订阅和 RID 校验，再按目标合并反馈 | [反向控制](../../streamcenter/src/control.rs) 可限频和丢弃重复项。需要确认结果的选层走命令 |
| 已发生的事实与最新状态 | [Topic 06](06-observability.md) 的事件记录与快照。只关心最新值时使用 watch | 观测、[服务发现](../../yam_server/src/lib.rs)、[MoQ 证书](../../servers/moq/src/cert.rs)。跳过中间值不得影响正确性 |
| 请求停止与确认退出 | 持久的取消状态唤醒所有者，任务监督者回收结果 | 停服、断连、撤销。取消信号不能代替清理完成回执 |

同一任务持有全部状态时直接调用。拆成独立任务需要明确的并发、隔离或生命周期理由。保留具体的 `StreamCenterHandle` 和 `WebRtcSignaling`，没有通用 `request<R>`、全局服务查找或任意载荷的事件通道。`service_fn` 可以适配一个方法，但无法替内部队列预留容量。避免外层再加隐含排队的 Buffer 或对有副作用的操作统一 Retry。

## 3. 契约、依赖和装配

建议将 HTTP 与 WebRTC 的唯一共享信令边界提取到轻量的 `webrtc-signaling` crate。这样 [HTTP](../../servers/http/Cargo.toml) 和 [WebRTC](../../servers/webrtc/Cargo.toml) 依然能独立构建，[server-utils](../../servers/utils/Cargo.toml) 也不用承载某个协议的完整调用接口。

- `webrtc-signaling` 依赖 [Topic 02](02-request-context.md) 的 `server-utils` 和 `stream-types`，容纳五个方法、请求值、领域结果、交付对象及有界通道。保持对 Axum、WebRTC Engine、codec 和 Stream Center 的依赖隔离。使用 ICE 配置的模块直接依赖 `ice-formats`。
- 普通调用方只拿发送句柄。跨 crate 的接收端构造和分派类型放在显式的服务端模块，`PreparedWebRtcServer` 创建配对并独占接收端。内部枚举保持私有，通过类型化分派接口取请求与一次性回复权。HTTP 不构造或持有接收端。
- `stream-center` 独立提供 [Topic 01](01-stream-ownership.md) 的资源接口，只接收已获准的流键、选项、端点与必要属性。中心无需理解 HTTP、完整授权上下文或 WebRTC 会话。
- HTTP 负责路径、条件头和 JSON 的解析与响应编码。授权请求绑定主体、目标和动作。信令请求保留协商所需的 SDP 或片段，禁止透传原始 Query、Authorization 和任意属性表。

```rust
impl WebRtcSignaling {
    async fn publish(&self, req: AuthorizedRequest<Publish>)
        -> Result<OpenHandoff<PublishReply>, SignalingError>;
    async fn play(&self, req: AuthorizedRequest<Play>)
        -> Result<OpenHandoff<PlayReply>, SignalingError>;
    async fn patch(&self, req: AuthorizedRequest<Patch>)
        -> Result<PatchReply, SignalingError>;
    async fn select_layer(&self, req: AuthorizedRequest<SelectLayer>)
        -> Result<Selection, SignalingError>;
    async fn delete(&self, req: AuthorizedRequest<Delete>)
        -> Result<(), SignalingError>;
}
```

以上为签名示意。`Play` 显式区分客户端 Offer 和服务端 Offer。`Patch` 携带 Answer 或 ICE 片段，只有会话能根据当前凭据区分补充候选与重启。`SelectLayer` 区分指定 RID 与恢复自动选层。每个操作只有一层领域 Result，接收失败也由句柄翻译。不能用布尔值同时表示已路由、已删除和未知资源。

### 3.1 就绪和缺席

1. 保留先绑定 HTTP 以确定实际端口、再准备 WebRTC 的顺序。准备完成得到 `Prepared` 及其句柄。调度循环接管套接字、命令接收端和监督任务后，向应用确认信令服务已就绪。应用等所有必需服务接管后，才统一接收对外信令并公布能力。任一步失败按逆序释放。
2. [应用配置](../../yam_server/src/config.rs) 禁用 WebRTC 时，HTTP 不挂载 WHIP、WHEP、资源、选层及对应 OPTIONS，也不公布发现项或 ICE Link。匹配不到路由返回 404。启用时给子路由注入必需的句柄和受授权约束的 ICE 提供者。运行中失去服务返回 503。
3. 建议当前 `yam_server` 在仅开启 WebRTC、关闭唯一 HTTP 信令入口时拒绝启动，指出冲突字段。嵌入方可以显式提供自己的信令调用者。这是新增的配置决定，交给 [Topic 09](09-service-composition-and-lifecycle.md) 的装配检查落实。
4. `Draining` 拒绝新建会及普通变更，保留清理和结果回收，`Closed` 唤醒等待者。每次启动创建新通道，旧句柄永远不能调用下一代服务。发送端克隆数不代表服务仍在运行。

## 4. 一次调用的公共规则

命令的生命周期分为入队、执行、提交、回复和领取。入队只转移处理责任。提交点由真正修改状态的所有者定义。调用者放弃等待后，已经提交的副作用仍需要有终局。

| 时刻 | 所有者的义务 | 调用方能作出的判断 |
| --- | --- | --- |
| 未入队 | 先检查尺寸、期限和预算，失败释放已拿到的许可 | `Busy`、`Unavailable` 或已过期，未执行 |
| 已入队，尚未提交 | 检查取消、剩余期限、授权、资源代次和前置条件。准备期间持有的临时资源可释放 | 只有收到明确拒绝，才能断言没有生效 |
| 已提交 | 记录结果与相关版本。回复失败仍完成清理，创建的资源随唯一拥有者交付或撤销 | 超时或通道断开可能意味着结果未知。禁止据此自动重放 |
| 已完成 | 回收在途计数，结束一次观测。长期资源继续消耗自己的名额 | 成功含义按方法定义，不能从排队成功推导 |

- 在入口生成操作 ID 和单调绝对期限，继承上游剩余预算。正文读取、鉴权、排队、准备、转发和等回复都消耗它。下一跳只可缩短期限。操作 ID 用于关联日志和晚到结果，不承诺幂等去重。授权有效期另行检查。
- 排队和在途工作同时受数量与字节限制，计入请求正文、待交付回复、准备中的状态和等待者。先按硬上限约束正文读取，再按实际保留大小计费，生成大型响应前取得预算。已离队的任务不能逃逸上限。会话、订阅、媒体缓冲分别计费。
- 默认 `try_send`，满载立即拒绝。确需等待时只允许在上游以有限等待者和剩余期限预约容量。中心、网络调度者和 Session 不在处理分支里等待下游空位、长任务或 join。多处配额依次尝试，失败归还已取份额。
- [Tokio mpsc](https://docs.rs/tokio/latest/tokio/sync/mpsc/fn.channel.html) 的顺序按实际发送确定。并发调用没有预设先后，跨队列没有总序。对外回复可按完成顺序返回。需要因果顺序的操作携带上一结果的资源键或版本。
- 取消只表示不再需要结果。已受理的关闭必须执行。其他变更在提交前最后一次校验，取消与提交并发时以所有者做出的决定为准。执行中的变更无法判定结果时返回 `OutcomeUnknown`，禁止假报未执行。

## 5. WebRTC 信令

### 5.1 调度与建会交付

调度者只接收一条有界信令 FIFO。建会、已有会话的控制和 DELETE 各有不能相互占用的入口名额及字节预算。全部普通名额耗尽时仍可受理删除。FIFO 决定调度顺序，建会准备可并发完成。每轮限制命令数量，同时推进网络、完成通知和期限，沿用 [Topic 07](07-protocol-engine-and-driver.md) 的公平性规则。

```mermaid
stateDiagram-v2
    [*] --> Preparing
    Preparing --> Offered: 资源和路由已预留
    Preparing --> Revoked: 取消或准备失败
    Offered --> Claimed: HTTP 同步领取
    Offered --> Revoked: 丢弃或到期或停服
    Claimed --> Closing: 删除或超时或退出
    Revoked --> Closing: 归还临时资源
    Closing --> Closed: 任务和资源已回收
    Closed --> [*]
```

1. `Preparing` 持有会话名额、临时标识和准备 Future。保留当前冲突检测和接收端关闭监听。成功后，调度者一次性装好待领取记录、路由及启动所需资源，领取之后不得再有可能拒绝创建的检查。等待期间仍占建会预算。
2. `Offered` 持有真实的 `Publication` 或 `Subscription`。此时 WHIP 可能已占流名，WHEP 可能已登记订阅。限定这段占用的时长。调度者拒绝外部控制，不向未领取会话交付网络包，也不发布建会成功事件。
3. 把唯一的 `OpenHandoff<T>` 放入 oneshot。它只持待交付记录的弱引用，SDP 留在可撤销的记录中。回复发送失败、接收端丢弃未读结果、HTTP 构造响应出错均使其 Drop。Drop 在很短的同步临界区内将仍为 `Offered` 的记录改为 `Revoked` 并唤醒调度者。没有普通命令入队或后台清理任务。接收端一直存活却不读取时，由调度者按期限执行同样的撤销。
4. `take_reply` 把回复连同字节许可一次性移交给响应构造方，仍保留撤销责任。未取走的 SDP 随撤销释放。取走后字节许可跟随实际载荷到 HTTP Body 释放，期间不能因领取超时提前归还。
5. `claim(self)` 同步检查服务代次、停止状态、授权、领取期限和媒体资源有效性。待交付记录与资源失效共享一个只允许一次决定的状态。停源、订阅被驱逐或权限撤销先发生就拒绝领取，领取先完成就按正常会话关闭。失效方必须同步标记，不能只依赖稍后处理的通知。临界区不做 I/O，不跨 await。
6. 状态持久保存，通知可合并，处理首包或控制前先读状态。调度者回收被撤销的记录、路由和媒体资源。领取成功后由正常会话生命周期负责回收。HTTP 只能确认应用已接管，无法确认客户端收到了 201。此后断连由 ICE 建连期限、会话超时、显式 DELETE 或停服处理。

```rust
let mut handoff = signaling.publish(authorized).await?;
let response = build_created_response(handoff.take_reply()?)?;
handoff.claim()?;
Ok(response)
```

响应体、Location、ETag 及获准输出的 Link 在领取前准备完毕。领取到返回之间无 await 或可能失败的步骤。WHIP、WHEP 两种 Offer 模式都采用这一顺序。服务端先发 Offer 的 WHEP 在领取后仍处于等待 Answer 的协议状态，另有完成协商的期限。

### 5.2 PATCH、选层和删除的交错

- **修改会话**　调度者按接收顺序向同一会话转发控制，给网络包和控制设独立容量。`AuthorizedRequest<Patch>` 只证明已通过本次请求的准入和资源访问检查。Session 根据[当前会话和载荷](../../servers/webrtc/src/engine/signaling.rs)生成处理计划，重启必须另有 `RestartIce` 权限。在异步授权返回后及提交前，核对同一会话、授权范围、计划依据的版本和 ETag。并发提交使用同一旧版本的条件更新时，前一次更新版本后，后一次按其条件重新判断。不能在入口只检查一次。
- **选层**　保留 [选层队列](../../servers/webrtc/src/session/selection.rs) 的一次一个在途操作。现有等待上限为 8，5 秒期限从进入本地队列算起，超时后仍等待原结果。目标使用入口期限。源提交时产生带订阅身份、操作序号与版本的结果。调用方超时后停止相冲突的选层，继续处理独立 ICE 操作和关闭。只在有界恢复期内等迟到结果，随后向源读取带版本的实际选择。无法确认则终止旧订阅和会话，禁止永久 Busy 或盲目再发。
- **删除**　调度者验证删除权和完整会话键，将其置为 `Closing`，撤掉数据路由并唤醒 Session。关闭标记与本地变更提交共用同步检查，未提交的 PATCH 即使先入队也应被拒绝。已交给源的选层在源端按顺序与退订收敛，迟到结果不能复活会话。保留关闭中的记录供经独立授权的并发 DELETE 等待同一结果，限制等待人数。
- **确认**　[WHIP 终止语义](https://www.rfc-editor.org/rfc/rfc9725.html#section-4)涉及媒体资源释放。本项目建议 WHIP、WHEP 都在会话任务退出，且中心确认该发布已结束或该订阅已移除后返回 200。无需等待远端消费缓存。请求取消或期限已到不撤销清理。成功后再次请求未知 ID 返回 404。
- **异常退出**　用任务 ID 关联完整会话键。正常退出、panic、abort 都走同一监督路径。监督者保留只读的媒体释放完成通知，任务异常时由资源 Drop 触发回收，确认前不能返回成功。[现有路由通知](../../servers/webrtc/src/server/routes.rs) 中仍需的地址更新改为有界、校验会话代次的控制消息。关键更新无法送达时显式关闭对应会话，退出事实由任务结果确认。

### 5.3 对外错误

[WHIP](../../servers/http/src/routes/whip.rs) 与 [WHEP](../../servers/http/src/routes/whep.rs) 共用一个错误映射。授权沿用 Topic 05 的 401、403、429。协议要求的媒体类型和方法校验留在 HTTP 层。

| 结果 | HTTP 行为 |
| --- | --- |
| 无效内容、未知资源、协商或流名冲突 | 分别为 400、404、409 |
| 条件不匹配、缺少必要条件 | 分别为 412、428，保留协议要求的条件响应 |
| 内部满载、未就绪、明确未提交的超时 | 503，返回安全的暂不可用原因 |
| 已接收但提交结果不明 | 503，独立错误码 `outcome_unknown`。不得鼓励自动重试，优先重新确认资源状态 |
| 内部不变量损坏 | 500，具体来源留在内部诊断 |

## 6. Stream Center 的顺序与容量

### 6.1 只在改变所有者时排队

```text
调用方  →  CenterCommand FIFO  →  中心注册表  →  SourceCommand FIFO  →  对应 StreamSource
  ↑                                    │                                 │
  └────── 一次性类型化回复 ─────────────┴─────────────────────────────────┘
```

- 中心独占发布表、代次、关闭状态与源任务。Publish 在中心登记并直接回复。Describe、Subscribe、SelectLayer、Unsubscribe 经中心校验后，同步转发到对应源。禁止部分句柄直接写源队列，禁止为一次转发另起等待任务。只要源队列无法接收普通请求，立即返回 Busy，继续处理其他流。
- 同一个命令携带原调用者的回复权。源在读到一致视图、注册订阅、应用选择或完成退订之后直接回复。[Describe](../../streamcenter/src/events.rs) 只返回协商视图。内部[状态查询](../../streamcenter/src/stream_center/state.rs) 复用这条有界通道。中心直接答复目录、指定代次和容量查询，订阅明细只转发到对应源。变长回复在复制前检查行数与字节上限，许可和结果一同进入一次性通道，取走或取消时释放。超出当前配额返回 `Busy`，不静默截断，也不占用清理名额。
- 源创建订阅时一并创建唯一的 `Subscription`，沿用 [MediaReceiver](../../streamcenter/src/events.rs) 的自动注销思想。发送失败或未读回复被丢弃都触发清理。Publish 同理，未领取的 `Publication` 释放唯一写入端。资源可以直接交给调用者时，无需 WebRTC 的二阶段交付。
- FIFO 只约束同一源的命令。媒体和反馈继续独立推进。[源循环](../../streamcenter/src/stream_source.rs) 在处理 Subscribe 时原子检查协商条件、选层和回放起点。早先 Describe 不能冻结后来的媒体。读取某个版本之后再变更必须携带对应条件。

### 6.2 为每个资源预付一次清理容量

目标是同时保证普通请求有上界、Drop 不等待、退订不能被后来请求越过。独立高优先级清理队列需要再做顺序合并。保留一条物理 FIFO，普通请求与清理请求使用不同的逻辑配额，避免当前 [Removals](../../streamcenter/src/stream_center/requests.rs) 旁路与 Stop 竞争。

| 物理队列 | 最小槽位数 | 每一项的含义 |
| --- | --- | --- |
| 每个中心 | `B₀ + K₀ + P` | 中心普通入口上限、全局订阅清理名额、发布清理名额 |
| 每个源 | `B + K + 1` | 该源普通命令上限、该源订阅清理名额、一次 Stop |

1. 普通命令入中心前取得 B₀，中心本地完成、拒绝或成功转交后立即归还。转交前取得该源的 B，由源持有到完成或拒绝。慢源不长期占用 B₀。最多 P 个源时，两级普通命令合计上界为 `B₀ + P × B`。可变载荷与未取回复另限字节，配置时检查乘加溢出和总内存。
2. 发布前取得 P，创建源时为 Stop 留一个槽。P 包含正在关闭的发布。订阅转发前同时取得 K₀ 与 K，涵盖准备注册、存活和退订中的订阅。两种资源分别生成一次性 `CleanupTicket`。票据是逻辑名额，不长期持有 Tokio 通道的 [OwnedPermit](https://docs.rs/tokio/latest/tokio/sync/mpsc/struct.OwnedPermit.html#method.send)。注册未发生即可归还。注册成功后，资源必须持有票据才能交付。
3. 订阅的显式 close 与 Drop 共用一份责任。同步把票据连同完整身份移进清理命令，用 `try_send` 走同一入口。发布仅在显式关闭时这样移交，直接 Drop 走 EOF。中心按序转交清理命令。清理命令大小固定，不申请普通请求的字节预算。
4. 归还 P、K₀ 或 K 要同时满足两个条件。资源已经终结，且没有仍在排队或转交的清理命令。主动驱逐、源异常和停服都原子撤销尚未移交的票据。已移交时，即使任务先退出也要等命令被消费或销毁。迟到的 close 只读取原代次终态。
5. 所有生产者均遵守配额时，持有清理票据而尚未入队就意味着至少有一个对应槽位可用。`Full` 表示内部约束被破坏，记录错误并通过独立的停止信号让监督者终止受影响的源，不能静默丢弃。`Closed` 通过资源终态判断是否完成，无法确认则报告失败。

**最小容量测试**　设 `B₀=B=1`、`K₀=K=2`、`P=2`，冻结已登记两个订阅的源 A。其他预算充足。分别验证两个场景。

- 中心已转交 A 的 Describe，随后受理两个退订和显式关闭。A 的队列刚好容纳 `Describe → 两次 Unsubscribe → Stop`。后续查询 A 被拒绝，查询另一个源仍可完成。
- 重置场景，先不关发布。A 消费首条 Describe 后再受理查询，确认查询排在两次退订之后。旧票据还在排队时，同一名额不能分给新订阅。

### 6.3 显式关闭、EOF 与停服

- **显式关闭**　`Publication::close(self)` 把唯一写入端随关闭命令一起移交，避免 EOF 抢在已受理的命令之前。中心比较完整发布键，标记 Closing 并保留同名占位，同步将 Stop 转交源。之后拒绝新业务，晚到清理等待该代终态。中心立即返回调度循环。
- **源收尾**　Stop 关闭媒体入口，若命令带有写入端则一并释放。应用停服也能在发布者仍握有写入端时关闭接收端。按 [Topic 04](04-media-delivery.md) 排空已接收的媒体，刷新 MixQueue，结束分发。[关闭接收端](https://docs.rs/tokio/latest/tokio/sync/mpsc/struct.Receiver.html#method.close)后仍要等待已有许可提交或释放，读到 None 才算排空。发布者直接 Drop 时释放写入端，由 EOF 触发同一收尾。自然 EOF 或源错误可能先于队列里的操作，未执行的请求需要明确失败，不能伪造成功。
- **确认退出**　中心通过 [JoinSet 的任务 ID](https://docs.rs/tokio/latest/tokio/task/struct.JoinSet.html#method.join_next_with_id) 查回完整发布键，任务失败也用 `JoinError::id` 归属。正常、错误、panic 与强制中止都执行一次终结，关闭观测记录、清理匹配注册、按票据规则释放配额并通知等待者。只有正常完成才能确认排空成功。替换任务末尾手发的 `SourceEnded`，迟到事件不能匹配新代次。
- **应用停服**　先停止外部入口并让协议会话交还资源，中心继续接收清理。随后关闭中心命令入口，以成功入队为界，按序处理完截止前的清理，对未执行的普通请求明确拒绝。确认中心 FIFO 排空后，只给还未进入 Closing 的源各发一次 Stop。截止后的清理直接关联原代次的终态。并发推进各源回收，到总截止时间才中止未退出的任务并报告未完成的资源。不得等待持有旧句柄的调用者全部退出。

## 7. 迁移、删除与验收

按一条完整调用路径一起替换入口、所有者和测试。下表是交付检查点，同一路径在切换时同步移除旧接口。保留现有容量作为对照数据，默认值由峰值负载、保留字节和延迟预算确定。

| 阶段 | 优先级 | 验收条件 |
| --- | --- | --- |
| 08-A | P0 | 在 [WebRTC 订阅测试](../../servers/webrtc/tests/subscription.rs) 固化第 1.1 节的两个未读回复用例。覆盖发送前取消、读取后构造失败、永不领取、领取与停服或驱逐竞争。撤销释放未读 SDP，已转交的字节许可覆盖 Body 生命周期 |
| 08-B | P0 | 五种操作切到类型化句柄。[应用装配测试](../../yam_server/src/lib.rs) 覆盖禁用、无信令入口、端口冲突、准备失败、就绪握手、旧句柄失效。HTTP 与 WebRTC 保持独立构建 |
| 08-C | P0 | 建会数、排队字节和待领取回复分别压满时，控制与 DELETE 仍有容量。验证入口期限不重置、无无限等待任务和无自动重试 |
| 08-D | P0 | [路由测试](../../servers/webrtc/src/server/routes.rs) 与 [选层测试](../../servers/webrtc/src/session/selection/tests.rs) 覆盖同 ETag 竞争、缺少重启权限、授权期间版本改变、PATCH 与 DELETE 交错、选层迟到与永不返回、任务 panic、删除者取消。DELETE 成功后可立即重发 |
| 08-E | P0 | [中心测试](../../streamcenter/src/stream_center/tests.rs) 验证两级普通容量均为 1、所有清理票据同时提交、主动驱逐与 Drop 竞争、旧代次迟到、回复无人读取。退订不会被越过，同名占位保留到收尾完成 |
| 08-F | P0 | [时间线测试](../../streamcenter/tests/timeline.rs) 覆盖正常关闭、EOF、停服时仍持有发送许可、源 panic 与清理超时。慢源不会阻塞其他流，正常退出尾帧只交付一次 |
| 08-G | P1 | [端到端信令](../../yam_server/tests/whip_whep_e2e/signaling.rs)、[协议矩阵](../../yam_server/tests/protocol_matrix.rs) 与 [客户端夹具](../../clients/webrtc/tests/webrtc_server_e2e/environment.rs) 验证两种 Offer、重启、选层、状态码、授权、发现与删除确认 |
| 08-H | P1 | 移除 `ServiceBus`、注册守卫、动态请求和错误类型、[旧契约](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/servers/utils/src/contracts/mod.rs) 与 ICE 类型的间接导出。清除 [HTTP-FLV](../../clients/httpflv/tests/httpflv_server_e2e.rs)、[MoQ](../../yam_server/tests/moq_e2e.rs) 和 [管理路由测试](../../servers/http/src/routes/observability/mod.rs) 中的空总线 |
| 08-I | P1 | 删除公开的中心事件发送端、被替换的[旧信令枚举](https://github.com/Leonezz/media-server/blob/f6c333266bd8af3223a40b5247291fb71947539b/streamcenter/src/signal.rs)、双层回复任务、Removals、手发退出通知及无生产消费者的 `OpaqueControl`。保留明确的关键帧反馈和必要的路由更新 |
| 08-J | P1 | 混合压测记录排队时间、执行时间、未领取时长、关闭耗时、拒绝原因、票据占用和保留字节。验证内存有界、无饥饿、停服后任务和配额归零，观测中没有原始 SDP、凭据或高基数资源标签 |

[Topic 09](09-service-composition-and-lifecycle.md) 接续服务装配、依赖注入与资源准备，统一各协议的工厂边界、就绪通知、失败回滚和停服次序。
