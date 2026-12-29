# Topic 10 · Wire、Codec 与 Adapter

**新功能开发入口**　从[第 8 节的语义与证据接入规范](#wire-semantics)选择定义和采集位置，按[验收清单](#wire-acceptance)检查实现。前文的历史问题和接口草图用于理解设计背景。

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
| [RTCP Compound](../../formats/rtp/src/rtcp/compound_packet.rs) | 当前扫描到缓冲末尾，追加另一条合法报文会改变结果。删除这种 `WireFrame` 实现。[UDP 入口](../../proto/rtp/src/track_engine/inbound.rs) 交付单个数据报，TCP 由外层给出精确范围，内部按各 RTCP 包长度遍历 |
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

[Adapter](../../adapters/rtp/src/engine.rs) 与 [RTP 服务](../../proto/rtp/src/loss_detector.rs) 各有一份缺包等待逻辑。按轨道、主 SSRC 和会话代次建立一份重排与重组状态。服务侧保留 RTCP、NACK、RTX 恢复和请求关键帧策略。RTX 恢复成原始 PT 与序号后进入同一个窗口。收到包、修复、放弃、到期走同一推进函数，返回下一期限给 Driver。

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

<a name="wire-semantics"></a>

## 8. Wire 语义与证据接入规范

**适用范围**　新增或修改协议、编码、容器、适配器、会话和分析能力时，按本节落实改动涉及的环节。第 1～7 节保留当时的基线、重构方案与验收计划。本节规定后续功能的设计和评审要求。

**设计目标**　让协议作者只写一份有明确含义的生产逻辑。定义值域时得到取值说明，读取时得到语法位置，做选择时保留所用依据，改变状态时留下实际效果。人和 AI 能从结果查回输入，也能从一条声明查到受影响的消费者。关掉采集后，这些类型、校验和操作仍应使生产代码更清楚。

以一个 AVC 样本为例。看到 `00 02 09 F0 00`，需要分别回答谁决定用两个字节读长度、第一次读出了多少、最后一个字节为什么不能构成下一条长度。三件事分别由配置的使用者、读取长度的游标和检查样本边界的解析器掌握。仅保存最终错误字符串就丢掉了前两个答案。[第 8.9 节](#wire-example)给出逐项预期。

**如何读本节**

- **现有入口**以 [WireSchema 派生](../../wire/macros/src/lib.rs)、[游标](../../wire/src/inspect/mod.rs)、[语法树](../../wire/src/inspect/tree.rs) 和各模块现有的强类型接口为准。
- **主线语义扩展**以 [已核对的版本](https://github.com/Leonezz/media-server/commit/50c3f0c744081556e987e36c67d883dd79f29398) 为例，包括有版本的定义键、文献索引、值表、`Opaque` 和显式声明审计。使用前核对所在分支及启用的特性。
- **逻辑契约**描述必须能区分的信息。下文的 `Operation`、`OccurrenceRef`、`EvidenceAvailability` 等名称及标为“示意”的片段不承诺已有同名 Rust API。能用现有类型、位置、受检返回值和索引表达的，直接复用。暂时无法采集的部分要说明缺口和影响，不能填入推测值或宣称已经覆盖。

### 8.1 从新功能找到接入点

先选一条正常输入和一条失败或回退输入，沿生产路径找到第一次知道该事实、且有权做决定的位置。给每个新增的可查询结果明确对象、单位、来源、作用域和失败时仍可知道什么。只改直接读取的标量时，完成定义、读取和相应测试即可。

| 开发任务 | 谁是事实来源 | 最小接入方式 |
| --- | --- | --- |
| 添加字段、标志、码点或语法变体 | `formats/*`、`codec/*` 中的原始定义 | 用强类型成员、枚举、受检新类型或共用登记表定义一次。把说明、值域和出处放在这里，见[定义与值域](#wire-definitions)、[角色与来源](#wire-values) |
| 读取长度、条件分支、表项或子语法 | 拥有本层语法的泛型解析函数 | 通过字段句柄、游标操作和实际分支保留实例与范围。通用机制放在 `wire/`，见[实例与坐标](#wire-identities)、[语法操作](#wire-operations) |
| 解释组合值、选择缺省值、换算时钟 | 负责该计算的 Codec、Format 或 Adapter | 让领域构造或计算的返回值保留实际选择及依据。相同规则同时供读取、校验和写出使用，见[领域计算](#wire-operations)、[有效状态](#wire-bindings) |
| 激活配置、协商、重组或切换轨道 | 拥有状态的参数集管理器、Adapter 或 Engine | 记录更新结果，在实际使用时绑定生效版本。按所属代次隔离，见[使用点绑定](#wire-bindings) |
| 排队、重放、到期、移交、写入或撤销 | 队列、Engine、Driver、Sink 或资源的唯一所有者 | 沿现有业务对象传递身份，在真实提交点记录效果，见[提交与交付](#wire-commit) |
| 增加解释、查询、诊断或导出 | Analyzer 的索引、分析和查询模块 | 投影已有事实，给出适用范围和缺口。CLI、UI 和 AI 共用查询结果，见[查询和缺口](#wire-evidence) |

静态定义随库提供。保有原始输入、版本、上下文和预算时可确定性重建的细节按需展开。协商选择、拒绝、丢弃、队列顺序和交付回执等不可重建的决定必须在现场由所有者保留。基础库禁止反向依赖 Analyzer、UI 或 AI，也不为每个字段额外写一遍 `record_*` 调用。

<a name="wire-definitions"></a>

### 8.2 定义、标准出处与值域

**定义**说明所有输入共用的知识。**实例**说明某份输入里发生的一次读取或选择。定义可以在没有样本时查阅。实例只能引用它实际使用的定义和版次。

| 概念 | 含义与用法 |
| --- | --- |
| 文献 `Spec` 与引用 `SpecRef` | 文献按发布者、文号和版次或登记表快照识别。引用再指定条款及用途，区分语法 `Syntax`、含义 `Semantics`、约束 `Constraint`、码表 `ValueTable` 和说明 `Informative`。草案、正式版和实现参考分别登记，升级时并存，禁止静默改绑旧记录 |
| 结构 `SchemaDef` 与字段 `FieldDef` | 结构确定所属语法。字段有稳定键、语法名、角色、值类型、实际编码规则、单位、短说明和必要的引用。实现用 `WireSchema` 派生 `Self::F` 与 `Self::SCHEMA`，用句柄读取。嵌套挂载不改变声明者 `owner` |
| 值域与值表 `ValueTable` | 值域规定可表示、允许、保留和禁止的取值。值表只解释其中有定义的码。按表名和 `ValueKey` 定位 `ValueInfo`，保留标签、状态、说明与出处。数值用精确码或不重叠的闭区间，文本用明确的规范拼写。标签和本地化文案不能充当键 |
| 概念 `ConceptDef`、属性 `PropertyDef` 与量 `quantity` | 概念用于跨格式检索，例如采样率。属性规定主体、类型、单位和基数，例如某音轨声明的采样率、某配置的输出采样率。量指出标量实际度量什么，例如 `PayloadBytes` 表示后续载荷的声明字节数。单位相同仍需核对属性和作用域 |
| 约束 `ConstraintDef` | 指出适用条件、要求和出处。验证器决定本次是否执行及结果。登记了“必须为零”的条款不能证明输入被检查过。检查在决定接受或拒绝的共享路径执行 |

**命名与演进。** 主线的 `FieldDescriptor.key` 形如 `codec-h264/avcc_nalu_stream@1.nalu_length`。包、结构 ID、正整数版本和字段 ID 共同识别字段，根键省略字段部分。这里称其为 `FieldKey`。它对应跨模块 `DefinitionRef` 中的命名空间、种类、键和版本。结构和字段 ID 默认取各自的语法名，版本默认 1。重命名且语义不变时先用 `id` 固定旧身份。改变单位、编码解释或取值含义而不再兼容时，分配新 ID 或提高结构 `version`，保留旧记录对应的定义。定义版本、标准版次和实现版本分别管理。

**写在原始定义上。** 每个生成字段都要有非空首行文档或 `doc`。文献从[版本目录](https://github.com/Leonezz/media-server/blob/50c3f0c744081556e987e36c67d883dd79f29398/media-standards/src/lib.rs)选择，按实际职责使用 `syntax`、`semantics`、`constraint` 等引用。标准字段只写该版标准所定义的含义。字段可直接引用，也可继承声明结构的语法、语义引用。不同来源需排除继承时用 `direct_only` 并提供自身引用。值表或父结构的约束不能代替字段来源。项目自有的分组、索引和诊断用 `local` 说明用途，不挂外部引用或值表。未核实的标准出处要列为缺口，禁止用 `local` 掩盖。实现偏差在实现、测试及问题跟踪中处理。

以[主线的 FLV 标签头](https://github.com/Leonezz/media-server/blob/50c3f0c744081556e987e36c67d883dd79f29398/formats/flv/src/tag/flv_tag_header/mod.rs)为例，以下节选展示如何让字段复用枚举的值表。

```rust
#[repr(u8)]
#[derive(Debug, PartialEq, Eq, Clone, Copy, InspectLabel)]
#[inspect(table = "flv.tag_type", spec = media_standards::FLV_10_1, clause = "Annex E.4.1")]
pub enum FLVTagType {
    /// Audio tag with a sound format header.
    Audio = 8,
    /// Video tag with a frame type and video format header.
    Video = 9,
    /// Script data such as stream metadata.
    Script = 18,
}
```

在所属结构上声明 `#[wire(name = "flv_tag_header", spec = media_standards::FLV_10_1, syntax = "Annex E.4.1")]`，在有说明的 `tag_type: FLVTagType` 上写 `#[wire(values = FLVTagType)]`。[读取处](../../formats/flv/src/tag/flv_tag_header/reader.rs)用 `b.try_map_bits(f.tag_type, 5, |v| FLVTagType::try_from(v as u8))?`。写出也使用同一领域类型。`InspectLabel` 本身只承诺提供可选的标签，不能假定它自动生成编解码转换。若多个协议共享属性丰富的登记表，直接复用表及其查找函数，不再复制一套枚举和文案。

[主线语义查询](https://github.com/Leonezz/media-server/blob/50c3f0c744081556e987e36c67d883dd79f29398/wire/src/inspect/semantics.rs)中，`descriptor.resolve(None)` 可浏览静态定义，`node.value_info()` 查询本次完整码值，`node.semantics().sources()` 区分表项、值表、字段和声明结构的出处，`refs()` 用于去重展示。表中没有命中只说明未查到。完整读到但被拒绝的码仍可解释，截断的码不能拼值查表。

文本码表默认精确匹配。协议按 ASCII 大小写不敏感的规则识别记号时，在所属枚举的 `#[inspect(table = …, ascii_case_insensitive, …)]` 或 `value_table!` 中显式声明 `ascii_case_insensitive`。声明和查询共用同一比较规则，编译时拒绝折叠后重复的键。节点保留实际拼写与原始字节范围，`value_info()` 返回登记表中的规范键。区分大小写的记号及未约定匹配规则的扩展保持精确匹配。

`ValueStatus` 表示码表分配状态。`Assigned` 有指定含义，`Unspecified` 表示规范明定的“未指定”，`Reserved` 留作保留用途，`Forbidden` 表示规范明确禁止该取值，`Unassigned` 尚未分配，`Deprecated` 已弃用，`Private` 用于私有约定，`Dynamic` 需要动态绑定。解析器是否接受取决于适用规则，不能仅按状态名推断。例如动态 PT 可先读出编号，只有同一协商代次、同一媒体段的实际绑定才能确定编码。

**用 `Semantics.domain` 指明字段怎样解释。** 复用已有声明能确定的取值类别。遇到下表中的例外，在原字段或产生它的宏上写 `#[wire(domain = ...)]`。这项声明不参与读写、校验或会话选择。

| `ValueDomain` | 何时使用 | 怎样声明 |
| --- | --- | --- |
| `Code` | 规范或登记表给离散值赋义 | 用 `values = T` 绑定可查询码表。优先在已有业务枚举上派生 `InspectLabel`，或投影已有登记表 |
| `Negotiated` | 会话或协议约定的绑定能决定或覆盖含义 | RTP 扩展 ID 和 SDP rtpmap 的 PT 写 `domain = Negotiated`。RTP 头的 PT 同时保留 `values = StaticRtpPayloadTypeInfo`，静态表命中仍不能代替实际协商 |
| `Numeric` | 数值本身表示量、计数或序号 | `quantity = Q` 自动给出。没有专门的量时可以直接写 `domain = Numeric`，如时钟刻度。带有单位的字段也可能存储编码索引 |
| `Flag` | 存在性、开关或其他二值命题 | 说清哪种状态使哪个条件成立。两个独立赋义的码点仍应使用值表 |
| `Bitmask` | 若干含义独立且可组合的位 | 说明位序和组合方式。规范单独定义的位段仍应由子游标逐一读取 |
| `Fixed` | 固定字面量、同步码、分隔符 | 在定义中说明要求的值及物理表示，在共享解析处校验 |
| `Reserved` | 本身是保留域、填充位或对齐数据 | 说明保留和填充规则。码表内某一段保留值使用 `ValueStatus::Reserved` |
| `Identifier` | 引用、实体标识、地址 | 说明身份所在的范围，例如轨道号或参数集 ID。协商可重定义的映射用 `Negotiated` |
| `Text` | 该层解释的名称、语言标记或 URI | 原始字节范围由文本游标保留。封闭的文本枚举用字面值表 |
| `Structure` | 含实际子结构、变体或重复项的存储字段 | 子项仍各有自己的定义。纯分组 `wire_scope` 没有独立取值 |
| `Bytes` | 字节串整体即是值，例如校验和 | 保留原始范围。值域不授予导出内容的权限 |
| `Contextual` | 含义取决于另一语法元素或配置 | 摘要指明依赖项。在作出实际选择的语法或状态所有者处记录依据。独立查表会错误解释时保留未决 |
| `Opaque` | 这一层只保留字节或文本供其他语法解释 | `wire_opaque` 自动给出。需要在业务类型里存储的原始内容用 `domain = Opaque`，如 RTP 扩展项的内容 |

判断一次检查是否仍有未解释范围时，使用 `SyntaxTree::coverage_map()`。字段声明的 `SyntaxNode::is_opaque()` 只描述这一层的职责。例如容器读出载荷后，编码层可能把一条或多条记录挂入同一字节域。只有成功的直接子记录在物理坐标上恰好无缝、不重叠地覆盖整个范围，外层才不再计作未解释。子记录内部残留的未知内容仍独立计数。另一字节域的解码附件不能证明原范围已经解释。延迟挂载或折叠后重新取得覆盖结果，行标记、摘要和严格模式使用同一份结果。

没有对应业务枚举的固定码域可在原语法旁用 [`value_table!`](../../wire/src/inspect/semantics.rs) 声明。每一行使用 `Exact(n)`、含端点的 `Range(lo, hi)` 或 `Text("token")`，随后给出分配状态、标签与含义。同一表中的键保持同类、有序且互斥。引用固定版次和条款，仅在来源没有编号时才传 `None`。多个格式共享同一码域时把定义放到共同依赖中。开放登记表只列已核实的赋义，查不到时保留原值。这里的声明不改变接收策略，也不让解释层重新执行协商。

**取值依赖同一条语法中的其他字段时**，把候选表声明在原字段上。宏生成的 `ContextualField` 必须显式选择后才能交给游标。所有变种共用稳定键、声明者、原始取值和输入位置。静态浏览可枚举 `contextual_values`，只有已选择的 `values` 才用于解释具体输入。

- 一张表有适用条件时用 `#[wire(contextual_values = T)]`，在计算出条件的位置传 `f.code.when(applies)`。例如 HEVC 的 profile 仅在对应 profile space 内可解释。
- 两个取值域互斥时可声明 `fallback_values = U`。条件为假时选择 U。版本未知、上下文冲突或判别字段尚未读取时，使用 `f.code.unresolved()` 保留原码，禁止按默认版本解释。多张表用 `contextual_values(A, B, C)` 并解构 `f.code.variants()`。例如 AVC 的等级同时取决于 profile 和约束位。
- 判别字段在后时，用字节、位或文本游标的 `select_fields` 包住能够确定选择的最小语法单元，在读取成功后返回静态字段对。用 `binding()` 或 `binding_when(condition)` 把未决字段关联到已有声明。只处理此次读取中成功记录的字段，保留原码、范围、子树和脱敏状态。普通游标跳过选表。后续无关内容失败时保留已经得到的判别结果。跨记录的协商、配置或引用仍交给相应状态所有者。
- 原始字节需要继续解析时，紧随读取调用 `inspect_last_bytes`。子树相对最后一个成功读取的字节字段挂载，基址取自实际读取范围。未知正文和有界游标的未读尾段保持 `Opaque`。混合位序的物理定位用 `node_at_bit_in(pos, order)` 明确输入位序。

**新增字段的验收。** 每个有标准来源、独立承载取值的字段都要在声明处给出值域。写出 `values = T` 即得到 `Code`，写出 `quantity = Q` 即得到 `Numeric`，其他类别在原字段声明。结构分组没有独立取值。只有确实没有规范定义的本地字段才能使用 `local`。本地结构里的标准字段同样需要值域。

`WireSchema` 在实际宏展开时检查所有生效的字段。未分类、单独声明 `Code` 却没有值表、仅引用表格条款却没有说明值域都会编译失败。表格也可以描述计算规则，此时应按实际含义选择值域。开放码表允许查不到，动态协商也可以没有静态码表。测试必须分别验证正常取值、未知或保留项，以及截断输入不产生含义。

`cargo test -p wire-macros` 还扫描工作区各包源码，覆盖未开启的模块和附加的 `cfg_attr` 字段。用 `cargo test -p wire-macros list_field_domains -- --ignored --nocapture` 按稳定定义键查看直接声明与条件声明。宏生成的字段要实际编译其所属包和相关特性，例如 `codec-hevc/decode`。审计分别统计直接声明、条件字段和生成字段，按稳定键去重。字段全部分类只说明解释方式明确，取值表的逐项正确性和特定输入的解析覆盖仍需独立验证。

<a name="wire-values"></a>

### 8.3 分开描述字段角色、值的来源和解释阶段

先问类型存什么，再问值从哪里来、当前解释到了哪一步。以 FLV 时间戳为例，结构体保存一个 `timestamp`，其值由两个线上字段组合，按特定时钟解释时还要明确符号和单位。为此再读一次原始字节会重复计数。

**字段角色 `FieldRole` 决定怎样承载语法。** `FieldSpec`、`ScopeSpec` 和 `ComputedSpec` 分别约束叶读取、结构分组和派生展示的入口。复合成员也能打开子作用域。句柄不能独自证明值域合法、上下文正确或某次读取确实发生过。

| 角色 | 使用场景与写法 |
| --- | --- |
| `Stored` | 有独立业务含义的字段默认保留为强类型成员。标量直接读入，组合成员可以由子字段共同形成。保留了成员不等于树中必然有同名单一叶节点 |
| `Transient` | 用 `#[wire_transient(...)]` 读取真实存在、无需第二份存储的语法，例如由集合长度、枚举、可选值或无损组合值唯一表达的前缀、判别位、分段，或固定字面量和纯填充。仍需记录范围并执行所需校验。不能用它丢弃独立参数或归并后无法还原的码 |
| `Scope` | 用 `#[wire_scope(...)]`、`scope` 或 `scope_indexed` 表示父子边界和重复项。已有复合成员可直接作为分组目标。父范围覆盖子范围，不再计为一份叶消费 |
| `Computed` | 用 `#[wire_computed(...)]` 和 `computed` 按需展示派生属性，例如合成后的毫秒数。占零个输入位，引用实际输入。业务需要的计算在共享路径执行 |
| `Opaque` | 主线 `#[wire_opaque(...)]` 表示本层明确不解释的叶范围，例如未知扩展、密文或下一层载荷。保留范围、可用类型、长度和限制原因。非空范围只证明已定界，不能宣称内部语义已覆盖 |

`#[wire(skip)]` 只控制派生时省略自动描述。检查被跳过的成员、元组项、枚举载荷与宏生成项是否有独立线上含义，有则指明实际语法承载处。主线 `variant_scopes` 只生成变体分组，解析器仍须读取判别项，并把实际选择与载荷相连。空分支也有选择依据，无需虚构载荷。

**结构体保存由其他字段得到的结果时**，在原成员上写 `#[wire(derived, values = T)]` 或 `#[wire(derived, domain = Numeric)]`。成员保持 `Stored`，宏为它生成只能用于 `computed` 的 `ComputedSpec`。例如 [VP9 Profile](../../codec/vp9/src/header.rs) 由低位和高位组合，[AV1 位深](../../codec/av1/src/seq.rs) 来自 Profile 和实际出现的标志位。在业务代码已计算出结果的位置，用 `b.computed(f.profile, || (SyntaxValue::UInt(profile.as_u8().into()), None))` 记录零位结果。构成位保留原路径，条件未满足时不补读，计算失败不产生结果。只用于展示、没有结构体成员的派生值仍用 `#[wire_computed(...)]`。

**同一码值拆成多个位段时**，用原字段句柄打开位作用域。所有组成位都成功读取后，在校验完整码值前调用 `bits.record_scope_uint(field, code)`。例如 [Matroska 元素 ID](../../formats/matroska/src/vint.rs) 包括标记位，[MoQ 流类型](../../formats/moq/src/transport/data_streams.rs) 使用同一次分派取得的完整整数。父节点以 `BitCoding::Group` 保存整体边界和码值，子节点保留各自的物理位。判定有无子节点要看树结构，不能只看 `SyntaxValue::Group`。短读时不提交码值，完整读取后被拒绝的保留码仍可查表。不得为取值再读输入，或把整个码表绑在某个子位段上。

**值的来源说明该结果怎样取得。** 这些是描述生产操作的词汇，允许串联。普通标量由读取操作直接确定为 `Direct`。复杂关系通过领域类型和操作表达，无需逐字段再维护一张分类表。

| 来源 | 判断方法 | 接入例子 |
| --- | --- | --- |
| `Direct` 直接读取 | 值来自一次完整的物理读取 | `c.u24_be(f.data_size)?` 保留字段、位宽和实际范围 |
| `Composite` 组合 | 多段输入按明确位权或顺序构成一个编码值 | [VP9 Profile](../../codec/vp9/src/header.rs) 的低位和高位分别读取，按角色组合。两个值相等也要保留两个位置 |
| `Delegated` 复用已有语法 | 另一结构已读到同一项，本层只赋予用途 | RTMP 命令参数引用相应的 AMF 值实例及参数位置，MP4 子项引用父框的类型。禁止再生成一份物理消费 |
| `Selected` 候选选择 | 规则从多个来源中选用一项 | MP4 样本时长按样本、片段、轨道的优先级选择，返回命中的层级和实例 |
| `Contextual` 上下文绑定 | 取值依赖某个使用点的有效状态 | AVC 样本引用当时配置决定的前缀宽度。动态 RTP PT 引用协商版本和媒体段 |
| `Derived` 领域计算 | 执行有明确定义的计算得到新的量 | 从 DTS 与有符号合成偏移计算 PTS，保留时钟、单位、精度和舍入规则 |
| `Defaulted` 规范缺省 | 已证明可选项缺席，且适用规范给出了缺省值 | 省略 RTMP Play 的起始参数与显式传入相同值分别留证。缺省引用规则和缺席依据，不占输入位 |
| `External` 外部提供 | 数据由调用者、协商接口或环境提供 | 调用方只传入长度宽度时保留参数来源。若能取得原配置引用则继续关联，不能凭数值虚构一条配置声明 |

**解释阶段**区分 `Raw` 原始编码或拼写、`Canonical` 按适用语法解码或规范化后的值、`Effective` 本次实际采用的值。相同阶段可以共用存储。不同阶段可有不同类型、合法性和来源，不能强制三者同时存在。

- 当另一种字节语法已经读取了公开文本码，且需要后续分派才能决定它属于哪个字段时，用 [`ByteCursor::delegated_text`](../../wire/src/inspect/byte_cursor.rs) 包住这一次读取。传入源结构、从零开始的参数序号、目标字段、读取函数、消费原值的业务逻辑和结果判定。源组只覆盖该参数，类型标志、长度和内容仍由源语法记录。业务成功且选中该角色后，组使用目标字段，只有命中的登记键能成为组值。其余分派、失败与裁剪不产生该绑定。普通游标只执行读取与业务逻辑。被保护的字段不得走这条公开码路径。例如 RTMP 的 `_result` 在收到后续参数前可能属于多种响应，只有选中了 Call 才能把参数 0 关联到 `CallCommandResponse.command_name`。
- 如果文本对象的判别字段可能晚于公共成员出现，用 [`TextCursor::select_fields`](../../wire/src/inspect/text_cursor.rs) 包住一次对象解析。按解析成功的类型化变体选择同一语法成员的声明句柄对，限定在本次新增的节点内。保留原值、脱敏、顺序、位置和下级结构。普通游标只执行解析，解析失败不切换声明。比如 [MSF 增量操作](../../formats/moq/src/msf/document.rs) 的 `tracks` 可以出现在 `op` 之前，新增轨道、更新属性和删除引用分别归入自己的定义。共享字段对随原始字段声明一起生成。
- 文本解析用 `scope_str`、`record_str`、`try_map_str` 绑定真实 UTF-8 子切片。若语法先转换文本，用 [`try_map_token(field, source, token, parse)`](../../wire/src/inspect/text_cursor.rs)。`source` 决定原文范围，`token` 同时交给解析函数和成功节点的值表查询。失败节点保留原文和诊断。禁止从转换后的文本搜索第一个同名片段，也不能用展示标签或兼容别名反推标准码。
- 例如 [DASH 读取器](../../formats/dash/src/parser.rs) 将 `type="st&#97;tic"` 解码为 `static`，范围仍覆盖完整的 `st&#97;tic`。按 [PresentationType 定义](https://github.com/MPEGGroup/DASHSchema/blob/cc941bd4e2e4fb3ea6c7b1c37d3d5edf2ef3fbfe/DASH-MPD.xsd#L147-L155) 和 [xs:string 空白规则](https://www.w3.org/TR/2004/REC-xmlschema-2-20041028/#rf-whiteSpace)，XML 属性处理后不再裁剪 `MPD@type` 的空白。显式写错应定位到该属性，省略时沿用规范缺省值且不产生物理节点。
- [Enhanced FLV](../../formats/flv/src/tag/enhanced/ex_video/reader.rs) 可以从 `ModEx` 进入 `Multitrack`，再得到实际包类型。每一层都是不同的判别实例。标注具体位段，后一个选择不能覆盖前一个判别码。
- 未知码按策略被接受或归并时，原始码仍为未知，实际采用的行为另记。协议要求禁止的码在共享解析路径拒绝。允许保留的码必须通过受检类型无损往返。

<a name="wire-identities"></a>

### 8.4 身份、字节域与坐标

同一字段定义可出现多次，同一组字节也可在不同上下文中解释。身份只在明确的所有者和范围内有效。优先复用已有实体、序号和代次，避免在每个业务值中附加全局 ID。

| 引用或身份 | 最小区分信息与使用范围 |
| --- | --- |
| `SourceId`、`SnapshotRef` | 输入来源及其一次不可变发布 `(source_id, revision)`。追加或补录产生新快照。工作台页签、文件名和相同偏移都不能替代输入身份 |
| `EntityRef` | 快照、对象种类和局部 ID。包、样本、编码单元、重建图片和显示动作分别编号。一个包可贡献多个样本，一个样本也可来自多包 |
| `InspectionRef` | 快照、检查目标、根范围及字节域、结构定义、初始绑定、解析版本和限制。换配置或检查范围后不能沿用旧检查结果 |
| `OccurrenceId`、`OccurrenceRef` | 本次检查内的字段实例及其可复查引用。路径每步带定义键、必要的重复序号、角色和附加树入口。`NodeId` 只索引当前树。挂载、裁剪、展开或重建后重映射引用，找不到端点就报告缺口 |
| `OperationId` | 某所有者在一次检查、采集或运行中执行某操作的身份。记录内可有多次操作，按实际顺序和局部序号区分。一次操作可消费或产生多个实例 |
| `EpochId`、`RevisionId` | 前者标识一次会话、发布、轨道或时钟连续期，后者标识该状态域与作用域内的有效版本。快照修订号、协议原生 ID、状态版本和操作序号不能互换 |
| `RunRef`、`EvidenceRef` | 前者固定一次分析的输入、算法或后端版本、参数和预算。后者带类型地指向字段实例、实体、操作、状态绑定、测量或缺口，可跨层导航 |

例如 AAC 输入 `2B 11 88 00` 在第 0 位与第 17 位两次读取 `audio_object_type`。只存字段键或不带出现序号的路径会合并两个角色。重复集合应按实际语法序号定位，业务过滤、显示排序和分页都不能改变原序号。

**位置如何保留。** `ByteDomain` 是坐标所指的那份原始或转换后的数据。`Span` 由域和半开位区间 `[start, end)` 组成。按读取方式保留字节序、位序、实际编码长度和 `effective_bits`。RBSP 要保留物理转义字节位置。未知位置不能写成零长度。跨域查询逐段使用下列映射。

| 映射 | 何时使用 | 可以承诺的精度 |
| --- | --- | --- |
| `ExactCopy` | 原始连续子片，或重组中逐段等长复制的正文 | 逐位回查。连续同域子树用 `mount_subtree_here`，偏移只换算一次 |
| `BitAssembly` | 例如 FU-A 重建 NAL 头 | 按输入位段、输出位段和拼装次序回查。分片之间的空洞不能并入来源 |
| `Transformed` | Base64、解压、转码或去转义等转换 | 记录输入片段与转换方法。有精确映射时保存，否则只承诺片段级。转换数据用独立域，附加解释可用 `attach_decoded_to_last` |
| `Generated` | 重建前导、补写或生成的字节 | 给出生成操作及依据，不提供虚假的线上位置 |
| `Unavailable` | 输入未保留、受限或映射缺失 | 给出原因和仍可用的范围，不外推相邻片段 |

值的来源和字节映射分别回答“采用了什么”和“对应哪些位”。例如缺省时长可有确定值而没有线上位置。原样保留的未知扩展可有精确位置而没有已知含义。

<a name="wire-operations"></a>

### 8.5 语法操作和领域计算

**操作 `Operation`** 是一次实际的读取、分支、组合、选择、计算或提交。简单标量由已有节点完整表达。需要解释多个输入、多个输出、失败或实际效果时才保留额外关系。一个结果依赖多个条件时，分别画几条无角色的连线会丢失顺序、选择和失败位置。

以下为逻辑结构示意。`[]` 表示有序集合，`?` 表示按条件存在。无需逐次构造通用对象或分配数组。

```text
Operation  (id, owner, kind, position, inputs[], outputs[], outcome, effects[])
Input      (role, ordinal, reference, use)
Output     (role, ordinal, reference)
Outcome    (status, reason?, attempted_range?, committed_range?)
Effect     (kind, subject, before?, after?, position)
```

- `owner` 给出决定所属的解析、领域或运行时对象。`kind` 指明所做操作。`position` 为该所有者的顺序位置，同一条记录可有多个位置。
- `role` 指明用途，如高位、低位、宽度、候选、触发者。`ordinal` 区分相同角色的多次出现，允许同一对象被引用多次。`reference` 指向真实实例、有效绑定、规则、外部参数或明确缺口。`use` 区分参与计算、已选中、已排除和未求值。短路分支不为采集额外执行。
- `outputs` 只列本次实际产生的值或实体，可为空。`outcome` 写明这个操作成功、仍需输入、拒绝、失败、取消或结果未知，并附安全原因与适用范围。局部成功与外层失败可以并存。`effects` 只列已发生的改变，详见 8.7。
- `Relation` 是从操作或已有结构投影的可导航关系。定义端点类型、方向、基数和限定条件，例如“此前缀限定这段载荷”“此样本使用该版本”。反查同一份引用即可，不再维护第二份选择规则。只要求用来证明结论的依赖无环，状态演进引用先前版本。

**在解析代码中接入。** [AVC](../../codec/h264/src/avcc.rs) 与 [HEVC](../../codec/hevc/src/hvcc.rs) 样本解析在进入循环前先验证宽度，再将允许的 1、2、4 字节映射为 `LengthPrefix`。即使样本为空也必须做这项检查。每条 NAL 只调用一次 [`ByteCursor::length_prefixed`](../../wire/src/inspect/byte_cursor.rs)。

```rust
let nalu = c.scope_indexed(f.entry, idx, |ec| {
    ec.length_prefixed(f.nalu_length, prefix, f.nalu, |nc| {
        NalUnit::read_nalu(nc, local.as_ref().or(sets))
    })
})?;
```

此操作用于无符号大端前缀直接声明后续载荷字节数的语法，长度不含前缀。子解析器负责空载荷和尾随数据策略。检查时从任一端的节点 ID 调用 [`tree.length_bound(id)`](../../wire/src/inspect/tree.rs) 可找到同一次读取的前缀与载荷。批量查询遍历 `tree.length_bounds`。前缀节点的编码和值分别给出宽度和声明量，载荷节点的状态给出局部结果。

- 前缀不完整时只有截断字段，未取得声明量，也没有载荷关系。
- `PayloadProgress::ShortBy(n)` 表示载荷短缺 `n` 字节。载荷诊断范围只覆盖实际可见部分，父游标只提交了前缀。
- `PayloadProgress::Consumed(n)` 表示子游标实际消费了 `n` 字节。即使子解析失败，父游标也已划出整段载荷。消费零字节与未进入子解析可明确区分。
- 两个端点都被保留时才能查询关系。折叠项、预算耗尽和只选取一个端点的子树都可能缺少关系。节点 ID 限于所属树，参数给出的宽度不能证明来自某份配置。

其他操作（例如按元素个数定界的 `counted`）也应遵守以下约束。

1. 接收字段句柄、受检宽度或计数规则、目标作用域与子解析函数。由实际读取返回值及可选的本次实例引用。上层知道宽度来自哪份配置时，在调用边界提供绑定。
2. 读取并校验前缀，按原有的长度、元素数和深度预算执行子解析。保留错误位置、分段行为和余量检查。前缀失败时不执行子解析，子解析失败时保留完整的前缀。
3. 由追踪游标用本次实例引用和实际游标进度生成关系。普通游标只走相同的业务步骤。不得让调用者在读取后手填起止位置或查找“最近一个长度字段”。

| 操作场景 | 操作由谁执行 | 必须留下的区别 |
| --- | --- | --- |
| 定界与计数 | 游标读前缀并限制子游标或迭代次数 | 声明量、可用量、实际消费、单位与是否计入头部。区分前缀截断、载荷不足、超限和尾随数据 |
| 条件存在与分支 | 判别字段和执行分支的同一函数 | [AV1 位深](../../codec/av1/src/seq.rs) 只在相应 Profile 且 `high_bitdepth` 为真时读 `twelve_bit`。条件为假、条件未知、必读位截断是三种结果，均不能补造一位零 |
| 表项、嵌套、探测与失败重放 | 遍历和维护游标的模块 | 保留逻辑序号和原条目位置，兼容扁平与分组两种树。探测使用局部状态。依赖前一项时，主线 `table_entries_with_previous` 仅传入上一条成功记录的只读引用。失败重放仅补诊断，不二次提交、发送或累计。不能依靠闭包中的全局副作用采集 |
| 多字段构造与校验 | 同时拥有各约束的领域类型 | 组合成功后外层仍可能失败。保留已完成的分量和失败所在分量。互斥或条件必需的字段优先用枚举、私有字段和受检构造表示 |
| 编码与回填 | 写出类型与事务写入器 | 计数和长度从实际内容派生。写出失败回滚本次缓冲及候选关系，保留失败依据。生成范围归输出域，不能当成独立收到的字节 |

**让约束直接体现在类型上。** [AAC 读取](../../codec/aac/src/mpeg4_configuration/audio_specific_config/reader.rs)与[写出](../../codec/aac/src/mpeg4_configuration/audio_specific_config/writer.rs)共用[采样频率声明](../../codec/aac/src/mpeg4_configuration/audio_specific_config/sampling_frequency_index.rs)。四位 `SamplingFrequencyIndex` 表示索引本身，完整的 ASC 声明用以下类型表示。

```rust
enum SamplingFrequency {
    Indexed(KnownFrequencyIndex),
    Explicit(Frequency24),
    Reserved(ReservedFrequencyIndex),
}
```

- `Indexed` 只接收已有频率映射的索引。`Explicit` 在转义索引后要求完整的 24 位值，写回时由变体派生转义码。即使频率相等，`SamplingFrequency::explicit(48_000)?` 与 `Indexed(KnownFrequencyIndex::F48000)` 仍能按各自形式回写。`Reserved` 只能保留该语法允许的原始码。
- 主配置用 `sampling_frequency`，分层扩展由 `HierarchicalExtension` 携带频率，同步扩展用 `Option<SamplingFrequency>` 表达是否声明。查看声明用 `declared_hz()`，显式零得到 `Some(0)`，保留码得到 `None`。取得输出时钟用 `AudioSpecificConfig::output_sample_rate()`，缺乏有效扩展频率时不能拿核心频率顶替已声明的扩展。
- [ADTS](../../codec/aac/src/adts.rs) 的头部只接受 `KnownFrequencyIndex`。从 ASC 转换时用 `as_indexed()` 精确匹配已有频率，不取最近值。目标无法表示的声明在写出前拒绝。

**怎样选抽象。** 固定码点优先用现有枚举与值表。若要引入 `WireCode`，应由一份定义同时约束正反转换、未知码策略和表项。成组语法可用局部 `FieldGroup` 绑定不同职责的强类型句柄。普通读取直接返回值，跨操作确需保留来源时才考虑 `ReadValue<T, M>`，其中 `T` 为业务值，`M` 为可省略的来源标记。上述名称均为可选设计。先在不同语法上验证共同的失败语义与成本，禁止要求协议作者手写一份与解析流程平行的关系描述程序。

<a name="wire-bindings"></a>

### 8.6 领域选择、有效状态和时间

**无状态选择。** 纯计算由领域函数一次完成。成功时可用 `Resolved<T, S>` 表示值 `T` 与实际来源 `S`。如结果可能未知、冲突或不适用，另用带原因的结果表达，禁止填入默认成功值。无需把领域判断写成通用表达式语言。

例如 [MP4 Fragment](../../adapters/mp4/src/fragment.rs) 在计算样本布局时直接选出 `SampleDuration`。每个 `traf` 先确定继承值，每个样本再按自身声明覆盖。用 `ticks()` 取本轨时基下的时长。

```text
trun 样本显式声明      → Sample(ticks)
否则 tfhd 有默认值     → Fragment(ticks)
否则有同轨 trex       → Track { trex, ticks }
其余                  → Missing
```

- 样本显式为 `0` 时，选择阶段仍认定来自样本，合法性由相应校验判断。样本时长缺席、片段和轨道都为 `1024` 时，来源为片段。全部缺席则不能推算下一 DTS。
- 需要留证时，严格播放用 `resolve_moof_samples_with_durations`，容错索引用 `index_fragment_with_durations`。回调按语法顺序收到参与布局的选中样本的 `DurationBinding` 和借用的 `FragmentRowResult`。用 `moof_offset` 和筛选、DTS 排序前的零基 `traf/run/sample` 定位原行，`trex` 是传入的 `all_trex` 切片下标。跨调用保存时由调用者同时绑定输入身份与初始化版本，按预算保留所需行。
- 严格路径报告首个失败行后停止，整次成功才提交解码时钟。容错路径可继续报告后续失败行。行成功只证明局部布局成功，若在解码或布局前置校验中止则没有对应行。
- 下一个样本的字节起点和解码时钟分别推进。缺时长不抹掉可定位的字节，缺偏移也不抹掉已知时间。出现独立锚点后各自恢复，不能跨缺口猜测。

**有状态选择。** 持有配置的模块维护以下三个对象。可用变化点和连续使用区间压缩存储，不必给每帧复制一份配置。

| 概念 | 何时产生 | 记录要求 |
| --- | --- | --- |
| `StateChange` 变更尝试 | 声明、合并、替换、激活、重置或失效时 | 记录作用域、顺序、输入及 `Applied`、`Unchanged`、`Rejected`、`Deferred` 等结果。相同值重复声明仍是独立尝试 |
| `StateVersion<T>` 有效版本 | 所有者真正提交生效值时 | 关联建立它的变更、所属代次、前一版本和生效边界。仅候选或被拒绝的值不能成为有效版本。重复声明是否改变来源由所有者决定 |
| `Binding<T>` 使用点绑定 | 样本、包、单元或输出计划实际消费配置时 | 记录使用者、用途、位置、选中版本或缺失依据。区分显式引用、继承、协商、规范缺省、实现回退与启发式选择 |

可用 `ActiveConfig` 一类领域对象封装更新和绑定。假设 A 声明两字节宽度，B 被拒绝，C 为后续样本。继续沿用时 C 指向 A，同时可查 B 的拒绝。若规则要求阻断，另记失效效果，C 缺少上下文。禁止按最后一次声明或数值相等回填。若一个记录内有两次更新，按单元及其前后边界排序，不得仅以 `FrameId` 作键。配置在多轨、RID、媒体段、参数集 ID 复用或同名重连时，必须限定到实际作用域和代次。

**AVC 与 HEVC 参数集的接入示例。** [参数表](../../codec/h26x/src/lib.rs)用 `ParameterEffect` 表达每次决定。只有安装产生新版本，重复、拒绝和忽略均保留原归属。`Invalidated` 清除槽位。AVC 的 PPS 因 SPS 改变暂时不可用时保留原声明和解析上下文，以 `Suspended` 和 `Resumed` 记录可用性变化。恢复后仍指向原声明。一次批次从 A 更新到 B 再回到 A 时，即使最终配置没有对外换代，仍保留这两次安装。

1. [Codec Common](../../codec/common/src/video/parameter_sets.rs) 在实际应用参数时报告原始 NAL 序号、处理顺序和生效边界。初始化取自 `Description`，`Prefix` 供本次图像使用，`Tail` 留给后续样本。AVC 在每批内先处理 SPS 再处理 PPS。整帧和单个 PPS 检查都使用该批次最终生效的同编号 SPS，即使它排在 PPS 之后。当前图像的所有切片仍使用图像开始时的参数。
2. [MP4 样本解释器](../../adapters/mp4/src/demux/tracks/inventory.rs) 将候选参数记录与解析结果一起提交。失败保留可检查的输入和诊断，丢弃试算变更。`avc1`、`hvc1` 从选中的描述取配置。`avc3`、`hev1` 沿用解释器提交的批次，描述切换时切断旧配置链。初始化描述与样本内操作分别限额。已有物理描述记录时复用其声明，避免首个样本重复计费。
3. [配置发布](../../adapters/mp4/src/demux/tracks.rs) 区分尚未产出完整配置、产出相同配置和发布新配置。依赖未齐时保留待发布的来源。完整配置与当前配置相同时结束这批来源的等待，保留实际安装的版本供切片引用。只有发布新配置时才关联本次的直接输入。随后处理尾部更新，留给后续样本。
4. [分析索引](../../analyzer/inputs/src/index/parameters/mp4.rs) 按原序号关联物理单元，按提交顺序更新版本来源。切片头解析成功即可记下局部选择。整幅图像通过参考图检查后才发布激活和反向关系。证据超限时标出缺口，保留解码状态。场配对使用实际代次和连续性，禁止用来源数量决定成败。

**MPEG-TS 中的独立参数。** [解复用器](../../adapters/mpegts/src/demux/parameters.rs)在实际写入 AVC 或 HEVC 参数表时记录决定。开启参数追踪后，`VideoPes` 在对应的配置和图像之前发出。没有 PTS、尚未凑齐配置、重复或拒绝的参数也能独立出现。每个决定携带原始 NAL 序号和相对 PES 载荷的范围。一次 PES 最多记录 4,096 项。超出部分照常解析，保留首次省略的 NAL 序号和总次数，两次决定之间的图像仍可使用此前的声明。视频 PID 在续包上发现的中断由该表保留至下一条可观察记录。中断阻止跨缺口引用图像，参数表是否重建由解复用器另行决定。

[直播采集](../../clients/utils/src/tap.rs)用表的首个有效输入包标识区分 PID 复用和解复用器重建。传输重置保留参数表时也保留该标识。每个 PES 保留自己的清单连续期。解复用器产生图像后，分段去重或直播恢复仍可能跳过它。采集端按同表的前一张图像序号连接记录。实际交付时，按顺序接回前面未交付图像携带的独立参数和带内参数，遇到已消费记录或表切换即停止。只关联参数所需的原始分片，禁止把跳过的图像或它的载荷包算作当前图像。待交付记录、参数决定、包映射和分片合计最多 32,768 项。来源不连续时保留可证明的后缀并报告缺口，禁止按相同 ID 或相同字节补认旧声明。

**RTP 的参数提交与选用。** [解包器](../../formats/rtp/src/packet/sequencer/parameters.rs)按实际提交顺序记录 `ParameterCommit<S>`。各层只转换来源身份 `S`。参数被替换或从样本剥离后仍保留决定，只有确实进入输出的输入才有相应的样本或配置序号。参数包和被过滤样本的已提交变更随下一次交付带出。

- [接收表](../../adapters/rtp/src/engine.rs)内，`commits` 是本次交付携带的决定区间，包含裁剪的后缀。`version` 仅在安装时推进。`binding` 标识当前图像采用的配置所对应的安装版本。`revision` 仅在对外发布配置时推进。
- `selected_after()` 给出本批中最近一次选用快照前已提交的决定数。若先接纳 B、再暂存依赖不全的 C，选用点在 B 后。若 B 与 C 同批且整批没有形成可用配置，保留旧快照，返回 `None`。上幅图像的尾部在本次空前缀生效时返回 `Some(0)`。
- 每批最多保留 4,096 个决定和 32,768 个关联包。超限时保留有序前缀和实际总数。没有唯一来源的修复片段不会抹掉其他片段的证据。关闭追踪不影响重组、校验和媒体交付。

**时间也有上下文。** 时间点同时指出时钟、连续期、用途、原始 ticks 与每 tick 的精确有理时基。区分到达时间、DTS、PTS、墙钟和单调期限。换算保留源和目标锚点、比例、偏移、舍入策略与适用范围。两侧未对齐不能直接相减。重置或跳变后建立新映射。换算后的显示毫秒不能代替原始计数。

<a name="wire-commit"></a>

### 8.7 运行时效果、提交和交付

**尝试**描述发起了什么，**效果**描述什么已经改变，**回执**说明哪一方确认到了哪一步。它们可能出现在不同的调用中。接受一份输入、提交一个新状态、产生零到多个输出、移交所有权、完成交付和释放资源均有各自的证据。

| 实际位置 | 在此处可以记录 | 还不能据此认定 |
| --- | --- | --- |
| [MoQ 输入队列与 Catalog](../../adapters/moq/src/ingest.rs) | 早到对象的入队身份、期限、实际释放或丢弃结果。Catalog 提交后记录生效的绑定和重放批次 | 返回空数组不能证明状态没变。新 Catalog 触发重放也不能证明它生成了所用的全部轨道配置 |
| [交接对象](../../servers/signaling/src/handoff.rs) | `take_reply` 取走回复，`claim` 成功才确认领取。分别记录撤销与许可归还 | 已取得回复或释放 Body 只证明相应动作发生，不能证明会话已建立或对端已收到 |
| [直播积压队列](../../media-core/src/delivery.rs) | `LiveBacklog` 在改动队列时报告跳过的输入、移除的位置、配置切换、等待关键帧和恢复点。客户端用 [LiveQueueDecision](../../stream-types/src/delivery.rs) 分别保留触发操作与受影响帧 | 一次成功的 `offer` 可能跳过输入，也可能移除其他帧。配置离开队列后仍可保留在缓存并再次入队 |
| [交付驱动](../../clients/utils/src/sink/driver.rs) | `offer` 的入队结果，`start_send` 成功提交给 Sink，`poll_flush` 成功完成该 Sink 的刷新 | 提交后仍可刷新超时。曾提交的项不能在恢复时重复提交。没有远端回执就不能声称对端收到、解码或显示 |
| 协议 Engine 与网络 Driver | Engine 决定待发动作，Driver 按实际被接受的字节数、包边界或协议回执推进 | 已生成待写数据不能证明已发出。半写、取消和不确定结果不能简单回退为未发生 |

**直播队列接入。** 调用方在 `offer_with`、`expire_with` 和轨道控制操作中接收同一决策路径产生的效果。队列借出正在处理的项，驱动立即投影为本会话的 `frame_seq`。例如帧 22 使帧 11 被裁剪时，触发输入是 22，移除的队列项是 11。时钟到期直接用 `Deadline`，不能借用最后一帧的身份。配置重放保留原帧序号，实际提交时再获新的 `submission`。分析端按事件和两个角色的帧序号查询，两个角色相同时只保存一条反向关联。关闭观测时普通入口复用相同的策略，不创建事件集合。若直接传给队列的观察回调发生 panic 并开始栈展开，队列停止本次操作的后续通知，完成原有状态变更后再向调用方传播该 panic。捕获异常的调用方不能假定操作已回滚。

**传递方法。** 复用业务已有的对象身份、代次和队列位置。若身份在拆分、合并或跨任务交接时会丢失，在拥有者的待处理项或有界批次中携带局部引用。用实际的输出序号范围关联本次输出和有序贡献者，逐一记录被拒绝、仍在等候或被释放的项。范围有空洞时分段。批次只在相应决定提交后发布。保留已经独立提交的效果，回滚时丢弃候选效果。取消或失去回执时区分已撤销、仍在处理和结果未知。

**反例。** 设对象 A、B 已经进入等待队列，调用 C 的有效载荷为空。在[先清理过期对象的路径](https://github.com/Leonezz/media-server/blob/50c3f0c744081556e987e36c67d883dd79f29398/adapters/moq/src/ingest.rs#L640)中，期限前调用 C 可以返回空且队列保留 A、B。到期时也可返回空，同时 A、B 已被移除。即使 C 随后失败，这两次移除也已生效。清理操作记录受影响的 A、B、期限和触发本次清理的 C，稍后读取累计计数不能重复记为两次新移除。这里的触发、被清理对象、配置来源各有自己的角色。

如果只有脱敏摘要、聚合计数或某一端的观测，只能报告相应精度。跨客户端、服务端和中继连边需要真实传递的关联键及一致的生命周期范围。不能用同名流、同值时间戳、相邻日志或相同载荷大小推断因果。重放得到的计算不得伪装成当时实际发生的会话事件。

<a name="wire-evidence"></a>

### 8.8 查询、缺口与成本

**从生产事实到查询。** 沿用[分析器的输入、索引与查询边界](../../analyzer/ARCHITECTURE.md)。`Knowledge` 提供定义，`Source` 提供输入快照和坐标，`Entity` 标识实际对象，`Context` 保存选择与有效版本，`Fact` 表达值和关系，`Analysis` 记录执行了哪项检查、依据及覆盖范围。生产模块只需要掌握自己负责的事实。

一条 `Fact<T>` 指明主体、属性、类型化值、适用范围、产生者及版本、依据 `basis` 和输入引用。直接看到的位或事件用 `Observed`，输入声称的内容用 `Declared`，上下文选择用 `Resolved`，规则计算用 `Derived`，后端实际测量用 `Measured`，启发式猜测用 `Heuristic`。例如，读到长度码、声明载荷有 64 字节、确认实际还剩 4 字节、计算短缺 60 字节是不同事实。缺少传输证据时不能归因为丢包。

**查询方法。** 从字段实例查定义和标准，从结果查使用点绑定、操作输入和实际片段。从声明反查消费者，沿已记录的关系返回受影响的样本。重复项未指定序号时返回集合，分页或过滤不能丢掉原先的限定条件。保留有符号和无符号整数的完整范围、布尔、文本、精确时基及单位，禁止以格式化字符串、带损转换或路径后缀作为事实键。Analyzer 可以执行有明确输入和版本的检查，但不得靠匹配字段名、标签、协议名或显示层特判来复刻解析、选择和状态机规则。AI 的假设与人工说明不能回填为观测。

**把以下问题分开回答。** 一个字段可以读得完整却被判为非法。一个完整执行的检查也可以得到证据不足的结论。

| 问题 | 契约与解释 |
| --- | --- |
| 读取是否成功 | `NodeStatus` 的 `Ok`、`Invalid`、`Truncated` 只描述本次读取。截断保留已读前缀和尝试范围，禁止借下一记录补足 |
| 证据能否取得 | `EvidenceAvailability` 描述所请求的那一项证据及原因，见下表。一份输入的不同范围可以有不同状态 |
| 能否确定值 | `Resolution<T>` 分为 `Known(T)`、`Unknown(reason)`、`NotApplicable(reason)` 和 `Conflicting(candidates)`。冲突保留各候选的依据。能按规则消解时记录选择，不再报冲突 |
| 检查能否作出判断 | 适用且证据充分才给 `Pass` 或 `Fail`。缺依据给 `Inconclusive`，条件确定不成立才给 `NotApplicable`。执行失败、取消或未运行另记 |
| 结果覆盖哪里 | `Coverage` 满足 `verified ⊆ examined ⊆ requested`，依次为能复核结论、实际检查和请求的集合。已证实的失败也属于已验证集合。区分输入是否完整、检查是否完成和当前页是否返回全部结果 |

| 证据状态 | 使用条件 | 例子 |
| --- | --- | --- |
| `Available` | 在声明的范围和精度内可取 | 可读的前缀或已提交变更。可取不保证值合法 |
| `NotPresent` | 已执行的判别或完整遍历证明没有该项 | AV1 分支确定不读第二位，或可选属性确实省略 |
| `NotApplicable` | 此主体或语法不适用该问题 | 对生成字节询问其线上原始地址 |
| `Unsupported` | 当前实现或后端没有此项能力 | 能识别轨道但不能解码该编码，轨道及已有元数据仍可查 |
| `NotCaptured` | 没有采集或未记录所需证据 | 未启用所需观测、队列拒收、树预算耗尽。记录原因和能确定的缺口 |
| `Truncated` | 需要的输入不完整 | 必需的两字节长度只剩一字节，前缀范围仍可取 |
| `Evicted` | 曾经保留，现已淘汰 | 有界窗口移除了历史输入，禁止重绑到同序号的新对象 |
| `Unknown` | 无法确定是否存在或缺失原因 | 只有部分抓取，无法判断更早是否协商过 |

未展开的表项若可从保留输入按需读取，应返回可展开范围和当前检查进度。它与输入截断、预算导致的不可恢复缺口分别处理。权限不足单独返回访问限制，不能泄露受限内容。已知业务数值 `0` 必须如实保留。证明“没有发生”或给出全范围计数 `0` 需要完整覆盖，不能从缺失记录或空页推导。

**成本和披露边界。** 关闭采集时不为证据建树、分配关系、格式化或重跑业务。开启时对节点、字节、关系、等待项和保留时间分别设限。预算不足要能在明细之外报告缺口，保留已知范围、原因及可确定的数量，不能改变校验、消费进度、资源寿命和交付顺序。只输出允许披露的类型化值、位置、标识和安全原因码。凭据、签名 URL、原始 SDP 和媒体载荷不得进入日志、遥测或默认报告。原始输入的取用遵守访问范围和字节限额。

<a name="wire-example"></a>

### 8.9 示例 · 追溯 AVC 样本的长度错误

**问题。** 某样本为什么在最后一个字节失败？受影响的是哪一条 NAL？解析时用了哪份配置？以 [AVCC 测试](../../codec/h264/src/avcc.rs)的 `00 02 09 F0 00` 为例，假设上层持有可核实的配置 A，声明样本内长度宽度为 2 字节。下面的范围相对该样本，以字节表示。

| 步骤 | 由谁提供 | 可验证的结果 |
| --- | --- | --- |
| 1. 选配置 | 配置所有者 | 将样本 S 的长度宽度用途绑定到 A 的有效版本。宽度为 2 字节。若只收到调用参数 `2`，只能报告参数，不能补出 A |
| 2. 定义与实例 | AVC 样本解析器 | `entry[0].nalu_length` 引用样本内长度定义，读取 `[0, 2)`，声明载荷为 2 字节。前缀宽度和读出的载荷长度恰好同值，用途不同 |
| 3. 子语法 | 受限子游标 | 第一条 NAL 消费 `[2, 4)`。它成功完成，后续错误不改变这个局部结果。是否交付该前缀由外层事务决定 |
| 4. 下一次读取 | 第二个前缀操作 | `entry[1].nalu_length` 仍需 2 字节，只见 `[4, 5)`，状态为 `Truncated`。没有第二个声明长度，也没有可证明的第二条 NAL 载荷范围 |
| 5. 查询与反查 | 索引与查询 | 从失败回查第二个前缀、宽度绑定和样本边界。从 A 反查采用它的样本 S。保留第一条成功记录。缺少传输证据时，传输层原因未知 |

改变一个条件再验收。若样本是 `00 40 65 01 02 03`，前缀完整，声明 64 字节，实际只有 4 字节，短缺 60 字节。若 `00` 和 `40` 分属两个 HTTP 分块，两段精确映射共同组成该前缀。若只有第一段可追溯，则仍可在保留的样本域内报告长度和短缺，但不能给出完整的传输位置。若检查预算使第二条记录从未展开，不能仅凭页面上只有一条就断言样本里只有一条。

<a name="wire-acceptance"></a>

### 8.10 新功能开发与评审清单

完备性以**本次功能声明支持的对象、语法分支、特性组合和运行阶段**为边界。审查按以下四类分别给出证据。已定义、编译通过、测试命中、语义正确和实际交付不能相互替代。

| 检查 | 作者要做什么 | 容易漏掉的反例 |
| --- | --- | --- |
| 定义覆盖 | 对照原始结构、成员、变体、派生结果和实际读取点。检查非空说明、来源、稳定键、值表、单位和约束。说明间接承载、明确不适用和待补的项目 | 嵌套宏、特性开关、元组载荷、`skip`、只有父范围的子元素、声明会保留但实际拒绝的扩展 |
| 行为一致 | 对照生产与检查路径的值、已提交长度、余量、错误类别和失败位置。涉及状态时比较提交、输出顺序和资源释放。写出后按独立预期解析 | 非最短编码、分段、逐处截断、非法值、尾随数据、探测重放、事务回滚、后续条目失败 |
| 来源正确 | 从结果回查具体输入和版本，再从输入反查消费者。用独立向量或参考计算验证值、顺序、条件与单位。只共享词汇或相同结果不足以提取公共逻辑 | 同名同值不同来源、显式零与缺省零、条件不成立与必读位截断、同条记录多次更新、旧代次迟到、零输出仍移除对象 |
| 成本与退化 | 比较关闭、开启、预算耗尽时的业务结果与采集成本。改变热路径时核对分配、保留字节、吞吐和尾延迟。验证限额、脱敏、淘汰和取消 | 缺口被报成零、内存无界增长、悬空引用、为留证延长资源寿命、刷新失败后重复发送、将本地完成写成远端成功 |

**如何处理没有同名节点的定义。** 首先查看声明和执行点。已有语法承载时，指出对应的子结构、实例或组合操作，用测试从结果反查它。纯缓存、内部索引等没有线上语法的成员应能说明不适用的原因。若声明承诺保留某个子元素，实际却直接跳过、只留父范围或拒绝该输入，必须核对适用标准，修复实现或更正声明。暂未支持时明确受限的对象和行为，不能把未解释的内容计为已覆盖。核对依据优先放在原类型、操作和测试里，不要求另建手工字段清单。

**审计方式。** [源码审计](../../wire/macros/src/coverage.rs)与[派生宏](../../wire/macros/src/lib.rs)共用定义键、摘要和来源校验。三列清单和包内跨结构查重覆盖直接声明，包括未启用的可选模块。顶层 `cfg_attr` 增加的字段在 `# conditional` 行单列条件和键，不并入直接声明总数。嵌套条件与变更元数据的属性需要编译展开。源码扫描不求值模块、类型或成员上的 `cfg`，也不展开生成代码。实际构建清单取决于编译目标和特性，需对照该组合的 `SCHEMA.items`。派生宏逐个检查参与编译的结构，包括外层宏生成项。新增生成器时逐项核对稳定键、出处和含义。批量声明可同时为测试提供原始字段名和说明，与实际字段句柄及 `SCHEMA` 对照。

结合适用的默认、最小和可选特性构建，检查宏展开所得定义与调用点，再用成功、拒绝、截断和裁剪输入检查实例。测试中未见节点的项要核对分支、委托、合成或缺失原因，不以“每个字段键都必须生成同名节点”作为门禁。

以下为带主线语义扩展时的核查入口，按改动范围选用。检查输出中实际运行的测试名和数量，过滤后运行零项不算通过。新增语法仍需在所属 crate 中添加针对自己的用例。

```sh
cargo test -p wire-macros --lib schema_ids_are_unique -- --nocapture
cargo test -p wire-macros --lib coverage::list_field_domains -- --ignored --exact --nocapture
cargo test -p mp4-formats --no-default-features --test av2_vvc sample_entry_schema_matches
cargo test -p mp4-formats --features av2 --test av2_vvc sample_entry_schema_matches
cargo test -p wire-codec --lib
cargo test -p codec-h264 --lib avcc::tests
cargo test -p flv-formats --lib
cargo test -p codec-hevc --features decode --lib decision_fields_retain -- --nocapture
cargo test -p codec-vvc --lib constraint_fields_retain -- --nocapture
```

**评审结论**应说明定义和决策归哪个模块、哪一步产生了可核对的事实、关掉采集后行为是否一致、哪些问题仍无法回答。局部功能优先使用局部类型。只有不同场景共享输入、约束、失败语义和状态寿命时才下沉公共原语，并由不同调用方的测试证明。接入相同种类的新协议时，通用查询和展示层应能沿已有关系回答问题，无需新增一套协议解释分支。
