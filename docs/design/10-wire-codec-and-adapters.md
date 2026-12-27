# Topic 10 · Wire、Codec 与 Adapter

**状态**　在工作分支实现，待评审。[Wire](../../wire/src/traits.rs) 区分完整值与前缀解码。FLV 输出共用配置与事务写入，MoQ 按轨道维护配置和时钟，RTP 统一处理排序、缺包和扩展时间戳。CI 校验基础 Wire 与协议适配器的依赖边界。

用 `cargo test --release -p moq-adapter --lib moq_payload_throughput -- --ignored --nocapture` 复测单 NAL 路径。每种编码 4,096 个 64 KiB 样本，整包载荷复制从约 256 MiB 降到 0。该指标不含描述符分配、网络和解码耗时。

**RTP 边界**　[聚合 AAC 的解码](../../formats/rtp/src/codec/mpeg4_generic/access_unit/reader.rs) 按 [RFC 3640 §3.2.3.2](https://www.rfc-editor.org/rfc/rfc3640.html#section-3.2.3.2) 在 RTP 时钟域恢复每个访问单元的时间，覆盖连续、跳号、显式 CTS 和回绕。RTSP、WebRTC 双端使用 [RTP 输出游标](../../adapters/rtp/src/engine.rs) 分批交付，常规上限为每批 32 包或 64 KiB。底层编解码器仍会在单帧限额内一次生成该帧的包列表。SRTP 长度校验不含外层 TURN 与网络头。

第 1 节保留重构前基线 `f6c3332` 的问题与复现条件。后文的接口草图和验收计划用于对照实现。

**决策**　把字节语法、编码媒体语义和目标协议的封装选择分开。Wire 提供有界读写与检查，Codec 解释编码配置与访问单元，Format 定义容器或协议结构。Adapter 持有每条轨道的转换状态，让配置声明、样本字节与时间戳来自同一次决定。客户端和服务端共享这条转换路径。

| 评审重点 | 建议选择 | 直接影响 |
| --- | --- | --- |
| 怎样统一读写 | 一份语法，普通读取与带字段追踪的读取共用。调用方显式选择前缀、完整值或流分帧 | 能发现尾随字节、截断和检查器与生产路径的分歧 |
| 怎样复用跨格式转换 | 用已编码的 `MediaFrame` 连接各 Adapter，目标端按轨道编译封装参数 | 增加目的协议不用逐个为来源协议写转换器。目标无法表达的信息必须明确处理 |
| 谁决定时间与编号 | 媒体时间保持原精度，目标轨道只做一次换算。包序号、样本时钟、对象位置各有一个所有者 | 分片不会多走一次采样时钟，切换视频不会重用音频位置 |
| 怎样证明转换正确 | 按对外声明独立解析字节，再检查序号、时钟和重组结果 | 项目两端采用相同错误假设时，测试仍能发现错误 |

## 1. 现状与复现

### 1.1 为什么自家往返测试会通过

用 [H.264 夹具](../../yam_server/tests/common/h264.rs) 中的参数集和 5 字节 IDR，将 `avcC.length_size_minus_one` 分别设为 0、1、3。按对应宽度写 [FLV Tag](../../adapters/flv/src/mux.rs)，编码后重新读回并[解封装](../../adapters/flv/src/demux/video.rs)，将配置和视频帧交给 [MoQ 输出](../../adapters/moq/src/egress.rs)。从 Catalog 的 `initData` 和首个视频对象的内联配置读取长度宽度，再按 Catalog 直接读取样本的第一个大端长度。

| FLV 输入宽度 | Catalog 和内联声明 | 样本开头 | 按声明读出的首个 NAL 长度 | 项目 MoQ 输入读出的视频帧数 |
| --- | --- | --- | --- | --- |
| 1 字节 | 1 字节 | `00 00 00 05` | 0 | 1 |
| 2 字节 | 2 字节 | `00 00 00 05` | 0 | 1 |
| 4 字节 | 4 字节 | `00 00 00 05` | 5 | 1 |

三种输出都是 9 字节。[配置转换](../../adapters/moq/src/codec_bridge.rs) 复用源记录，样本固定写 4 字节长度。[接收端](../../adapters/moq/src/ingest.rs) 的自动探测也尝试 4 字节和 Annex B。两端都看过相同的字节，却没有检验声明能否解释这些字节。只断言收到一帧会漏掉这个问题。

### 1.2 其他可重复的边界

下列结果来自本地库的内存实验。RTP 的起始序号和时间戳随机，表中只比较差值。音频载荷用于测试封装，未进行音视频解码或第三方播放器互通验证。

| 输入与入口 | 当前观察 | 目标 |
| --- | --- | --- |
| [FLV AVC](../../formats/flv/src/tag/video_tag_header/reader.rs) 的 DTS 为 100 ms，合成偏移 `FF FF EC` | PTS 为 16,777,296 ms | 偏移为 −20 ms，PTS 为 80 ms |
| [RTP 输出](../../adapters/rtp/src/engine.rs) 连续两次传入 Opus，PTS 为 0 和 2,500,000 ns，48 kHz | 时间戳差 96 | 相差 120 个时钟单位 |
| [AAC-hbr](../../formats/rtp/src/codec/mpeg4_generic/packet/packetizer.rs)，ASC 为 `11 90`，MTU 参数 256，依次输入 32、600、32 字节，相邻访问单元相隔 1024 个采样 | 中间三包相对首包为 1008、2032、3056，三个 Marker 均为 1，第一片序号跳了 4，最后一个访问单元回到 2016 | 相对时间为 0、1024、1024、1024、2048。中间三包 Marker 为 0、0、1，所有相邻包序号差 1 |
| [SDP](../../formats/sdp/src/session.rs) 视频段 `m=video 5004 RTP/AVP 96 97`，两个 H.264 `rtpmap` 同序，`fmtp` 先 97 模式 1、后 96 模式 0 | 分别取首项得到 PT 96 和 PT 97 的参数 | 选择 96 只会得到模式 0，若不支持则显式选择下一候选或拒绝 |
| [MoQ 输出](../../adapters/moq/src/egress.rs) 先发 51 个 Opus 对象，再发视频配置、两个关键帧、一个音频对象 | 第 50 至 52 个音频位置是 `(0,49) (1,0) (1,0)` | 同一音轨的新对象位置严格前进。重复请求历史对象仍返回原位置 |
| [MoQ 输入](../../adapters/moq/src/ingest.rs) 两个连续的 Opus 包均为 `84 FF FE`，首包 PTS 为 100 ms，第二包省略时间戳 | 第二包 PTS 为 0 ms。在两包中间插入一个无时间戳的 H.264 对象，第二包变为 20 ms | 已知首包时长 2.5 ms，两种顺序都应推导出 102.5 ms |
| [RTSP ANNOUNCE](../../formats/rtsp/src/lib.rs) 声明 `text/plain`、`Content-Length: 3`，正文为 `\r\nA` | 100 字节已完整，普通探测仍返回 `None`，检查入口能读出正文 | 两条路径都消费 100 字节，保留正文开头的两个字节 |
| [ULEB128](../../wire/src/byte_reader.rs) 经通用写入后读回 | `2^56 − 1` 成功，`2^56` 写出 9 字节，读取报溢出 | 通用读写值域相同，字段专属限制在使用处声明 |
| [长度回填](../../wire/src/byte_writer.rs) 以 `prefix` 开始，`try_with_u16_be_len` 内写入 `01` 后返回错误 | 缓冲残留 `prefix 00 00 01` | 返回原错误，缓冲仍为 `prefix`，可以继续追加下一条 |

## 2. 复用的单位

`Codec` 在工作区里有三种含义。`tokio_util::codec` 将流接到异步 I/O，`WireDecode` 读取一种数据结构，`codec-h264` 理解编码视频。三者有不同的输入边界和状态寿命。保留窄接口和静态分派，不引入统一的 `Codec<T>`、转换器注册中心或逐包中间件链。

| 所有者 | 采用的模式 | 负责的决定 |
| --- | --- | --- |
| [wire-codec](../../wire/src/traits.rs) | 读写游标、受限子游标、带上下文的泛型解析函数 | 字节、位、端序、长度、错误位置与回填。知道当前可读范围，不猜协议 |
| [codec-*](../../codec/h264/src/avc_decoder_configuration_record/mod.rs) 与 [codec-common](../../codec/common/src/video/mod.rs) | 类型化配置、值对象、按编码类型分派 | 解释参数集、NAL、OBU、ASC 与 Opus 配置。产生有效解码配置和已编码的样本单元 |
| [formats/*](../../formats/flv/src/tag/reader.rs) | 每种格式一份语法，拆包与组包策略按载荷格式选择 | FLV Tag、SDP 属性、RTP 头与载荷、MoQ 对象属性等。字段需要时可调用具体 Codec 解析 |
| [media-core](../../media-core/src/lib.rs) | 协议无关的媒体表示 | 承载配置、元数据、已编码音视频、时间和层信息。无需理解网络连接、PT、SSRC、Catalog |
| [FLV](../../adapters/flv/src/mux.rs)、[RTP](../../adapters/rtp/src/engine.rs)、[MoQ](../../adapters/moq/src/egress.rs) Adapter | 每轨道的有状态 Adapter，组合不可变封装参数和可变进度 | 把协议对象映射为媒体事实，或依据已选参数封装。允许一次输入产生零到多个有序结果 |
| Engine 与 Driver | 协议状态机与外部驱动 | 协商选择、连接、超时、反馈、背压和网络提交。显式传入时间和预算，Adapter 内部不启动任务 |

例如 RTMP 发布到 WHEP，RTMP Engine 先组出一条视频消息，FLV 语法读取视频体，FLV Adapter 用当前配置拆出 NAL 单元。中心按 [Topic 01](01-stream-ownership.md) 校验发布和协商版本，按 [Topic 04](04-media-delivery.md) 交付媒体。WHEP 选好的 RTP 轨道将同一批 NAL 单元按包长切分并添加 RTP 头，WebRTC 层负责扩展、保护和发送。改为 MoQ 输出时只替换最后的封装和传输。路径中不解码像素，也不先拼成 Annex B 再重新扫描。

[FLV 视频头](../../formats/flv/src/tag/video_tag_header/mod.rs) 里的 `TryFrom<&VideoFrameInfo>` 同时选择封装字段和换算时间。将这类跨层转换移入 Adapter 的具名函数。两端类型都属于其他 crate 时使用本地函数或有语义的本地类型。保留格式自身的读写与约束检查，避免为保留旧调用方式再造一层转发。

## 3. Wire 先确定边界，再解释字段

### 3.1 读一个值、读完整值、找下一帧

[WireDecode 与 WireDecodeWith](../../wire/src/traits.rs) 已支持泛型 `Buf` 和显式上下文。现有 `decode_from_bytes` 与 `decode_from_slice` 创建临时 Reader 后只返回值，调用者无法从结果判断还剩多少字节。保留底层 `decode(&mut reader)` 供嵌套结构使用，替换含糊的顶层便捷入口。

| 调用方式 | 成功条件 | 不完整或错误时 |
| --- | --- | --- |
| `decode_prefix(input)` | 返回一个值和未消费的后缀，支持连续字段与分段 `Buf` | 在局部游标上尝试，失败不提交外层游标 |
| `decode_exact(input)` | 已知边界内恰好一个完整值。允许的填充、扩展和尾位由对应语法显式消费 | 字节不足报截断，多余报尾随数据。禁止借下一条消息补齐 |
| `peek_frame_len(input)` | 头足以确定总长就返回 `Some(total)`，含头和外层填充。追加任意后缀都不改变结果 | 头不够返回 `None`，两种结果都不消费。非法值、超限或算术溢出立即失败 |
| 有状态的增量解析 | 接受一段数据后可以只推进重组状态，稍后产出消息 | [RTMP Chunk](../../formats/rtmp/src/chunk/reader.rs) 已消耗片段时报告 `Progress`。确实缺数据才报告 `NeedInput` |

带上下文的读取沿用相同规则。子结构声明长度后只交给它对应范围，验证剩余量和配置上限后才分配。按输入字节、元素数、嵌套深度、未完成重组总量分别限制。空结构也必须有可证明递减的计数，禁止成功返回零进度的流循环。

[FramedWireCodec](../../wire/src/traits.rs) 只适用于可以从前缀确定自身长度的类型。等到 `total` 字节后切出一帧做完整解析。完整帧非法时结束该流的解析，禁止从载荷中试探下一个头。数据报按单个报文报告错误。EOF 先排出完整帧，剩余半帧或未完成的重组报告截断。连续工作受 [Topic 07](07-protocol-engine-and-driver.md) 的轮次预算约束。

### 3.2 哪一层知道长度

| 路径 | 边界归属与迁移决定 |
| --- | --- |
| [RTCP Compound](../../formats/rtp/src/rtcp/compound_packet.rs) | 当前扫描到缓冲末尾，追加另一条合法报文会改变结果。删除这种 `WireFrame` 实现。[UDP 入口](../../servers/rtp/src/track_engine/inbound.rs) 交付单个数据报，TCP 由外层给出精确范围，内部按各 RTCP 包长度遍历 |
| [ICE-TCP](../../formats/webrtc/src/rfc4571.rs) 与 [RTSP 交错帧](../../formats/rtsp/src/interleaved/reader.rs) | 各自保留头部规则。前者按 [RFC 4571 第 2 节](https://www.rfc-editor.org/rfc/rfc4571.html#section-2) 允许空包，读掉两字节长度，计入预算，不交付媒体。当前读端会拒绝该值 |
| [TURN ChannelData](../../formats/turn/src/message.rs) | 长度字段只计应用数据。按 [RFC 8656 第 12.5 节](https://www.rfc-editor.org/rfc/rfc8656.html#section-12.5) 在 TCP 上消费对齐填充，UDP 按单报文检查允许的填充。不能一律向上取整再等待 |
| [FLV Tag](../../formats/flv/src/tag/reader.rs) | Tag 占 11 字节头加 `DataSize`。[文件语法](../../formats/flv/src/file.rs) 统一给出 `DataOffset`、Tag 边界和 `PreviousTagSize` 的完整性。文件头后的回指为零，Tag 后的回指为 Tag 的字节数。RTMP 普通消息已有消息边界，聚合消息中的每个子消息另有回指 |
| [RTSP 文本](../../formats/rtsp/src/lib.rs) | 先定位一次头部结束位置，按 [RTSP 1.0 第 12.14 节](https://www.rfc-editor.org/rfc/rfc2326.html#section-12.14) 取 `Content-Length` 个字节。正文原样保留，按内容类型决定是否解释成文本 |

RTSP 是值得单独处理的例子。[读行工具](../../formats/rtsp/src/util.rs) 可以跨过连续 CR/LF，[请求读取](../../formats/rtsp/src/request/reader.rs) 又有检查路径。改为请求和[响应](../../formats/rtsp/src/response/reader.rs) 共用一次增量头扫描，缓存扫描位置、正文起点和经检查的长度。禁止在正文起点继续跳空行。头未闭合时就限制行数、单行和总字节。冲突长度直接拒绝。缓存只在当前缓冲的这一条消息内有效，消费完毕再判断下一字节是否为 `$`。避免每追加一个字节都重建一次请求。

### 3.3 普通读取和诊断共享语法

沿用 [WireInspect、BitInspect、TextInspect](../../wire/src/inspect/mod.rs) 以泛型游标执行同一份解析函数。普通游标只产生值，追踪游标附加字段位置和错误树。[WireSchema](../../wire/macros/src/lib.rs) 提供字段元数据。以 [FLV Reader](../../formats/flv/src/tag/reader.rs) 的委托方式为模板，删除另写的检查版语法。

派生 `WireSchema` 时，每个实际生成的字段都要有非空说明（首行文档或 `doc`），并直接引用规范或继承所属结构的语法、语义引用。值表和容器约束不能代替字段来源。与所属结构采用不同规范的字段用 `direct_only` 单独列出出处。项目自定义的分组、索引和诊断显式标记 `local` 并说明含义，标准定义中不写实现行为。字段说明随生成字段的宏参数传入，见 [HEVC CABAC](../../codec/hevc/src/decode/cabac/tables.rs)。

[工作区审计](../../wire/macros/src/coverage.rs) 按 Cargo 包统计源码中显式声明的定义，在包内检查稳定标识冲突，覆盖未启用的可选模块。运行 `cargo test -p wire-macros schema_ids_are_unique -- --nocapture` 查看统计。源码扫描不展开其他宏。派生校验覆盖参与编译的宏产物，生成的字段用启用对应功能的测试核对，例如 `cargo test -p codec-hevc --features decode decision_fields_retain`。

- 同一输入、上下文和限制下，两种入口的值、错误类别、失败字段位置和已提交的输入长度一致。诊断树可记录尝试读取的范围，不能因此改变提交位置。对截断的 QUIC 整数 `40`，[普通游标](../../wire/src/inspect/byte_cursor/plain.rs) 与[追踪游标](../../wire/src/inspect/byte_cursor/traced.rs) 目前对剩余字节处理不同。
- [AV1 OBU](../../codec/av1/src/obu.rs) 可在 `C::TRACING` 下追加更深层的解释。额外解释失败只贡献诊断。若某字段决定生产路径能否接受样本，其校验必须进入共同语法。诊断自身有节点与字节预算，截断显示不得改变解析结果。
- 通用 ULEB128 读写覆盖 `u64`，最多十字节，第十字节只允许最低一位取值且不能继续。AV1 的八字节和 `u32` 上限放在 OBU 字段，读取时就限制。对 [MoQ 变长整数](../../formats/moq/src/varint.rs) 同时保留实际消费长度和值。[RFC 9000 第 16 节](https://www.rfc-editor.org/rfc/rfc9000.html#section-16) 允许一般字段有非最短表示。`40 01` 消耗 2 字节，即使重编码值 1 只需 1 字节。

### 3.4 一次追加要么完整，要么不留下结果

`encoded_size_hint` 只用于有上限的容量提示。输出前检查确定的约束，变长内容采用作用域内的单次写入与长度回填。

1. 顶层记录起点，给子写入器一个只能在本次范围追加和回填的视图。长度槽由闭包内部持有，在原缓冲和原作用域内结算一次。收回跨调用可复用的偏移槽和允许修改已提交前缀的 `inner_mut` 出口。
2. 用实际写入量计算字段值，明确该长度是否包含头和填充。位对齐、嵌套字段、最终长度转换任一步失败都撤销本次追加。不能限制写范围的第三方写入器先使用受限临时缓冲。
3. 若同时更新封装状态，先生成候选结果，成功移交到有界待发位置时才对外发布。已移交的包即使写失败也不能简单回退序号。网络写入游标、重传记录与发送统计按 [Topic 07](07-protocol-engine-and-driver.md) 的实际提交点结算。

[wire-codec](../../wire/Cargo.toml) 直接使用 `bytes` 表达缓冲，把 `tokio_util::codec` 接入集中在可选模块。保留 [Decoder 与 decode_eof](https://docs.rs/tokio-util/latest/tokio_util/codec/trait.Decoder.html) 作为异步边界，纯分帧逻辑可以独立测试。固定长度前缀可复用通用分帧器，RTSP 混合流和 RTMP 多路重组保留各自状态机。

## 4. Codec 与 Adapter 共用一份有效配置

### 4.1 从输入声明到输出计划

以 H.264 为例，[VideoConfig](../../codec/common/src/video/mod.rs) 可以同时携带 `avcC` 和独立的 SPS、PPS。若写初始化数据时用前者，从后者计算尺寸，两份内容冲突时同一轨道会给出两个答案。按 [Topic 03](03-construction-and-validation.md) 在构造边界一次校验，区分以下三件事。

1. **解码需要什么。** Codec 持有完整的有效参数集和引用关系，派生尺寸、profile 等信息。保留多个参数集和必要扩展。带外和带内信息按该编码及所选格式的规则合并，同一标识的冲突必须有明确的替换时点或报错。不能简单取第一个 SPS 代表所有样本。
2. **输入怎样切分。** 来源 Adapter 记录已声明的封装。按 [WebCodecs AVC 注册说明](https://www.w3.org/TR/webcodecs-avc-codec-registration/) 区分带配置记录的 AVC 和 Annex B。`00 00 00 01` 既可能是长度 1，也可能是起始码。声明明确时只用一种读法，失败报告字段和偏移。仅在来源明确允许的探测入口处理未知封装，歧义不自动选边。
3. **输出怎样描述和写入。** 目标 Adapter 以已验证配置、目标能力和选定模式生成不可变计划。初始化数据、样本写法、可选内联配置从同一计划派生。保留 [NaluPackaging 读取](../../codec/common/src/video/reader.rs) 和[写入](../../codec/common/src/video/writer.rs) 的显式上下文，删除生产路径里的猜测与无条件默认值。

```rust
// 草图，仅展示 AVC 输出。字段私有，构造时一起验证。
struct AvcOutput {
    config: AvcDecoderConfigurationRecord,
    init_data: Bytes,
}

impl AvcOutput {
    fn packaging(&self) -> NaluPackaging {
        NaluPackaging::LengthPrefixed {
            len_bytes: self.config.length_size_minus_one + 1,
        }
    }
}
```

[wire 的 NAL 工具](../../wire/src/nalu.rs) 能处理通用宽度。AVC 与 HEVC 的目标计划只接受项目支持的 1、2、4 字节，写入前验证每个 NAL 放得下。VP8、VP9 的完整帧、AV1 的 OBU、AAC 的访问单元与 Opus 包各有自己的结构。不能要求所有编码都提供 NAL、固定采样数或显式序列头。

### 4.2 转换状态的寿命

共享的是解析后的不可变配置。源状态按发布代次、轨道和实际 RID 隔离。输出计划还要区分目标格式、选定参数和配置版本。每个独立发送流拥有自己的时钟、序号与未完成批次。只有确实共用同一已封装对象序列的订阅才能共享这些进度，例如 MoQ 的实时订阅和历史 FETCH 引用同一对象缓存。

- 配置首次到达时先验证并生成候选计划。配置不完整时返回等待原因，按协议允许的数量、字节和期限暂存，或明确丢弃并请求恢复。不得为缺失的配置编造采样率、声道或参数集。
- 按 [Topic 01](01-stream-ownership.md) 比较有效配置。重复等价配置不增加源版本，码率等元数据可以独立更新。首次确认遵循 `ConfirmAnnouncedCodec`，依赖精确描述的轨道遵循 `Exact`。仅改变目标长度宽度不修改源版本。
- 允许流内重配时，配置与首个依赖它的可解码样本按顺序切换。需要随机访问点的视频等待该点。需要重新协商时先停止使用过期计划。新计划构造失败不破坏旧快照，也禁止将新样本交给旧计划。
- 每次转换返回有序结果。配置更新、输出样本、等待分片、等待配置、明确跳过和失败可区分。等待要说明是否已接收输入、还缺什么，由外层安排唤醒。拆包错误保留轨道、方向、位置和原始错误，禁止用空数组吞掉损坏样本。将 [RtpIngestOutput](../../adapters/rtp/src/engine.rs) 的两个平行数组改为逐项绑定 `frame` 与可选 `rtp_timestamp` 的记录。

### 4.3 FLV 与 MoQ 的不同选择

**FLV 的三条输出路径**　[RTMP 客户端](../../clients/rtmp/src/engine/media.rs)、[RTMP 服务端](../../servers/rtmp/src/engine/session_engine/media.rs) 和 [HTTP-FLV](../../servers/http/src/sessions/httpflv/engine.rs) 都各自保存长度宽度并在缺失时回退到 4。用 `FlvMuxState` 对应现有 `FlvDemuxState`，统一生成序列头和后续 Tag。保留可用且可表达样本的源宽度，若要改宽度须先发匹配的新配置。输出端保留自己的时间起点、是否启用增强格式和最外层封装。

**MoQ 输出**　本项目的 AVC、HEVC 目标统一写 4 字节长度。复制并重写目标 `avcC` 或 `hvcC` 的长度字段，保留其他参数集及扩展，序列化一次供 Catalog 与内联属性共享。这样不必随大 NAL 临时换宽度，代价是短 NAL 多出 2 或 3 字节。该选择只约束本项目输出，读端仍按对端有效声明支持不同宽度。第 1.1 节三行的目标都是声明 4、首个长度 5、恰好消费 9 字节。

**MoQ 输入**　[当前实现](../../adapters/moq/src/ingest.rs) 先改 Catalog 再重建绑定，音视频去重状态跨轨道共享，提前到达的对象重放失败会被忽略。[客户端](../../clients/moq/src/engine.rs) 又过滤配置并从 [Catalog](../../clients/moq/src/engine/catalog.rs) 为已选轨道生成配置。改为一次解析 Snapshot 或 Delta，在候选快照里验证各轨道绑定、配置和移除项。整次成功后返回带轨道身份的变化集。客户端和[服务端](../../servers/moq/src/session/ingest.rs) 只负责选轨与订阅。按轨道输出一次配置后，在预算内重放匹配对象，过期、冲突和损坏分别记录。移除轨道时清理该代待处理对象，禁止同名新轨道继承。

**MoQ 位置**　当前视频开始新组时按旧视频组号加一来设置音频组号。音频已自行换组就可能重用位置。改为视频只发出对齐请求，音频从自己的最后位置继续。若当前音频组有数据则结束一次，下一音频对象开新组，连续对齐请求合并。第 1.2 节的最后一个音频对象应在 `(2,0)`。对象、结束事件与缓存索引共同提交。[FETCH](../../clients/moq/src/engine/fetch.rs) 读取已提交位置，不重新编号。

## 5. 时间按媒体语义换算

[公共时间类型](../../codec/common/src/lib.rs) 保存纳秒级 PTS 与 DTS。保留精度到目标边界。时间运算先扩宽，检查范围后收窄。媒体时间、到达时的单调时钟和发送期限分别传递。

| 路径 | 换算和失败语义 |
| --- | --- |
| FLV AVC 与增强视频 | 按 [FLV AVC](https://rtmp.veriskope.com/pdf/video_file_format_spec_v10.pdf#page=14) 和 [Enhanced RTMP](https://veovera.org/docs/enhanced/enhanced-rtmp-v2.pdf#page=33) 对带合成偏移的字段读写有符号 24 位毫秒值。分别量化目标 PTS、DTS 后用宽有符号整数相减，检查 `−8388608..=8388607`。解封装时先符号扩展，乘以单位后再加到 DTS 上 |
| MoQ LOC | 当前输出以微秒写 PTS。按[对象、轨道、默认值的优先级](../../formats/moq/src/loc.rs) 确定 timescale，检查非零和溢出。只有 PTS 的输入在公共时间类型中将 DTS 标为未知。无重排时可按明确规则取相同时间，无法推导解码顺序时拒绝要求准确 DTS 的输出 |
| RTP 音频 | 有可靠采样位置时按采样数与协商时钟的比例推进。只有纳秒时，以固定锚点计算 `round((pts_ns − origin_ns) × rate / 10^9)`，加初始随机值后取低 32 位。中间用 `i128`，半单位按远离零取整，禁止每帧先截到毫秒或反复累加截断值 |
| RTP 视频 | 根据显示时间生成 RTP 时间戳，按发送顺序分配序号。[RFC 3550 第 5.1 节](https://www.rfc-editor.org/rfc/rfc3550.html#section-5.1) 允许重排视频的时间戳回退。接收端结合轨道、扩展序号和时钟锚点处理回绕，禁止把每次回退都当作跨周期 |

[MoQ 输入](../../adapters/moq/src/ingest.rs) 当前用全局 `fallback_pts_us` 给无时间戳对象每次加 20 ms。改为每轨道维护最近的时间锚点和前一样本时长。只有已知起点、对象连续且能确定时长时才允许推导，结果标明来源。例如从 [Opus 包](../../codec/opus/src/packet.rs) 取得样本数，音频时间不受中间视频对象影响。缺少起点、出现缺口或时长未知时，暂停推导并报告缺失，按轨道预算等待新锚点或丢弃，禁止回退到零。收到明确的时间戳后以它重新定位。

[FLV 输出](../../adapters/flv/src/mux.rs) 与 [AVC 头构造](../../formats/flv/src/tag/video_tag_header/mod.rs) 目前对负差值分别会饱和归零或在 `unwrap()` 处触发 panic。合法的负偏移应完整保留。若计算后绝对时间落到公共类型范围之外，只有已选定共同时间起点的路径才可整体平移音视频，否则返回不可表达的时间错误。切源或明确时间断点时重建锚点，普通配置重发不能清零时钟。

## 6. RTP 统一到已协商的轨道

### 6.1 先绑定同一个 PT，再选择策略

[RTSP 客户端](../../clients/rtsp/src/sdp.rs) 分别获取首个 `rtpmap` 与 `fmtp`。[WebRTC 协商](../../proto/webrtc/src/negotiate/codec.rs) 已按 PT 关联参数和媒体列表。复用后者的关联规则，把协议自己的偏好留给调用方。

1. [SDP](../../formats/sdp/src/session.rs) 保留 `m=` 的候选顺序，在同一媒体段内按 PT 关联 `rtpmap` 与 `fmtp`，遵循 [RFC 8866](https://www.rfc-editor.org/rfc/rfc8866.html)。静态映射仅在相应 profile 允许时补入。未列出的 PT 不能成为候选，冲突的重复声明要报告。
2. [RTP Adapter](../../adapters/rtp/src/sdp.rs) 将候选解析成 `RtpTrackSpec`，包含媒体种类、PT、编码、非零时钟、音频声道和该编码的类型化参数。校验配置与分包模式。保留现有 `RtpMediaParameters` 从配置生成描述的路径，让读写共用参数校验。
3. RTSP 与 WebRTC 选择支持的候选，决定方向、层、反馈与传输。RTX 的 `apt` 指向已选媒体 PT，不能把 RTX 当成主编码。把选定参数直接交给收发工厂，去掉[客户端重新拼接 SDP 字段](../../clients/webrtc/src/engine/tracks.rs)和[服务端另建分包器](../../servers/webrtc/src/engine/egress.rs)的分叉。SSRC 和 MTU 在绑定发送流时提供。

### 6.2 时间按访问单元推进，序号按包推进

现有 [RtpPayloadizer](../../formats/rtp/src/packet/packetizer.rs) 已能把载荷切分与 RTP 头分开。沿用这个策略边界，把 `set_frame_timestamp → packetize → build` 多步可变操作收敛到两个输入入口。

- `configure(config)` 校验并缓存参数，不提前分配序号、不推进时钟。若需要随下一个随机访问点发送参数集，记录在待发状态中。
- `push(timed_sample, budget)` 按目标时钟定位样本。载荷策略只产出片段、Marker 和对应采样位置。轨道层统一写 SSRC、PT、序号和时间戳。多访问单元聚合时，包时间取第一个访问单元的位置，其余按所选载荷格式表达。单次输出有包数和字节上限，返回的批次游标负责在预算恢复后继续分片。游标未结束前，该轨道不接收下一样本。取消时释放剩余片段，保留已移交包的序号。

以第 1.2 节 AAC 为例，[分片逻辑](../../formats/rtp/src/codec/mpeg4_generic/packet/packetizer.rs) 在生成片段和最终生成 RTP 包时各推进一次序号，又给每包加 1024 并置 Marker。按 [RFC 3640 第 3.2.3.1 节](https://www.rfc-editor.org/rfc/rfc3640.html#section-3.2.3.1) 切分同一访问单元时，时间戳相同，仅最后一片置 Marker。存在 `AU-size` 时写[整个访问单元的长度](https://www.rfc-editor.org/rfc/rfc3640.html#section-3.2.1)，此处每片都应声明 600。1024 是本例配置的采样间距，不能写成各种音频的通用常量。

[Opus 分包](../../formats/rtp/src/codec/opus/mod.rs) 已按同一批内每包的样本数推进。把该精度保留到跨调用的轨道时钟，2.5 ms 对应 [120 个单位](https://www.rfc-editor.org/rfc/rfc7587.html#section-4.2)。视频按每种载荷规则决定分片和 Marker，禁止套用 AAC 规则。

传输层给出可用包长，明确已经扣除哪些外层开销。按实际 CSRC、扩展、保护开销、必要填充和载荷头逐层扣除一次。载荷策略负责自己的分片头，例如 AAC 的 `AU-headers-length` 和 AU Header。空间不足以承载最小有效片段时直接报错。对最终线上长度再做断言，防止漏算扩展，也防止减法下溢或零长度循环。

### 6.3 输入只重排一次

[Adapter](../../adapters/rtp/src/engine.rs) 与 [RTP 服务](../../servers/rtp/src/loss_detector.rs) 各有一份缺包等待逻辑。按轨道、主 SSRC 和会话代次建立一份重排与重组状态。服务侧保留 RTCP、NACK、RTX 恢复和请求关键帧策略。RTX 恢复成原始 PT 与序号后进入同一个窗口。收到包、修复、放弃、到期走同一推进函数，返回下一期限给 Driver。

例如依次收到 1、3、5，放弃 2 后可以交付 3，此时必须立即观察到缺 4 并安排期限。即使再也收不到包，也能按时处理 5。缺片导致的残缺访问单元要废弃，不能将之后的片段拼到旧样本。迟到的 2 不会触发第二次交付。限制重排跨度、每个访问单元字节、未完成样本总量和等待时间。

## 7. 迁移与验收

每次迁移一条完整路径，先把复现写成失败测试，再替换实现和所有调用方，随即删除失效入口。验收同时使用手工字节向量、按声明独立拆包和跨协议测试。普通读取和诊断的对照测试不能代替独立的预期值。

| 阶段 | 优先级 | 验收条件 |
| --- | --- | --- |
| 10-A | P0 | 固化第 1 节的输入。AAC 时间按 `floor(i × 1024 × 10^9 / 48000)` 纳秒构造。分别记录生成字节、实际消耗、相对序号、时间戳、Marker 与轨道位置 |
| 10-B | P0 | 实施完整值与前缀入口。对 RTSP 文本加交错帧、RTMP 交错 CSID、TURN 填充、RFC 4571 空包逐字节切分并覆盖 EOF。两条 RTCP 复合报文有独立外层边界。超限在预留内存前失败 |
| 10-C | P0 | 普通和追踪路径对单段、跨段、逐处截断输入结果一致。覆盖 ULEB 第 8、9、10 字节，AV1 限制，QUIC 非最短长度。嵌套回填失败、实际长度越界都保留原前缀，随后能写下一帧 |
| 10-D | P0 | 三个 FLV 输出入口复用同一实现，各自持有独立状态。验证 AVC、增强 HEVC 正负偏移、零、两端极值与越界，配置缺失、源宽度变化、大 NAL 和多参数集。失败不能留下半条 Tag |
| 10-E | P0 | FLV 转 MoQ 覆盖 AVC 和 HEVC 的 1、2、4 字节输入。依据 Catalog 和内联配置逐个读出全部 NAL，比对内容与剩余长度。故意改错声明时必须失败，源记录保持不变 |
| 10-F | P0 | MoQ 覆盖先音频后视频、连续关键帧、同名重建、多个视频轨道、Delta 中途失败、提前到达的对象超限和 FETCH。逐轨道核对配置顺序、缓存、对象位置与结束事件。交错无时间戳音视频，验证同一音轨推导出 102.5 ms，缺包时停止推导 |
| 10-G | P0 | RTSP 和 WebRTC 双端用顺序打乱的 SDP 验证 PT 绑定，覆盖冲突、模式不支持、RTX 与时钟错误。选定结果直接构造收发轨道，禁止二次协商 |
| 10-H | P0 | AAC 按每片头字段与重拼字节验收，Opus 比较跨批和同批结果。覆盖 44.1 kHz 长时间、视频重排、序号和时间戳回绕、最小 MTU、扩展与保护开销、分批输出失败及取消 |
| 10-I | P1 | 用可控时间验证 `1,3,5`、迟到修复、无后续输入、跨 RID 和更换 SSRC。移除重复的缺包计时与重排。验证内存上限和每轮推进预算，未完成样本不会串轨 |
| 10-J | P1 | 回归[协议矩阵](../../yam_server/tests/protocol_matrix.rs)、[MoQ](../../yam_server/tests/moq_e2e.rs) 和 [WHIP/WHEP](../../yam_server/tests/whip_whep_e2e.rs)。沿用 [CI 依赖检查](../../.github/workflows/ci.yml)，验证 `rtp-formats --no-default-features`、无异步接入的 Wire 和 Adapter 不依赖中心。比较重构前后主要路径的分配次数、复制字节与吞吐 |

实现顺序允许先合入已有独立用例覆盖的单点修复。长期保留的边界是可以分别验证的语法、轨道配置与传输提交。新增编码先补齐配置、样本和载荷策略，新增协议先定义边界与媒体映射。只有两条路径确实共享输入、状态寿命和失败语义时，再提取公共实现。
