# Topic 03 · Builder、对象约束与配置校验

**状态**　03-A 至 03-H 已在工作分支实现，待评审。第 1 节的数量来自重构前基线 `f6c3332`。资源归属见 [Topic 01](01-stream-ownership.md)，请求参数与凭据见 [Topic 02](02-request-context.md)。

**决策**　一个对象交给业务代码时，类型应当保证其自身的约束。能从内容计算的值只保存一份事实来源。构造阶段只处理数据，获取系统资源放在准备阶段。直接删除被替代的接口、重复验证及兼容包装，同步迁移所有调用方、示例和测试。

## 1. 如何选择构造方式

基线中除 analyzer 外有 18 个显式声明的公开 Builder 类型。RTP/RTCP 相关 10 个、RTSP 3 个、SDP 2 个、STUN、H.264 和 TURN 各 1 个。选择方式取决于约束，数量本身没有优化目标。

| 约束 | 采用方式 | 例子 |
| --- | --- | --- |
| 参数已经合法，组合没有额外失败条件 | `new(...)` | 将已验证的配置和依赖交给服务 |
| 少量输入需要检查 | `try_new(...)` 或 `TryFrom` | RTSP 交织帧的长度 |
| 单值有范围或不同身份不能混用 | 标准受限类型或私有字段的新类型 | `NonZeroUsize`、`PayloadType`、`PublicationId` |
| 选择互斥或各自携带不同数据 | 带数据的枚举 | `CertificateSource`、`ReplayPolicy` |
| 多个可选项、重复项或跨字段约束 | 带必填参数的 Builder | RTSP 报文、SDP、STUN 属性、RTCP 报告块 |
| 增加独立、可选的能力 | 消费自身的 `with_*` | [HTTP-FLV 客户端的 WireTap](../../clients/httpflv/src/client.rs) |
| 某个阶段完成后才能使用下一组操作 | 用不同的 Rust 类型表示阶段（Typestate） | `PreparedMoqServer`、`AuthorizedRequest<T>` |
| 输入来自多个配置来源 | 私有输入模型合并后受检转换 | `RawAppConfig → AppConfig` |
| 资源操作可能失败且需要一致提交 | 计划、准备、提交与 RAII | TURN Allocation、发布与订阅 |

优先使用标准库类型和现有依赖。集合有协议上限时先封装受限操作，确有内联存储收益再选用 `arrayvec`。暂不引入全局 Builder 派生宏、校验框架、统一的 `Builder` 或 `Validatable` trait。类型留在负责该约束的模块。

## 2. 保证构造后的约束

以 [HevcVpsId](../../codec/hevc/src/params.rs) 为例，外部数值必须先验证，解析位流时才可以提取约定的位段。采用相同规则处理 [RTP Header](../../formats/rtp/src/header.rs)。

```rust
pub struct PayloadType(u8);

impl TryFrom<u8> for PayloadType {
    type Error = RtpError;

    fn try_from(value: u8) -> RtpResult<Self> {
        match value {
            0..=127 => Ok(Self(value)),
            _ => Err(RtpError::InvalidPayloadType(value)),
        }
    }
}

pub struct RtpHeader {
    pub marker: bool,
    payload_type: PayloadType,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    csrc_list: CsrcList,
    header_extension: Option<RtpHeaderExtension>,
}
```

