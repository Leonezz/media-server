# Topic 07 · 协议引擎、会话驱动、时钟与网络写入

**状态**　在工作分支实现，待评审。[RTMP](../../servers/rtmp/src/session.rs) 在等待外部操作时继续处理套接字，RTSP 和 RTP 在写出确认后结算发送状态。[QUIC](../../proto/moq/src/connection_driver.rs) 对控制流和媒体流分别轮转，发包后重新读取期限。协议回归覆盖阻塞消费者、取消和双端通信。真实网络负载下的尾延迟仍需单独测量。

**互通验证**　本机启动调试版 `yam_server`，用 FFmpeg 7.1.1 分别从 RTMP 和 RTSP TCP 推送 640×360、30 fps H.264 与 48 kHz 双声道 AAC，同时通过 HTTP-FLV、RTMP、RTSP TCP、RTSP UDP 拉取。每路取 3 秒，使用 `framemd5` 校验解码结果。同一轮四路的 90 帧视频哈希一致。RTSP 推流修复聚合 AAC 时间戳后，四路均解出 141 帧音频。另按固定帧数取样，前 140 帧音频哈希逐帧一致。SIGTERM 后进程正常退出，三个 TCP 监听端口关闭。

第 1 节保留重构前基线 `f6c3332` 的问题与复现条件。后文的接口草图和验收计划用于对照实现。

**决策**　有状态协议优先用 Sans-I/O 状态机，由单一所有者驱动。每种协议保留自己的输入、输出和合法状态转换。跨协议统一推进规则、在途操作、期限、容量、写入确认和退出语义。先复用小型组件与测试，不引入覆盖全部协议的 Engine trait。无状态报文和 HTTP Body 沿用更贴合的执行方式。

| 评审重点 | 建议选择 | 直接影响 |
| --- | --- | --- |
| 谁拥有会话及提交权 | 每个会话或连接由一个 Driver 串行提交，异步操作只返回带身份的结果 | 晚到结果不能覆盖新状态，取消后不会重复创建资源 |
| 什么时刻可以休眠 | 本轮可立即推进的工作已经处理，所有剩余工作都有唤醒源，并且已重新取得最早期限 | 持续流量下定时器也能运行，静默时不丢重传 |
| 什么时候算写出 | 区分生成、排队、传输接受和对端确认。保留待写内容直到得到对应结果 | 短写不会重复发送，RTP 历史与发送统计一致 |
| 共享到什么层次 | 共用有界缓冲、进度、时间和测试工具。协议驱动按 TCP、UDP、QUIC 和 HTTP 各自组织 | 不强迫 STUN 建长期会话，也不接管 Hyper 或 QUIC 已经拥有的协议状态 |

[Topic 01](01-stream-ownership.md) 定义发布和订阅的唯一所有者，[Topic 03](03-construction-and-validation.md) 约束配置与准备阶段，[Topic 04](04-media-delivery.md) 定义媒体交付、解码恢复和取消，[Topic 05](05-admission-and-middleware.md) 定义授权与请求执行，[Topic 06](06-observability.md) 消费已确认的事实。本篇只定义如何让这些工作在同一个会话中持续取得进展。

## 1. 现状与证据

