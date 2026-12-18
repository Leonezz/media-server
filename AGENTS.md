# YAMS 开发指南

本仓库是 Rust 2024、nightly 的媒体服务器与客户端工作区。依赖版本在根 `Cargo.toml` 统一声明。先读涉及的设计、当前实现、调用方和测试。设计文档的“现状”可能描述旧版本，示意代码也可能省略参数。执行约束以设计的契约和验收条件为准，对照当前接口落地。

## 开始改动前

1. 从一条实际路径追踪输入、决策、提交、交付和释放。指出哪一层拥有可变状态，谁能关闭它，什么事实才算成功。
2. 在相邻协议中寻找相同的策略与不同的语义。相同约束只有一个实现，协议差异留在各自的模块。例如多个清单可共用分片窗口、轨道计划和授权流程，各自负责语法与刷新规则。
3. 选能表达约束的最小模式。无需为旧接口保留兼容层。替换时同步迁移工作区内的调用方和测试，移除失效的入口、依赖、开关与重复实现。保留协议约定及真实互通要求。

## 代码放在哪里

| 位置 | 拥有的职责 | 边界 |
| --- | --- | --- |
| `wire/` | 字节、位、文本游标，长度回填，解析诊断 | 核心不依赖异步运行时。流式 I/O 接入按 feature 隔离 |
| `codec/*` | 编码语义、参数集、有效配置、样本单元 | 不处理传输、容器路由或中心注册 |
| `formats/*` | 报文、容器、清单的语法、字段约束与读写 | 生产和检查共用语法。保持纯格式可独立构建 |
| `media-core/`、`stream-types/` | 前者负责媒体帧与交付策略，后者负责流身份、轨道、回放与选层值 | 共享值不持有连接、协议会话或鉴权凭据 |
| `adapters/*` | 格式与媒体帧之间的双向映射、封装计划、时钟换算 | 不依赖 `stream-center`，不打开文件或建立连接 |
| `proto/*`、协议私有 `engine` | 同步协议状态机、合法转换、动作与期限 | 双端确有共享语义才提取到 `proto/`。不持有 Socket、任务或中心资源 |
| `servers/*`、`clients/*` | 协议入口、会话驱动、传输、错误映射与清理 | 分别复用 `servers/utils`、`clients/utils` 的接入能力，避免跨协议复制控制循环 |
| `streamcenter/` | 发布代次、注册、订阅、时间线、回放和分发 | 只接收类型化业务输入。路由、原始参数与协议格式留在入口 |
| `diagnostics/` | 错误上下文、源码位置、安全报告和属性宏 | 保留标准错误源链。无全局日志、协议或运行时依赖 |
| `observability/`、`analyzer/*` | 运行事实与诊断采集 | 观测可关闭，业务行为和资源身份不受影响 |
| `yam_server/`、`yam_client/`、`src/` | 配置合并、依赖装配、命令和进程生命周期 | 库接收最小依赖集。宿主拥有全局运行时、日志和信号 |

按所有权、变化原因与测试边界拆模块。`lib.rs` 声明必要的公开入口，内部实现优先私有或 `pub(crate)`。当一个文件同时管理注册表、等待者、传输输出和任务退出时，把这些职责分开。大型测试按行为或协议分组，复用 fixture。不要按行数机械切分，也不要为复用少量语句引入万能 trait、全局注册表或通用事件总线。

## 从哪里开始迭代