- 第 16 个 CSRC 在加入列表时返回错误。依据 [RFC 3550 §5.1](https://www.rfc-editor.org/rfc/rfc3550.html#section-5.1)，`CsrcList` 最多 15 项，CC 从长度计算，X 从扩展是否存在计算。PT 超过 127 直接拒绝。
- 发送端固定 RTP v2。扩展长度由实际扩展数据导出。由 [完整 Packet](../../formats/rtp/src/packet/mod.rs) 确定填充和 P 位。解码时保留校验原始标志、长度和填充的能力，诊断工具可以查看原始字段。
- 所有写入路径遵循相同约束，包括构造函数、Builder、反序列化、批量追加和构造后的修改。只暴露只读视图和受检操作。只有默认值确实合法时才实现 `Default`。禁止可变集合引用或派生的反序列化绕开检查。
- 写入前使用受检算术计算长度，包含对齐、前缀和尾部。缩窄用 `TryFrom`。掩码仅用于已验证字段的打包。输入不合法时返回所属模块的类型化错误，避免部分写入。

## 3. Builder 的契约

创建时一次提供必填项和决定后续编码的上下文。链式方法消费 `self`，立即可判定的错误在添加时返回。跨字段约束在 `build(self)` 检查，检查可能失败时返回模块的 `Result`。只有组装已经合法的值时才直接返回对象。需要一次性完成签名等编码步骤时用 `finish(self, ...)`。这些步骤均不进行系统 I/O。

### 3.1 RTSP 与 SDP

```rust
let request = RtspRequest::builder(method, target)
    .header(RtspHeader::CSeq, "42")?
    .body(ContentType::Sdp, bytes)
    .build()?;

let response = RtspResponse::builder(status)
    .header(RtspHeader::CSeq, "42")?
    .build()?;
```

[请求](../../formats/rtsp/src/request/builder.rs) 与 [响应](../../formats/rtsp/src/response/builder.rs) 共用消息体和派生头部的最终处理。目标类型按支持的 scheme 和方法检查，禁止用字符串前缀匹配。存在正文时一起提供类型与内容，按实际字节数生成 Content-Length。保留头字段由专用方法管理，普通 Header、批量 Header 及可变访问器都不能覆盖它们。无正文时不得残留非零长度。

[SDP Builder](../../formats/sdp/src/builder.rs) 创建时要求 Origin、Session Name 和首个时间描述，媒体行要求类型、端口、协议及至少一个格式。最终检查连接信息等跨字段要求，保证正常输出能由[本项目 Reader](../../formats/sdp/src/reader.rs) 接收。基础语法依据 [RFC 8866 §5](https://www.rfc-editor.org/rfc/rfc8866.html#section-5)，WebRTC 与 RTSP 各自处理更具体的协商约束。允许在协商中用端口 0 拒绝媒体。

### 3.2 STUN

[MessageBuilder](../../formats/stun/src/builder.rs) 创建时固定事务 ID。IPv6 XOR 地址依赖该 ID，见 [RFC 8489 §14.2](https://www.rfc-editor.org/rfc/rfc8489.html#section-14.2)。

```rust
let request = StunMessage::request(method, transaction_id)
    .attr(&username)?
    .finish(signing)?;

let response = StunMessage::success_response(&request)
    .attr(&mapped_address)?
    .finish(response_signing)?;
```

响应继承方法与事务 ID。[RawAttribute](../../formats/stun/src/attributes/mod.rs) 没有记录编码时使用的事务 ID，直接复用可能把事务 A 的 IPv6 XOR 地址写入事务 B。正常发送通过类型化属性使用当前 ID 编码，扩展属性也遵循同一契约。原始字节仅供解析、诊断和测试使用。

普通属性和扩展属性均不能插入完整性校验字段或 Fingerprint。由 `finish` 按协议顺序生成尾部，检查每一步所需的长度和最终带对齐的完整消息体长度。[Message 编码](../../formats/stun/src/message.rs) 复用长度计算。完成后的受保护内容不可再改，错误不包含密钥。

### 3.3 逐类清理

| 对象 | 构造与校验 |
| --- | --- |
| [RTP 包](../../formats/rtp/src/packet/mod.rs) | `RtpTrivialPacket::new(header, payload)` 固定版本，由 `with_padding` 同时控制尾部和 P 位 |
| [RTSP 交织帧](../../formats/rtsp/src/interleaved/mod.rs) | `try_new(channel, bytes)` 拒绝超过 16 位长度的载荷 |
| [RTCP Compound](../../formats/rtp/src/rtcp/compound_packet.rs) 及报告类 Builder | 保留重复项构造，检查计数及长度。同类报告保持输入顺序，`build` 校验首个报告和对应 CNAME，`build_reduced` 用于协商 `a=rtcp-rsize` 后的 RFC 5506 精简 RTCP 包 |
| [MPEG-4 AU Header](../../formats/rtp/src/codec/mpeg4_generic/au_header/builder.rs) | 先从 FMTP 确定字段布局，显式区分首个 AU、后续 AU 与分片。sizeLength 为零不能清除独立的 auIndex |
| [H.264 SPS 扩展](../../codec/h264/src/avc_decoder_configuration_record/mod.rs) | 从集合导出计数并拒绝溢出，检查位宽。禁止通过 `as u8` 截断扩展数量 |

## 4. 配置加载与校验

```mermaid
flowchart LR
    A[内置默认值] --> M[按规范字段合并]
    B[可选文件] --> M
    C[环境变量] --> M
    D[CLI 显式参数] --> M
    M --> R[RawAppConfig]
    R --> V[受检转换]
    V --> S[AppConfig]
    S --> P[准备资源]
    P --> T[PreparedApplication]
    T --> U[运行]
```

[应用入口](../../src/media_server.rs) 在创建 Runtime 之前调用 `AppConfig::load(cli)`。[输入层](../../yam_server/src/config/input.rs) 合并配置文件、环境变量与显式参数。[领域转换](../../yam_server/src/config.rs) 生成各服务所需的类型。[日志初始化](../../src/logger.rs) 直接使用已校验的级别和目录。

1. 统一优先级为 **默认值 < 配置文件 < 环境变量 < 显式 CLI**。无文件可用默认值启动，明确指定的文件不可读必须失败。路径只由加载入口解析一次。
2. `config`、Serde 和 Clap 负责来源读取及语法。建立唯一字段映射，环境变量集中读取。CLI 只提交显式值，保留 false、0 与未提供的区别。OTEL 通用与 traces 专用端点先按来源解析，跨来源优先级先于同来源内的专用项优先级。[OTLP 端点](../../observability/src/otlp/config.rs) 区分基础地址和 traces 地址。基础地址在已有路径后追加 `/v1/traces`。当前导出器只支持 HTTP，拒绝凭据和片段，服务发现不公开查询参数。
3. 文件语法和未知的应用字段在读取时报告。对合并后的最终值进行类型转换和跨字段校验。私有 `RawAppConfig` 可以表示不完整输入，只有通过 `TryFrom` 的 `AppConfig` 才能交给应用。直接调用库时通过相同的领域构造函数建立约束。
4. 使用 `thiserror` 返回字段路径、来源和原因。敏感值不进入错误、Debug、日志或快照。应用和库返回 `Result`，只有二进制入口决定退出码。[配置测试](../../yam_server/src/config/tests.rs) 覆盖冲突来源、未知字段、部分证书、非法 IP 和脱敏。

| 配置 | 纯校验与目标类型 | 准备阶段 |
| --- | --- | --- |
| [MoQ 引擎](../../proto/moq/src/moqt_engine.rs)、[服务端](../../servers/moq/src/config.rs)、[客户端](../../clients/moq/src/client.rs) | `max_pending_video_groups: NonZeroUsize`，默认 2。0 会让[淘汰循环](../../proto/moq/src/moqt_engine/data_streams.rs) 在空队列中继续执行。会话容量也要求正数 | 应用已验证的限制，传输超时无法表示时显式报错 |
| [MoQ 证书](../../servers/moq/src/cert.rs) | `CertificateSource::Ephemeral` 或 `Pem { cert, key }`。两项都缺省选临时证书，只提供一项则失败 | 读取、解析并验证证书与密钥，或生成临时证书 |
| [WebRTC](../../servers/webrtc/src/config.rs) | 使用 `IceMode`。候选地址取 `CandidateIps::Auto` 或 `Explicit` 携带的非空列表。逐项检查地址，禁止丢弃错误项后回退到自动发现 | 探测接口、解析 DNS、绑定端口、确认有效候选地址 |
| 监听端口与回放数量 | 根据字段语义允许 0。前者表示系统分配，后者转换为 `ReplayPolicy::LiveOnly` | 绑定后公布实际端口。回放由订阅执行 |

## 5. 资源准备与提交

### 5.1 服务启动

[MoqServer](../../servers/moq/src/server.rs) 和 [WebRtcServer](../../servers/webrtc/src/server.rs) 在 `prepare` 阶段获取证书、套接字及协议所需的资源。只有准备好的实例提供 `run_until`。

```rust
let server = MoqServer::new(config, deps);
let prepared = server.prepare(&startup).await?;
let port = prepared.bound_port();
prepared.run_until(stop).await?;
```

[应用](../../yam_server/src/lib.rs) 为 RTMP、RTSP 和 HTTP 先绑定 TCP 监听器，再移交给服务构造函数。HTTP 直接从监听器读取实际端口。所有准备步骤成功后再启动任务。准备失败或取消时，已取得的资源随所有者释放。跨服务就绪与统一接入由 [Topic 09](09-service-composition-and-lifecycle.md) 细化。

### 5.2 TURN Allocation

[会话](../../servers/turn/src/session.rs) 直接执行[引擎](../../servers/turn/src/session_engine.rs) 生成的计划。[PendingAllocations](../../servers/turn/src/pending.rs) 独占尚未提交的资源。[回归测试](../../servers/turn/src/session/tests.rs) 检查响应、资源与运行状态的一致性。

1. **Plan**　引擎验证请求，生成使用预留或新分配的计划。复用已有五元组。预留按服务管理，可跨五元组兑换。检查令牌时不提前永久消费。
2. **Prepare**　分配器私有持有本次 Socket 和预留租约。以 `PendingAllocations` 的所有权保证失败或取消时释放新资源，恢复仍在有效期内的旧预留。并发兑换最多一次成功。
3. **准备响应**　根据实际分配结果生成状态变更和已签名、可发送的响应。按 [RFC 8656 §7.2](https://www.rfc-editor.org/rfc/rfc8656.html#section-7.2)，允许的双栈部分成功必须在响应中用 ADDRESS-ERROR-CODE 描述失败的地址族。全部失败时不安装资源。
4. **Commit**　所有可失败操作完成后，由会话同步提交，与响应一致地转移资源、更新引擎、注册观测并启动任务。提交段不等待 I/O。提交前的任何失败都不能留下可见的新分配。
5. **发送及运行**　提交只覆盖本地状态。同一五元组的已鉴权 Allocate 重传按事务 ID 复用已签名响应，避免重复安装资源。分配结束后清除响应。

## 6. 实施顺序与验收

各阶段同步迁移调用方，删除被替代的实现。下表用于代码评审和回归检查。

| 阶段 | 优先级 | 验收条件 |
| --- | --- | --- |
| 03-A | P0 | MoQ 配置通过应用、客户端和直接调用引擎三条路径验证。0 在进入循环前拒绝，1 正确淘汰，2 保持默认行为。证书缺一项和超时溢出明确失败 |
| 03-B | P0 | TURN 注入第二次绑定失败、签名失败、提交前取消和预留竞争。覆盖双栈全部成功、合法部分成功及全部失败。检查资源、任务、观测和响应一致 |
| 03-C | P0 | RTP 覆盖 CSRC 15/16、PT 127/128、扩展和填充。有效值编码后再解析，非法输入无截断、无部分输出 |
| 03-D | P0 | STUN 覆盖 IPv6 XOR 地址往返、不同事务下重新编码、响应继承 ID、重复受保护属性、签名顺序及含尾部的 65532/65536 字节消息体边界 |
| 03-E | P1 | 配置覆盖来源冲突、显式 false/0、未知字段、无文件启动、指定文件缺失、单项非法 IP 和错误脱敏。库调用与 CLI 得到一致的领域约束 |
| 03-F | P1 | RTSP 空正文与多字节正文、SDP 必填项与往返、RTCP 同类顺序、AU 字段组合、SPS 数量边界均有回归用例 |
| 03-G | P1 | 服务准备失败释放端口，取消不遗留任务。端口 0 可取实际地址，运行时不二次绑定。未准备的类型不提供运行入口 |
| 03-H | P1 | 搜索并清除废弃入口、重复字段和已无语义的配置。检查全部调用方、示例、工作区测试及 [CI 依赖隔离](../../.github/workflows/ci.yml) |