| 位置 | 现有可复用设计 | 需要解决的问题 |
| --- | --- | --- |
| [RTMP 服务端](../../servers/rtmp/src/session.rs) 和 [Engine](../../servers/rtmp/src/engine/session_engine.rs) | 输入缓冲、握手、单次读写、写入前缀确认、读空闲和写停滞分开 | 逐项等待 [绑定与转发](../../servers/rtmp/src/session/binding.rs) 会暂停同一循环的网络与时钟。退出排空没有独立期限，部分错误被忽略 |
| [RTSP 服务端](../../servers/rtsp/src/session.rs) 与 [控制处理](../../servers/rtsp/src/session/control.rs) | 同一任务推进 TCP、UDP、媒体与 RTCP，已有 prepare_setup | 首个录制 SETUP 先取得发布并安装角色，之后 UDP 绑定和轨道提交仍可能失败。UDP 固定顺序遍历，发送结果被忽略 |
| [RTMP 客户端](../../clients/rtmp/src/client.rs)、[RTSP 客户端](../../clients/rtsp/src/client/session.rs) 与 [传输](../../clients/rtsp/src/client/transport.rs) | 两端 Engine 已保留输出缓冲和写入确认 | 循环外或分支内等待写空和 flush。慢写时同一任务失去处理 Stop、超时和保活的机会 |
| [WebRTC 服务端](../../servers/webrtc/src/session.rs)、[客户端](../../clients/webrtc/src/client/session.rs) | 并发轮询写进度、控制、媒体和计时，客户端跨轮持有同一次 HTTP exchange | [写队列](../../proto/webrtc/src/transport/outbound.rs) 的部分 UDP 失败和过载都返回成功。落后追帧单轮可能额外处理 2048 帧 |
| [MoQ 连接](../../proto/moq/src/connection_driver.rs)、[服务端](../../servers/moq/src/session.rs)、[客户端](../../clients/moq/src/client.rs) | 双端共用 QUIC、WebTransport 和 MOQT 状态机，流被阻塞时保存剩余片段 | 部分路径先取期限再取待发包，固定优先级可能挤压计时。服务端持有 MOQT 可变借用等待业务，收发和内部推进缺乏统一轮次上限 |
| [STUN 服务](../../servers/stun/src/server.rs)、[TURN 会话](../../servers/turn/src/session.rs) 和 [Allocation](../../servers/turn/src/allocation.rs) | STUN 可直接给出 Reply 或 Discard，TURN 已有独立分配引擎 | STUN 共享 UDP 循环串行等待鉴权。TURN 会话等待分配命令结果时，分配任务可能正在等待会话接收事件，满队列下有相互等待风险 |
| [HTTP-FLV Body](../../servers/http/src/sessions/httpflv/session.rs) 与 [拉流客户端](../../clients/httpflv/src/client.rs) | Body 按需消费，客户端与 HTTP 传输解耦 | 低频媒体可能不足以触发按大小刷新。客户端每轮重建相对读超时，无效控制也会让期限后移 |

### 1.1 MoQ 期限的对照实验

调用仓库的 `QuicMoqConnectionDriver` 和锁定的 [quinn-proto 版本](../../Cargo.lock)，在内存中分别使用 `moqt` 和 `h3`。固定同一单调起点，先读取 `drive(t).next_timeout`，取完初始 `poll_transmit`，再推进一次读取期限。不给对端回包，只推进到新期限，观察后续发包。

| 本次条件 | 取首批输出前 | 取首批输出后 | 推进到新期限 |
| --- | --- | --- | --- |
| 客户端初始连接，两种 ALPN | 无期限 | 约 999 ms | 产生 2400 字节待发数据 |
| 服务端接受 Initial 后，两种 ALPN | 30 s | 约 999 ms | 产生 2400 字节待发数据 |

另以真实 `MoqClient::pull` 连接本机只收不回的 UDP 端，关闭 keep-alive，观察 2.3 秒。两种路径都先收到一个 1200 字节包，约一秒后又收到两个 1200 字节包。[拉流循环](../../clients/moq/src/client.rs) 开头已有一次发送推进。[服务端](../../servers/moq/src/session.rs) 还有统计 tick 能间接触发下一轮。实验说明缓存的期限可能失效，没有证据表明这两个端到端路径必然漏掉首轮重传。表中数字是本次观测，验收应以连接实际返回的新期限为准。