新增或修改报文、清单、容器或编码语法时，同步落实 [Wire Inspect 接入与验收](#wire-inspect-接入与验收)。只改写出路径时，也要用实际生成的字节验证。

- **新协议**　沿 [RTMP Engine](servers/rtmp/src/engine/session_engine.rs) 和 [Session](servers/rtmp/src/session.rs) 查看状态机与驱动如何分工。独立请求可以直接用函数处理。HTTP 流式输出参考 [HTTP-FLV Body](servers/http/src/sessions/httpflv/session.rs) 按需拉取，避免额外的无界生产任务。
- **新编码或容器**　先定义有效配置、样本表示和可支持的组合，再沿输入解析、媒体映射、输出协商、初始化数据、样本写出逐段接入。检查录制、回放与切层。无法表示的组合在交付前明确拒绝。参考 [Wire 契约](wire/src/traits.rs) 和 [FLV 单一解析入口](formats/flv/src/tag/reader.rs)。
- **新公共能力**　先确定策略归属，再复用机制。例如 [客户端交付驱动](clients/utils/src/sink/driver.rs) 管理 Sink 进度和背压，[中心资源对象](streamcenter/src/events/ownership.rs) 管理发布与订阅，[信令交接](servers/signaling/src/handoff.rs) 管理建会结果的领取和撤销。不要在每个协议再实现一个同义版本。

## 模式选择与必须保持的约束

### 构造和配置 · [Topic 03](docs/design/03-construction-and-validation.md)

| 场景 | 首选做法 |
| --- | --- |
| 输入已合法，组合不会失败 | `new`。单个独立可选能力用消费自身的 `with_*` |
| 需要校验的值或组合 | `TryFrom` / `try_new`。用私有字段、新类型、`NonZero*` 和带数据的枚举消除非法状态 |
| 多个可选项、重复项或跨字段约束 | Builder 接收必填项，`build` 做最终组合校验。只有合法默认值才实现 `Default` |
| 前一阶段完成才能操作 | 用不同类型体现阶段，如 `Prepared*`、`AuthorizedRequest<T>` |
| 文件、环境变量和 CLI 输入 | 先按优先级合并，再转为受检配置。保留字段和来源用于报错。库、CLI 与反序列化共用同一组约束 |

在分配大缓冲、绑定端口、发请求或打开输出文件前完成静态校验。可失败的变更先生成候选计划，准备成功后再提交。各构造路径对非法值的处理必须一致，避免入口拒绝、库内静默改值。

### 请求和权限 · [Topic 02](docs/design/02-request-context.md) · [Topic 05](docs/design/05-admission-and-middleware.md)

- 入口按协议解码一次，校验重复、冲突、未知参数和长度。区分 `RequestMeta`、凭据、类型化意图、`PlaybackOptions` 与协议局部参数。原始签名材料只借给验证方。
- 先做有界的路由、容量和身份检查，再做昂贵解析与资源分配。通过 `AdmissionService` 认证和授权，业务操作消费已授权目标。改变流、层、动作或扩大范围时重新授权，继承最早到期时间。非法凭据不得降级为匿名。
- HTTP 用 Axum 提取器和 Tower `Service` / `Layer` 处理独立请求。就绪与调用使用同一服务实例。响应返回后仍占用的配额交给 Body，直到结束、出错或 Drop。Hyper 负责 HTTP 传输。
- 长连接由专用状态机驱动。可组合的独立查询可用 Tower，可替换的认证与授权规则用策略模式（Strategy），简单规则用函数。逐包、逐帧热路径不装中间件链。
- 客户端复用 `clients/utils` 的 HTTP、拨号、TLS 和凭据范围校验。重定向、清单子资源、控制和清理地址都要检查。错误、Debug、指标及追踪不得暴露凭据、签名 URL 或原始 SDP。

### 资源和内部通信 · [Topic 01](docs/design/01-stream-ownership.md) · [Topic 08](docs/design/08-typed-command-services.md)

- 用 `StreamCenterHandle` 访问中心。可克隆的身份和查询句柄与唯一的 `Publication` / `Subscription` 分开。正常关闭等待确认，Drop 同步兜底。只清理当前操作实际取得的资源，文件输出同理。
- 只需要当前流用 `SubscribeRequest::current`，已绑定发布用 `same_publication`，依赖协商快照用 `negotiated`。协商与订阅使用相同 RID 和版本策略。派生资源、缓存、异步结果与清理都要核对实例代次。同名重发、窗口重建、切层和重连不能让旧结果覆盖新状态。
- 同一所有者内直接调用。跨任务命令使用有界的类型化句柄和一次性回复，如 `WebRtcSignaling`。按数量、字节和期限计费，给清理保留容量。资源交付区分领取与撤销。提交后超时可能意味着结果未知，不自动重试副作用。
- 最新快照用 `watch`，历史事实用有界有序事件，媒体走专用交付通道。等待时先订阅再一致地检查状态，通知只用于唤醒。

### 媒体交付与驱动 · [Topic 04](docs/design/04-media-delivery.md) · [Topic 07](docs/design/07-protocol-engine-and-driver.md)

- 有状态协议优先用 Sans-I/O。Engine 只接收输入、完成结果与显式时间，返回动作。Driver 独占推进权，执行 I/O、计时与外部调用。分片、重传、重载、切层等协议决策各有一个所有者。禁止持 Engine 锁跨 `await`。
- 每轮限制字节、帧数和工作量。慢读、慢写、鉴权、等待 Sink 时仍推进控制、取消与期限。记录部分写入游标，区分排队、接受、写出与确认。状态变化后重新计算期限，区分到期推进和 EOF 排空。
- 客户端复用 `SessionOptions`、`DeliveryDriver`、`FrameSink` 和 `SequencedMediaFrame`。每处积压都要有适用的数量、字节、年龄与超时预算。分批解复用并推进 Sink，避免整段一次入队制造拥塞。
- `Ordered` 保留完整有序前缀，缺段、过载和截断显式返回。`Live` 在有效配置和可解码边界恢复，确认视频轨后即使静默也有恢复期限，纯音频独立推进。回放与直播交接不重不漏，慢订阅者不能阻塞源。

### 编解码和封装 · [Topic 10](docs/design/10-wire-codec-and-adapters.md)

- 先确定输入边界。完整记录用 `decode_exact`，允许剩余输入时用 `decode_prefix` 并处理余量。区分等待更多、截断与非法输入。校验长度、深度、计数、整数运算与展开后的累计预算，再分配或循环。
- 对内存缓冲使用 [`ByteWriter::transaction`](wire/src/byte_writer.rs) 等方式保护整条记录。长度、偏移与计数从实际写入派生。失败保留原有前缀，不提前提交封装状态。对已写入网络的字节保留真实进度。
- 每条轨道和层用同一份有效配置生成初始化数据、样本、编解码声明和分片属性。按声明解释载荷。配置切换与依赖样本有明确边界，等待、跳过、丢失与失败可区分。
- RTP 在同一 SDP 媒体段内按 PT 关联 `rtpmap` 和 `fmtp`，用 [RtpTrackSpec](adapters/rtp/src/sdp.rs) 校验协商结果。收发沿用选定的参数。时间戳按访问单元确定，序号按包推进，配置更新本身不消耗序号。
- 分清 DTS、PTS、有符号合成偏移、媒体时基和单调期限。保留精度并检查溢出。用实际样本验证时间线、独立解码声明和音视频尾部。

### Wire Inspect 接入与验收

`wire/` 提供游标和追踪机制，`formats/*`、`codec/*` 各自描述本层语法。**每个已消费的比特都有明确归属，每个读取的字段都能定位回原始输入。** 这项能力随基础库交付，用所属 crate 的测试验收。Analyzer 独立开发，基础库不依赖它的代码或开发进度。

**普通解析和 Inspect 共用一份语法。** 按[游标契约](wire/src/inspect/mod.rs)写泛型解析函数，生产入口直接委托。新增游标操作时同时实现普通与追踪路径。两者在相同输入、上下文和限制下，值、已提交的输入长度、余量、错误类别及失败位置须一致。

| 输入 | 接入方式 |
| --- | --- |
| 字节 | 实现 `WireInspect` 的 `decode_wire<C: ByteCursor>`，让 `WireDecode::decode` 调用 `Self::decode_wire(reader)`。依赖版本、长度字段宽度或参数集时用 `WireInspectWith<Ctx>` 显式传入。见 [FLV Tag](formats/flv/src/tag/reader.rs)。 |
| 位 | 用 `BitInspect` 或共享的 `BitCursor` 函数。用 `msb_fields`、`lsb_fields`、`msb_bits` 或 `rbsp_bits` 进入子结构。逐个读取标志和位段，避免只记录一个整数再用掩码拆字段。见 [VP8 帧头](codec/vp8/src/frame.rs)。 |
| 文本 | `TextInspect` 的 `parse_text` 和 `inspect_text` 共用 `decode_text`。用 `TextCursor` 的 `scope_str`、`record_str`、`try_map_str` 等记录原文子切片。偏移按 UTF-8 字节计算，禁止从规范化文本或首次匹配位置反推。见 [SDP 字段取值](formats/sdp/src/attributes/rtpmap.rs)。 |

**字段随读取记录。** 用 [WireSchema](wire/macros/src/lib.rs) 派生 `Self::F` 和 `Self::SCHEMA`，读取时传入字段句柄，如 `c.u16_be(Self::F.length)?`。仅派生元数据不会产生节点。使用稳定的语法名，保留原始值的类型和单位。条件字段按实际分支记录，重复项用 `scope_indexed` 或相应的索引读取方法。

- 长度前缀、类型标记、保留位、对齐填充、分隔符和尾位即使不存入业务对象，也用 `#[wire_transient(...)]` 对应的字段读取。派生值用 `#[wire_computed(...)]` 和 `computed`，占零位，不能替代原始字段。
- 组合结构用 `scope`，纯分组可声明 `#[wire_scope(...)]`。有长度边界的子记录用 `sub_bytes`，在闭包返回前显式处理子游标余量。父游标已跨过声明长度，不能据此认定子结构已读完。
- 禁止用跳过、裸切片另读或整段 `payload` 掩盖本层已知语法。未知扩展、加密内容或属于另一层的载荷保留明确的原始范围和可用的类型、长度及上下文，供独立解析。

**校准位置与连续性。** [BitSpan](wire/src/inspect/tree/span.rs) 使用相对本棵树原始输入的半开区间 `[start, end)`。按实际字节序、位序、符号和变长编码读取。RBSP 保留物理位置、`0x03` 转义表和逻辑 `effective_bits`，不能用去转义后的下标冒充原始偏移。

- 同一原始输入的连续子切片可用 `mount_subtree_here` 按真实起点挂载，偏移只换算一次，连同诊断和转义位置一起校验。Base64、解压等转换后的数据用 `attach_decoded_to_last` 保留独立字节和坐标。分片重组逐段保留来源，禁止把不相邻的区间合成连续原始范围。
- 用 `try_map_*` 等把非法值定位到具体字段。失败时保留已解析前缀、可用的原始位和诊断，区分 `Invalid` 与 `Truncated`。诊断可覆盖尝试读取但未提交的字节，不能借下一条记录补齐。
- 影响接受或拒绝输入的校验放在共享路径。`C::TRACING` 只控制附加解释。关闭时不建树、不为诊断分配或格式化。附加解释失败或[检查树预算](wire/src/inspect/tree/builder.rs)耗尽时显式报告，保持业务解析结果和游标进度。

**库内验收要同时断言 `InspectReport` 的 `parsed` 和 `tree`。**

1. 用独立字节向量或规范样例，通过 [`find_by_path` 和 `node_at_bit`](wire/src/inspect/tree.rs) 核对字段值、索引、位范围、原始切片及反向定位。仅测读写往返或根节点总长度不足以验收。
2. 对未裁剪的成功输入逐层检查覆盖。子项须落在父范围内，同层顺序消费的字段从起点到终点无空洞、无重复计数。单独核对转义位置，排除零位派生值和同一载荷的附加解释。
3. 按适用性覆盖分段输入、逐处截断、非法值、尾随数据和写出再读。完整记录对照 `decode_exact` 与 `inspect_bytes`，前缀对照 `decode_prefix` 与 `inspect_prefix` 的余量。失败时断言具体节点的状态、诊断范围及已保留的前缀。

例如用两字节长度前缀解析 [AVCC 样本](codec/h264/src/avcc.rs) `00 02 09 F0 00`。首个长度占 `0..2`，NAL 占 `2..4`。第二个长度 `entry[1].nalu_length` 仅有 `4..5`，状态为 `Truncated`。树中保留完整首项，普通游标和 `inspect_prefix_with` 都应留下未消费的末字节 `00`。

### 错误设计、传播与日志

新增或修改失败路径时，从出错点追到最终处理者。每层补上只有本层知道的事实。评审时必须能回答失败了什么、在哪里失败、哪次操作受影响、谁决定如何恢复或结束、在哪里能查到这次失败。参照 [诊断接口](diagnostics/src/lib.rs) 和 [截断 NALU 的跨层测试](wire/tests/diagnostics.rs)。

**按处理方式设计错误。** 模块用 `thiserror` 定义 `*Error` / `*Result`。调用方需要区分的取消、超时、截断、非法输入、过载、部分提交等必须能按类型或变体匹配。保留原始 `Error::source()`，禁止用 `to_string()`、`format!` 或通用 `Other(String)` 替代已有错误，禁止解析错误文案决定重试、协议响应或退出。回滚、关闭失败单独记录，保留触发清理的首个错误。

**在语义边界补上下文。** 用 `yams-diagnostics = { workspace = true, features = ["macros"] }` 和 `ResultExt`。把 `#[with_context]` 写在 `#[derive(Debug, thiserror::Error)]` 前，每个标记的单元变体各自生成 `#[source] ContextError`。保留独立的业务变体，禁止把所有失败收进一个 `Context` 变体。需要直接匹配下层类型时保留具体字段和普通 `#[from]`。

| 失败路径 | 要求 |
| --- | --- |
| 首次发现错误 | 保留实际值、预期值、单位和输入偏移等可用事实。需要记录创建位置时，在 `#[track_caller]` 构造函数中保存 `SourceLocation::caller()`，通过 `Reason::with_origin` 传出。源码行号和输入偏移分开记录 |
| 一个来源唯一对应上层变体 | 用 `#[context(from = LowerError)]`，直接 `?` 或 `.await?` 记录转换位置。避免 `map_err(UpperError::from)` 丢失调用位置 |
| 同一来源可能对应多个操作 | 各变体标 `#[context]`，用 `.at(AdapterError::DecodeVideo)?` 选定变体并记录位置 |
| 本层掌握额外事实 | 用 `.ctx(...)` 在失败时补充轨道、阶段、序号、已写字节等定位信息。经 `Diagnostic` 显式挑选安全原因码和字段，避免依赖下层错误文案 |
| 同类型向上传递 | 无新信息时用 `?`。需要区分调用点时用 `.here()?`。它只给已有上下文追加位置，普通同类型 `?` 不会自动记一层。成功路径禁止提前格式化、复制载荷或构造诊断字段 |

**在决定结果的地方输出一次。** 中间层继续返回错误时不重复打印。请求、会话、后台任务或进程的最终处理者必须处理失败，尤其检查脱离调用栈的任务、通道接收端、重试耗尽、回退和清理路径。禁止用 `let _ =`、`.ok()`、空分支或默认值静默丢弃意外错误。可忽略的结果须能说明原因和资源状态。

- 预期的取消、正常 EOF、等待更多输入和常规拒绝按协议处理，按需计数或用 `debug!`。影响交付的降级、丢弃和可恢复异常用 `warn!`。意外终止、启动失败、重试耗尽和不可恢复的内部故障用 `error!`。重复故障限频或聚合并保留次数，禁止逐包、逐帧刷日志。
- 确认日志级别或接收端启用后再调用 `DiagnosticReport::capture(&err)`。由所有者通过 `FailureSink` 或 `tracing` 输出操作、结果、原因码、报告、截断标志和可公开的关联 ID。无上下文时也要给出操作与安全分类。不能只写 “failed”。指标仅用低基数标签，位置和实例 ID 留在日志里。遵守接收端字节预算，关闭观测不得改变控制流、错误类型或资源清理。
- 按[请求安全约束](docs/design/02-request-context.md)逐字段选择。禁止直接输出未经审查的 `%err`、`?err`、整条源链、请求、凭据、签名 URL、原始 SDP 和媒体载荷。静态字符串也须审查。对端只接收协议允许的安全错误信息。

例如解码层只补充本次操作的事实。会话所有者确认异常终止后再输出一次，预期取消等分支在此前单独处理。

```rust
// 解码层
decode_nalus().ctx(AdapterError::DecodeVideo, |e| {
    frame!("flv.decode_video", track_id, dts_ms).with_reason(e.diagnostic())
})?;

// 会话终止处理分支
if tracing::enabled!(tracing::Level::ERROR) {
    let report = DiagnosticReport::capture(&err);
    tracing::error!(operation = "session.run", session_id, code = report.code(),
        truncated = report.truncated(), error = %report, "session terminated unexpectedly");
}
```

**验收失败路径。** 用真实失败输入断言上层变体、原始错误向下转型、关键字段和调用位置。涉及日志时用测试接收端断言最终失败只记录一次、预期退出不误报、敏感样本不出现。覆盖相关的重试、回退或清理分支，不能仅断言 `is_err()`。

### 观测与生命周期 · [Topic 06](docs/design/06-observability.md) · [Topic 09](docs/design/09-service-composition-and-lifecycle.md)

- 资源所有者通过领域 Probe 一次报告已确认事实。Observer 只做本地同步只读通知，不能改变控制流或等待 I/O。指标使用有限标签，快照、事件游标和关闭按实例隔离。原始 WireTap 独立启用、限制成本，保留包到帧的关联。
- 装配根显式注入依赖。先校验、准备资源，任务接管并确认后才发布实际可用的能力。失败逆序回滚。为派生任务保留取消和回收路径，避免无主 `spawn`。
- 退出先撤回发现、停新入口，随后限时结束会话并释放资源，再停中心，最后排空观测。传递剩余期限，超时后中止并回收。保留最初失败原因。

## 开发与评审检查

- crate 用 kebab-case，模块用 snake_case，类型用 CamelCase。按标准库、外部、工作区、本模块分组导入。按需开启 Cargo features。逐条检查[错误设计、传播与日志](#错误设计传播与日志)，确认没有丢失错误源、静默失败或重复记录。
- 新协议先测纯状态机，再测驱动与真实端点。覆盖慢消费者、半写、取消、超时、旧结果晚到、同名重建、鉴权失败和关停。新编码和格式优先用属性测试覆盖往返、拆包、尾随、越界、部分失败回滚及 Inspect 一致性。修复先增加能复现原问题的回归。
- 涉及媒体时核对配置、轨道、帧数、关键帧、时间戳和实际解码。区分单测、回环、第三方互通与真实负载的证据。涉及新 crate 或可选后端时，更新并运行 [依赖和特性检查](.github/workflows/ci.yml)，同时验证默认与最小构建。
- 按变更范围选用以下命令，提交前检查实际 diff。评审定位到具体版本、文件和行，说明触发条件、影响、修复边界和回归用例。

```bash
cargo build --workspace
cargo build -p codec-h264
cargo build --workspace --release
cargo nextest run -p codec-h264
cargo nextest run -p http-server --no-capture
cargo tree -p wire-codec --no-default-features --edges normal
cargo check -p httpflv-client --no-default-features
cargo check --workspace
cargo nextest run --workspace
cargo test --workspace --doc
cargo clippy --workspace -- -D warnings
cargo fmt --all
cargo fmt --all --check
git diff --check
```