[Quinn 的连接契约](https://docs.rs/quinn-proto/latest/quinn_proto/struct.Connection.html#method.poll_timeout) 明确指出 `poll_transmit` 产生输出后可能改变超时。将最终期限读取移到本轮所有相关状态变更之后，禁止依赖遥测 tick 或偶然入站包修正时钟。

## 2. 按所有权选择模式

```mermaid
flowchart LR
    I[网络或 Body] -->|输入及完成结果| D[Session Driver]
    C[控制与取消] --> D
    T[单调时钟] --> D
    D -->|协议输入与显式时间| E[Sans-I/O Engine]
    E -->|状态变化和待办操作| D
    D -->|有界在途请求| A[准入与中心服务]
    A -->|带身份的结果| D
    D -->|交付或反馈| M[Publication / Subscription / Sink]
    D -->|可恢复写入| I
    D -->|已确认事实| O[领域 Probe]
```

| 所有者 | 持有内容 | 边界 |
| --- | --- | --- |
| 协议 Engine | 解析进度、事务及合法状态、编码与重传所需的协议数据、协议期限 | 同步方法接收显式输入与时间，不创建任务、不等待外部服务、不持有中心资源 |
| 会话 Driver | 唯一 Engine、连接与传输代次、待办请求、业务资源、取消令牌、预算和终态 | 发起 I/O，选择下一步，将结果按顺序交还协议。不会在借用 Engine 时等待鉴权、中心或 Sink |
| 传输适配器 | Socket、TLS、HTTP 连接、数据报目的地、实际读写及 flush 进度 | 只报告真实的传输结果，不解释发布、播放和鉴权 |
| Listener / Endpoint | 接受连接、共享 UDP 分流、路由表、子任务和全局容量 | 按代次注册与回收，单个会话的慢操作不得阻塞其他会话 |
| 业务服务和交付驱动 | 授权、资源注册、订阅顺序、回放、恢复和消费结果 | 通过类型化操作和有限结果交互，协议状态只在会话内提交 |

一个所有者可以管理多个并发 Future。每个 Future 取得操作所需的独立输入和句柄，返回计划或结果。允许特定传输使用单独的读写任务，例如共享 UDP 路由与 WebRTC TCP 连接，前提是生命周期、容量和结果归属明确。禁止用跨 await 的 Engine 锁代替顺序管理。

### 2.1 保留三类驱动

1. **连接状态机。** RTMP、RTSP、WebRTC、MoQ、TURN 等由专用状态机处理时间、输入、输出与控制。保留 [TransportEngine::drive](../../proto/webrtc/src/peer.rs) 一类借用回调或 [RTMP step](../../servers/rtmp/src/engine/session_engine.rs) 一类增量接口，避免强制所有协议构造同一个事件集合。
2. **独立请求或报文。** 独立 STUN Binding 沿用 [无状态引擎](../../servers/stun/src/engine.rs)。涉及远端材料时由有界事务承接。客户端 STUN 的重传和响应匹配仍有状态。Tower 只包装能独立执行的请求或后端查询。
3. **框架按需轮询。** HTTP 保留 Axum / Hyper 的连接和 HTTP 协议驱动。HTTP-FLV 由 Body 拥有订阅和封装状态，按 [Body::poll_frame](https://docs.rs/http-body/latest/http_body/trait.Body.html#tymethod.poll_frame) 的需求产出。SSE 同理由 Body 推进游标。禁止额外复制一套无界生产者任务。

## 3. 单轮推进与公平性

各 Engine 保留自己的类型。下面的返回值只描述增量解析的公共语义，是否抽成公共 Rust 类型取决于真实复用情况。

```rust
enum Step<E, Wait> {
    Event(E),
    Progress,
    NeedInput,
    Blocked(Wait),
    Yield,
    Closed,
}
```

`Event` 交付一个可处理的协议事实或待办操作。`Progress` 必须已消费字节、推进状态或完成一项输出。`NeedInput` 需要更多输入。`Blocked` 要指明依赖的事务、流量额度或容量。`Yield` 表示仍有即时工作但本轮预算已经耗尽。错误以领域 Result 表达，不能变成空进度。

### 3.1 每一轮的顺序

1. 读取当前单调时间。检查停止、撤销和总期限，必要时进入收尾。先处理已经到期的强制失效，再按预算推进重传、保活等维护。对同一时刻的事件制定确定顺序。
2. 从上次轮转位置开始，给网络输入、写进度、控制、外部完成、媒体与协议内部工作各自的机会。单个分支只处理一个有界批次，可立即完成的操作也计入预算。状态改变时重新检查依赖，禁止只按轮首状态继续发送过期数据。
3. 将状态机产生的控制、媒体和异步请求移入对应的有界位置。已完成的操作同步核对身份并提交。新产生的事件在休眠前继续处理或标为下轮立即工作。
4. 用最新状态重算最早期限和各唤醒条件。仍有即时工作时结束本轮并安排续调。只在确实需要输入、时间、结果或容量时等待。无唤醒源且未结束属于驱动错误。
5. 每次被唤醒后重新取时间与状态。回调式 poll 在耗尽预算且还有工作时登记一次自唤醒。异步循环在批次间协作让出执行权。没有进展的 Blocked 必须等待其依赖，禁止无条件自唤醒和空轮询。

[Tokio select!](https://docs.rs/tokio/latest/tokio/macro.select.html) 只对本次轮询中的分支做选择。固定 `biased` 顺序需要自行保证后续分支有机会运行。取消可以优先，常就绪的 UDP 和媒体不能一直排在计时器之前。不要假设改用默认分支顺序就能约束分支内部的长循环。

### 3.2 预算必须覆盖内外两层

| 范围 | 预算 | 达到上限时 |
| --- | --- | --- |
| 一轮计算 | 输入字节、解析步骤、数据报、媒体帧、输出字节、外部完成数 | 保留游标与轮转位置，剩余工作下一轮继续 |
| 一条连接 | 未解析输入、分片、已编码未写数据、队列中的包和在途操作 | 停止相应生产，保留控制和清理容量，按协议返回过载或关闭 |
| 一个共享端点 | 活跃会话、未完成握手、来源额度、排队字节、待回写报文、后台任务 | 显式拒绝新工作或丢弃允许丢失的报文，保留已建立会话的处理能力 |

[RTMP](../../servers/rtmp/src/session.rs) 和 [RTSP](../../servers/rtsp/src/session.rs) 现在用 512 KiB 水位判断是否再取最多 64 帧。整批编码和控制响应仍可能越过水位。软水位控制何时暂停和恢复拉取，硬上限决定是否有空间接纳下一项。按受检的最大编码长度预留，无法提前界定时分段编码或使用受限暂存区。一次取出的整批、共享底层大块的切片、协议内缓冲和写任务排队都需纳入总量。单项大于硬上限时立即返回明确错误，不能无限等空位。

同步解析一次只能做有限工作。一个视频帧可能产生很多 RTP 包，一个 UDP 批次可能产生很多 QUIC 事件。跨轮保存尚未完成的分片、轨道、数据包和操作位置，不能把一次内部 drain 算作一步。预算必须容许合法的最小单元取得进展。阈值由 [受检配置](03-construction-and-validation.md) 提供，压测后确定默认值。

## 4. 时间与超时

生产驱动从同一单调时钟取值并传给 Engine。测试向 Engine 传入受控的 `std::time::Instant`，Tokio 驱动可用 [tokio::time::Instant](https://docs.rs/tokio/latest/tokio/time/struct.Instant.html) 在边界转换，确保暂停时间的测试中读时钟和睡眠来自同一时间轴。NTP、协议日期等墙钟值通过 [ClockAnchor](../../servers/rtp/src/clock.rs) 或显式输入提供。新建轨道按实际创建时刻设置起点。握手随机数、事务 ID 和 RTCP 抖动从受控入口取得，便于重放测试，生产仍满足协议的随机性要求。

| 期限 | 起点与更新条件 | 到期处理 |
| --- | --- | --- |
| 建连、握手、鉴权、协商 | 操作开始时固定，子阶段取本地上限与剩余总预算的较小者 | 停止新副作用，使事务失效，释放准备资源 |
| 读空闲 | 收到符合该阶段定义的有效输入时更新。单个消息的组装另有总期限 | 区分对端静默、截断、主动暂停读取和下游过载 |
| 写停滞 | 输出从空转为非空时启动，底层实际接受正数字节时更新，排空后撤销 | 返回写停滞。新入队、可写通知和 Pending 均不能续期 |
| 最老待发项年龄 | 原始入队时间固定，部分写和后来入队均不改写 | 对尚可裁剪的数据执行 Topic 04 策略，已开始的可靠单元超限则关闭 |
| RTCP、ICE、DTLS、QUIC、STUN、TURN | 对应协议状态机提供下次重传、刷新、维护和过期时间 | 调用协议处理函数，保留其退避、抖动、次数与最终失败语义 |
| 输出合并、消费恢复 | 首个未刷新字节或首次积压时启动 | 刷新低频内容，或执行媒体恢复及终止策略 |
| 资源过期、撤销、关停与排空 | 取授权、资源和上级剩余绝对期限的最早值 | 终止受保护操作并限时清理，不能被进度无限延长 |

本轮结束取全部适用期限的最小值，`None` 表示没有对应计时任务。出现更早的期限必须使等待更新。到期函数需要消费当前到期项、安排未来时刻、明确阻塞来源或结束。错过多个维护周期时按协议跳过或合并，限制单轮补偿次数。控制命令与休眠分支被反复打断时不重新创建完整超时窗口。外层 timeout 无法约束没有让出执行权的同步循环。

典型正例是 [WebRTC 引擎](../../servers/webrtc/src/engine/mod.rs) 汇总传输、序号缺口、维护与 RTCP 期限，[STUN 事务池](../../proto/stun/src/tx_pool.rs) 独立处理 RTO，[TURN 分配](../../servers/turn/src/allocation_engine.rs) 处理租约。保留这些策略，统一由外层选择最早唤醒时刻。

## 5. 读写与取消契约

### 5.1 输入和 EOF

- TCP 与 TLS 使用连接持有的输入缓冲。一次 read 的结果可以是半条、恰好一条或多条协议消息。先检查头、声明长度、分片总量和连接总量，再申请内存。部分解析保留准确游标，处理已完整的前缀后才等待更多输入。
- [RTMP Chunk 读取](../../formats/rtmp/src/chunk/reader.rs) 已区分消耗了片段与完整消息。统一向上暴露实际进度，删除把已消费片段转换成普通错误再循环的适配。除单条消息上限，还要约束所有 CSID 的未完成消息总量。
- [RTSP 文本和交错帧](../../formats/rtsp/src/lib.rs) 分别限制头部、声明正文和交错帧大小，在等待完整正文之前拒绝超限值。通用 [wire](../../wire/src/traits.rs) 的完整帧上限无法独自覆盖所有协议解析中间态。适合单流分帧的路径可以复用 [Decoder / decode_eof](https://docs.rs/tokio-util/latest/tokio_util/codec/trait.Decoder.html#method.decode_eof)。
- EOF 先处理完整消息和允许刷新的尾部。残缺报头、截断帧、协议允许的半关闭、正常媒体结束、连接重置各自有结果。UDP 保留报文边界、来源、目的和传输实例，不能把零长度数据报当成 TCP EOF。

### 5.2 TCP 与 TLS 的写入游标

有序字节流保留一个权威写游标，可沿用 Engine 管理的输出切片，或将已编码单元完整移交给传输队列。一个字节在同一时刻只有一个推进者。输出单元保存剩余字节、已提交位置、原始入队时间、完成标记和传输代次。

| 单次写结果 | 驱动动作 |
| --- | --- |
| `Ok(n)` 且 n 大于零 | 验证 n 未越过提供的切片，精确推进该前缀。跨越多个边界时按顺序通知完整单元，单元内的剩余字节留待下次 |
| 非空输入返回 `Ok(0)` | 报告 WriteZero，结束当前传输，禁止当作成功排空 |
| Pending 或暂时不可写 | 保存原游标并登记可写唤醒，继续处理其他来源。可重试错误也受轮次和期限约束 |
| 永久错误或写期限到达 | 终止未完成单元，结算实际写入量与失败。禁止在同一字节流上从头重放 |
| flush 或 shutdown 仍未完成 | 保持明确的刷新或关闭阶段，独立推进并受剩余期限限制 |

例子中 A 为 6 字节，B 为 4 字节。连续写入结果是 2、Pending、5、3。第一次只计 2 字节，第二次不移动，第三次完成 A 并保留 B 的 3 字节，最后一次完成 B。中途有新的控制回复也不能插入已开始的 A，或越过依赖它的先前响应。控制容量的作用是允许接纳和在合法边界调度，不能破坏协议顺序。

在 [Tokio 的取消安全约束](https://docs.rs/tokio/latest/tokio/macro.select.html#cancellation-safety) 下，可重建单次 [write](https://docs.rs/tokio/latest/tokio/io/trait.AsyncWriteExt.html#method.write) 等待。多步 read_exact、write_all、解析、握手、HTTP 请求与跨任务预约须由长期对象保留已完成部分或原 Future。被其他分支打断后，禁止重新从原始输入开始。若取消时彻底销毁连接且不再复用，明确丢弃剩余工作并结算即可。TLS 写入接受的是明文字节，flush 和底层实际发送各有语义。

### 5.3 数据报、RTP 与 QUIC 的提交边界

对独立数据报保留完整内容、目标、Socket 代次与截止时间。成功提交整包才确认。失败、过期、主动丢弃和路径失效分别报告。短结果按异常处理，绝不把余下字节当作新数据报补发。按路径与轨道轮转，保证 RTCP、握手和其他控制有容量。可靠控制不能沿用实时媒体的丢弃策略。

[RTSP 打包](../../servers/rtsp/src/engine/media.rs) 当前在编码与排队前调用 [on_outbound_rtp](../../servers/rtp/src/track_engine.rs)，会更新发送统计和重传历史。[RTCP 报告](../../servers/rtp/src/rtcp_context.rs) 在生成时已推进发送状态。目标分成以下步骤。

1. 生成时预留序号、生成协议所需的时间戳和报告快照，带上有界的完成标记。已分配序号按协议处理，禁止失败后简单回退共享计数器。
2. UDP 整包接受或 TCP 写入游标越过完整交错包边界后，才提交该包的发送统计和有效重传历史。写入独立 writer 的通道只表示已排队，必要时由 writer 回传完成结果。
3. 同一报告在途时禁止反复生成。成功只结算它覆盖的统计区间，保留生成后新增的数据。失败解除在途状态，按协议重新安排报告时间，避免原到期项导致忙循环。

QUIC 另有两层进度。将应用字节交给 quinn 时只推进它实际接受的前缀，Blocked 时保留剩余部分，等待 Writable 或额度。已有的 [流缓冲、FIN 和待开流队列](../../proto/moq/src/connection_driver.rs) 还需限制总字节和条数。quinn 产出的 Transmit 需在有发送容量时提取，复用 scratch 前移交发送或保存独立内容。提取后 QUIC 状态已经变化，UDP 回写失败由传输策略报告，不得回滚 quinn 或自行重放应用请求。FIN 提交、对端确认与单次 UDP 发出是不同的阶段。

## 6. 在途事务、顺序与回滚

```mermaid
stateDiagram-v2
    [*] --> Preparing
    Preparing --> Pending: 发起一次外部操作
    Pending --> Validating: 结果到达
    Validating --> Committed: 身份与期限仍有效
    Pending --> Cancelled: 取消或超时
    Preparing --> Released: 准备失败
    Cancelled --> Released: 回收未提交资源
    Validating --> Released: 失效或拒绝
    Committed --> [*]
    Released --> [*]
```

- 发起前记录操作 ID、资源或连接代次、协议事务信息、依赖关系和绝对期限。只移动独立载荷与句柄进入 Future。单在途场景存一个 Future，多路场景使用有容量上限的集合，参考 [WebRTC 建会](../../servers/webrtc/src/server/opening.rs)。
- 等待外部结果时只暂停依赖该结果的命令。RTMP 和 RTSP 可按会话串行化有副作用的控制。不能安全越过前一命令时保留后续输入并在达到上限时停读。仍推进可用输出、时钟、独立传输与停止。MoQ 按请求和流约束依赖，允许独立请求继续。
- 回执到达，先核对事务、授权、取消、代次及版本，再同步提交。停止和到期已被观察到时拒绝新的业务提交。已提交的外部操作需要由所有者完成对账。丢弃迟到结果时要释放其中的 Publication、Subscription、Socket 与 Permit，不能让延迟回调触及后继资源。
- 取消后不复用旧 Future 或旧请求 ID。既有协议的挑战、QUIC 重传、RTSP 传输回退和应用重新发起分别建模。授权重试和跨源限制见 [Topic 02](02-request-context.md)，内部命令的排队与回执由 [Topic 08](08-typed-command-services.md) 细化。

以首个 RTSP 录制 SETUP 为例。固定 ANNOUNCE 授权目标，准备传输、UDP 端口、轨道状态和可写响应，最后获取发布。验证仍有效后一次安装角色、轨道和响应。准备失败只释放本次临时资源，后续轨道失败保留已安装轨道。若成功响应写到一半连接失败，走已提交会话的关闭流程。PLAY 首次 UDP 出包前等待对应控制响应完成本地写入，缓冲型传输还需完成必要刷新。此约束只定义本地顺序，不承诺两个网络通道的到达次序。

## 7. 各协议的迁移决定

### 7.1 RTMP 与 RTSP

- 在 [RTMP 服务端](../../servers/rtmp/src/session.rs) 现有单次读写和 [客户端 Engine](../../clients/rtmp/src/engine.rs) 的前缀确认上收敛双端实现。保留握手、ACK、Chunk、事务 ID 和 PendingPublish / PendingPlay 屏障。播放中的读空闲规则沿用协议角色语义，不能把安静的播放端统一判成超时。
- [RTSP Engine](../../servers/rtsp/src/engine/mod.rs) 拥有控制顺序与轨道协议状态，Driver 拥有 Socket、资源和计时。把 [UDP 轨道](../../servers/rtsp/src/session/udp.rs) 的固定顺序改为轮转。处理 [客户端](../../clients/rtsp/src/engine.rs) 的 Digest、保活和 UDP 回退时，校验当前连接代次，旧 TCP 回复或 UDP 包不得进入新会话。
- 删除双端无期限的整体排空路径。正常停流以同一套单步写入规则限时完成最后一批。保留 [RTMP 服务](../../servers/rtmp/src/server.rs) 与 [RTSP 服务](../../servers/rtsp/src/server.rs) 已有的外层停服能力，将协议内收尾和超时结果纳入会话终态。

### 7.2 WebRTC

- 保留 [共享传输引擎](../../proto/webrtc/src/peer.rs) 和 [双端写队列](../../proto/webrtc/src/transport/outbound.rs) 的控制预留、绝对期限及成功后出队。细分媒体主动丢弃、通道排队、UDP 接受、发送错误和选中路径关闭。失效候选只清除自身积压，不能关闭已选中的其他路径。
- [客户端信令](../../clients/webrtc/src/client/session.rs) 已跨轮保存单次 PATCH，继续由同一操作持有 ETag。ICE 重启、重新绑定和选层完成须检查当前资源版本。取消后不重复 PATCH 或 DELETE。
- [服务端路由](../../servers/webrtc/src/server/routes.rs) 的控制和删除预留依赖单个生产者。多生产者场景必须原子预留或拆通道。将落后追帧转给 [Topic 04](04-media-delivery.md)，每轮同时推进 ICE、DTLS、RTCP、控制、写入与媒体。

### 7.3 MoQ

- 保留共享连接驱动，客户端与服务端共用一次受预算限制的协议推进逻辑。处理可读流、端点事件、业务事件、流写入和 UDP 待发数据后，按 Quinn 的约定重取期限。若又产生即时事件或待发数据则续调，不能拿着旧期限睡眠。
- 保留控制流优先和同批 FIN 先于业务提交的规则。跨轮切分输入时保留对应请求的未决标记，必须完成相关取消检查才能接受请求或安装别名。开流额度晚到时丢弃已经取消的请求。不可因一条流持续繁忙而无限推迟其他流的 FIN。
- 将 [首帧等待](../../servers/moq/src/session/egress.rs)、[发布交付](../../servers/moq/src/session/ingest.rs) 与授权移出连接推进中的内联等待。Bootstrap、控制流和待发包各有额度。停服和业务结束分别记录，完成终止时必须把必要的 Endpoint 事件交回路由所有者。
- [服务端入口](../../servers/moq/src/server.rs) 对连接事件 `try_send` 的所有错误都移除路由。改为区分 Full 和 Closed。Full 保留活动路由，只丢允许丢失的数据报并计数。必须交付的端点控制使用独立有界路径，超限时明确结束对应连接。Closed 或终止回执只移除匹配的路由实例。限制目前无界的 EndpointFeedback，避免两个方向同时等待对方释放容量。

### 7.4 STUN 与 TURN

- [STUN UDP](../../servers/stun/src/server.rs) 的本地验证可同步完成。远端材料查询按来源和全局容量调度，保留事务所需报文与地址，限制总字节和时间。TCP 有独立读取、组装与写入期限。[客户端](../../clients/stun/src/client.rs) 的连接与首写受建立期限约束，开始事务后由事务池决定重传。
- [TURN UDP](../../servers/turn/src/server.rs) 已在队满时保留活动路由。延迟关闭通知还要核对地址与代次。只有 Binding 的独立请求优先按无状态路径处理。必须保留的未分配会话有闲置期限及数量上限，[现有会话期限](../../servers/turn/src/session_engine.rs) 主要覆盖 EVEN-PORT 预留。分配、权限与绑定保留自己的期限。
- 会话发送 Allocation 命令后保留待回执事务，继续接收分配事件。可靠控制回复、终止通知和可丢的数据报分开处理。[TURN 客户端](../../clients/turn/src/session.rs) 的中继接收者过慢时按有界数据报策略处理，仍推进 [刷新和租约](../../clients/turn/src/engine.rs) 与 Deallocate。

### 7.5 HTTP-FLV 和 HTTP 传输

[封装 Engine](../../servers/http/src/sessions/httpflv/engine.rs) 按最老未刷新的内容计算期限。Body 的 poll 同时注册接收与定时唤醒。首个有效媒体、达到字节阈值、合并到期和正常 EOF 均可产出，尾部最多一次。单次 poll 限制跳过无输出帧的次数。下游没有继续轮询时，Body 无法自行把数据写给对端，外部停服、授权期限及资源回收需要独立可唤醒的所有者。

客户端以最后一次非空 Body 进度计算绝对读空闲期限，控制消息不能续期。主动暂停摄取时使用单独的消费过载预算。审查 [Native](../../clients/utils/src/http/native.rs) 与 [Hyper](../../clients/utils/src/http/hyper_backend.rs) 的请求和读取进度，跨轮持有不可重建操作。保留 Hyper 连接推进与 Body 消费之间的依赖。协议外层依然负责取消、凭据作用域和唯一清理。

## 8. 关闭、依赖与实施

### 8.1 有限退出

| 终止原因 | 操作与结果 |
| --- | --- |
| 正常媒体 EOF | 停止接受新输入，处理完整尾部，限时写出允许排空的数据，执行协议结束动作并关闭资源。完成后才报告正常结束 |
| 客户端 Stop、显式删除或停服 | 使待提交请求失效，停止非必要媒体。按剩余预算完成协议允许的 TEARDOWN、DELETE、关闭通知与清理，停止信号不需要普通队列空位 |
| 协议错误、读写异常、授权失效或超时 | 记录主因，停止受影响的工作。在传输仍可使用且协议允许时限时发送错误响应。已损坏的字节流不再拼接新响应 |
| 上级强制中止或对象释放 | 同步 Drop 释放唯一句柄与许可，不等待网络。上级继续回收受管任务。未得到确认的远端清理不得记录为成功 |

[共享 TCP 接受循环](../../servers/utils/src/tcp.rs) 已有子取消令牌和 JoinSet。[应用](../../yam_server/src/lib.rs) 目前给协议与中心的顺序退出共用 5 秒。目标是先停新入口，再结束协议会话、归还资源，随后停止中心，最后排空观测。每层传递剩余期限并为后续阶段保留预算。到期中止仍在运行的任务并回收结果。记录清理失败，保留原始终止原因。不要在 Drop 中启动脱离管理的异步任务。

### 8.2 复用边界

解析与协议状态留在已有 Engine 和 proto 模块。运行时逻辑留在各自客户端、服务端与传输适配器。先在 RTMP、RTSP 双端验证写游标与可控时钟夹具，再提取无媒体依赖的公共原语。只有接口、错误和容量语义一致时才共享实现。保留 [CI 的依赖隔离](../../.github/workflows/ci.yml)，不为复用调度把 Stream Center、codec 或 HTTP 带进独立 STUN/TURN。`media-core` 继续保持无运行时依赖。

内部命令的有界队列、答复与服务句柄交给 [Topic 08](08-typed-command-services.md)。Listener 的创建、注入和失败回滚交给 [Topic 09](09-service-composition-and-lifecycle.md)。帧头、变长字段与编解码适配细节交给 [Topic 10](10-wire-codec-and-adapters.md)。迁移以端到端路径为单位，随调用方删除原有的重复 drain、临时停止转发和旧类型，不保留双套行为开关。

### 8.3 验收顺序

| 阶段 | 优先级 | 验收条件 |
| --- | --- | --- |
| 07-A | P0 | 建立脚本化读写与可控时钟夹具。2、Pending、5、3 的写入脚本不重复字节或完成回调。覆盖零写、短读、截断、flush 卡住、取消和错误后的清理 |
| 07-B | P0 | [MoQ 双端内存测试](../../servers/moq/src/tests.rs) 与 [客户端测试](../../clients/moq/src/engine/tests.rs) 覆盖两种 ALPN，关闭统计唤醒，首批发送后只推进时钟。验证新期限、重传、流控与 [FIN 取消](../../proto/moq/src/moqt_engine/tests.rs) |
| 07-C | P0 | 持续媒体与 UDP 流量下仍能推进硬期限、每轨 RTCP、控制和停止。人为把单轮预算降到一个最小单元，验证没有丢唤醒、空转或控制饥饿 |
| 07-D | P0 | [RTMP Engine](../../servers/rtmp/src/engine/session_engine/tests.rs) 和 [全双工测试](../../servers/rtmp/src/session/tests.rs) 覆盖慢鉴权、挂起发布、长拆包、批量超水位、读写并行、写停滞和超时后晚到的资源 |
| 07-E | P0 | [RTSP Engine](../../servers/rtsp/src/engine/tests.rs)、[会话测试](../../servers/rtsp/src/session/tests.rs) 与 [RTP 轨道测试](../../servers/rtp/src/track_engine/tests.rs) 覆盖 SETUP 逐阶段失败回滚、UDP 发送失败、TCP 交错包部分写和 RTCP 报告区间的成功与失败 |
| 07-F | P0 | [WebRTC 服务端](../../servers/webrtc/src/session/tests.rs) 与 [客户端取消测试](../../clients/webrtc/src/client/tests.rs) 覆盖满队列仍响应 PATCH、旧候选关闭、ETag 一次提交及取消后最多一次 DELETE |
| 07-G | P0 | [TURN 分流](../../servers/turn/src/server.rs) 与 MoQ 验证 Full 保留、Closed 比对代次、旧任务晚退出。测试两个方向容量均为 1 时的控制响应、纯 Binding 回收和 STUN 慢后端隔离 |
| 07-H | P1 | HTTP-FLV 稀疏音频到期刷新，控制洪泛不延长读空闲。两种 HTTP 后端取消时不会重放请求。[阻塞 Sink](../../clients/webrtc/tests/webrtc_server_e2e/backpressure.rs) 的测试推广到各拉流驱动 |
| 07-I | P1 | 正常 EOF、连接重置、主动停止、任务 abort 与应用停服均有界退出。验证路由、任务、配额和活跃资源计数回到基线，清理失败不覆盖主因 |
| 07-J | P1 | 压测混合慢连接、控制突发和多轨输入，记录总内存、最长积压、控制尾延迟、计时偏差和单轮工作量，确定默认预算，删除旧循环与重复包装 |
