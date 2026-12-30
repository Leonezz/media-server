# YAMS 使用与技术参考

[项目首页](../README.zh-CN.md) · [English](../README.md) · [下载各平台工具](https://yams.zhuwenq.cc/#downloads) · [Server 控制台](https://yams.zhuwenq.cc/studio/)

这份参考按产品和协议列出支持范围。首次试用可直接跳到 [Client](#28-yams-client-推拉流与自动化检查)、[Analyzer](#29-yams-analyzer-文件直播与诊断报告)、[下载与校验](#下载校验与发布) 或 [Server 的 Studio 控制台](#用在线-studio-连接本机)。

## 目录

- [1. 系统架构全景](#1-系统架构全景)
- [2. 功能全景与标准文献映射](#2-功能全景与标准文献映射)
  - [2.1 媒体接入与分发协议](#21-媒体接入与分发协议)
  - [2.2 实时传输、安全加密与拥塞丢包恢复](#22-实时传输安全加密与拥塞丢包恢复)
  - [2.3 NAT 穿透、连通性检测与中继基础设施](#23-nat-穿透连通性检测与中继基础设施)
  - [2.4 视音频编解码器与容器元数据规范](#24-视音频编解码器与容器元数据规范)
  - [2.5 流媒体中枢与跨协议互转矩阵](#25-流媒体中枢与跨协议互转矩阵)
  - [2.6 接入鉴权、全栈可观测性与性能剖析](#26-接入鉴权全栈可观测性与性能剖析)
  - [2.7 YAMS Server 的浏览器控制台 Studio](#27-yams-server-的浏览器控制台-studio)
  - [2.8 YAMS Client 推拉流与自动化检查](#28-yams-client-推拉流与自动化检查)
  - [2.9 YAMS Analyzer 文件、直播与诊断报告](#29-yams-analyzer-文件直播与诊断报告)
- [3. HTTP 信令、直播与可观测性端点](#3-http-信令直播与可观测性端点)
- [4. Workspace 工程结构](#4-workspace-工程结构)
- [5. 快速开始与构建指南](#5-快速开始与构建指南)
- [6. 配置文件参考](#6-配置文件参考)
- [7. 标准文献与技术规范索引](#7-标准文献与技术规范索引)
- [8. License](#8-license)

---

## 1. 系统架构全景

```text
┌───────────────────────────────────────────────────────────────────────────────────────────┐
│                                 YAMS Media Server Workspace                               │
├───────────────────────────────────────────────────────────────────────────────────────────┤
│                                                                                           │
│  ┌──────────────┐  ┌──────────────┐  ┌────────────────────┐  ┌─────────────────────────┐  │
│  │ RTMP Server  │  │ RTSP Server  │  │    HTTP Server     │  │      MoQ Server         │  │
│  │  TCP :1935   │  │  TCP :8554   │  │     TCP :8000      │  │       UDP :4443         │  │
│  │ RTMP / eRTMP │  │ RTSP 1.0/2.0 │  │ • HTTP-FLV / fMP4  │  │ • Native QUIC (moqt-23) │  │
│  └──────┬───────┘  └──────┬───────┘  │ • WHIP / WHEP / ICE│  │ • WebTransport / HTTP/3 │  │
│         │                 │          │ • CMAF / HLS / DASH│  │                         │  │
│         │                 │          │ • REST / SSE / Prom│  └────────────┬────────────┘  │
│         │                 │          └────┬──────────┬────┘               │               │
│         │                 │               │          │ SDP / Trickle /    │               │
│         │                 │               │          ▼ Layer Control      │               │
│         │                 │               │   ┌───────────────────────┐   │               │
│         │                 │               │   │     WebRTC Server     │   │               │
│         │                 │               │   │   UDP & TCP :8080     │   │               │
│         │                 │               │   │ ICE(Lite/Full) • DTLS │   │               │
│         │                 │               │   │ SRTP • RTX • Simulcast│   │               │
│         │                 │               │   └──────────┬────────────┘   │               │
│         ▼                 ▼               ▼              ▼                ▼               │
│  ┌─────────────────────────────────────────────────────────────────────────────────────┐  │
│  │                  Protocol Adapters: flv-adapter • rtp-adapter • moq-adapter         │  │
│  └──────────────────────────────────────────┬──────────────────────────────────────────┘  │
│                                             ▼                                             │
│  ┌─────────────────────────────────────────────────────────────────────────────────────┐  │
│  │                         StreamCenter (Central Pub/Sub Media Hub)                    │  │
│  │   Multi-GOP Backtrack Cache • MixQueue A/V Sync • PLI Rate Limiter • Simulcast Hub  │  │
│  └──────────────────────────────────────────┬──────────────────────────────────────────┘  │
│                                             │                                             │
│      ┌──────────────────────────────────────┼──────────────────────────────────────┐      │
│      ▼                                      ▼                                      ▼      │
│ ┌──────────────────────┐       ┌─────────────────────────┐       ┌──────────────────────┐ │
│ │ Codecs & Formats     │       │ NAT Traversal & Relay   │       │ Observability & UI   │ │
│ │ • H264/HEVC/VP8/9/AV1│       │ • STUN Client & Server  │       │ • ObservabilityHub   │ │
│ │ • AAC / Opus / CICP  │       │   (RFC 8489 / RFC 5780) │       │ • Prometheus / OTLP  │ │
│ │ • FLV / AMF0 & AMF3  │       │ • TURN Dual-Stack Relay │       │ • REST / SSE Events  │ │
│ │ • RTP / RTCP / SDP   │       │   (RFC 8656 / RFC 8016) │       │ • SIGPROF Flamegraph │ │
│ │ • MOQT / MSF / LOC   │       │ • ICE Lite/Full & TCP   │       │ • Server UI (Studio) │ │
│ └──────────────────────┘       └─────────────────────────┘       └──────────────────────┘ │
└───────────────────────────────────────────────────────────────────────────────────────────┘
```

### 核心工程设计

- **Sans-I/O 纯状态机协议栈**：全协议核心状态机（`RtmpServerHandshakeEngine`、`RtmpSessionEngine`、`FlvStreamMuxEngine`、`RtspServerEngine`、`RtpTrackEngine`、`RtpMuxedEngine`、`RtpIngestTrackEngine` / `RtpEgressTrackEngine`、`WebRtcPeerEngine`、`IceAgent`、`StunEngine`、`TurnServerSessionEngine`、`TurnAllocationEngine`、`TurnClientEngine`、`MoqtSessionEngine`、`H3WebTransportServerSession`、`MoqIngestEngine` / `MoqEgressEngine`、`dimpl` DTLS 引擎、`quinn-proto` QUIC 引擎）均将协议逻辑、显式单调时钟推演与底层 Socket 读写彻底剥离，支持确定性单测、微秒级事件推进与高并发零锁调度。
- **零拷贝单遍回填编解码与统一帧定界（`wire-codec`）**：基于 `WireDecode` / `WireEncode` / `WireFrame` 与 `FramedWireCodec` 零拷贝字节/位流契约，用同一份纯函数实现同时服务 UDP 数据报整包解析与 TCP 任意分片流式定界。
- **中心化协议无关媒体总线（`StreamCenter`）**：所有推流协议统一解封装为 `MediaFrame` 进入中枢，所有拉流协议按需通过 `flv-adapter`、`rtp-adapter`、`moq-adapter` 实时重封装，实现任意异构协议的一推多拉互通。
- **零锁热路径可观测性（`ObservabilityHub`）**：媒体转发热路径仅执行 `Relaxed` 原子递增、环形速率桶与线程局部 `HdrHistogram` 采样；控制面按需拉取实体快照（`Introspectable`）、SSE 实时事件流、Prometheus 指标、OpenTelemetry 链路追踪与按需 `SIGPROF` CPU 火焰图。

---

## 2. 功能全景与标准文献映射

### 2.1 媒体接入与分发协议

| 功能模块 | 所属 Crate / 默认入口 | 核心能力描述 | 涉及标准与技术规范 |
| :--- | :--- | :--- | :--- |
| **RTMP / Enhanced RTMP 推拉流** | `rtmp-formats`<br>`rtmp-server`<br>`TCP :1935` | • 完整 C0/C1/C2 握手、Chunk Stream（fmt 0–3 动态分块复用）、Window Ack Size / Peer Bandwidth 流控与 User Control 事件<br>• 支持 `connect`、`createStream`、`publish`、`play`、`FCUnpublish`、`deleteStream`、`@setDataFrame` / `onMetaData` 全生命周期交互<br>• 完整支持 Enhanced RTMP v1/v2 `fourCcList` / `capsEx` 协商与多编码 FourCC 推拉流（视频 `hvc1` HEVC、`av01` AV1、`vp09` VP9、`vp08` VP8 的 `SequenceStart` / `CodedFrames` / `CodedFramesX`；音频 `Opus` / `mp4a`；以及 `ModEx` 亚毫秒纳秒时间戳偏移封装） | • **Adobe RTMP Specification v1.0** (*Real-Time Messaging Protocol*)<br>• **Veovera Enhanced RTMP Specification v1 / v2** |
| **HTTP-FLV / Enhanced FLV 直播拉流** | `flv-formats`<br>`flv-adapter`<br>`http-server`<br>`GET /live_stream/v1/{app}/{stream}.flv` | • 基于 HTTP 分块流式传输（Chunked Transfer）下发 FLV Header、音视频 Sequence Header（`avcC` / `hvcC` / `vpcC` / `av1C` / `AudioSpecificConfig` / `OpusHead`）、缓存 GOP 关键帧序列与实时 Legacy / Enhanced FLV Tag<br>• `flv` 指定标准、增强或带 ModEx 时间戳的增强封装 | • **Adobe Flash Video File Format Specification v10.1**<br>• **Veovera Enhanced RTMP / FLV v1 / v2**<br>• **IETF RFC 9110** (*HTTP Semantics*)<br>• **IETF RFC 9112** (*HTTP/1.1 Chunked Transfer Coding*) |
| **CMAF 推流与 HTTP-fMP4 拉流** | `mp4-formats`、`mp4-adapter`、`http-server` | 输入带初始化段的分片 MP4。按流配置和可解码边界提供连续 HTTP-fMP4 输出，支持在 Studio 中上传、播放和检查会话 | ISO BMFF、CMAF、MSE |
| **HLS / LL-HLS 与 MPEG-DASH** | `hls-formats`、`dash-formats`、`http-server` | 默认共用 CMAF 分片窗口，分别观测清单和媒体请求。另提供 MPEG-TS HLS 和 ISO BMFF Live DASH 两个完整分片入口，用于兼容 MP3 等非 CMAF 组合 | HLS、MPEG-DASH、CMAF |
| **RTSP 1.0 / 2.0 推流与拉流** | `rtsp-formats`<br>`rtsp-server`<br>`TCP :8554` | • 推流：`OPTIONS` → `ANNOUNCE`（SDP 解析）→ `SETUP` → `RECORD` → `TEARDOWN`<br>• 拉流：`OPTIONS` → `DESCRIBE`（SDP 生成）→ `SETUP` → `PLAY` → `TEARDOWN`<br>• 全编码 SDP `a=rtpmap` / `a=fmtp` 协商与 RTP 收发：覆盖 `H264`、`H265`、`H266`（单层 VVC）、`VP8`、`VP9`、`AV1`、`mpeg4-generic`（`AAC-hbr`）与 `opus`<br>• 同时支持 **TCP Interleaved（`$` 通道交织）** 与 **UDP 单播** 双模式承载 RTP/RTCP。单播 UDP 可由双端协商 `rtcp-mux` 扩展，未协商时使用独立端口。支持 `Range`（`NPT` / `SMPTE` / `UTC`）与 `RTP-Info` 头解析 | • **IETF RFC 2326** (*Real Time Streaming Protocol — RTSP 1.0*)<br>• **IETF RFC 7826** (*Real-Time Streaming Protocol Version 2.0*)<br>• **IETF RFC 3986** (*URI Generic Syntax*) |
| **WebRTC HTTP 信令接入（WHIP）与拉流（WHEP）** | `http-server`<br>`webrtc-server`<br>`TCP :8000`（信令）<br>`UDP/TCP :8080`（媒体） | • 标准 HTTP `POST` SDP Offer/Answer 协商，返回 `201 Created`、会话资源 `Location`、`ETag` 与 `Link: <turn/stun>; rel="ice-server"` 头<br>• 支持 `H264`、`H265`、`VP8`、`VP9`、`AV1` 视频及 Opus、PCMU、PCMA、G.722、可选的 MPEG4-GENERIC AAC-hbr 音频，按 Payload Type 和 `fmtp` 匹配及带内序列参数集实时提取<br>• 通过路径定位流（`/webrtc/v1/whip/{app}/{stream}`、`/webrtc/v1/whep/{app}/{stream}`）<br>• 支持 `PATCH`（`application/trickle-ice-sdpfrag`）增量候选注入、保留原媒体会话的 **ICE Restart** 及 `DELETE` 会话销毁 | • **IETF RFC 9725** (*WebRTC-HTTP Ingestion Protocol — WHIP*)<br>• **IETF `draft-ietf-wish-whep`** (*WebRTC HTTP Egress Protocol — WHEP*)<br>• **IETF RFC 8829** (*JSEP: JavaScript Session Establishment Protocol*)<br>• **IETF RFC 8840** (*Trickle ICE SDP Fragmentation*) |
| **IETF Media over QUIC（MoQ）推拉流** | `moq-formats`<br>`moq-proto`<br>`moq-adapter`<br>`moq-server`<br>`UDP :4443` | • 同一 UDP 端口接入原生 QUIC（仅 ALPN `moqt-23`）和 WebTransport（ALPN `h3`，默认路径 `/moq`，应用协议 `moqt-23`）。WebTransport 要求协商 DATAGRAM 和扩展 CONNECT。草案 17 要求可靠流重置，服务端也识别浏览器明确声明的草案 02 和 07<br>• 双端各用一条单向控制流发送 `SETUP`。每个请求使用独立双向流，更新与响应复用原请求流。支持订阅、逐轨和命名空间发布、按前缀发现命名空间和轨道、轨道状态查询<br>• 媒体采用 MSF-02 Catalog 和 LOC-05 对象。MSF 实时发布使用子组流，Fill 和独立 FETCH 使用带请求 ID 的 FETCH 流。独立的 MOQT 对象中继也支持数据报<br>• `/rest/v1/server-info` 提供当前证书指纹，供可信本地连接固定证书 | [MOQT-23](https://www.ietf.org/archive/id/draft-ietf-moq-transport-23.html)<br>[MSF-02](https://www.ietf.org/archive/id/draft-ietf-moq-msf-02.html)<br>[LOC-05](https://www.ietf.org/archive/id/draft-ietf-moq-loc-05.html)<br>[WebTransport-17](https://www.ietf.org/archive/id/draft-ietf-webtrans-http3-17.html) |

<a id="media-capabilities"></a>

**按入口选择协议。** 下表区分服务端路由、客户端会话、Analyzer 直播抓取和离线语法检查。服务端跨协议分发保留源编码，接收能力与目标容器、播放器支持范围需要分别核对。

| 场景 | 服务端与客户端 | 分析边界 |
| --- | --- | --- |
| WebRTC | WHIP 推流，WHEP 拉流。Rust 客户端用 `enable_datachannel` 协商 SCTP/DCEP，接收方可配置有界消息通道 | Analyzer 可用 `--protocol whep` 抓取 WHEP 会话，WHIP 是推流入口 |
| SRT / RIST | SRT 使用 Stream ID 路由。RIST 的 Simple / Main 监听一次选择一个方向和一个流。Client 可推可拉 | 可用 `srt://`、`rist://` 抓取，媒体载荷是 MPEG-TS |
| MPEG-TS | Client 从 HTTP(S)、UDP、RTP 接收，协议名为 `httpts`、`udpts`、`rtpts` | Analyzer 的 HTTP-TS 直播输入用 `--protocol httpts`，也可直接打开 TS 文件 |
| GB/T 28181 / ONVIF | 平台接收 SIP 注册并邀请设备发送 PS over RTP。Client 可模拟设备推流，或通过 ONVIF 获取摄像机媒体地址后拉 RTSP | 抓取可播放的 RTSP 地址，或离线打开 MPEG-PS 录制文件 |
| TLS 和 HTTP/3（H3） | RTMPS、RTSPS 与 HTTPS 分别监听。HTTP/3 通过 QUIC 进入共享 HTTP 路由。WS / WSS 支持 FLV 与分片 MP4 播放 | HTTP(S) 抓取必须明确选择协议。RTMPS 与 RTSPS 可从地址识别 |
| 文件与编码 | Matroska（MKV/WebM）、Ogg、MPEG-TS 与 MPEG-PS 分别有容器读取器。G.711 A 律 / μ 律、G.722、ProRes 由各自的 codec 库处理 | 文件结构、轨道、样本语法与实际解码分层提供。按具体轨道核对解码支持 |
| SFrame / CENC | `sframe-formats` 的 `crypto` 特性提供帧保护原语。CMAF 封装可启用 CENC。Client 的 `--cenc-key` 接收本次会话的密钥配置 | Analyzer 能检查 SFrame 包头。包头可见不代表加密载荷已解码 |
| Relay / VOD | Relay 可持续拉流、按需回源或主动转推。VOD 从归档目录提供 GET、HEAD 和单字节范围请求 | 归档内容可作为本地文件分析，直播抓取沿用实际分发协议 |

---

### 2.2 实时传输、安全加密与拥塞丢包恢复

| 功能模块 | 所属 Crate | 核心能力描述 | 涉及标准与技术规范 |
| :--- | :--- | :--- | :--- |
| **RTP / RTCP 核心会话与传输统计** | `rtp-formats`<br>`rtp-session` | • RTP 固定头、CSRC、扩展头、Padding 编解码，16-bit 序列号回绕（ROC）与扩展序列号解算<br>• RTCP 复合包解析与生成：`SR`（Sender Report，含 NTP↔RTP 时间戳映射）、`RR`（Receiver Report）、`SDES`（`CNAME`）、`BYE`、`APP`<br>• 精确实现区间丢包率计算、到达间隔抖动（Interarrival Jitter）平滑估算及 RTCP 发送定时器重评估（Timer Reconsideration）<br>• 支持单端口 RTP/RTCP 复用（`a=rtcp-mux`）与 `SSRC` / `ssrc-group`（`FID` / `SIM`）源属性协商 | • **IETF RFC 3550** (*RTP: A Transport Protocol for Real-Time Applications*, §6.3, Appendix A.1 / A.3 / A.8)<br>• **IETF RFC 5761** (*Multiplexing RTP Data and Control Packets on a Single Port*)<br>• **IETF RFC 5576** (*Source-Specific Media Attributes in SDP*) |
| **RTP 头部扩展体系** | `rtp-formats`<br>`webrtc-formats` | • 同时支持 One-Byte（`0xBEDE`）与 Two-Byte（`0x1000`）RTP 头部扩展读写与动态 `a=extmap` URI 映射<br>• 已内置 `sdes:mid`、`sdes:rtp-stream-id`（RID）、`sdes:repaired-rtp-stream-id`（RTX 修复流关联）、`transport-wide-cc` 包级传输序号及 `abs-send-time`（6.18 固定点绝对发送时间） | • **IETF RFC 8285** (*A General Mechanism for RTP Header Extensions*)<br>• **IETF RFC 8843** (*BUNDLE — `sdes:mid`*)<br>• **IETF RFC 8852** (*RTP Stream Identifier Source Description — `rtp-stream-id`*)<br>• **IETF `draft-holmer-rmcat-transport-wide-cc-extensions-01`** |
| **RTP 视音频净荷封装与解封装** | `rtp-formats`<br>`rtp-adapter` | • **H.264**：完整支持 Single NALU、聚合包（`STAP-A`、`STAP-B`、`MTAP16`、`MTAP24`）与分片单元（`FU-A`、`FU-B`），支持 `profile-level-id`、`packetization-mode` 与 `sprop-parameter-sets` 解析生成<br>• **H.265 / HEVC**：完整支持 Single NALU（`0..=47`）、聚合包（`AP`, Type `48`）、分片单元（`FU`, Type `49`）与 `PACI`（Type `50`），支持 `profile-space` / `profile-id` / `tier-flag` / `level-id` / `sprop-vps` / `sprop-sps` / `sprop-pps` SDP `fmtp` 编解码<br>• **H.266 / VVC** 支持 `H266/90000`、单 NAL、聚合包与分片，按动态 PT 关联参数集和 profile、tier、level。仅交付单层、无解码顺序重排的码流<br>• **VP8**：完整支持 1–6 字节扩展载荷描述符（`X` / `N` / `S` / `PID`、7/15-bit `PictureID`、`TL0PICIDX`、`TID`/`Y`/`KEYIDX`）、分片重组与丢包帧边界保护，支持 `max-fr` / `max-fs` `fmtp` 参数<br>• **VP9**：完整支持 Non-Flexible（`F=0`）与 Flexible（`F=1`，`1..=3` 项 `P_DIFF`）双模式描述符、时空层头（`TID`/`U`/`SID`/`D`）与 Scalability Structure（`SS`）编解码，支持 `profile-id` / `max-fr` / `max-fs` `fmtp` 参数<br>• **AV1**：完整支持 1 字节 `Aggregation Header`（`Z | Y | W | N`）、显式计数（`W=1..=3`）与 `leb128()` 动态长度（`W=0`）多 OBU 聚合及跨 RTP 包 OBU 分片重组，支持 `profile` / `level-idx` / `tier` `fmtp` 参数<br>• **AAC**：支持 `mpeg4-generic`（`AAC-hbr` 高码率模式）AU-headers-length / AU-header 多帧聚合与分片解封装<br>• **Opus**：支持 Opus RTP 载荷打包检视及全量 RFC 7587 `fmtp` 强类型双向协商（`maxplaybackrate`、`sprop-maxcapturerate`、`maxaveragebitrate`、`ptime`/`minptime`/`maxptime`、`stereo`/`sprop-stereo`、`cbr`、`useinbandfec`、`usedtx`） | • **IETF RFC 6184** (*RTP Payload Format for H.264 Video*)<br>• **IETF RFC 7798** (*RTP Payload Format for High Efficiency Video Coding — HEVC*)<br>• **IETF RFC 9328** (*RTP Payload Format for VVC*)<br>• **IETF RFC 7741** (*RTP Payload Format for VP8 Video*)<br>• **IETF RFC 9628** (*RTP Payload Format for VP9 Video*)<br>• **AOMedia RTP Payload Format for AV1 v1.0**<br>• **IETF RFC 3640** (*RTP Payload Format for Transport of MPEG-4 Elementary Streams*)<br>• **IETF RFC 7587** (*RTP Payload Format for the Opus Speech and Audio Codec*) |
| **丢包检测、乱序重排与重传恢复（NACK / RTX / PLI / FIR）** | `rtp-formats`<br>`webrtc-server` | • **上行入站（WHIP）**：基于 `RtpTrivialSequencer` 乱序重排缓冲与 `LossDetector` 间隙追踪生成周期性 RTCP Generic `NACK` 位图；支持 `video/rtx` 关联流（`a=fmtp:... apt=<pt>` + `a=ssrc-group:FID` 或 `repaired-rtp-stream-id`）OSN 原包恢复；遇关键帧丢失或首帧缺失主动发送 `PLI` / `FIR`<br>• **下行出站（WHEP）**：维护每轨道 RTP 历史发送环形缓存，收到客户端 `NACK` 后优先通过协商的 `RTX` SSRC/PT 重传，未协商 RTX 时自动回退原流重传 | • **IETF RFC 4585** (*Extended RTP Profile for RTCP-Based Feedback — RTP/AVPF: Generic NACK & PLI*)<br>• **IETF RFC 4588** (*RTP Retransmission Payload Format — RTX*)<br>• **IETF RFC 5104** (*Codec Control Messages in RTP/AVPF — FIR*) |
| **带宽评估反馈（TWCC / REMB）与 MoQ 慢消费者防堆积控制** | `rtp-formats`<br>`webrtc-server`<br>`moq-server` | • **WebRTC 上行**：记录每个入站 RTP 包的传输层序号与微秒级到达时刻，周期构造 **TWCC**（Run Length Chunk / 1-bit & 2-bit Status Vector Chunk + Recv Delta）及 **REMB** 反馈包驱动推流端拥塞控制器<br>• **WebRTC 下行**：解析拉流端发回的 TWCC / REMB 反馈实时提取对端带宽估计并暴露至监控面板<br>• **MoQ 下行** 优先发送控制消息和目录，音频优先于视频。按发送方向的 Track Alias 分别限制待完成的视频组数，超过 `max_pending_video_groups` 时重置该别名下的陈旧组。正常结束时等待在途子组、FETCH 和终止消息排空 | • **IETF `draft-holmer-rmcat-transport-wide-cc-extensions-01`** (*Transport-Wide Congestion Control*)<br>• **IETF `draft-alvestrand-rmcat-remb-03`** (*RTCP Message for Receiver Estimated Maximum Bitrate*)<br>• **IETF RFC 9000** (*QUIC Stream Prioritization & `RESET_STREAM`*, §2.3, §4.5, §19.4) |
| **WebRTC 多层联播（Simulcast）与媒体轨道语义（MSID）** | `webrtc-formats`<br>`webrtc-server`<br>`stream-center`<br>`http-server` | • 支持 WHIP 推流端 `a=rid` + `a=simulcast:recv ...` 多空间层协商，基于 RTP `sdes:rtp-stream-id`（及 `repaired-rtp-stream-id`）独立维护每层解包器、GOP 缓存与 PLI 目标路由<br>• WHEP 拉流端可通过 HTTP API（`PATCH/DELETE /webrtc/v1/resource/{session_id}/layer`）动态选择目标层：中枢自动向目标层请求关键帧、在新层 IDR 到达前平滑保持当前层输出，并在切换瞬间重写 RTP Sequence Number、Timestamp 与 Marker 位保持解码器连续无花屏<br>• 支持会话级 `a=msid-semantic` 与媒体级 `a=msid` 协商、入站提取与跨中枢至 WHEP Answer 透传 | • **IETF RFC 8851** (*RTP Payload Format Restrictions — `a=rid`*)<br>• **IETF RFC 8853** (*Using Simulcast in SDP and RTP Sessions — `a=simulcast`*)<br>• **IETF RFC 8852** (*RTP Stream Identifier Source Description*)<br>• **IETF RFC 8830** (*WebRTC MediaStream Identification in SDP — `msid`*) |
| **传输层安全与媒体加解密（TLS 1.3 / DTLS-SRTP / SRTP）** | `webrtc-server`<br>`moq-server` | • **连接首字节分流**：单端口零歧义分流 STUN（`0..=3`）、DTLS（`20..=63`）与 RTP/RTCP（`128..=191`）报文<br>• **DTLS-SRTP 密钥导出**：基于纯 Rust Sans-I/O `dimpl` 实现 DTLS 1.2 握手、ECDSA P-256 证书指纹（`a=fingerprint:sha-256`）校验、`a=setup` 角色协商与 SRTP 主密钥/盐值导出<br>• **高性能纯 Rust SRTP / SRTCP**：完整支持 `SRTP_AEAD_AES_256_GCM`、`SRTP_AEAD_AES_128_GCM` 与 `SRTP_AES128_CM_HMAC_SHA1_80` 三套加密套件，内置轮密钥预扩展缓存、64-bit 滑动防重放窗口与 ROC 翻转管理<br>• **QUIC TLS 1.3**：基于 `rustls` + `ring` 提供 TLS 1.3 加密握手与 ALPN 协商 | • **IETF RFC 7983** (*Multiplexing Scheme Updates for Secure Real-time Transport Protocol*)<br>• **IETF RFC 6347** (*Datagram Transport Layer Security Version 1.2*)<br>• **IETF RFC 5764** (*DTLS Extension to Establish Keys for SRTP*)<br>• **IETF RFC 8122** (*Connection-Oriented Media Transport over TLS in SDP*)<br>• **IETF RFC 3711** (*The Secure Real-time Transport Protocol — SRTP*)<br>• **IETF RFC 7714** (*AES-GCM Authenticated Encryption in SRTP*)<br>• **IETF RFC 8446** (*The Transport Layer Security Protocol Version 1.3*) |

---

### 2.3 NAT 穿透、连通性检测与中继基础设施

| 功能模块 | 所属 Crate / 工具 | 核心能力描述 | 涉及标准与技术规范 |
| :--- | :--- | :--- | :--- |
| **ICE 连通性引擎（ICE-Lite & Full ICE）** | `webrtc-formats`<br>`webrtc-server` | • **双工作模式**：支持公网服务端零开销 **ICE-Lite** 被动响应模式，以及复杂局域网/对称 NAT 环境下的 **Full ICE** 主动探测模式（Host / Server-Reflexive / Peer-Reflexive / Relayed 全类型候选收集、RFC 8445 候选对优先级排序、周期性 Connectivity Check 状态机、`USE-CANDIDATE` 提名与 Tie-Breaker 角色冲突消解）<br>• **同意保活与多路复用**：实现周期性 STUN Consent Freshness 保活检测与超时保护，全面启用 `BUNDLE` 单传输通道音视频复用 | • **IETF RFC 8445** (*Interactive Connectivity Establishment — ICE*)<br>• **IETF RFC 7675** (*Session Traversal Utilities for NAT Usage for Consent Freshness*)<br>• **IETF RFC 8843** (*Negotiating Media Multiplexing Using SDP — BUNDLE*) |
| **ICE-TCP 候选与流式帧定界** | `webrtc-formats`<br>`webrtc-server` | • 在 UDP 受限防火墙场景下提供 `tcptype passive` TCP 候选监听，使用 2 字节大端长度前缀在单条 TCP 连接上承载 STUN、DTLS 与 SRTP/SRTCP 报文 | • **IETF RFC 6544** (*TCP Candidates with Interactive Connectivity Establishment*)<br>• **IETF RFC 4571** (*Framing RTP and RTCP Packets over Connection-Oriented Transport*) |
| **STUN 协议栈、服务端与 NAT 行为探测客户端** | `stun-formats`<br>`stun-server`<br>`stun_server`<br>`stun_client` | • 完整解析/序列化 20 字节 STUN 头部（Magic Cookie `0x2112A442`、96-bit Transaction ID）及全量 TLV 属性<br>• 支持短期与长期凭证认证：`MESSAGE-INTEGRITY`（HMAC-SHA1）、`MESSAGE-INTEGRITY-SHA256`（HMAC-SHA256）、`USERHASH`（匿名用户名 SHA-256）、`PASSWORD-ALGORITHMS` 与 `FINGERPRINT`（CRC-32 XOR `0x5354554e`）<br>• `stun_client` 支持 UDP/TCP、IPv4/IPv6 映射探测及基于 `CHANGE-REQUEST`、`RESPONSE-ORIGIN`、`OTHER-ADDRESS` 的 NAT 映射与过滤类型诊断 | • **IETF RFC 8489** (*Session Traversal Utilities for NAT — STUN*, obsoletes RFC 5389)<br>• **IETF RFC 5780** (*NAT Behavior Discovery Using STUN*) |
| **TURN 双栈中继协议栈与中继服务器** | `turn-formats`<br>`turn-server`<br>`turn_server` | • Sans-I/O `TurnServerSessionEngine` / `TurnAllocationEngine`（服务端）与 `TurnClientEngine`（WebRTC Full-ICE 内嵌中继客户端）双向完备实现<br>• 支持 UDP 与 TCP 客户端传输、长期凭证 Nonce 挑战认证、5 元组隔离分配（`ALLOCATE` / `REFRESH`）、IPv4 与 IPv6 双栈中继地址申请（`REQUESTED-ADDRESS-FAMILY`）<br>• 支持对端 IP 级权限管理（`CREATE-PERMISSION`，300s 过期）、`SEND` / `DATA` 指示中继，以及低开销 4 字节头 `ChannelData`（`0x4000..=0x4FFF`）快速通道绑定（`CHANNEL-BIND`）<br>• 支持 `EVEN-PORT` 与 `RESERVATION-TOKEN` 连续奇偶端口对预留及 `MOBILITY-TICKET` 会话无缝迁移 | • **IETF RFC 8656** (*Traversal Using Relays around NAT — TURN*, obsoletes RFC 5766 & RFC 6156)<br>• **IETF RFC 8016** (*Mobility with Traversal Using Relays around NAT — MICE*) |

---

### 2.4 视音频编解码器与容器元数据规范

| 功能模块 | 所属 Crate | 核心能力描述 | 涉及标准与技术规范 |
| :--- | :--- | :--- | :--- |
| **H.264 / AVC 视频语法与位流引擎** | `codec-h264`<br>`codec-common`<br>`wire-codec` | • Annex-B（`0x000001` / `0x00000001`）起始码零拷贝切分、流式零分配 RBSP 防竞争字节（`0x000003`）位级读取（`RbspBitReader`）与加壳（`MsbBitWriter::into_ebsp_bytes`）、通用变长编码（`ue(v)` / `se(v)` / `te(v)` / `uvlc()` / `ns(n)` / `su(n)`）<br>• 完整解析与生成 `SPS`（含分辨率宏块换算、帧率提取、色度格式）、`PPS`、`SPS Extension`、`Scaling Lists`、`VUI`（Video Usability Information）及 `HRD`（Hypothetical Reference Decoder）参数<br>• 完整实现 `AVCDecoderConfigurationRecord`（`avcC` 长度前缀格式）与 Annex-B 双向无损互转 | • **ITU-T Rec. H.264** / **ISO/IEC 14496-10** (*Advanced Video Coding*)<br>• **ISO/IEC 14496-15** (*Carriage of NAL Unit Structured Video in ISOBMFF*) |
| **H.265 / HEVC 视频语法与配置记录** | `codec-hevc`<br>`codec-common` | • 2 字节 NAL Unit Header（6-bit `HevcNaluType`、`HevcLayerId`、非零 3-bit `HevcTemporalIdPlus1`）与零拷贝 `HevcNalUnit` RBSP 解转义<br>• 完整解析与生成 `profile_tier_level()`、`HevcVps`、`HevcSps`（含 `conformance_window` 裁剪宽高换算与 `HevcBitDepth` 校验）及 `HevcPps`<br>• 读写 `HEVCDecoderConfigurationRecord`（`hvcC`），可查询长度前缀、并行模式、色度格式、恒定帧率与 NAL 类型码表，支持 `hvc1.*` / `hev1.*` RFC 6381 参数串双向解析 | • **ITU-T Rec. H.265** / **ISO/IEC 23008-2** (*High Efficiency Video Coding*)<br>• **ISO/IEC 14496-15:2024 §8.3.2.1**（配置记录）<br>• **ISO/IEC 14496-15:2022 Annex E.3**（编码字符串）<br>• **IETF RFC 6381** |
| **H.266 / VVC** | `codec-vvc`<br>`codec-h26x` | Annex B 与 NAL 头、单层参数集、HRD 时序、图像头和切片头。按生效配置组装访问单元，保留防竞争字节和原始切片范围。未实现 CABAC 和像素重建 | [ITU-T H.266（01/2026）](https://www.itu.int/rec/T-REC-H.266-202601-I/en) §7、Annex B |
| **VP8 视频帧头、算术熵解码与 `vpcC`** | `codec-vp8`<br>`codec-common` | • RFC 6386 §7.3 布尔算术熵解码器（`Vp8BoolDecoder`）、§9.1–§9.2 3 字节未压缩帧标签、关键帧起始码（`0x9D 0x01 0x2A`）、14-bit 尺寸与上采样比例、`color_space` / `clamping_type` O(1) 零分配检视与零拷贝 `Vp8Frame` 分区切片<br>• 完整实现 WebM / ISO-BMFF `VPCodecConfigurationRecord`（8 字节裸 `vpcC` 与 12 字节 `VpcCFullBox` 自适应解析生成） | • **IETF RFC 6386** (*VP8 Data Format and Decoding Guide*)<br>• **WebM VP Codec ISO Media File Format Binding (`vpcC` v1)** |
| **VP9 未压缩头、Superframe 与 `vp09.*`** | `codec-vp9`<br>`codec-common` | • VP9 Bitstream Spec §6.2 未压缩帧头解析与生成（Profile 0–3、8/10/12-bit、`ShowExistingFrame` / `KeyFrame` / `IntraOnly` / `InterFrame`、色彩空间至 CICP 三元组映射、编码尺寸与渲染尺寸）<br>• Annex B Superframe 索引零拷贝拆包（`split_superframe`）与打包（`pack_superframe`），以及 `vp09.PP.LL.DD...` WebCodecs 参数串双向解析 | • **WebM VP9 Bitstream & Decoding Process Specification (v0.6)**<br>• **WebM VP Codec ISO Media File Format Binding**<br>• **IETF RFC 6381** |
| **AV1 OBU 流、序列头与 `av1C`** | `codec-av1`<br>`codec-common` | • AV1 §5.3 Open Bitstream Unit（`Av1ObuHeader`、可选扩展头 `temporal_id`/`spatial_id`、`leb128()` 长度定界）零拷贝流式切分与重封装<br>• AV1 §5.5 `sequence_header_obu()` 与 `color_config()` 跨字段规范校验解析与生成，Temporal Unit 关键帧快速检视<br>• AV1-ISOBMFF v1.3.0 `AV1CodecConfigurationRecord`（`av1C`）及 `av01.<profile>.<level><tier>.<bitDepth>...` RFC 6381 参数串双向解析。参数串缺省尾部表示 4:2:0、BT.709 和有限范围。显式 `02.02.02` 保留未指定的色彩描述。生成时优先使用样本条目的 `nclx`，否则读取序列头的声明和范围 | • **AOMedia AV1 Bitstream & Decoding Process Specification v1.0.0**<br>• **AOMedia AV1 Codec ISO Media File Format Binding v1.3.0**<br>• **IETF RFC 6381** |
| **AV2 码流检查** | `codec-av2` | 保留 OBU 原始长度和载荷，解析层标识、序列头、跨帧头、元数据外层和帧头的受支持分支。按时间单元关联有效参数、编码帧和输出指令，保守判断独立起播条件 | [AOMedia AV2 v1.0.0](https://av2.aomedia.org/v1.0.0/index.html) §5、§7、Annex B |
| **AAC（MPEG-4 Audio）全规格配置解析** | `codec-aac`<br>`codec-common` | • 完整解析与序列化 `AudioSpecificConfig`，覆盖全部标准 Audio Object Types（AAC Main / LC / SSR / LTP、SBR / HE-AAC、PS / HE-AAC v2、ER-AAC-ELD 等）<br>• 子配置完备支持：`GASpecificConfig`、`ProgramConfigElement`、`ELDSpecificConfig`、`SSCSpecificConfig`、`TTSSpecificConfig`、`CELPSpecificConfig`、`HVXCSpecificConfig`、`DSTSpecificConfig`、`ALSSpecificConfig`、`SLSSpecificConfig`、`StructuredAudioSpecificConfig`、`ErrorProtectionSpecificConfig` | • **ISO/IEC 14496-3** (*Information technology — Coding of audio-visual objects — Part 3: Audio*) |
| **Opus 规范级包帧、多声道头与容器封装** | `codec-opus`<br>`codec-common` | • RFC 6716 §3.1 32 项闭合 `OpusTocConfig`、§3.2 `Code 0..=3`（CBR/VBR、双字节帧长编码、多字节 Padding、120ms 时长上限校验）零拷贝 `OpusPacket` 与 O(1) `OpusPacketSummary`、§4.2.3 SILK LBRR 带内 FEC 与 DTX 检测<br>• RFC 7845 `OpusHead`（Q7.8 定点增益、Family 0 单/双声道、Family 1 `1..=8` 声道 Vorbis 环绕声布局、RFC 8486 Family 2/3 ACN/SN3D 与 S16LE Q15 投影矩阵 Ambisonics、Family 255 离散声道）与 `OpusTags`（含 `R128_TRACK_GAIN` / `R128_ALBUM_GAIN`）<br>• 完整实现 ISO-BMFF `OpusSpecificBox`（`dOps` 大端封装）与 `OpusHead` 无损互转 | • **IETF RFC 6716** (*Definition of the Opus Audio Codec*)<br>• **IETF RFC 7845** (*Ogg Encapsulation for the Opus Audio Codec*)<br>• **IETF RFC 8486** (*Ambisonics in an Ogg Opus Container*)<br>• **Xiph.Org Opus in ISO Base Media File Format (`dOps`)** |
| **CICP 色彩空间、容器格式与会话描述** | `wire-codec`<br>`amf-formats`<br>`flv-formats`<br>`sdp-formats`<br>`moq-formats`<br>`iana-formats` | • **CICP 色彩码点**：强类型实现 ITU-T H.273 `CicpColorPrimaries`、`CicpTransferCharacteristics` 与 `CicpMatrixCoefficients`（严格拒绝规范保留禁用码点）<br>• **AMF0 / AMF3**：完整支持 Number、Boolean、String、Object、ECMA Array、Strict Array、Date、XML、ByteArray 等类型编解码<br>• **FLV & Enhanced FLV**：传统 Audio/Video/ScriptData Tag、Enhanced FLV 多编码 FourCC（`hvc1`/`av01`/`vp09`/`vp08`/`Opus`/`mp4a`）、`Multitrack`、`ModEx` 纳秒偏移及加密元数据头<br>• **SDP**：会话级与媒体级描述（`v=`、`o=`、`s=`、`c=`、`t=`、`m=`、`a=`）及可扩展强类型属性注册表（`SDPAttrManager`）<br>• **MSF & LOC**：MOQ Streaming Format JSON Catalog 生成解析、LOC 头部 TLV 扩展（含视频帧标记与音频电平扩展）及 WebCodecs 编解码器注册表字符串全编码互转 | • **ITU-T Rec. H.273** / **ISO/IEC 23091-2** (*CICP*)<br>• **Adobe AMF0 / AMF3 Specifications**<br>• **Adobe FLV v10.1** & **Veovera Enhanced RTMP v1/v2** & **IETF RFC 2630**<br>• **IETF RFC 8866** (*SDP*, obsoletes RFC 4566)<br>• **IETF RFC 5234** (*ABNF*) & **IETF RFC 5322**<br>• **IETF `draft-ietf-moq-msf`** & **`draft-ietf-moq-loc`**<br>• **IETF RFC 9626** & **IETF RFC 6464**<br>• **W3C WebCodecs Codec Registry** & **IANA Numbers** |

---

### 2.5 流媒体中枢与跨协议互转矩阵

`streamcenter` 作为协议无关的核心发布/订阅（Pub/Sub）媒体总线，提供以下实时处理能力：

1. **多 GOP 关键帧回溯缓存（`GopGroup`）**：按视频关键帧（IDR）边界切分并保留最近 `N` 个完整 GOP 及最新音视频 Sequence Header，新订阅者接入实现首屏秒开；同时在 GOP 队列超限时自动裁剪旧 GOP 防止慢消费者内存膨胀。
2. **音视频时间戳交织与漂移自愈（`MixQueue`）**：对乱序到达的音频与视频流按单调时间戳重排交织，并在检测到推流端时间戳跳变或音画偏移超限（默认阈值 `500ms`）时自动平滑校准。
3. **关键帧请求冷却限流（PLI Cooldown）**：汇总下游 WebRTC WHEP 与 MoQ 订阅者的关键帧请求，按最小冷却窗口向上游 WHIP / MoQ 推流源转发，防止海量观众同时进房引发“关键帧风暴”。
4. **Simulcast 多层中枢调度**：在同一流标识下并行维护多条 RID 空间层轨道与独立 GOP 缓存，支持下游按层订阅与运行期关键帧对齐无缝切层。

#### 跨协议实时互转支持矩阵

下表列出 YAMS 已实现的路径，`V_ALL` 表示 H.264、HEVC、VP8、VP9 和 AV1。协议允许的其他封装或可选载荷不一定已在本实现或播放器中启用。跨协议播放先核对两端编码，再核对样本配置、协商结果和播放器能力。

| 输入或输出 | 方向 | 视频 | 音频 | 播放约束 |
| --- | --- | --- | --- | --- |
| RTMP / Enhanced RTMP | 推拉 | `V_ALL` | AAC / Opus / MP3 / AC-3 / E-AC-3 | Opus、AC-3 和 E-AC-3 需要增强封装与对端 FourCC 能力 |
| RTSP | 推拉 | `V_ALL` / 单层 VVC | AAC / Opus / MP3 / AC-3 / G.711 / G.722 | MP3 走 MPA 载荷，不支持 MPEG-2.5。按 SDP 协商 RTP 载荷及电话事件 |
| SRT / RIST | 推拉 | H.264 / HEVC / 单层 VVC | AAC / Opus / MP3 / AC-3 | 使用 MPEG-TS。RIST 支持 Simple 和 Main 两种配置 |
| WebRTC | WHIP 推流、WHEP 拉流 | `V_ALL` | Opus / G.711 / G.722 / AAC-LC | 按 SDP 协商，支持 Simulcast 选层。AAC 使用 MPEG4-GENERIC、AAC-hbr，浏览器互通优先使用 Opus |
| MoQ | 推拉 | `V_ALL` | AAC / Opus | 浏览器需通过 WebTransport 协商 `moqt-23` 并支持对应的 WebCodecs 编解码器 |
| CMAF | 推流 | `V_ALL` | AAC / Opus / AC-3 | 上传包含初始化段的分片 MP4 |
| HTTP-FLV | 拉流 | `V_ALL` | AAC / Opus / MP3 / AC-3 / E-AC-3 | 默认增强模式。传统模式需 H.264 及可由传统标签表示的音频 |
| HTTP-fMP4 | 拉流 | `V_ALL` | AAC / Opus / MP3 / AC-3 / E-AC-3 | MP4 适配器支持的样本类型见 [track.rs](../adapters/mp4/src/track.rs) |
| HLS、DASH 默认入口 | 拉流 | `V_ALL` | AAC / Opus / AC-3 | 两者共享 CMAF 分片窗口。DASH 音视频分开声明，按轨道生成初始化段和媒体段 |
| HLS MPEG-TS | 拉流 | H.264 / HEVC / 单层 VVC | AAC / MP3 / Opus / AC-3 | `index-ts.m3u8`，完整明文 TS 分片。播放器需支持相应 PMT 和音频格式 |
| DASH ISO BMFF Live | 拉流 | `V_ALL` | AAC / Opus / MP3 / AC-3 | `manifest-isoff.mpd`，完整明文分片。MPEG-1、MPEG-2 Layer III 分别声明为 `mp4a.6b`、`mp4a.69` |

- **WebRTC 音频**　原生 WHIP 可按源配置提供 AAC-LC。WHEP 客户端发起 Offer 时用 `--whep-aac-config <ASC_HEX>` 传入源的完整 AudioSpecificConfig。服务端发起 Offer 时使用 `--whep-mode server-offer`，两项不能混用。仅支持单声道或双声道、采样率不超过 48 kHz 的匹配配置。H.264 + AAC 源遇到只提供 Opus 音频的播放器时，自动协商可能只得到视频。需要双轨的测试应显式核验两轨。
- **E-AC-3**　MP4 和普通分片 MP4 按 `ec-3` 与 `dec3` 保留配置，每个样本中每项服务须有六个音频块。当前路径不跨样本凑块。普通 MP4 收尾时，`dec3` 中的码率取输入声明与已写样本峰值的较大者。分片 MP4 发出初始化段后，若新样本超过已声明的峰值，写入会失败并要求重新初始化。经过增强 FLV 或 RTMP 时仍需接收端识别 `ec-3`。YAMS 的 CMAF、HLS-TS、DASH ISO BMFF 直播入口均未开放此编码。
- **MP3**　默认 CMAF 路径拒绝 MP3。可选用上表的 TS 或 ISO BMFF 入口。若 MP3 分片首帧通过 `main_data_begin` 借用前一段的字节，解码需保留前段数据，DASH 清单会省略该音频适配集的 `startWithSAP="1"`。视频轨独立判断。启用 CMAF 内容加密时，这两个明文入口不会出现在 `/rest/v1/server-info` 的 `http_media.playback` 中，也不能直接请求以绕过加密。播放器对裸 MP3 的支持不能保证它能解复用 MP4 内的 MP3。
- **VP8 / VP9**　读取 v1.0 配置记录时兼容未指定的 `level=0`。增强封装缺少尺寸时，从可验证的编码帧恢复。VP9 轨道逐帧核对超级帧内的配置，整个样本通过检查后才能切换带内配置。文件 MP4 可用多份样本描述表示配置切换，固定初始化段的输出遇到无法表示的变更会显式失败。

VVC 的 RTSP 端点使用 RFC 9328 的 `H266/90000`，可经 TCP 交错通道或 UDP 传输。要求动态 PT、单层和顺序发送。非零 `sprop-max-don-diff`、依赖 SSRC 专属参数集的会话及未支持的分层模式会被拒绝。此支持范围不延伸到 WebRTC、RTMP、HTTP-FLV、MoQ 或 CMAF。

MPEG-TS 读写支持单层 VVC（PMT `0x33`）。SRT 与 RIST 推拉、本地文件读写和 HLS 的 `index-ts.m3u8` 输出共用同一个 MPEG-TS 适配器。Studio 内置的 hls.js 无法从 TS 解复用 VVC。可选择仅音频或使用支持 VVC 的外部播放器。`0x34` 子画面子比特流只识别，不交付。HLS 输入可使用 TS 读取器，服务端 HLS/DASH 的 CMAF 输出仍受 MP4 写入能力限制。AV2 仅在文件分析路径提供支持。

HLS 拉取 MPEG-TS 时，只有 H.264 或 HEVC 参数集的分片在解复用器接受参数后即可继续。客户端保留配置，等相应画面到达再交付，不补造画面或时间戳。404 和空响应仍可重试。已消费 TS 包却没有得到有效参数或媒体的分片按缺段处理，`Ordered` 返回错误，`Live` 跳过并恢复。

---

### 2.6 接入鉴权、全栈可观测性与性能剖析

| 功能模块 | 所属 Crate / 编译特性 | 核心能力描述 | 涉及标准与技术规范 |
| :--- | :--- | :--- | :--- |
| **协议准入与授权** | `server-utils` | `AdmissionService` 统一验证身份与动作范围。RTMP、RTSP、HTTP 媒体、WHIP/WHEP 与 MoQ 在各自入口解析凭据，播放、发布、资源控制和管理操作独立授权。 | [准入设计](design/05-admission-and-middleware.md) |
| **Prometheus / OpenMetrics 指标导出** | `observability`<br>`http-server` (`GET /metrics`) | • 导出全量活跃流数、协议级会话计数、上下行字节/帧吞吐、重传/丢包计数、TURN 分配统计及进程级 CPU/内存指标，可直接接入 Prometheus 与 Grafana | • **CNCF OpenMetrics 1.0** / **Prometheus Text Exposition Format 0.0.4** |
| **OpenTelemetry 分布式链路追踪** | `observability` · `--features otlp` | 通过 OpenTelemetry SDK 批量导出 OTLP/HTTP Protobuf。跨任务保留父 Span，订阅与发布用 Span Link 关联。导出队列有容量上限。 | [观测设计](design/06-observability.md) |
| **REST 实时内省与 SSE 事件流** | `observability`、`http-server` | 查询流、会话和最近关闭的实例，订阅结构化事件。CMAF 推流与 HTTP-fMP4 拉流分别记录会话。HLS 和 DASH 按分片窗口和 HTTP 请求统计交付结果，避免把每个分片当成一个播放器。 | [观测设计](design/06-observability.md) |
| **进程资源监控与按需 CPU 火焰图剖析** | `observability`<br>`--features cpu-stats`<br>`--features cpu-profiling` | • `cpu-stats`：Unix 通过 `getrusage` 采集 CPU 使用率、RSS 和上下文切换次数，Windows 通过 Win32 采集进程时间及工作集<br>• `cpu-profiling` 仅在 Unix 上通过 `GET /debug/pprof/profile?seconds=10&hz=99` 按需触发 `SIGPROF` 栈回溯采样（单实例互斥保护），同时返回交互式 **Flamegraph SVG**、按子系统归类的 Self/Total CPU 热点排行以及兼容 **Firefox Profiler / speedscope** 的标准 Profile JSON | • **IEEE Std 1003.1 (POSIX.1)** `getrusage(2)` / `setitimer(2)` `SIGPROF` |

---

<a id="27-yams-studio-实时流媒体控制台"></a>

### 2.7 YAMS Server 的浏览器控制台 Studio

Studio 是 YAMS Server 的可选浏览器控制台。服务端可独立运行。[在线 Studio](https://yams.zhuwenq.cc/studio/) 和本地 `studio/` 共用 React、TypeScript 和 Vite 实现。在线版只连接显式确认的本机实例，支持推拉流、拓扑、事件、归档和 `/metrics`。需要切换远程实例、提交管理令牌或使用 Grafana、Jaeger、PromQL 和性能分析工具时，请运行本地开发版。

- **Overview 全局态势与在线性能剖析**：实时展示全服上下行总吞吐、活跃流/会话分布、60s 滚动告警流、外链监控跳转（Grafana / Jaeger / Prometheus）以及可视化一键 **CPU 火焰图采样器**。
- **Stream 实时流拓扑与协议深度检视**：
  - 自动绘制 `推流端 → StreamCenter 中枢 → 多协议拉流端` 动态有向拓扑图，直观呈现每条链路的码率、帧率、AV Sync 偏移、队列水位与卡顿率。
  - 点击任意节点展开协议与编码深度检视器（`StreamCenter` 全编码 Profile / Level / Tier / BitDepth / Chroma / CICP 色彩空间与 `AAC` / `Opus` 音频参数、WebRTC ICE 候选对 / DTLS 指纹 / SRTP 套件 / NACK & RTX 效率 / TWCC 延迟、MoQ ALPN / Subgroup 统计 / `RESET_STREAM` 计数、RTMP Chunk 流控、RTSP 传输通道、HTTP-FLV 首帧耗时等）。
  - **内置多编码多源浏览器推流器**：支持 **WHIP (WebRTC，可选 `H.264` / `HEVC` / `VP8` / `VP9` / `AV1` + `Opus`)** 与 **MoQ (WebTransport + WebCodecs，可选 `H.264` / `HEVC` / `VP8` / `VP9` / `AV1` + `Opus` / `AAC` → MSF + LOC)** 两种浏览器直推协议，自动探测浏览器硬件/软件编码能力，内置 **合成彩条毫秒表 + 1kHz 整秒蜂鸣同步源**、摄像头麦克风、桌面屏幕共享与本地 MP4 文件循环推流四种信号源。
  - **CMAF 文件推流** 支持通过 POST 或 PUT 上传分片 MP4，以服务端接收结果为准。
  - **同屏多协议播放器** 可对比 WHEP、MoQ、HTTP-FLV、HTTP-fMP4、HLS 和 DASH。按协议提供音视频轨道、回放、选层和 FLV 封装选项。通过 `server-info.http_media` 发现 HTTP 能力，通过会话 ID 与分片窗口实例关联实际交付。
- **Compare 多协议横向对比**：在同一测试流下对齐采样各协议的首帧时间（TTFF）、转发延迟（均值 / P95）、卡顿占比与恢复开销。
- **TURN 中继专题页** 与 **History 历史会话归档**：监控 TURN 分配池、通道绑定与中继流量，回溯已断开推拉流会话的退出原因与生命周期指标。

### 2.8 YAMS Client 推拉流与自动化检查

`yam_client` 可以独立运行。`push` 向指定端点发布，`pull` 拉取并统计，`pipe` 把同一输入交给一个或多个输出。需要从脚本读取报告时，将全局参数 `--format json` 放在子命令前，单独读取标准输出，日志走标准错误。

| 目标 | 命令 | 如何解读 |
| --- | --- | --- |
| 在没有直播源的电脑上检查媒体管线 | `./yam_client --format json pipe -i synthetic -o stats --max-frames 60` | `frames_forwarded` 和第一个接收端的 `frames_consumed` 均为 60。包含音频和视频，不能据此推断解码质量或网络延迟 |
| 检测已知视频流 | `./yam_client --format json pull "$STREAM_URL" --protocol httpflv --duration 10s --min-video-frames 1 --max-ttff-ms 3000` | 先将 `STREAM_URL` 设为可访问的播放地址；`http://` 与 `https://` 地址必须显式传 `--protocol`（可选 `httpflv`、`httpfmp4`、`httpts`、`hls`、`dash`、`whep`、`onvif`，HTTPS 还可选 `moq-wt`）。首个媒体帧到达时间和视频帧总数是两个独立条件，纯音频源应改用 `--min-audio-frames` |
| 检查并录制 VVC | `./yam_client pull "$RTSP_URL" --duration 10s --expect-video vvc --min-video-frames 1 -o capture.ts` | 使用可拉取的单层 VVC RTSP 地址。用 `yams-probe info capture.ts --format json` 检查接收的轨道和样本 |
| 生成本地测试文件 | `./yam_client pipe -i synthetic -o sample.mp4 -o sample.m4s --duration 3s` | 一次写出 MP4 和分片 MP4。请在空目录运行，避免与已有文件冲突 |
| 检查本机 YAMS Server 跨协议分发 | `./yam_client --format json matrix --ingest rtmp --egress httpflv,rtsp` | 先用示例配置启动 Server。自动发现端口、推流、拉流和清理，核对 `passed` 为 2 且 `failed` 为 0。任意用例失败，命令以非零状态退出 |
| 从直播录制分析样本 | `./yam_client pull "$STREAM_URL" --protocol httpflv --duration 10s -o capture.flv` | 确认源编码可封装为 FLV，结束后用桌面 Analyzer 打开或运行 `./yams-probe doctor capture.flv` |
| 追查客户端交付过程 | `./yam_client pull "$STREAM_URL" --protocol httpflv --duration 5s --tap-out trace.jsonl` | 用新的文件名保存脱敏事件。拉流结束后[按会话反查帧与传输单元](#反查客户端交付事件) |

推流可选 RTMP、RTSP、WHIP、CMAF、MoQ、SRT、RIST 和 GB/T 28181 设备模拟。拉流可选 RTMP、RTSP、WHEP、HTTP-FLV、HTTP-fMP4、HTTP-TS、UDP-TS、RTP-TS、HLS、DASH、MoQ、SRT、RIST 和 ONVIF。WebSocket 可承载 FLV 或 fMP4 拉流。`http://` 与 `https://` 地址不做路径或扩展名猜测，必须显式传 `--protocol`（`pipe` 中分别使用 `--in-protocol`、`--out-protocol`）；`rtmp(s)://`、`rtsp(s)://`、`udp://`、`rtp://`、`srt://`、`rist://`、`sip://`、`onvif://`、`moqt://`、`moq://`、`quic://`、`wt://` 直接由 URL scheme 确定。具体参数以 `./yam_client push --help`、`./yam_client pull --help` 和 `./yam_client pipe --help` 为准。不要把带凭据的地址贴到公开报告中。

**MoQ 实时订阅与独立读取。** 以下示例从自己启动的本机服务获取证书指纹。远端的证书指纹应通过可信渠道取得。使用启用 MoQ 的示例配置启动服务后，先向 `live/demo` 持续推流。

```sh
./yam_client --moq-server-info http://127.0.0.1:8000 pull moqt://127.0.0.1:4443/moq/live/demo --moq-fill relative:1 --duration 10s
./yam_client --moq-server-info http://127.0.0.1:8000 pull wt://127.0.0.1:4443/moq/live/demo --moq-fetch standalone --moq-track video
```

- 实时订阅默认请求 `--moq-fill relative:1`。以订阅确认时的最大对象位置为界，Fill 读取该组已发布的部分，实时数据从边界之后开始。可选 `off`、`relative:N` 或 `absolute:GROUP:OBJECT`。取消 Fill 后可继续接收直播。
- 独立 FETCH 默认选择 `video`。省略两个边界时，客户端用目录订阅固定当前时间线，查询目标轨道的 `TRACK_STATUS`，再从最大位置所在组的对象 0 读取至该位置。无最大位置时报告 `moq.fetch_no_largest_object`。目录订阅、状态查询与历史读取各自鉴权。
- `--moq-start GROUP:OBJECT` 与 `--moq-end GROUP:OBJECT` 均包含端点。只给终点时从 `0:0` 开始，只给起点时读取至最新位置。显式请求 `0:0` 可能覆盖更早的发布代次。已驱逐的前缀用 `Gone` 表示，独立读取会保留可用记录并报告 `moq.fetch_incomplete`。可用 `--moq-group-order ascending|descending` 选择组顺序，组内对象始终升序。
- 独立 FETCH 按[本次响应的最大位置](https://www.ietf.org/archive/id/draft-ietf-moq-transport-23.html#section-3.2)核对返回范围。若 `LARGEST_OBJECT` 落在请求区间内，必须返回该对象或以 `Gone`、`Unknown`、`TimedOut` 标明缺失。漏报该位置、声明该对象不存在，或组尾、轨尾标记与最大位置矛盾时，客户端会拒绝这次读取。最大位置在请求终点之后时，历史区间可以为空。
- 在推流或拉流命令后加 `--tap-out moq.jsonl` 可核对交付路径。对象记录的 `moq.delivery` 为 `subgroup`、`datagram`、`fill` 或 `fetch`。Fill 的 `request_id` 指向请求补取的订阅或更新，`subscription_id` 始终指向原始订阅或发布。诊断文件保留位置与长度，省略控制帧原文、目录和媒体载荷。
- 接收 [MSF-02 目录](https://www.ietf.org/archive/id/draft-ietf-moq-msf-02.html#section-5) 时，每组对象 0 是完整快照。缺少中间增量会暂停依赖该目录的交付，并在原订阅上补取一次当前组。修复仍不完整时报告失败。单独读取目录的 FETCH 保持指定范围。
- [LOC 对象流](https://www.ietf.org/archive/id/draft-ietf-moq-msf-02.html#section-4.1.1) 支持每组一条流和每个对象一条流。独立对象乱序时，每个接收会话最多暂存 64 个对象、8 MiB，等待前序对象最长 5 秒。只补取后面的位置不会消除前面的缺口。Rust 接收端按轨道或对象声明解压 GZIP，支持一个 GZIP 文件中的多个成员。重复声明、成员校验失败和无效尾部都会被拒绝。单个媒体对象的压缩输入和所有成员合计解压输出各不得超过 32 MiB。
- Rust 客户端和服务端为每次 MSF 发布按需分配互不重叠的组号段，每段 256 个。同一进程内，即使时钟回拨，同名重推的组号也会前进。重启后以 Unix 微秒时钟为起点，组号计数器不跨进程持久化。
- 每条音视频轨道最多缓存 4096 个对象、64 MiB，服务端最多保留 2 组，客户端发布时最多保留 4 组。对象从进入历史缓存起最多保留 30 秒，静默时也会到期。当前目录快照独立保留。到期不会重置轨道最大位置，后续请求会收到 `Gone` 前缀。
- Rust 发布端在同一会话内为每次订阅分配新轨道别名。收到 `PUBLISH_DONE` 后，接收端会等已打开的数据流结束，对计数中尚未到达的流最多额外等到该消息抵达后 5 秒。对象和子组的发送时限不会缩短这段等待。
- `SUBSCRIBE_NAMESPACE` 和 `SUBSCRIBE_TRACKS` 可以观察本机已注册的发布。支持空前缀、`yams`、`yams/<app>` 和 `yams/<app>/<stream>`，按完整分量匹配。前缀枚举、具体流和派生轨道分别鉴权，公开播放权限不包含前缀枚举。发现本身不会发起按需回源。更换前缀会重新授权，保留交集中仍获准的发布，同名重推按新发布处理。
- 每会话最多 32 个发现请求，每个前缀在逐流授权前最多匹配 32 路发布。初次匹配超限返回 `NAMESPACE_TOO_LARGE`，不会截断列表。每个 `SUBSCRIBE_TRACKS` 另可记住当前前缀之外最多 32 个仍活跃的发布代次，避免切回旧前缀时重复提议或跳过同一轨道。切换前缀若会超出这项额度，服务端会在确认前返回 `EXCESSIVE_LOAD`。
- 派生轨道在对端确认 `PUBLISH` 后才开始交付，每会话最多 32 路，待确认最长 5 秒。共享同一发布源的轨道分别检查授权期限，目录授权过期不会缩短视频轨的授权。跨协议 Relay 通过 `MediaFrame` 转换封装。
- WebTransport 版本与 MOQT 版本分别协商。原生 Rust 客户端使用 [WebTransport-17](https://www.ietf.org/archive/id/draft-ietf-webtrans-http3-17.html#section-3.1)，要求 `RESET_STREAM_AT`。服务端按 HTTP/3 SETTINGS 选择双方支持的最高版本。声明 17 的客户端缺少可靠流重置时连接失败。无匹配声明时也会拒绝连接。
- 浏览器可通过 [草案 07](https://www.ietf.org/archive/id/draft-ietf-webtrans-http3-07.html#section-3.1) 的 `0xc671706a > 0` 或 [草案 02](https://www.ietf.org/archive/id/draft-ietf-webtrans-http3-02.html#section-6) 的 `0x2b603742 = 1` 连接，使用 `:protocol = webtransport` 和获准的 `Origin`。草案 02 还要求 `sec-webtransport-http3-draft02: 1` 和成功响应中的 `sec-webtransport-http3-draft: draft02`。每条连接只接受一个会话。所有版本都要求 QUIC DATAGRAM、HTTP/3 DATAGRAM 和 `moqt-23` 应用协议。未协商可靠重置时，失败的 Fill 要等对端确认流前缀和 FETCH_HEADER 后才重置流。
- 调试日志 `moq.webtransport_connect` 记录已排队的 CONNECT 响应码。200 表示请求获准，400 表示握手字段或应用协议无效，403 表示来源被拒，405 表示路径不匹配。连接可能在 CONNECT 前失败。查看 `moq.session` 中的 `moq.quic_datagram_required`、`moq.reset_stream_at_required` 或 `moq.webtransport_setting_required`。最后一项的 `setting` 给出设置编号，`advertised=false` 表示对端未发送该项，`true` 表示显式禁用。

<a id="moqt-object-relay"></a>
**MOQT 对象中继（实验性）**

在 `[moq_server]` 中配置 `object_relay_port = 4444`，或设置环境变量 `YAM_MOQ_OBJECT_RELAY_PORT=4444`，即可开启独立的 UDP 监听。省略此项时关闭，填 `0` 时由系统选择空闲端口。启用后，管理接口 `/rest/v1/server-info` 通过 `moq.object_relay_port` 返回实际端口。公开的 `/rest/v1/moq-endpoint` 只公布媒体端口。两个端口共用监听地址、TLS 证书、WebTransport 路径、浏览器来源策略和 `max_concurrent_sessions` 总额度。Studio、`yam_client` 的 MSF 推拉流和跨协议中继仍使用媒体端口。

- 对象端口按 [MOQT-23 第 7 节](https://www.ietf.org/archive/id/draft-ietf-moq-transport-23.html#section-7) 路由。它保留命名空间分量和轨道名的原始字节、对象位置、优先级、子组、属性字节和载荷。每跳重新分配请求 ID 和轨道别名。对象不会进入 `StreamCenter`，也不会解包为音视频帧。
- 直接发布用 `PUBLISH`。注册可用的命名空间前缀用 `PUBLISH_NAMESPACE`。有下游订阅时，中继向匹配的发布端订阅同名轨道，共享已经建立的上游订阅。下游可用 `SUBSCRIBE_NAMESPACE` 观察公告，用 `SUBSCRIBE_TRACKS` 接收匹配的发布请求。自定义策略通过 `Action::MoqObject` 按二进制名称和操作授权。公开播放白名单不授予对象转发权限。
- 获得订阅授权后，发布者可在同一连接上显式 `SUBSCRIBE` 自己直接发布的轨道。自动发现和命名空间回源不会把请求发回原连接。只有本连接供源时，Fill 从缓存读取，缺口用 `Unknown` 标记。
- 收到足以确定位置的对象头后，中继就更新直播的最大位置。只有完整对象才会进入缓存和下游交付队列。获得授权的发现请求可触发暂停源恢复，等上游确认后再提议轨道。对支持动态分组的源，中继合并尚未满足的 `NEW_GROUP_REQUEST`，随订阅或更新向上游发送。发布方给出的 `EXPIRES` 是预计寿命，零表示未知。授权期限独立生效。
- [缓存期限](https://www.ietf.org/archive/id/draft-ietf-moq-transport-23.html#section-10.3) `MAX_CACHE_DURATION` 从收到首字节起算。中继按记录检查对象和范围标记的期限，等待确认或 QUIC 发送额度都不会延长该期限。部分命中的历史请求保留有效对象，按缺口回源。若历史响应已经确认，却无法在期限内开始转发下一条记录，中继重置该数据流。直播对象开始转发后仍受独立的交付时限约束。
- 中继通过 `SUBSCRIBE_TRACKS` 发送派生 `PUBLISH` 时，按当时声明的最大位置确定直播和 Fill 范围。等待 `PUBLISH_OK` 期间会暂存选中的对象及子组结束信号，保留原始交付时限。每个连接的所有待确认轨道共用 64 项、8 MiB 的独立额度，等待确认最长 5 秒。额度不足或无法将完整前缀移入发送队列时，结束受影响的请求。
- 数据报超过下一跳的实际大小上限时，中继仅丢弃该次转发的对象。其他订阅和后续数据继续交付。本地 MSF 推流的音频和视频均走子组流，不受单个数据报大小限制。
- 每条轨道的内存缓存最多保留 1024 项、8 MiB。`FETCH` 和 Fill 优先使用仍有效的缓存，缺失时可向发布端请求。中继无法证实的范围用 `Unknown` 或 `TimedOut` 表示，只有上游明确返回 `Gone` 才保留此标记。发布结束后，下一次同名发布使用新缓存。
- 当前实现面向直接连接本机的发布者和订阅者。它不提供持久历史库、自动多跳寻路或循环检测。

- **跨协议验证**　`./yam_client --format json matrix --include-advanced` 默认组合 6 种推流与 14 种拉流，再运行 4 个高级场景。标准 FLV 的视频单轨和拒绝不兼容音频是不同用例。`entry.status` 为 `ready` 才会开始推拉流。`timed_out`、`request_failed`、`rejected` 或 `invalid_response` 表示服务发现失败，执行数为零。`publish` 或 `activation` 失败阻塞依赖用例。`pull`、`verify`、`publisher_stop` 和 `cleanup` 分别定位拉流、验证、停推和清理问题。
- **HLS 观察窗口**　矩阵中的 HLS 和 HLS-TS 会在 `playback.hls` 分别记录观察时长 `window_ms`、首帧上限 `max_ttff_ms` 和结束原因 `observation_end`。结束原因包括窗口到期 `window_elapsed`、上游正常结束 `source_ended`、取消 `cancelled` 和拉流失败 `pull_failed`。用 `first_playlist_ms`、`first_media_request_ms`、`first_media_complete_ms` 区分首次清单、首个媒体请求和首次媒体完成。未观测到的阶段省略，缺失的快照不填零。低延迟分片和晋升后的完整片段可能包含相同样本，`demux_media_samples` 可大于去重后交付的帧数。判定仍按实际收到的媒体和首帧时间。若观察窗口先到且没有首帧，首帧耗时未知，该项仍未达标。
- **低延迟 DASH 双轨拉流**　客户端先获取两轨初始化信息和已完成分段。两条分别承载音视频的活动分段同时可读时，客户端在同一会话内交替推进两路读取。每路独立检查读空闲超时和分段大小，共用媒体交付与停止控制。一路提供新数据不会延长另一路的读期限。已封段、字节区间和选层探测仍按各自请求处理。
- **顺序读取**　`./yam_client --format json pipe -i - --in-format mp4 -o stats` 可从标准输入读取前置 `moov` 且样本可顺序访问的 MP4 或流式分片 MP4。需要回读时返回 `mp4.seek_required`，请提供可寻址文件。`--audio-track none` 显式排除音轨，`source.detail.track_selection` 记录请求、实际选择和跳过的轨道。平铺 MP4 自动跳过空轨，显式选择空轨或所选音视频轨全部为空时返回 `mp4.empty_track`。标准输入中，含 `mvex` 的初始化段允许空样本表，遇到新的初始化段时重新选轨。
- **FLV 输出起点**　HTTP-FLV 和 FLV 文件在协商确认双轨或实际取得两份配置后，可短暂保留先到的媒体，按两轨的解码、呈现时间和有效前导数据确定共同起点。零毫秒的媒体起点和单轨可直接写出。另一轨静默时，首批媒体最多等待 200 毫秒，达到 256 项或 8 MiB 的启动预算、正常结束时可提前写出。HTTP 的常规分块定时器只发送已提交的数据。写出后才到达且早于起点的样本仍会报错。
- **录像起点**　MP4 和分片 MP4 等待匹配配置的可独立解码视频，初始恢复期限为 8 秒。WHEP、RTSP 和经 RTSP 拉流的 ONVIF 以实际协商结果判断是否等待视频。确认有视频时，提前到达的音频受帧数、字节和时长上限约束。裁掉不可解码的视频前缀时，按音频包的结束时间和 Opus 预跳量保留跨越起点的包。纯音频可直接录制。分片 MP4 在音轨已协商、已从 MP4 输入选中或已收到配置时，首片可跨越多个关键帧等待首个音频样本。文件和标准输入均按实际选轨结果处理，`--audio-track none` 不等待音频。E-AC-3 配置仍需首个样本验证。时间戳中断、封装限制、默认 10 秒媒体跨度或 32 MiB 载荷上限以及输入结束都能提前触发写出。
- **录像结果**　容器标志无法将依赖帧变成独立帧。AVC 的即时全画面恢复点可起播，渐进刷新需要预滚。没有媒体时报告 `recording.no_media`，未取得视频起点时报告 `recording.no_random_access` 和跳过的视频样本数。普通 MP4 已有可播放内容，但在新配置的同步帧到来前正常结束时，保留已有内容并在输出详情标记 `unreferenced_video_config`。分片 MP4 写入初始化段后不能新增轨道或更换样本描述。输出详情的 `video_samples` 和 `audio_samples` 统计实际写入的样本数。有协商快照时同时报告 `negotiated_tracks`，已协商的轨道没有写入任何样本会标记 `partial`。
- **RTSP 传输**　默认 TCP。`--rtsp-transport udp` 强制使用 UDP，`--rtsp-transport udp-fallback-tcp` 允许协商拒绝或媒体超时后回退。某轨的 UDP SETUP 被拒时，先前成功协商的 UDP 轨可与 TCP 轨并存。只要仍有 UDP 轨且整个会话尚未接受任何 RTP，媒体超时仍可触发一次全 TCP 重试。已接受媒体后不会自动重连重放。强制 UDP 拉流在收到 PLAY 成功响应后仍未接收有效 RTP 时，只有媒体超时或对端结束才会报无有效 RTP，主动停止仍正常退出。拉流报告的 `tracks` 记录每轨协商结果，`udp_fell_back_to_tcp` 和 `udp_fallback` 记录是否回退及原因。
- **RTSP 单端口**　普通 RTSP 1.0 单播 RTP/AVP 的 UDP SETUP 可将单个非零偶数端口与下一个奇数端口配对。显式给出的相同端口不会触发该推导，RTSP 2.0 也不沿用此规则。协商 RTCP-mux 时共用已选中的 RTP 端口。重复的端口参数会被拒绝。
- **RTSP 换源与反馈**　拉流端先交付旧源已经排好序的样本，再处理同批交错输入中的新源。换源不补齐旧源未收到的包，也不凭空增加丢包次数。确认了新的主视频 SSRC 后，Live 模式等待该源的关键帧，Ordered 模式保留完整的有序输入。使用底层引擎的调用方应处理 `RtspClientEvent::VideoSourceChanged`。请求关键帧时若还没有视频 SSRC，客户端合并待发请求，等接纳视频源后再决定是否发送。若首个实际视频源与 SETUP 预告的 SSRC 不同，后续关键帧请求改发给已接纳的源。其他视频轨换源时，保留当前层的解码依赖。发送端只对指向本轨视频 SSRC 的 PLI 或 FIR 条目请求关键帧。
- **RTP 丢包与录制**　RTSP 的 `tracks[].rtp_sequence_gaps` 与 WHEP 的 `rtp_sequence_gaps` 只统计重排和修复后仍存在的序号缺口。乱序包补回不计缺口。WHEP 出现缺口时，`webrtc_rtp_gaps.audio` 和 `webrtc_rtp_gaps.video` 分别记录本次会话的缺口事件数 `events` 和最后一次的 `last.expected`、`last.received`。未发生缺口的轨道 `last` 为空。两个序号按 16 位回绕，一次事件可能跨越多个序号，不能直接据此推算网络丢包数。合成源矩阵在 `playback.rtp_sequence_gaps` 汇总，非零时验证失败。有序录制遇到已确认的缺口会报告 `rtp.sequence_gap` 并取消文件提交。直播跳过起点不明的画面，等待完整随机访问帧。开头未收到过的包和结束后没有后继序号的丢失无法仅凭此计数发现。
- **WebRTC 接收报告**　RTCP RR 按实际收到的主流包统计。RTX 或 Opus RED 修复已填补缺口时，随后通过接收校验的原包仍计入该主流的接收数，不会再次交付媒体或移动重排窗口。重建的样本不能代替主流网络收包计数。参见 [RFC 3550 §6.4.1](https://www.rfc-editor.org/rfc/rfc3550.html#section-6.4.1)。
- **RTP 同步与发送确认**　同一发送会话使用共同媒体时间线，将每个输入样本的呈现时间与封包后的 RTP 时间关联一次。多批次采样音频不会用后续分包重定起点。同频率的电话事件可先于主音频建立时钟。RTSP 客户端推流时，UDP 整包写出或 TCP 写游标越过完整交错包后才计入发送统计和重传历史。`WireTap` 在分包时回调，不能用来确认发送。如果此时请求停止，尚未写出的包不计数。若在一批完整写出后停止且 TCP 没有待写数据，优先发送包含最终统计的 RTCP BYE 复合包，再发 RTSP TEARDOWN。遇到 TCP 半包时直接结束连接。
- **RTSP 录制对时**　`RECORD` 已建立一条音轨和一条视频轨时，服务端把两轨开头一起暂存至多 250 毫秒，仍受直播队列的帧数和字节上限限制。以首个完整音视频样本、各轨有效的 RTCP 发送报告和同一非空 CNAME 核对起点，仅将较晚的轨道整体后移。两条轨道首样本都从零开始时，若差值未超过两轨各半个时钟刻度之和及纳秒换算误差，按同时起播处理。解码时间同为零时先交付首个视频关键帧及其配置，使同时到达的音频也可随首个 GOP 回放。各个 `SETUP` 的独立 RTP 会话可以有相同数字的 SSRC，报告只在所属轨道内生效。未能及时关联、来源变更或偏移超出直播队列时间上限时沿用各轨本地时间。已交付的时间线不再回改，单轨无需等待。参见 [RFC 3550 §3](https://www.rfc-editor.org/rfc/rfc3550.html#section-3)、[§6.4.1](https://www.rfc-editor.org/rfc/rfc3550.html#section-6.4.1) 和 [§6.5.1](https://www.rfc-editor.org/rfc/rfc3550.html#section-6.5.1)。
- **WHIP 入站对时**　单视频层加音频时，首轨直接交付。另一轨在音频最多 120 毫秒、视频最多 200 毫秒内等待有效的主源样本、同一 CNAME 和双方的 RTCP 发送报告，按 [RFC 3550 §6.4.1](https://www.rfc-editor.org/rfc/rfc3550.html#section-6.4.1) 的时钟对应关系校准。无法关联时保留原始时间，不回改已交付的媒体。单轨和多视频层不走此校准路径。下游 WHEP 客户端的同步记录只说明播放端的观察结果。
- **WebRTC 纠错**　视频采用 RED/ULPFEC 时，主媒体和校验数据分别封装为单块 RED 包。计算校验时，仅在副本中清零已协商的绝对发送时间和传输序号扩展值。接收端先校验各块，再更新当前源的恢复缓存。RTP 填充保留长度，重建时以零填充，末字节为长度，无法逐字节复原外部非零填充内容。同一 SSRC 的 RED 校验包与填充探针占用序号，不交给媒体解析器。已声明主源的纯填充可以早于媒体到达，仅在同源媒体证实相应空位时补位。每个窗口最多暂存 32 个填充包，单包不超过 2,048 字节，按重排等待时间过期。校验包的到达统计和序号入窗分开处理。RTX 探针使用独立的重传序号，可按已协商的 FID 或 repaired RID 标识重传源，不填补主轨缺口。协商 RED/ULPFEC 后，H.264 和 HEVC 每组计算校验，在访问单元结束后分批发送，避免打断同一 NAL 的分片。单帧待发校验包最多 8,192 个、8 MiB。接收侧恢复受缓存、重排时限和实际丢包分布限制。RTX 和 FEC 共用主轨重排窗口，已占用、已过期或超窗的候选不会重置游标。只有窗口接纳的 FEC 重建数据才写入修复历史并计为恢复。同批修复候选按主媒体序号处理，包含回绕。首次由修复数据建立媒体起点时，丢包反馈也从该位置开始。后续提前恢复的包只用于免除相应的 NACK。
- **WHEP 视频协商**　优先选择对端提供的独立 SSRC FlexFEC。部分浏览器对 HEVC 的同源 RED 校验序号处理不完整，可能只解码关键帧。因此服务端应答 HEVC 播放请求时按 [RFC 5109 §14.3](https://www.rfc-editor.org/rfc/rfc5109.html#section-14.3) 省略 RED 和 ULPFEC，保留主编码及匹配的可选 RTX。该策略不影响 WHIP 接收 HEVC、H.264 的 RED 协商或音频 RED。
- **多地址 TCP 拨号**　共享客户端按解析结果交错尝试 IPv4 和 IPv6，正常间隔 250 ms，失败后最短间隔 100 ms，参照 [RFC 8305 §5](https://www.rfc-editor.org/rfc/rfc8305.html#section-5)。YAMS 每次拨号最多保留 4 个在途连接。下个地址到期且已满时，保留各地址族最早的在途连接，释放其余连接中最早的一条。只有获胜的 TCP 连接继续 TLS 和业务请求。DNS、建连和握手共用原拨号期限。WHEP 服务端发起 offer 时，POST 和答复 PATCH 还受同一个信令期限约束。延长矩阵观察时间不会延长信令期限。
- **WHEP 选层**　`webrtc_layers.fixed` 与 `auto` 的 `started` 统计本地启动的选层操作，`confirmed` 统计服务端确认目标的应答，`video_delivered` 统计应答后有新组装的视频帧完成交付的次数。最后一项可能包含旧层视频。高级矩阵的 `SimulcastSwitch` 会同时等待低层确认后的新视频交付和统计端收到 160×96 关键帧，再请求高层。最后两个不同的关键帧尺寸必须依次为 160×96 和 320×192。普通拉流仍按命令行指定时间切层。选层应答的 `active_layer` 和 `switch_count` 来自流中心受理请求时的同一份快照。会话观测的 `media.target_layer` 表示请求的偏好，自动选层时为空。某层关键帧的所有主媒体分片进入发送队列后，才更新 `media.active_layer` 和 `media.layer_switches`。这些计数无法证明对端已解码。队列有积压时，这两组数据可以暂时不同。
- **WebRTC 报告**　按方向查看 `webrtc_tracks`、`webrtc_ice`、`webrtc_layers`、`webrtc_sync`。验证双轨时检查实际交付和同步依据。没有共同时间参考时，不能从首包到达差推断声画偏移。`webrtc_ice` 中的 `restarts_started`、`restarts`、`restarts_renominated`、`restarts_video_delivered` 依次记录本地启动、应用应答、新一代候选对提名以及此后新组装并交付视频的重启次数。高级 ICE 重启探针要求四项均有进展，观察时间至少覆盖 900 ms 触发延迟、一次连接超时和 1600 ms 媒体窗口。这些计数不能逐包证明流量已迁移到新端口。
- **WHIP 与 WHEP 的单一传输**　初始提议把 ICE 凭据、候选和 DTLS 参数放在 BUNDLE 的标记段。后续仅捆绑的媒体段带有 `a=bundle-only`，端口为零。回答只在选定的标记段写媒体级传输属性。两端根据组内顺序和实际接纳的媒体选择传输，媒体级凭据逐项覆盖会话默认值。WHEP 只选后续的音轨时，首段可保留非零端口并标记为 `a=inactive`，只承载共享传输。检查实际轨道时应结合方向、组内标记和交付的媒体，不能只看端口号。参见 [RFC 9143 §7.3](https://www.rfc-editor.org/rfc/rfc9143.html#section-7.3)、[§10](https://www.rfc-editor.org/rfc/rfc9143.html#section-10) 和 [RFC 9429 §5.2.1](https://www.rfc-editor.org/rfc/rfc9429.html#section-5.2.1)。
- **WHIP 与 WHEP 的 HTTP 条件**　YAMS 服务端在建会时返回强 `ETag`。添加候选时，客户端把当前标签连同双引号填入 `If-Match`。成功返回 `204`，无正文、无新标签。重启时用 `If-Match: *`（星号不加引号），同时更新用户名片段与密码。成功返回 `200`、新的强标签和 `application/trickle-ice-sdpfrag` 正文。后续候选使用新标签。请求缺少条件返回 `428`，失配返回 `412`，通配符不能用于增量候选。ICE PATCH 支持同一行或分行发送的标签列表，按 [RFC 9110 §5.2](https://www.rfc-editor.org/rfc/rfc9110.html#section-5.2) 合并。通配符不能和标签列表混用。为兼容已部署的对端，服务端也接受准确匹配当前代次的强标签发起重启。WebSocket 的 `ifMatch` 仍使用该接口自己的会话令牌语义。
- **滚动升级**　先升级服务端，再升级客户端。只接受当前强标签的旧服务端会拒绝新版客户端的通配符重启请求并返回 `412`。仅验证初次播放成功无法确认重启可用。
- **ICE 重启片段**　片段中的用户名片段和密码沿用本端最初的 SDP 作用域。读取时会话级属性仅提供默认值，片段缺省的字段保持缺省。请求和响应各自沿用本端最初声明的 `ice-options`、`ice-lite` 和 `ice-pacing`，未声明的属性保持缺省。单一 BUNDLE 传输只接受一个媒体段。若片段包含 MID，它必须匹配协商后的标记。两端会在更新凭据和候选之前拒绝额外的媒体段、重复的 MID 或同一作用域内的重复凭据。重启成功后，新候选集替换上一代候选。片段的占位 `m=` 行不改变音视频轨道或编码。参见 [RFC 9725 §4.3](https://www.rfc-editor.org/rfc/rfc9725.html#section-4.3)、[WHEP 草案第 5 版 §4.5](https://www.ietf.org/archive/id/draft-ietf-wish-whep-05.html#section-4.5) 和 [RFC 8840 §4.4](https://www.rfc-editor.org/rfc/rfc8840.html#section-4.4)。
- **ICE 重启与直连 UDP**　客户端换绑时从新端口做连通性检查。原路径仍有效时，WHIP 媒体和 RTCP 继续从已选端口发出，直到新候选对获提名。客户端最多保留上一组套接字 10 秒，重复换绑会淘汰更早的套接字。Full ICE 提前完成一次检查不会截断旧端口上的在途媒体。原端口已退役而新路径尚未就绪时，暂停推进发送。尚未写出的旧端口数据报不计入成功发送。
- **服务端收包交接**　已建立媒体的直连 UDP 路径换址后，服务端在本次重启起算的 10 秒期限内，允许上一个地址的 RTP 和 RTCP 进入同一会话的 SRTP 和 SRTCP 接收校验。返回路径使用当前选择。再次重启、地址改由其他会话使用或会话结束都会终止这段交接。这个时限是 YAMS 的实现选择，UDP 仍可能丢包。参见 [RFC 8445 §9](https://www.rfc-editor.org/rfc/rfc8445.html#section-9) 和 [RFC 9725 §4.3.3](https://www.rfc-editor.org/rfc/rfc9725.html#section-4.3.3)。
- **时间戳检查**　矩阵使用无 B 帧的合成源，按音频轨和视频层分别检查 PTS。回退会使验证失败，`first_video_pts_regression`、`first_audio_pts_regression` 记录首次回退前后的帧号和纳秒 PTS、DTS。帧号按媒体类型从 1 计数。普通拉流按需启用 `--check-monotonic-pts`，含 B 帧的文件在解码顺序下可能发生合法的 PTS 回退。
- **MoQ 报告**　直播推拉流的 `detail.moq` 与矩阵的 `publisher.moq`、`playback.moq` 记录关闭前的 `setup_progress`。从 `connecting` 到 `quic_connected` 只确认 QUIC 与 ALPN，WebTransport 还要等待 CONNECT。`transport_ready` 后才开始 MOQT 协商。订阅依次看 `setup_complete`、`catalog_received`、`subscribed`，推流看 `publish_ready`。主动停止先于会话创建时为 `before_session`，未取得报告时进度未知。收发字节包含握手、控制和关闭报文，`frames_delivered` 包含配置和元数据。检查实际媒体请看 `stats.video_frames` 与 `stats.audio_frames`。矩阵拉流时限包含建连和订阅。
- **MoQ 目录格式**　Rust 与 Studio 按 [MSF draft-02 §5](https://www.ietf.org/archive/id/draft-ietf-moq-msf-02.html#section-5) 交换目录，完整快照使用字符串 `"version":"draft-02"`。旧的数字版本和布尔式增量会被拒绝，升级时请同时更新推流端、服务端和拉流端。组内对象 0 是独立目录，之后按连续对象号应用带 `generatedAt` 的有序 `deltaUpdate` 数组。支持 `add`、`remove`、`clone`、`update`，整批通过后才替换目录。按命名空间和轨道名共同识别轨道，逐一检查授权。`initRef` 引用根目录的 `initDataList`。Rust 和 Studio 按声明从目录内联数据（`inline`）、轨道属性（`track-property`）或对象属性（`object-property`）读取初始化信息。源未提供可靠码率或帧率时，Rust 不会补造这些值，要求完整字段的第三方接收端可能拒绝这类目录。
- **MoQ 目录变更**　完整标记 `isComplete=true` 生效后，仍可修订已有轨道的码率等元数据。禁止新增轨道或恢复直播，即使同一增量随后撤销操作。相邻独立快照中的 `tracks` 和 `publishTracks` 都按完整轨道名检查，已结束的轨道不能恢复直播。改名或移除后再占用原名称会重建解码状态。仅把 `initRef` 改为同类型且同内容的别名时保留配置和推导时钟，属性编号 `0x0F` 与 `0x0f` 等价。Rust 客户端按更新后的媒体角色筛选订阅，Studio 也核对完整轨道名称和媒体角色，旧绑定的迟到数据不能用于新轨道。
- **MoQ 轨道分组**　`renderGroup` 和 `altGroup` 使用独立的编号空间。Rust 的 `MsfGroupId` 与 Studio 均接受 −9007199254740991 至 9007199254740991 的整数。每个组的直播轨道须使用相同的 [目标延迟或缓冲参数](https://www.ietf.org/archive/id/draft-ietf-moq-msf-02.html#section-5.2.9)，只比较 `buffers` 中的 `target`、`min` 和 `max`。同一 `altGroup` 内所有轨道的 [可访问窗口](https://www.ietf.org/archive/id/draft-ietf-moq-msf-02.html#section-5.2.45) `accessibleWindowTime` 也须一致。可在同一批增量中依次修改多条轨道，整批校验通过后生效。
- **MoQ 播放时间**　建议给每个 LOC 媒体对象发送时间戳。Studio 只为同轨、同组、对象号连续且已知起点的普通单流 Opus 推算下一时间，帧数和包长按 [RFC 6716 §3](https://www.rfc-editor.org/rfc/rfc6716.html#section-3) 检查。换组、对象缺口、时基或有效配置改变后需重新提供时间戳。AAC、视频及多流 Opus 也请显式提供时间戳。无法确定时间时播放器报告错误，显式零时间戳有效。
- **MoQ 互通范围**　会话内历史 FETCH 的解码状态按请求独立，历史音频不会修改直播推算时钟。按 [MOQT draft-23 §3.4](https://www.ietf.org/archive/id/draft-ietf-moq-transport-23.html#section-3.4) 使用 `FILL_PARAMETERS` 在订阅或 `REQUEST_UPDATE` 上请求补取。需要单独指定轨道和位置范围时使用独立 FETCH。YAMS 双端测试只验证所列组合，第三方互通仍取决于版本、属性和会话能力。
- **MoQ 跨组交付**　[MOQT draft-23 §2.3.1](https://www.ietf.org/archive/id/draft-ietf-moq-transport-23.html#section-2.3.1) 允许不同组乱序到达。单一接收者的升序直播媒体订阅收到标记为 FIN 结束整组、子组编号模式为零的数据流时，如果已看到同轨较早的这类组且它尚未结束，接收端暂存新组，等待前组 FIN 或 RESET。不会等待从未见过的组号。共享数据流、独立 FETCH 和不透明转发不参与此等待。从首条完整记录到达起，每组最多等待 40 ms。会话内最多等待 16 条流，合计缓冲容量上限为 4 MiB。处理本轮已就绪的输入后，按组号放行到同轨已到期的最后一组。超出容量时释放触发限制的轨道。发送端优先调度升序订阅中可写的较早音频组。这些限制是 YAMS 本地调度策略。
- **MoQ 迟到对象**　客户端升序订阅与服务端直播接收共用逐轨顺序检查。目录到达后按位置回放先前缓存的同轨升序对象。新组媒体解包成功后，迟到的旧组对象不能覆盖解码配置或下一帧的推算时钟。客户端直播丢弃这些对象并记录 `late_objects`，`first_late_object` 给出首次迟到的轨道类型、别名、位置与已交付的新组号。有序录制返回 `moq.late_group`。矩阵中发生这类丢弃会使验证失败。此规则不用于历史 FETCH、降序订阅或同组视频帧排序。
- **TURN 释放**　驱动会话的同时等待 `TurnClientHandle::deallocate()`。匹配的释放回执返回 `Confirmed`，服务端报告分配已不存在时返回 `AlreadyAbsent`。超时或断连应保留错误，不能据此推断服务端已释放。

普通 WHIP 输出根据实际配置和样本探测轨道。元数据只能提供线索。收到首个样本后，伴随轨道的探测窗口最长为 40 毫秒，按实际投递时间计算。同一文件用 `--pace asap` 和 `--pace realtime` 可能得到不同结果。

如果单轨协商后才收到另一轨道的配置或样本，`push` 和 `pipe` 会报告 `webrtc.whip_tracks_changed`，在关停期限内等待 WHIP DELETE 完成，并以状态码 1 退出。命令不会自动重连或重放输入。`pipe` 同时停止其他输出，丢弃本次暂存的录制文件，保留已有文件。需要持续转推和重新协商时，使用[常驻 Relay](design/12-stream-relay-and-clustering.md)。

<a id="analyzer"></a>

### 2.9 YAMS Analyzer 文件、直播与诊断报告

桌面端 `yams-analyzer` 和命令行 `yams-probe` 共用分析能力。选择「打开文件…」或「连接直播…」即可开始，不需要本机运行 YAMS Server。[产品短片与中英文界面](https://yams.zhuwenq.cc/#analyzer)使用 macOS 上的 [v0.1.0-alpha.2](https://github.com/Leonezz/media-server/releases/tag/v0.1.0-alpha.2) 实机录屏。

#### 用一段实拍 MP4 复现短片

下载 [train-passage.mp4](../landing/media/analyzer/train-passage.mp4?raw=1)（7.1 MiB），用桌面版打开。下列记录号、时间戳和字节偏移只适用于这份文件。重新封装或转码后，请按新文件的索引定位。

- 样片取自 [Benoît Prieur 拍摄的列车视频](https://commons.wikimedia.org/wiki/File:Passage_d%27un_train_%C3%A0_Saint-Maurice-de-Beynost.webm)（[CC0 1.0](https://creativecommons.org/publicdomain/zero/1.0/)）。从原片第 11 秒起截取并转码为 12.012 秒的 MP4，保留现场声。
- 概览可见 H.264 视频（1280 × 720，30000/1001 fps）和 AAC-LC 立体声（48 kHz）。927 条记录包括 360 个视频样本、565 个音频样本和 2 条配置记录。记录号在音视频轨道之间共用。
- 以下使用默认单键快捷键。退出输入框后按 **G**，选择按记录定位，输入 **453** 回车。macOS 也可用 **⌘G**。按 **1** 可随时回到概览。

**从像素找到参考帧。** 按 **4** 查看视频，打开「引用图」和「对照参考帧」，选中 **#451**。在左侧画面锁定坐标 `(326, 325)`，可见该块的 L1 运动矢量为 `(+30.75, −4.75)` 像素，指向右侧画面中的 `(356.75, 320.25)`。运动矢量指向预测来源。解码器还可能叠加另一方向的预测和残差。

[![当前帧 #453 与参考帧 #451 的挡风玻璃对照](../landing/media/analyzer/zh/preview.webp)](../landing/media/analyzer/zh/reference.webp)

#451 的 **73.8%** 表示 #453 的 921,600 个可见亮度采样位置中，有 680,448 个在预测时使用了这张参考图。双向预测可同时使用 L0 和 L1，两张图的覆盖率相加可能超过 100%。语法中的候选列表能说明解码器可以选哪些图，实际使用情况来自解码结果。

| 接着检查 | 操作 | 在这份文件里能确认什么 |
| --- | --- | --- |
| [时序](../landing/media/analyzer/zh/timing.webp) | 按 **2**，打开 PTS 图，跟随连接解码位置和显示位置的线 | #451 的 DTS 为 5839.166 ms，早于 #453 的 5872.533 ms。#451 的 PTS 为 5939.266 ms，比 #453 晚约 66.7 ms。这是正常的 B 帧重排 |
| [码流](../landing/media/analyzer/zh/bitstream.webp) | 按 **3**，按 **J** 跳到文件偏移 `0x2E7BEB`。在 `slice_header` 下点选 `slice_type` | 原字节为 `9E`。从最高位起跳过 1 位，后面 5 位为 `00111`，按无符号 Exp-Golomb 解出 6，即 B 切片。同一字节可能容纳多个字段 |
| [音频](../landing/media/analyzer/zh/audio.webp) | 从 #453 按 **5**，在波形上拖选约 5.33–8.00 秒，按空格试听 | 对应时刻落在音频记录 #452。波形、时频图和选区共用时间轴，可把听到的声音和画面对照 |
| [导出](../landing/media/analyzer/zh/export.webp) | 在时序视图拖选一段，点「导出」（macOS **⌘E**），输入起止记录 428 和 570，选择音视频两轨 | 起止记录均包含在内。默认向前对齐到关键帧 #310，实际范围是 #310–#570，共 261 条记录。检查范围后另存为 MP4，保留原始编码 |

**在脚本里复查。** 把 `yams-probe` 和样片放在同一目录，在没有同名输出文件的目录中运行。

```bash
./yams-probe doctor train-passage.mp4 --format json
./yams-probe inspect train-passage.mp4 --frame 453
./yams-probe extract train-passage.mp4 --start 428 --end 570 --output train-clip.mp4
./yams-probe doctor train-clip.mp4 --format json
```

原片的报告有 6 个关键帧，错误和警告均为 0。第二条命令沿 MP4 样本、AVCC、NAL 单元展开到 `slice_type: 6 (B)`。导出的片段重新建立索引，包含 102 个视频样本、159 个音频样本和 2 条配置记录。若改为精确起点，开头的帧可能缺少解码所需的参考图。只需分享诊断结论时，可导出报告（macOS **⇧⌘E**），选择 Markdown 或 JSON。

#### 在终端交互分析

命令行打包流程同时开启 `tui` 和 `deep-analysis`，旧版本可用 `yams-probe --help` 检查是否有 `tui`。从源码构建时可单独开启 `tui`。标准输入和标准输出都需要连接到支持光标移动的终端。设置 `NO_COLOR=1` 可用粗边框和反显区分焦点、选中项。

```bash
cargo build -p analyzer-cli --features tui,deep-analysis
./target/debug/yams-probe tui --demo
./target/debug/yams-probe tui landing/media/analyzer/train-passage.mp4 --record 453 --view timing
./target/debug/yams-probe tui media.m4s --init init.mp4
```

打开示例后按 `i` 浏览问题。上下键只预选，按 `Enter` 提交，再按一次跟到关联记录。`Backspace` 返回，`F` 前进。输入 `g`、`#11`、`Enter` 可直接检查损坏的记录。按 `2` 进入时序，`t` 切换时钟，记录行保持源顺序。

| 操作 | 按键 |
| --- | --- |
| 切换概览、时序、码流、视频、音频 | `1`、`2`、`3`、`4`、`5` |
| 轮换焦点，放大或还原当前面板 | `Tab`、`Shift-Tab`，`f` |
| 在记录、包、传输、信令和问题间切换 | 在左栏按 `←`、`→` |
| 定位记录、轨道上的 PTS 或其他对象 | `g` 后输入 `#453`、`5872ms`、`packet:2`、`transport:1`、`signal:0` 或 `issue:0` |
| 高亮或筛选 | `:` 输入 `frame.type == "key"` 默认高亮，`h` 切换为只显示命中，`n`、`N` 遍历命中。提交空输入清除 |
| 步进记录、关键帧、问题 | `[`、`]`，`(`、`)`，`{`、`}` |
| 标记位置、跳到下一个标记 | `m`、`M` |
| 打开本地文件、切换标签、关闭多余标签 | `o`、`T`、`x` |
| 对比两个来源、切换对齐时钟、交换两边 | `C` 进入对比，`Tab` 选择 B，`t` 换时钟，`x` 交换，`Esc` 退出 |
| 设定范围起点、终点和清空范围 | `I`、`O`、`R` |
| 导出选区、保存诊断报告 | `e`、`D` |
| 查看可复现的 CLI 命令或分析计划 | `y`，有计划时按 `Tab` 切换 |
| 搜索操作、查看帮助、取消、退出 | `/`、`?`、`Esc`、`q` |

宽度低于 120 列时保留两个面板，低于 80 列时只显示当前面板。大文件索引时可浏览已发布的前缀，按 `Esc` 中止索引后会保留部分数据标识。

在火车样片的 #453 按 `3` 打开语法树。`,`、`.` 切换封装与编码层，`<`、`>` 切换同层对象。方向键折叠、展开，`Enter` 打开分支或附件，`a` 轮换同一节点的附件，`u` 返回外层，`w` 标记字段。按 `Tab` 进入字节面板，空格切换按位移动。按 `b` 可在有对应关系时切换媒体与线上字节。

用 `g` 输入字段名或路径可查找当前层中的字段。十六进制地址按当前字节面板的坐标解释，`0x2E7BEB.1` 表示该字节的第 1 位，位序来自当前语法。启用 `--features tui,deep-analysis` 后，支持上下文解析的分支可以按需读取。离开请求的字段会取消过期的深读结果。

例如在 #453 输入 `0x2E84BA.7`，可从原始位定位到 `macroblock[1620].mb_type.cabac_bin[0]`。此操作需要从可解码的起点回放参考帧，建议使用 `--release` 构建。读取时可以继续浏览，或在语法树、字节面板按 `Enter` 取消。树上标为 `omitted` 的条目没有在本页展开。

**查看重建数据。** 使用包含解码器的构建。普通 `tui` 构建仍可检查记录和语法，缺少解码器时会显示原因。

```bash
cargo build --release -p analyzer-cli --features tui,deep-analysis
./target/release/yams-probe tui landing/media/analyzer/train-passage.mp4 --record 453 --view video
./target/release/yams-probe tui --demo --record 8 --view audio
```

- 视频面板用 `g` 输入 `pixel:326,325`，按方向键逐点移动，`c` 回到中心，`p` 切换分量。字符预览按原始位深映射灰阶，光标处显示原始分量值。按 `r` 请求重建证据和预测过程，再按一次取消或收起。按 `s` 可沿有效来源回到语法树，没有位范围时只定位到编码单元或记录。
- 用 `Tab` 进入参考图面板，左右换切片，上下选参考项。第一次 `Enter` 选中配对，再按一次跟到参考图。候选列表和实际使用量分别显示，缺少观测时保留未知状态。
- 音频面板用 `g` 输入 `sample:912,0`，定位到当前记录中通道 0 的第 912 号采样。左右移动，切换通道用上下键。`w` 切换波形和频谱，`+`、`-` 缩放窗口。详情面板用左右键选择来源，`Enter` 追到对应的编码字段。音频记录可能依赖之前的编码数据。

定位的坐标都从 0 开始。视频与音频间切换时按可用的媒体时间对齐，保留源记录编号。有解码损伤时，界面区分尽力恢复的预览和可复核的重建数据。

**对比两份输入。** 用 `o` 打开另一份本地录制，按 `C`。A 是当前标签，B 按两边都可用的 PTS、DTS、到达时间或记录序号对齐。按左右键移动 A，显示的差值按 B 减 A 计算。找不到匹配时，B 侧旧记录不参与对比。语法字段仅比较已读取且路径唯一的数值和布尔值，树很大时只检查选中的字段。

**保存片段与报告。** 在起点按 `I`，移到终点后按 `O`。范围按源记录序号计算，包含两端。按 `e` 输入新文件名，查看标记区间、关键帧调整后的实际区间和警告。比如内置示例的 #5 到 #9 会从 #3 开始输出。按 `D` 可保存当前快照的完整诊断报告，使用 `.json` 或 `.md`。两种导出都要先完整显示预览，再按 `Enter` 确认。确认前可按 `Esc` 取消，已有文件不会被替换。

**复现当前选择。** 在本地录制或内置示例中按 `y`，查看当前已确认选择对应的命令。可以用 `Tab` 切到 v1 JSON 计划，按预览里的 `run` 命令在相同输入上执行。按 `Esc` 返回，按 `Enter` 退出并打印当前文本，工具不会执行该命令。选区只生成导出预演。不能精确还原时，请查看预览中的范围说明。直播地址和未完成索引的输入不能直接生成复现命令。

**检查直播。** 将文件名换成 URL。HTTP(S) 需要用 `--protocol` 指明协议。协议选择、[交付策略](#跟踪直播与分析最终快照)、MoQ 证书、`--strip-transport` 和采集上限与 `capture` 共用。

```bash
./target/debug/yams-probe tui "$STREAM_URL" --protocol httpflv --view timing --max-records 5000
./target/debug/yams-probe tui "$RTSP_URL" --delivery live
```

- `L` 在跟随最新记录（FOLLOW）与固定当前选择（PINNED）之间切换。预选其他行时自动固定位置，新记录仍会追加到列表。
- `P` 冻结或恢复界面更新（FROZEN）。采集继续，仍受字节和记录上限约束。
- `S` 停止采集。等到 SNAPSHOT 后可继续查看最后的数据。发生中断或达到上限时，仍能使用的前缀标有 `partial`。没有可用媒体的连接失败会报告错误。

直播不接受 `--init` 和 `--record`。按 `D` 保存的报告以协议命名来源，例如 `HTTP-FLV capture`，采集结束后也不会把主机和端口写入来源名。退出或关闭直播标签时会停止采集。仅用于自动化的定时采集请用 `capture --duration`。

#### 从命令行查询索引

先用 `capabilities` 查看当前构建的文件读取器、本地清单、直播协议和编码分析器。加文件名可以检查具体轨道的索引、预览限制和选中记录。`info` 的统计范围是整份输入，`--track` 只筛选轨道列表。轨道和记录编号从 0 开始，`--record`（也接受 `--frame`）使用全局记录号，`--sub-unit` 是记录内序号。`source_track_id` 仅表示容器里的编号。

```bash
./yams-probe capabilities --format json
./yams-probe capabilities train-passage.mp4 --record 453
./yams-probe info train-passage.mp4 --verbose
./yams-probe query fields
./yams-probe query records train-passage.mp4 --where 'frame.type == "key"' --select frame.pts,frame.size --format ndjson
./yams-probe query timing train-passage.mp4 --track 0 --from 5s --to 6s --clock pts
./yams-probe query records train-passage.mp4 --record 453 --select 'syntax.unit[0].nal_unit_type,syntax.slice_header.slice_type' --format json
./yams-probe query issues --demo --code DTS_ROLLBACK
```

按编码或具体输入运行 `capabilities` 时，终端只显示相关编码。JSON 保留读取器和协议清单，按以下范围列出能力。

| 范围 | 如何解释 |
| --- | --- |
| `data.protocols` | 采集驱动支持的选项。`live_delivery` 表示可选 `--delivery live`。`request_keyframe` 表示支持请求关键帧，实际生效还取决于会话和对端 |
| `data.codecs` | 当前构建安装的分析器、解码器和语法检查器。视频参考列表和参考槽对应不同的查询方式。检查 `motion_model` 和 `max_trace_depth` |
| `data.tracks` | 当前输入的轨道是否已建立媒体索引，以及封装和配置是否允许预览或语法检查。容器可提供 `capabilities.reason` |
| `data.record` | 本条记录是否是可解码的媒体，是否有参考列表和可深读单元，是否已损坏或受前序损坏影响。配置记录仍可查看基本语法 |

`available` 表示具备尝试条件。用 `doctor --decode` 验证实际解码结果。`not_built` 表示构建未启用解码支持，`not_implemented` 表示缺少对应实现，`not_applicable` 表示该操作对当前对象不适用。`missing_prerequisite` 表示缺少已索引的样本或可供深读的单元，`unsupported_configuration` 表示当前轨道配置受限。

| `query` 对象 | 可查内容 |
| --- | --- |
| `tracks`、`records`、`configs`、`units` | 轨道、记录、配置代次和编码单元。`records` 的 `--where` 与 `--select` 共用桌面端字段注册表。动态语法路径有歧义时用 `syntax.unit[N].字段` 限定。跨页重组的编码单元用 `source_ranges` 列出各段字节，`range` 为 `null` |
| `parameter-changes` | AVC、HEVC 参数表按处理顺序给出的安装、重复、拒绝、忽略和失效结果。`change.ordinal` 通常是原始列表中的零基位置。RTP 中没有对应物理单元的变更使用本条记录内的提交序号。`phase` 区分配置、描述、单个带内 NAL、当前图像之前的批次和延后到后续样本的批次 |
| `parameters` | 已安装的参数集及使用次数。`--declared-by 记录编号` 按声明列出使用它的完整图像中的切片，另加 `--record` 可限定使用者。`query units` 的 `activation` 给出成功成图的切片依赖。仅完成局部解析时给出 `selection`，不会计入反查 |
| `framing` | FLV、Matroska 和 MP4 中 AVC、HEVC 样本的长度字段宽度、配置来源和读取结果。用 `--declared-by` 反查配置记录的使用者，或用 `--description 包编号,轨道编号,条目序号` 反查 MP4 样本描述。条目序号从 1 开始 |
| `packets`、`transport`、`signaling` | 包与记录的关联、传输及信令元数据。传输事件使用独立编号。查询不输出报文正文 |
| `signaling` 中的 `rtp_negotiation` | RTSP、WHEP 接收方收到的远端 SDP 的协商编号。描述中的候选项未必会安装。发送的本地 SDP 和局部更新不会冒充该描述 |
| `transport` 中的 `rtp_track` 和 `rtp_binding` | 接收轨安装后才有 `rtp_track`。它记录媒体段、主 PT、实际编码、时钟率和可选 RTX 映射。媒体段、格式项及属性位置从 0 开始，静态映射没有 `rtpmap` 属性位置。用 `--negotiation N` 查该次协商的配置与接收决策，可再加 `--track-key K` 限定接收轨。轨道键可为 0，与分析器轨道编号、SSRC、窗口代次独立。查询计划中对应参数为 `negotiation`、`track_key`，不能同时按队列帧号查询 |
| `transport` 中的 `rtp` | RTSP、WHEP 采集按输入单元 `unit` 记录序号跳跃、RTX 解封装和重排窗口的接纳结果。`packet_id` 指向原始输入包。RTSP 在同一次拉流中从 UDP 回退到 TCP 时继续分配输入编号，重新建立轨道和接收窗口。WebRTC 直连 UDP 的本地端口按接收或选定发送的套接字记录，通配绑定保留未指定的 IP。发送方向的采集事件不能代替底层写入确认。`retired_source` 表示旧来源，`auxiliary_rejected` 表示填充、修复或电话事件包不符合当前接收窗口的条件。`ingest_failed` 表示接收处理出错，未得到接纳结果。`repaired_gap` 只表示缺口检测器的结果，实际参与组帧的记录见 `records` |
| `transport` 中的 `live_queue` | RTSP、WHEP 的 Live 交付记录触发操作 `trigger` 和实际效果 `effect`。例如帧 22 触发帧数上限时，`trigger.frame_seq` 为 22，受影响的 `effect.frame` 可为 11。若在接收新帧时发现恢复超时，`offer` 保留该帧号。定时器触发的 `deadline` 没有输入帧。`header_scheduled` 与 `trimmed` 记录队列槽位变化，同一配置头可在一次操作内移除后重新排入，不能据此统计实际丢帧或重播次数。配置重放沿用原帧号，提交编号单独分配。使用 Live 策略的 `yam_client --tap-out` 记录对应的 `LiveQueue` 事件。分析器内置采集默认使用 Ordered，未采集到决定时无法判定裁剪原因 |
| `transport` 中的 `delivery` | RTSP、WHEP 拉流以 `frame_seq` 关联帧来源和交付。每次 `submitted` 有独立 `submission`，与对应的 `flushed`、`flush_failed`、`flush_timed_out` 或 `flush_cancelled` 共用编号。`records` 的 `delivery_events` 可反查采集端实际接收的提交和刷新。仅 `offered` 不能证明已发送，仅 `submitted` 不能证明已刷新，`flushed` 只确认本地接收端 |
| `pictures`、`displays` | 分别按重建和显示顺序列出，保留隐藏图像和重显示来源。需要轨道提供显示索引，例如 VP9 超帧。H.264 的参考关系可通过 `inspect` 查看 |
| `gops`、`timing`、`issues` | 视频 GOP、时间轴与诊断事件。时间窗口命中任一成员就返回整组 GOP。到达时钟只使用真实采集时间，记录取最早关联包 |

`query transport --queue-frame-seq 11` 只查与本次交付驱动输入序号 11 相关的队列决定，即使该帧从未送达、没有分析记录编号也可查询。`queue_role` 给出它在每条决定中的角色。`trigger` 表示触发操作，`subject` 表示受到影响，两者相同时只返回一行 `trigger_and_subject`。在[直播分析计划](#跟踪直播与分析最终快照)中使用 `queue_frame_seq`。筛选发生在分页之前，不能与 `--record` 等媒体筛选条件合用。

`--records 100..200` 与 `--from 5s --to 6s` 均左闭右开。时间单位有 `s`、`ms` 和 `us`，默认按 PTS 筛选，也可选 `dts` 或 `arrival`。`frame.pts` 等注册字段沿用毫秒，`timing` 同时保留微秒和索引提供的时基。缺失时间用 `null` 表示。分页默认 100 行，最多 10000 行。将 `data.next_cursor` 传给同一输入和筛选条件的 `--cursor`，直到其为 `null`。

`info`、`capabilities` 和 `query` 接受 `--format text|json|ndjson`。JSON 包含版本化的 `schema`、`status`、`source`、`selection`、`data`、`coverage` 和 `diagnostics`。分页 NDJSON 每项一个 `row` 事件，以 `end` 事件结束。字段缺失、有歧义或文本受保护时，按行返回 `field_status` 和部分结果。分页本身不算缺失。

默认成功退出码为 0，输入读取或分析失败为 1，参数错误为 2。`doctor --fail-on warning|error` 写完原格式报告后，命中阈值返回 3。请求的能力不可用返回 4，`--require-complete` 遇到部分结果时写完报告返回 5。

要核对动态 PT，先在同一份采集的查询计划里读取 `query.signaling` 和 `query.transport`。每条已知协商编号的接收决策都可通过 `rtp_binding.configuration` 追到配置的传输事件，通过 `rtp_binding.remote_sdp` 追到信令。仅当 `state` 为 `unique` 时才有唯一的 `id`。`missing` 表示快照中没有定义，`conflict` 表示同一身份有多个声明。决策缺少协商编号时整个绑定为 `null`。不同采集中的编号不能拼接使用。

`inspect --path` 只筛选显示的字段，完整性仍按所选语法树判断。例如，Enhanced FLV 多轨视频的 `track[i].track_data.composition_time` 保留各轨自己的 24 位偏移。只要树中还有未展开的非空轨道载荷，报告就会包含 `opaque_payload`，即使所选偏移已完整读取。未选定轨道时，这些偏移不会绑定到整条记录的时钟。

#### 从原始位定位到编码语法

```bash
./yams-probe inspect train-passage.mp4 --offset 0x2E7BEB --bit 1 --format json
./yams-probe inspect train-passage.mp4 --record 453 --layer all --path slice_header.slice_type --format json
./yams-probe inspect train-passage.mp4 --record 453 --layer unit --byte 1 --bit 1 --format json
./yams-probe inspect train-passage.mp4 --track 0 --time 5872.533ms --layer frame --depth 2
./yams-probe inspect train-passage.mp4 --record 453 --layer all --deep --path 'macroblock[1620]' --depth 0 --format json
```

前三条可交叉核对同一字段。首条从媒体源反查，第二条同时给出样本和单元内的路径，第三条使用单元内坐标。`span.bits` 是树内位范围，`span.media_bits` 只用于连续映射到媒体源的树。两者均为左闭右开。比特序见 `span.order`，`effective_bits` 排除转义字节。重组数据保留各段 `source_ranges`，转换后的附件以 `tree`、`node` 和 `index` 关联父字段，独立计数。

- `--layer` 支持从 0 开始的层号、`container`、`transport`、`frame`、`config`、`unit`、`signaling` 和 `all`。按名称或 `all` 可列出同层兄弟节点。`--path` 匹配完整路径或后缀并包含子树，可用 `--depth 0` 仅看匹配字段。`--expand` 可重复指定省略的 MP4 表项。结构化输出默认每页 1000 个节点，使用 `--limit` 和 `--cursor` 翻页。
- 入口可选 `--record`、`--packet`、`--transport`、`--signaling`、`--issue`、`--picture`、`--display`、`--track`，或按 `--time` 在单条轨道上找最近的记录。`--byte` 相对单层，`--offset` 默认相对媒体源，实录收发流可指定 `--domain rx|tx`，单层局部坐标可用 `--domain local`。
- 仓库的命令行打包流程启用深度分析。旧版本请先检查可用命令。源码构建时使用 `cargo build --release -p analyzer-cli --features deep-analysis` 启用解码器。用 `capabilities` 查构建能力，再运行 `./target/release/yams-probe inspect landing/media/analyzer/train-passage.mp4 --record 453 --layer all --deep --format json`。深读需要从有效配置和参考图像恢复状态。按字节重新定位可载入对应的算术编码页。一次请求至多检查 128 个层内对象，执行 32 次单元读取，达到限制后保留已取得的字段和覆盖信息。
- 查询算术编码分区时，`--deep --path` 可通过首个语法页上同类分组的定义重读指定编号。上例的宏块 1620 包含像素 (326, 325)，样本层与单元层的 `media_bits` 均为 `[24389079, 24389097)`。将路径改为 `macroblock[1620].mb_origin_y` 可取到值 320。用单引号保护方括号，避免 Shell 展开。
- `--cursor` 只对已载入的节点翻页。算术编码的折叠范围按符号计数，无法直接当作宏块序号。显式指定字节时优先定位该字节。若其他范围仍被折叠，即使找到目标，整棵树的 `coverage.complete` 仍为 `false`。按 `coverage.matched_nodes` 检查命中数。`compare fields --deep` 和计划中的 `inspect` 也遵循这套规则。

#### 从诊断核对原始字段和生效配置

```bash
./yams-probe query issues --demo --record 11 --format json
./yams-probe inspect --demo --record 11 --layer frame --path nalu_length --explain --format json
./yams-probe query framing --demo --record 1 --format json
./yams-probe query framing --demo --declared-by 1 --limit 5 --format json
./yams-probe query units train-passage.mp4 --record 453 --format json
./yams-probe query parameter-changes train-passage.mp4 --record 0 --format json
./yams-probe query parameters train-passage.mp4 --declared-by 0 --record 453 --format json
./yams-probe query durations sample.m4s --limit 10 --format json
```

原始样片的记录 #453 使用记录 #0 安装的 PPS 0 和 SPS 0。在 `query units` 里找到这两个声明，在 `parameter-changes` 里核对它们各自在 `avcC` 中的位置，最后用 `--declared-by` 反查同一切片。同一编号被改写后，旧切片仍指向旧版本。MP4 中同时切换样本描述和更新参数集时，`query configs` 的 `source_ranges` 分别列出新描述中的解码记录和参与更新的 NAL。尾部参数在后续样本生效时，来源仍指向原样本。

独立带内 NAL 的头部损坏时，如果仍可识别为 SPS、PPS 或 VPS，`parameter-changes` 保留原单元和 `rejected`，无法确认的参数编号为 `null`。MP4 按整个样本提交。样本被拒绝时保留可检查的语法和诊断，丢弃该样本的试算变更。

在 MPEG-TS 中，AVC 和 HEVC 的参数集可以独占一个 PES。本地文件中的独立参数有自己的记录，可以从 `query parameter-changes` 追溯到原始包，不计作带时间戳的图像。合成配置只关联实际进入该配置的参数。直播采集在下一张图像交付时带回之前的独立参数。HLS 跳过重叠的图像时，已生效的参数更新仍能追溯到原分段，跳过的图像不计入样本数。采集结束前尚未等到图像的尾部更新可能没有进入快照。

**追溯 RTSP 和 WHEP 的 AVC、HEVC 参数集。** 从 `query units` 的 `activation` 找到声明记录，再用 `query parameters` 和 `query parameter-changes` 核对安装和变更来源。`rtp_parameter_source.kind` 的取值见下表。

| 取值 | 能确认的来源 |
| --- | --- |
| `negotiated` | SDP 中声明的参数 |
| `packets` | `packets` 按组装顺序列出已关联的包编号，可与 `query packets` 对照。`packet_nal` 是聚合包内从 0 开始的 NAL 序号，单个 NAL 和分片均为 0。`incomplete` 表示包来源是否有缺口 |
| `before_gap` | 来自缺口之前的缓存。恢复时沿用该值不代表再次收到声明 |
| `no_unique_packet` | 观察到修复，无法唯一定位原始数据报 |
| `not_captured` | 缺少所需的观测，或采集时已省略 |

`query records` 的默认行和 `query configs` 中的 `rtp_parameter_record` 保留接收端的参数快照。检查 `delivery.state`。`awaiting` 表示仍在等待来源。`observed` 的 `delivery.incomplete` 标记该条记录的参数证据是否有缺口，`null` 表示无参数时间线可供判断。`replay` 通过 `delivery.original` 指向原记录，重放配置不会重复安装参数。

默认的 `query records` 仅对本页实际返回的 RTP 参数记录检查完整性，统计见 `coverage.rtp_parameter_records`。等待来源、证据有缺口、缺少时间线或无法定位原始观测时，报告标记为 `partial`，加 `--require-complete` 时退出码为 5。重放记录沿用原观测的完整性。`--select` 只检查投影的字段，筛选掉的记录与其他页不会改变这一页的结果。

`commits` 给出接收端的左闭右开提交区间，`clipped` 表示有提交未保留。`selected_after` 是选定解码配置之前已处理的决定数，0 表示采用上一批的尾部，`null` 表示延续原选择。`query parameter-changes` 中的 `change.rtp_commit` 是本条记录内从 0 开始的提交序号。对应的 `rtp_commit.sample_ordinal`、`rtp_commit.config_ordinal` 分别保留样本和配置里的位置，二者都可能为空。

`coverage.parameters` 统计整份快照的缺口，独立于分页。

- `uninterpreted_samples` 统计实际选用了无法解释的 AVC 或 HEVC 描述的 MP4 样本，例如原始格式为 `avc1` 的加密样本。未使用的描述不计入。如果不支持的必需样本组阻止了整轨或后续分片的样本定位，只有该轨的所有描述都明确属于 AVC 或 HEVC 时，才计入受阻的样本数。该值大于零时，`parameters`、`parameter-changes`、`units` 和 `configs` 都会报告覆盖不完整。
- `unobserved_parameter_records` 统计参数历史有缺口或仍在等待来源的记录数。直播中已交付的图像和配置可能尚未分配记录 ID，此时计数会增加，`first_unobserved_record` 只标出已有 ID 的最早受影响记录，可能为 `null`。来源补齐后，新快照的等待计数相应减少。已记录的 `rejected` 不计入缺口。
- `omitted_changes` 和 `omitted_selections` 是因预算省略的观察次数，`first_omitted_change` 和 `first_omitted_selection` 分别标出最早受影响的记录和单元。
- `parameters --declared-by` 始终保留已确认的使用者。从首次发现缺口或省略变更的记录起，即便未查到声明，查询也会返回部分结果。超出快照范围的记录编号仍会报参数错误。
- 采集不完整、缺少参数来源或图像重建关系不完整时，`parameters` 的 `users` 为 `null`，`known_users` 只计已确认的切片。查询变更和配置来源仅要求变更历史完整。可用 `--require-complete` 让证据不完整的查询返回退出码 5。

`inspect --explain` 为当前页的每个字段返回定义标识、说明、匹配的值表条目和可用的标准版次与条款。`explanation.value_domain` 来自语法定义。`Code` 表示规范码值，`Numeric` 表示数值或计数，`Opaque` 表示本层保留的原始内容，`Negotiated` 表示含义可能由会话协商决定。比如 RTP 载荷类型即使命中静态表，也不能仅凭表项断定本次会话的编码。定义未标注类别时该项为 `null`。不同语法里的同名字段有独立标识。标准引用说明定义的出处，执行了哪些检查以实际诊断为准。自由文本值保持脱敏。桌面端与终端选中字段时使用相同的定义。

- 在第一条结果中取 `issue` 编号，用 `inspect --demo --issue 编号 --explain --format json` 查看对应的 `data.evidence`。记录 #11 的两条诊断各有依据。时间戳检查使用同轨的 #9 和 #11，视频 DTS 从 99 ms 回退到 90 ms。长度检查使用记录 #1 的配置、当前记录边界和长度前缀。两者都无法单独证明网络丢包或解码画面受损。
- `fields` 列出检查直接引用的字段。成功定位时，`occurrence.media_bits` 是媒体源上的半开位区间。无法唯一定位时标明 `unavailable` 或 `ambiguous`，并将检查标记为 `partial`。`input_records` 按记录号列出本次核对的媒体区间及 SHA-256，范围仅限这些记录。进程内的 `source.snapshot` 标识同一来源的一次发布，跨进程核对还需比较内容和位置。
- 视频合成偏移的 `explanation.clock` 只关联读取器实际采用的字段。增强型 FLV 多轨标签尚未选定具体轨道时，仍可查看各字段的定义和偏移量。
- 在长度字段或载荷上查看 `explanation.length_bound`，可取得同一棵语法树内两端的节点、位区间和状态。即使另一端在当前结果页之外，也可以核对它。`short_by` 表示当前边界内缺少的字节数，子解析器尚未运行。`consumed` 表示子解析器实际读取的字节数，读取量小于声明长度时仍须查看载荷的状态。只有保留了完整关系的读取才有这一项。
- FLV 音频的 DTS 回退检查会在 `data.evidence.clock_adjustments` 中列出影响时间的额外输入。若一个标签内有多个音频帧，`sample_offset` 提供前序帧的媒体字节范围、累计采样数、采样率和实际纳秒偏移。例如 22 ms 的标签中，第二帧之前已有 1,152 个 48 kHz 采样，其 DTS 为 46 ms。增强型标签的 `modifier_ns` 保留显式零值，原始修饰字段可在 `fields` 中核对。
- `framing.binding` 记录读取器实际采用的宽度，`declared` 指向生效记录，`fallback` 表示读取器默认值。相同宽度的重复声明有独立记录。FLV 拒绝新配置后，沿用值会保留 `last_rejection`。Matroska 的 `CodecState` 替换失败会清空当前宽度。MP4 的 `description` 给出初始化包、Analyzer 轨道、样本描述序号和配置记录的媒体字节范围，带内更新参数集不会改变宽度的声明身份。尚未记录此类决策的输入返回退出码 4。
- `query durations` 按原始分片顺序列出 fMP4 样本的时长和时基。`--moof` 接收分片的包编号，`--record` 接收已发布的帧编号，`--same-source-as` 反查与指定帧共用同一处声明的样本。`source` 指向 `trun`、`tfhd` 或 `trex` 的实际语法位置，同值的不同声明独立计数。`ticks: 0` 是显式零值，`source: null` 表示该行没有可用声明。未发布的行仍可按分片查询，`frame` 为空，按帧、轨道或时间筛选时略过。超过保留上限时结果标为 `partial`，`duration_rows_omitted` 显示整次采集的遗漏总数。
- 检查声明本身时，若此前已有生效配置，`previous_declaration` 指向直接前态的字段，`input_records` 同时包含前后两条声明的指纹。中间被拒绝的尝试不会成为前态。检查样本时只追踪该次读取所用的配置及相关拒绝记录。
- `shortfall` 区分声明量、可用量与计算出的缺口。示例中的 4 字节前缀完整，声明 64 字节，正文只剩 4 字节，缺少 60 字节。前缀本身不完整时没有声明值，见 `failures.terminal`。`prefix.wire_rx` 只列出核验过的接收片段，跨 HTTP 分块时各段独立。离线样本的 `wire_coverage` 为 `unavailable`。

#### 解码、参考关系和像素追踪

以下命令以启用了 `deep-analysis` 的构建和同一份样片为例。仅查参考候选列表时可使用轻量构建。

```bash
./yams-probe video frame train-passage.mp4 --record 453 -o frame.png
./yams-probe video refs train-passage.mp4 --record 453 --mode candidates
./yams-probe video refs train-passage.mp4 --record 453 --mode used --direction inputs
./yams-probe video blocks train-passage.mp4 --record 453 --xy 326,325
./yams-probe video motion train-passage.mp4 --record 453 --limit 10 --format ndjson
./yams-probe video histogram train-passage.mp4 --record 453 --format json
./yams-probe video pixel train-passage.mp4 --record 453 --xy 326,325 --component y --format json
./yams-probe video trace train-passage.mp4 --record 453 --xy 326,325 --depth 2 --format json
```

- `--xy` 是可见亮度平面上的零基坐标。`samples` 给出可见画面的原位深分量值，`native` 提供已捕获的重建证据。`preview` 保留分量的高 8 位，RGB 和 PNG 由原位深样本转换到 8 位。样片该点的 Y 为 80，预测值为 80，残差为 0。直方图按各自的可见平面计数。64 个区间共用相同的高 6 位索引，`native_bin_width` 给出原位深下的区间宽度，`bin_width` 给出 8 位预览下的宽度。
- `frame.color` 分别给出码流及其解码配置 `coded`、容器 `container` 和实际采用的 `effective`。MP4 的 `nclx` 只补齐缺失或标为未指定的字段，明确声明不一致时 `conflict` 为真。`mapping` 记录 RGB 预览采用的转换，`approximate` 表示当前只能近似显示。
- `--mode candidates` 读取 AVC / HEVC 的参考列表。用 `--mode used` 检查解码后实际使用的参考，`--direction users` 反查依赖当前图像的使用者。扫描有范围限制，未能验证的部分见 `coverage` 和 `diagnostics`。
- MP4 和 Matroska 中采用帧场自适应编码的 AVC 轨道，可用 `query pictures` 和 `query displays` 查看重建与显示顺序。分开存放的两场只占一个画面编号。用 `video frame` 选择首场记录、`--picture` 或 `--display`。次场的 `capabilities --record` 通过 `continuation_of` 标出首场，仍能单独检查原始切片。`doctor --decode` 按整幅画面计数，缺少互补场时报告 `missing_prerequisite`。
- VP8、VP9 和 AV1 可以用 `--picture` 选择重建图像，或用 `--display` 选择显示事件。隐藏图像仍能查引用关系。三者支持输出当前采样点的直接输入，AVC / HEVC 可继续追踪最多三层。查看 `capabilities --codec vp9 --format json` 中的 `motion_model` 和 `max_trace_depth`。
- 输出文件须使用新路径。遇到同名文件、输入文件或它们的链接时，命令保留已有内容并返回错误。损坏的图像可能仍有可用预览。`video frame --require-complete` 会报告损坏并跳过 PNG 写入，`data.written` 为 `false`，退出码为 5。

#### 音频采样、频谱和 WAV

```bash
./yams-probe audio frame train-passage.mp4 --record 452 --limit 3 --format json
./yams-probe audio sample train-passage.mp4 --record 452 --channel 0 --sample 512 --series --format json
./yams-probe audio waveform train-passage.mp4 --track 1 --time 6s --window 5s --format ndjson
./yams-probe audio spectrum train-passage.mp4 --record 452 --channel 0 --limit 30
./yams-probe audio spectrogram train-passage.mp4 --track 1 --time 6s --window 1s --channel 1 --limit 1 --format json
./yams-probe audio wav train-passage.mp4 --track 1 --from 5s --to 8s -o clip.wav
```

- 声道和采样号均从 0 开始。采样号在单个未裁剪的音频访问单元内按声道计数。第 452 条记录声道 0 的第 512 号采样约为 0.166729。`rows` 列出覆盖该时刻的编码区域，区域可跨多个声道。`sources` 保留来源记录和物理位范围，`--series` 同时展开记录到的系数序列。
- `waveform` 输出每个区间的有符号极值。`spectrogram` 输出从直流到奈奎斯特频率的各列，0 到 255 对应 −96 到 0 dBFS。两者支持 1、5、10、30 秒窗口，默认 5 秒。缺失区间见 `window.gaps`，整列缺失时数值为 `null`。`spectrum` 默认返回单帧连续采样的线性幅度，显式指定窗口时返回所选帧首个有效采样所在列的量化频谱。
- WAV 保留原始声道顺序、采样率和 32 位浮点值。按 PTS 指定左闭右开的区间，最长 30 秒，边界按原始采样时钟就近取整。范围越界、解码缺口或配置切换导致覆盖不足时不写文件。样片的 5 到 8 秒应有每声道 144,000 个采样。
- 同一轨道的 PTS 回退后可能有多个音频包覆盖 `--from`。此时先用 `query timing` 查看记录号，再给 `audio wav` 加上 `--record N` 指定包含起点的包。若未指定或记录与起点不符，命令返回 2，保留原有文件。

#### 按范围诊断和验证解码

```bash
./yams-probe doctor --demo --check timing,references --format json --fail-on error
./yams-probe doctor train-passage.mp4 --track 1 --from 5s --to 6s --decode --decode-limit 64 --require-complete --format json
```

不带筛选参数时保留原有报告。可用 `--check timing|references|integrity|transport` 选择时间戳、参考关系、数据完整性、传输检查，多个组用逗号分隔。筛选后的报告仅统计所选事件，文件信息和轨道清单仍描述整份输入。`--fail-on` 基于报告内的实际严重程度判断。第一条示例会输出时间戳回退，随后以 3 退出。

对于 FLV 文件，`doctor --check integrity --fail-on error` 会报告回指值错误、回指缺失或截断，以及不完整或非法的 Tag 头。已有的完整 Tag 仍可查看。Tag 头完整但音视频正文无法解析时，保留轨道和时间戳，按损坏的 `Unit` 记录。用 `query issues` 获取编号，再用 `inspect --issue 编号 --explain` 查看原始字节和字段说明。`doctor` 和 `query issues` 返回的 `evidence.kind` 为 `container` 时，`[start, end)` 表示文件中的字节区间。`inspect` 将同一组事实放在 `data.evidence.issue.inputs`。文件末尾整个回指缺失时区间为空。`--record` 筛选不会选中这些没有关联媒体记录的诊断。

`--decode` 额外验证音视频数据，默认按记录顺序检查 32 条，最多 512 条。记录有多幅重建图像时校验解码器给出的图像与索引一致。查看 `coverage.decode` 中的检查数、失败数、不可用数和预算外记录数。可从 `next_record` 开始下一段。解码失败计入已检查和错误数。未覆盖所有请求时，`--require-complete` 使进程以 5 退出，已触发的严重程度门槛优先。新增诊断的 ID 仅在当前报告内有效，用 `--record` 复查。异常中的 `record` 标识请求记录。解码器能定位到具体输入时，`failed_record` 和 `stage` 标识实际失败的记录及阶段，包括预解码依赖和互补场。不可用项的 `reason` 保留能力分类，`cause` 在已知时给出底层原因码。

HE-AAC 在首次收到 SBR 头之前可以先播放核心音频。此时 `doctor --decode` 会以 `aac.missing_header` 报告扩展缺失。

#### 先检查切片计划，再导出

```bash
./yams-probe extract train-passage.mp4 --records 428..571 --dry-run --format json
./yams-probe extract train-passage.mp4 --from 5s --to 6s --clock pts --dry-run
./yams-probe extract train-passage.mp4 --records 428..571 --audio-track 1 -o audio-only.mp4
```

- `--start 428 --end 570` 包含两端，等价于 `--records 428..571`。按时间选择时，先取覆盖命中记录的连续区间，再按默认规则回退到可用的随机访问点。重排序、轨道交织和起点回退会把额外记录纳入切片。`matched_timed_records` 和 `additional_records` 分开计数。`--no-snap-idr` 可关闭回退。
- `--dry-run` 不打开目标文件。上例的双轨计划从记录 310 开始，包含 102 条视频记录和 159 条音频记录。MP4 重封装时 `source_sample_bytes` 只统计输入样本，实际写出后 `file_bytes` 才包含新容器的开销。
- FLV 切片保留文件头扩展和所选完整 Tag 的原始字节，按写出的 Tag 长度重新生成回指。原文件中的回指错误可单独用 `doctor --check integrity` 查看。
- 已知受损样本随计划报告，使用 `--require-complete` 时拒绝写出这样的切片。导出能力与初始化、轨道、起始样本以及源格式有关，无法切片时保留输入。

#### 比较两份文件或两条记录

```bash
./yams-probe compare streams train-passage.mp4 train-clip.mp4 --format json
./yams-probe compare timing train-passage.mp4 train-clip.mp4 --align pts --track 0 --tolerance 20ms --limit 20
./yams-probe compare fields train-passage.mp4 --left-record 453 --right-record 451 --layer unit --path slice_header.slice_type --format json
./yams-probe compare frames train-passage.mp4 --left-record 453 --right-record 451 --format json
./yams-probe compare audio before.mp4 after.mp4 --from 5s --to 8s --format json
```

- `streams` 按媒体种类和出现顺序并排显示轨道属性。多轨文件可显式指定 `--left-track` 和 `--right-track`。`--left-init` 和 `--right-init` 各自提供初始化分片。
- `timing` 在同类媒体中按 PTS、DTS 或实际到达时间找最近记录，偏差为右侧减左侧，单位为微秒。等距时取记录号较小者。不会自动平移两份文件的时间原点。超过 `--tolerance` 的行保留偏差并标为未匹配。无时钟的输入可选 `--align record` 按相同全局记录号精确匹配。
- `fields` 和 `frames` 可显式选两条记录，省略右侧文件表示在同一份输入内比较。也可提供两份输入，仅指定左侧记录，让右侧按时钟匹配。上例通过路径后缀匹配 `body.slice_header.slice_type`，值从 6 变为 5。若切片正文仍有未解释的位，整份报告为 `partial`。只有缺少字段的一侧已完整解析时才能判定 `left_only` 或 `right_only`，否则该字段为 `unavailable`。字段比较保留各自的位坐标，支持 `--deep` 和 `--changes-only`。每侧最多比较 10,000 个语法节点，可用 `--layer` 和 `--path` 缩小范围。隐藏的文本、原始字节范围或不完整的字段不会被判定为相等。
- `frames` 比较相同尺寸、平面布局和颜色矩阵下的 8 位预览，`audio` 比较同采样率、同声道布局的原始浮点 PCM。逐平面或逐声道输出变化数、首个差异、最大绝对差、平均绝对差和差值 RMS。位深相同时，`native_difference` 同时报告原始样本的差异。位深不同时该字段为 `null`，`native_comparison` 为 `bit_depth_mismatch`，此时只有 8 位 `difference` 可比。遇到重复时间段时，`compare audio` 可用 `--left-record` 和 `--right-record` 分别指定两边的起始音频包。

#### 一次索引，多项分析

将以下内容保存为 `analysis.json`，运行 `./yams-probe run train-passage.mp4 --plan analysis.json`。也可使用 `--plan -` 从标准输入读取整个计划。

```json
{
  "version": 1,
  "queries": [
    {"id":"overview", "command":"info"},
    {"id":"health", "command":"doctor", "check":["timing","references"]},
    {"id":"index", "command":"query.records", "record":453, "select":["frame.pts","frame.size"]},
    {"id":"syntax", "command":"inspect", "record":453, "layer":"unit", "path":"slice_header.slice_type"},
    {"id":"pixel", "command":"video.pixel", "record":453, "xy":[326,325], "component":"y"},
    {"id":"sample", "command":"audio.sample", "record":452, "channel":0, "sample":512},
    {"id":"clip", "command":"extract.plan", "records":[428,571]}
  ]
}
```

- 结果按请求顺序出现在 `data.rows`，每项携带 `id`、`command`、`status`、`exit_code` 和 `result` 或 `error`。可用 `--format ndjson` 逐条读取。计划先校验所有参数，运行时单项失败仍继续，进程返回第一个非零退出码。
- 请求通过点号指定子命令，长选项用下划线表示，例如 `decode_limit`。支持 `info`、`capabilities`、`doctor`、`query.*`、`inspect`、只读的 `video.*`、`audio.*` 和 `extract.plan`。禁止切换输入、建立连接、嵌套计划和写文件。每个计划最多 1 MiB、64 个唯一请求 ID，结果数据按 16 MiB 预算计量。
- 常驻模式 `./yams-probe run train-passage.mp4 --stdio` 按行接收上面 `queries` 中的单个对象。每行最多 1 MiB，单项结果预算 16 MiB。每次立即回复一行 JSON。无效输入或不可用功能仅影响本行。标准输入正常结束时进程退出 0，逐项查看 `exit_code`。

#### 反查客户端交付事件

将 `STREAM_URL` 设为可播放的 HTTP-FLV 地址。先让客户端完成一次拉流，再用探针读取事件。需要检查编码字节时，可在拉流命令中另加 `-o capture.flv` 保存媒体。

```bash
./yam_client pull "$STREAM_URL" --protocol httpflv --duration 5s --tap-out trace.jsonl
./yams-probe tap trace.jsonl --limit 10 --format json
./yams-probe tap trace.jsonl --session 1 --frame-seq 0 --format json
./yams-probe tap trace.jsonl --session 1 --unit 0 --format json
./yams-probe tap trace.jsonl --session 1 --event 1 --format json
```

从第一份探针报告的 `data.rows` 读取实际编号，替换示例中的数字。每次反查都要指定 `--session`，另选下表中的一项。单独指定会话可列出它的时间线。`pipe` 的网络输入和各推流输出分别拥有独立的 `session_id`。即使帧号和时间戳相同，也不能跨会话关联。

上面的 HTTP-FLV 示例可从 `FrameLineage.unit_ids` 找到对应的 FLV Tag。不同协议提供的事件不同。要检查本地提交、刷新和直播队列，可使用带相应采集点的 RTSP 拉流。

| 查询 | 如何核对 |
| --- | --- |
| `--frame-seq N` | 查看客户端帧号对应的 `FrameLineage`、`FrameDelivery` 和 `LiveQueue`。从 `unit_ids` 选取要反查的传输单元。帧号和单元号都可能为 0。重放沿用帧号，用 `submission` 区分各次提交，`delivery_peer` 指向配对的提交或刷新结果 |
| `--unit N` | 查看原始传输事件及引用它的行。`unit_role` 区分帧的实际来源、接收决策的输入和重排窗口的起始单元。仅有接收决策不能证明某一帧使用了这个包 |
| `--event N` | 按全文件从 1 开始的 `event_seq` 定位一行，并核对所属会话。编号表示入队顺序。顺序相邻不代表因果关系 |
| `--negotiation N` | 在同一会话内定位远端 SDP 的脱敏摘要、接收轨配置和决策。加 `--track-key K` 可只看一条接收轨的配置和决策。归档中的 `rtp_binding` 使用事件序号，缺失配置时显示 `unknown`。归档只保留音频或视频类别，不能从 PT 猜出编码 |

**如何看缺口。** `unit_status` 为 `recorded` 表示已保留采集点提供的来源列表，`partial` 表示已知有缺口，`unknown` 表示来源未知。`budget_exceeded` 只保留前 4,096 项，`units` 仍为原始数量。用 `missing_unit_ids` 检查引用的单元是否缺少对应事件。即使提交和刷新都成功，缺少来源事件时 `frame_sources` 中对应项的 `status` 仍为 `unknown`。缺少回执也不能据此认定丢包。

**脚本与分页。** `--format json` 返回 `yams.tap.v1` 报告，`--format ndjson` 逐行返回结果并以 `end` 汇总。每页默认 100 行，`--limit` 可设为 1 到 10,000。保持筛选条件和 `source.sha256` 所标识的文件不变，将 `data.next_cursor` 传给下一次的 `--cursor`。覆盖情况只针对当前页。查询无匹配或本页有证据缺口时，报告标为 `partial`，加 `--require-complete` 会在输出报告后以 5 退出。

**采集和读取限制。** `--tap-out` 适用于 `push`、`pull` 和 `pipe`，仅记录已接入的协议事件。纯本地管线可能生成空文件。归档省略凭据、原始报文头、SDP 原文和媒体载荷，仍含时间、长度和协议标识。请使用独立的新路径，成功写出会替换目标文件。写入队列溢出或写盘失败会使管线报错，不能依赖失败时生成的文件。

探针只读带 `tap_version: 1` 的非空 JSONL，每条记录须以换行结束。导入上限为 64 MiB、200,000 条记录、4,096 个会话、1,000,000 项关联和每行 96 KiB。版本不符、序号中断、会话角色改变、同一会话重复定义传输单元、末行未提交或超出上限时，整份导入失败，不输出部分结果。`--limit` 只限制返回行数。请用 `--duration` 控制采集时长。

#### 跟踪直播与分析最终快照

```bash
./yams-probe capture "$STREAM_URL" --protocol httpflv --duration 10s --follow
./yams-probe capture "$WHEP_URL" --protocol whep --delivery live --duration 10s --follow
./yams-probe capture "$STREAM_URL" --protocol httpflv --duration 1.5s --plan analysis.json
./yams-probe capture "$STREAM_URL" --protocol httpflv --max-records 5000 --require-complete --format json
./yams-probe capture moqt://127.0.0.1:4443/moq/live/demo --cert-sha256 "$MOQ_CERT_SHA256" --follow
./yams-probe capture https://127.0.0.1:4443/moq/live/demo --protocol moq --cert-sha256 "$MOQ_CERT_SHA256" --follow
```

- MoQ 地址包含路由、应用和流名三段。上例分别使用原生 QUIC 和 WebTransport。默认使用系统信任根。连接自己启动的本机示例服务时，可从该实例的 `/rest/v1/server-info` 获取 `moq.cert_sha256_hashes` 中的当前值，核对后将它赋给 `MOQ_CERT_SHA256`。远端服务请通过可信渠道取得指纹。
- Android 上直接运行原生 CLI 时，`rustls-native-certs` 可能找不到可用的 CA，即使系统浏览器可以访问同一站点。此时默认校验会在握手前报错。可在启动进程前用 `SSL_CERT_FILE` 指向已核验的 PEM 根证书文件，或为 `yam_client` 指定 `--ca-cert <PEM_FILE>`。已知 MoQ 服务器指纹时，`yam_client` 和 `yams-probe` 都支持下述指纹校验。
- `--cert-sha256` 仅对本次 MoQ 连接生效，取值为叶证书的 64 位十六进制 SHA-256 指纹。轮换时可重复传入，任一匹配即可。任一项格式有误或用于其他协议时，在连接前返回 2。指纹不匹配时握手失败，返回 1。可用 `capabilities --format json` 的 `data.protocols[].cert_sha256` 检查支持情况。
- 默认抓取 5 秒，输出 Stream Doctor 报告。`--plan` 在连接前检查计划，在停止并处理完尾部数据后执行一次，默认输出 JSON。计划中引用的轨道和记录必须与实际直播匹配。JSON 的 `capture` 对象给出结束原因、预算和完整性。
- `--follow` 使用 NDJSON，每条事件带有 `yams.capture.v1`。先发送 `start`，快照变化时发送 `snapshot` 摘要，最后发送同一版本的 `report` 和 `end`。首版标记 `initial`，只有索引确认保留先前所有记录时才标记 `append` 并附上 `base_revision`。`replace` 表示先前索引已失效。单独指定 `--format ndjson` 只提供最终快照和报告。
- 正常结束原因为 `eof` 或 `duration`。默认上限为 64 MiB 或 200000 条记录，`--max-bytes` 和 `--max-records` 可调整。预算包括排队数据、协议记录和重组成本，可能高于媒体大小。到达上限保留已接收的前缀，标记 `limit` 和 `partial`，指定 `--require-complete` 时退出 5。Ctrl+C 会先结束抓取并输出已有快照，再以 130 退出。拉流失败返回 1。

**选择交付策略。** 默认的 `--delivery ordered` 保留完整的有序前缀。RTSP 和 WHEP 可选 `--delivery live`，让接收端在丢包或积压后尝试从可解码的边界恢复。其他协议指定 `live` 时，在连接前返回 2。两种策略都受相同的采集上限约束。`--follow` 仅控制输出方式。

例如，将 `RTSP_URL` 设为流地址，抓取后用同一份快照核对参数声明、使用者、原始包和队列决定。`transport` 查询列出传输事件，`queue` 查询只返回与驱动输入序号 1 相关的队列决定。

```bash
./yams-probe capture "$RTSP_URL" --delivery live --duration 10s --plan - <<'JSON'
{"version":1,"queries":[
  {"id":"frames","command":"query.records"},
  {"id":"changes","command":"query.parameter-changes"},
  {"id":"parameters","command":"query.parameters"},
  {"id":"units","command":"query.units"},
  {"id":"packets","command":"query.packets"},
  {"id":"transport","command":"query.transport"},
  {"id":"queue","command":"query.transport","queue_frame_seq":1}
]}
JSON
```

查询结果的 `source.live_source.delivery` 记录本次选择。即使直播恢复且抓取正常结束，`coverage.parameters.first_unobserved_record` 仍可能指出最早缺少参数证据的记录。常规交付可能未触发队列决定，`queue` 为空时应对照 `transport` 中的 `delivery` 核对提交和刷新。

每次发布的 `snapshot` 与 `boundary` 一起冻结。JSON 的 `capture.boundary` 和 NDJSON 的 `snapshot`、`end` 事件包含已计费的 `usage`、接收事件数 `accepted_inputs`、首次拒收 `first_rejected` 和最终状态 `end`。一个事件可以占多条预算记录。首次拒收只记录类别、成本和触发的上限，其成本未计入用量。若拒收的是 HTTP 分块分隔符，保留的分块可能看起来被截断，此时不能断定对端漏发了分隔符。即使没有新媒体，结束状态也可以单独形成一个新版本。

拉流失败时，`capture.boundary.end` 为 `failed`。如果已接收的数据足以建立索引，仍可从最终报告中读取诊断和查询结果。例如，HTTP-FLV 的长度前缀跨越两个分块，客户端因后续正文不足而停止时，`query.framing` 仍可返回两段已核验的范围。自动化调用方应分别检查进程退出码、采集状态及每项查询的覆盖情况。

#### 输入与诊断边界

桌面启动页也提供「HTTP-FLV 示例」，可演练时间戳回退和 NAL 截断。能读取轨道和原始字节的文件，仍可能因编码配置或解码预算而无法预览某些画面。

| 输入 | 范围 |
| --- | --- |
| [本地文件](../analyzer/inputs/src/ingest/mod.rs) | MP4、含 ProRes 的 MOV、fMP4、CMAF、FLV、MPEG-PS、H.264 / HEVC / VVC Annex B、AV1 / AV2 OBU、IVF、Matroska / WebM、Ogg Opus、AAC ADTS、MP3、AC-3、E-AC-3、PCAP / PCAPNG、RTSP、SDP |
| [分片录制](https://github.com/Leonezz/media-server/pull/157) | 可直接打开本地 HLS 或 DASH 点播清单（`.m3u8` / `.mpd`），引用的文件须在清单所在目录或其子目录内。检查不含初始化信息的媒体分片时，同时打开对应的初始化文件，例如 `./yams-probe doctor segment.m4s --init init.mp4` |
| [本地 MPEG-TS](../analyzer/inputs/src/ingest/mpegts.rs) | 按传输包检查节目和轨道，沿 PES 分片追溯媒体帧的来源 |
| [直播地址](../analyzer/live/src/capture.rs) | HTTP-FLV、HTTP-fMP4、HTTP-TS、HLS、DASH、RTMP、RTSP、MoQ、SRT、RIST、WHEP。直播抓取与本地文件解析的输入范围不同。直播抓取的 JSON 报告在 `summary.live_source` 中保留输入协议和采集信息。抓到的媒体样本与原始网络报文分开计数 |
| [命令行](../analyzer/cli/src/main.rs) | `info` 查看输入，`capabilities` 检查可用能力，`query` 查询索引，`inspect` 追踪语法，`video` 和 `audio` 查看解码数据，`compare` 比较两侧数据，`run` 批量分析，`doctor` 诊断，`capture` 抓取，`extract` 检查并写出片段。使用 `--help` 查看参数 |

没有明确格式提示时，H.264 / HEVC Annex B 裸流探测只在开头 64 KiB、最多 32 个 NAL 单元内查找可解析的序列参数集（SPS）。两种编码都匹配或都缺少依据时保留未知格式。截取的片段如果只有切片，可以用 `.h264` 或 `.h265` 扩展名指定解析器，画面重建仍需要有效参数集。

从 `master` 构建的桌面版支持在视频和音频视图中分别选轨。视频单画面下按空格可静音预览，暂停后检查当前画面。没有时间戳的输入按记录顺序每秒预览 10 张画面。在音频视图按空格则可试听选区。

[MPEG-PS](../analyzer/inputs/src/ingest/mpegps.rs) 优先采用当前节目流映射表（PSM）的编码声明。没有声明时，在重组视频访问单元后按流 ID 确认 AVC 或 HEVC。声明的编码不受支持或缺少可靠依据时，保留视频轨道和原始包，不生成视频样本。`yams-probe info recording.ps --verbose --format json` 可查看流 ID 和限制原因。

[Matroska / WebM](../analyzer/inputs/src/ingest/matroska.rs) 按轨道和块建立索引，支持 AVC、HEVC、VP8、VP9、AV1、ProRes、AAC、Opus、MP3、AC-3 和 E-AC-3 的原始样本。实际预览还取决于配置、样本和解码器能力。用 `yams-probe info recording.mkv --verbose --format json` 可查看轨道号、CodecID、配置状态和预览限制。字幕、未知编码和带内容变换的轨道保留声明及字节范围，可继续检查其他轨道。隐藏帧和负时间视频帧保留在记录中，按时间播放时跳过。

[Ogg](../analyzer/inputs/src/ingest/ogg.rs) 可以查看页、跨页包、逻辑流和 Opus 头，按 48 kHz 的采样位置裁掉预跳过和尾部填充。链式文件的每一段都建立独立轨道。Vorbis、FLAC 等其他映射只提供包和轨道信息。记录必须从逻辑流起始页开始。校验失败、缺页、续包不完整或包超过 16 MiB 时会报错。缺少结束标记但包完整时可打开，`info --verbose --format json` 中的 `eos_page` 为空。

**VVC 与 AV2 的画面索引和支持范围**

用 `yams-probe info 文件名 --verbose --format json` 查看轨道，或用 `yams-probe inspect 文件名 --record 0 --layer unit --explain` 查询首条记录的位范围和规范来源。

- [VVC](../codec/vvc/src/lib.rs) 接受 `.vvc`、`.h266` 和 `.266`。无扩展名时，在前 64 KiB 内最多检查 32 个 Annex B 单元，跳过应丢弃的 NAL。发现可解析的 VVC SPS 时，还会检查同一范围内是否存在可解析的 AVC 或 HEVC SPS，以免误判。起始码、尾部零字节与 NAL 载荷分别定位。组帧时按 SPS、PPS 和 APS 解析图像头与切片头，记录生效参数的原始位置。只有已核对的单层 IDR 可以作为回放起点。CRA、GDR 保留各自类型。
- [AV2](../codec/av2/src/lib.rs) 接受 `.av2`、`.av2obu` 和 FourCC 为 `AV02` 的 IVF。对共用的 `.obu` 扩展名，检测到 AV2 时间分隔符及可解析的序列头时选择 AV2。片段缺少这些信息时请使用 `.av2`。裸流的序列头仅给出宽高上限，尺寸取自能够确定输出大小的画面。IVF 保留容器声明的尺寸和时钟，一条记录可能含多个时间单元。
- AV2 长度前缀完整但值为零时，只标记这段前缀损坏，继续检查下一单元。若长度前缀不完整或声明范围越界，保留当前记录的剩余字节，不在载荷中猜测下一边界。每条 AV2 IVF 记录最多检查 16,384 个 OBU。超限时会报告 `IVF_UNIT_LIMIT` 警告，尾部可按原始字节查看，下一条记录重新计数。
- 裸流仍逐 NAL 或 OBU 建立物理记录。用 `yams-probe query pictures 文件名 --record 记录号` 检查画面与组成单元。画面可能跨多条记录，一条 IVF 记录也可能对应多个画面。`indexed_samples` 统计已索引样本。无显示事件时，`output` 区分隐式输出、隐藏和未知状态。裸流不根据图像顺序推算时间戳，导出选区也不会补写缺失的参数集。
- 用 `yams-probe query displays 文件名` 查看显示顺序。AV2 从闭环关键帧开始，在单层、每个时间单元一幅编码画面、常规帧至多更新一个参考槽的范围内，按帧头和参考槽状态确认隐式输出。一次指令可能触发多幅画面显示。`inspect --picture` 定位原始编码数据，`inspect --display` 定位触发显示的指令。历史中断或仅到达文件末尾时，缺少触发依据的画面仍保持待确认。MP4 延迟显示沿用原编码样本的合成时间，IVF 记录的时间戳不分配给单幅 AV2 画面。
- MPEG-TS 中的 VVC 画面可以跨 PES，分析器保留每段与原始 TS 包的对应关系。MP4 的 `vvc1`、`vvi1` 和 Matroska 的 `V_MPEGI/ISO/VVC` 可识别轨道、时间和样本范围。保留原始 `vvcC` 或 CodecPrivate，不推断 NAL 长度宽度。
- RTSP 实时采集按 VVC 访问单元索引画面，保留画面对应的 RTP 包和重组后的 NAL。NAL 的字节坐标属于重组媒体，不能直接当作网络包内偏移。只有带内参数具备可追溯的媒体字节，单独由 SDP 提供的参数不会生成虚构的文件位置。
- AV2 的 MP4 文件检查采用 [AV2-ISOBMFF 草案 5e2d7a3](https://github.com/AOMediaCodec/av2-isobmff/blob/5e2d7a346571ab0474b4a8a72ceb4d7378e876a2/index.bs)。`av02` 从 `av2C` 读取外带配置，`au02` 配合 `au2C` 使用带内参数。每个样本定界一个时间单元，样本中不应再插入时间分隔符。未实现的外带参数组合会报告 `MP4_AV2_UNRESOLVED`，无法确认起播条件的样本不会标为关键帧。
- 两种编码都没有原生预览解码器，不能用通用 MP4 写入器转封装。画面和切片的结构检查不验证熵编码内容或重建像素。

本地读取和裁剪导出有各自的格式限制。ProRes 可在分析器中查看和解码，暂不支持写回 MP4 裁剪片段或通过服务器转推。E-AC-3 的文件封装和协议范围见上方编码表，能否预览还取决于子流与解码工具。

各编码的预览与下钻范围如下。

- [硬件预览](../analyzer/videotoolbox/src/lib.rs)　macOS 桌面端对可定位的 MP4、MOV、Matroska 和 WebM 视频样本尝试 VideoToolbox 硬解和 Metal 转色、缩放。可尝试 AVC、HEVC、AV1、VP9 和常规 ProRes。带透明度的 ProRes 必须取得独立的 Alpha 平面。支持范围取决于设备、码流配置和实际输出平面。播放和缩略图只接收已确认帧号的 BGRA 图像。单张缩略图遇到像素数不超过 640 × 360 的 AVC IDR 或可独立起播的 HEVC 关键帧时，先尝试原生解码以节省硬件初始化时间。批量请求和依赖其他帧的预览继续优先尝试硬解。暂停检查优先用原生解码，只有硬件能出图时会标记“仅显示画面”。遇到不支持的采样、色彩转换或硬件故障时会尝试原生解码。可用 `cargo build -p analyzer-gpui --no-default-features` 构建不含硬解后端的桌面端。
- [可选的 GStreamer 硬解](../analyzer/gstreamer/src/lib.rs)　Linux 桌面可用 `cargo build -p analyzer-gpui --features linux-desktop,gstreamer-video`，Windows 目标用 `--features gstreamer-video`。构建需 GStreamer 1.20 或更高版本的开发库（含 App 和 Video），运行需对应动态库和硬解插件。用 `gst-inspect-1.0` 查看 Linux 的 `vah264dec`、`vah265dec` 或 Windows 的 `d3d11h264dec`、`d3d11h265dec`。只尝试有完整配置和重放起点的 AVC、HEVC 4:2:0 视频，读取 NV12 或 P010 系统内存并转成 BGRA。每批最多保留八张显示图，要求设备传回每帧的原始时间标记。插件缺失、缺帧、时间标记不唯一或画面格式不符时，整批放弃并尝试原生解码。Linux 和 Windows 默认构建均不引入 GStreamer，macOS 桌面仍直接使用 VideoToolbox。

- [色彩和动态范围](../analyzer/playback/src/color.rs)　原生预览、RGB 取样、缩略图和 PNG 共用色彩转换。BT.2020 PQ / HLG 按 1,000 cd/m² 参考峰值映射到 100 cd/m² 的 SDR 预览，超出参考峰值的高光会截断。支持 BT.2020 SDR 和 Display P3 转 sRGB，超出目标色域的颜色会裁剪。恒定亮度 BT.2020、ICtCp 或不完整的 HDR 声明只给出近似预览。分量值、直方图和重建证据保留原始精度。

- [H.264 画面与预测](../analyzer/decode/src/avc.rs)　支持 8 至 14 位单色以及各分量等位深的 4:2:0、4:2:2 和 4:4:4 画面，可检查多切片、CABAC 和 CAVLC、帧内与帧间预测、残差及去块滤波。支持 Baseline 和 Extended 中 CAVLC 的 7 种灵活宏块排序（FMO）布局，可按组寻址并解析乱序切片。锁定像素可追溯到所属切片、切片组和已记录的宏块语法。支持允许场编码的序列中的独立帧、按帧或按场混合编码宏块对的 MBAFF 帧，以及互补场。Annex B 中相邻的互补场共用一个显示时间。MP4 和 Matroska 可将两场存放在同一样本或同轨相邻的两个样本中。分开存放时保留两组字节位置、时间戳和切片，按首场时间显示一次。在界面选择次场时仍能查看整幅画面。两场可使用不同的 PPS，`avc3` 的带内更新保留在原样本。更换样本描述、时间线中断、序列不兼容、损坏或文件结束会中断配对。上下场按原始行序交织显示，点选可区分参考场和实际取样行。4:4:4 独立颜色平面分别重建并维护各自的预测和去块信息。选择分量时可查看该平面的切片、宏块、权重和参考取样，默认查看第一平面。缺少配对场、分场长期参考、不能按整帧执行的参考标记和联合编码时分量位深不一致的彩色画面仍保留可解析的语法和原始字节。

- [HEVC 画面与滤波](../analyzer/decode/src/hevc.rs)　支持基础层 8 至 16 位单色以及各分量等位深的 4:2:0、4:2:2 和 4:4:4，支持 4:4:4 跨分量预测，可检查 CTU、CU、预测候选、变换、残差和各滤波阶段的原位深样本。屏幕内容编码（SCC）按当前参数集判断，支持帧内边界滤波开关、切片级整像素运动向量和 4:4:4 自适应颜色变换（ACT）。可分别查看 ACT 逆变换前和加到预测值上的残差，未编码本地系数的分量不显示系数矩阵。调色板编码可查看表项复用、扫描方向和各分量的表项索引或转义值。帧内块复制（IBC）使用当前图像已重建的滤波前样本，可沿块向量查看亮度来源和色度插值输入。锁定像素可定位到所属切片段和已记录的语法。边界强度描述滤波输入，实际变化由样本对照确认。

- [HEVC 多层码流](../codec/hevc/src/slice/sets.rs)　SHVC 和多视角视频可解码内嵌且可独立重建的基础层。MP4 和 Matroska 的配置保留各层原始参数，重建只选择基础层的参数链。其他层保留原始字节和位置，不参与基础层时间线或参考关系。容器的同步标记仍可检查，增强层的随机访问帧不会单独触发基础层跳转。缺少必需的 VPS、基础层由外部提供、需要跨层预测或 POC 重置时不提供重建。混层样本交给原生解码器，不承诺增强层或其他视角的画面。

- [ProRes](../analyzer/decode/src/prores.rs)　支持常规 Proxy、LT、422、HQ、4444 和 4444 XQ，不含 RAW。可查看 10 位 4:2:2、12 位 4:4:4 和独立位深的透明度，按帧或场定位切片与分量块。MOV 保留完整帧，Matroska 按 `V_PRORES` 规定从帧体开始定位。

- [AAC](../analyzer/decode/src/aac.rs) 与 [Opus](../analyzer/decode/src/opus.rs)　桌面端可查看解码后的采样、波形与时频图，选区试听或导出 WAV。显式声明 SBR 的 HE-AAC 从缺少首个扩展头的位置启动时，先用 LC 核心出声，等待有效扩展头，检查视图会保留尚未解析的扩展位。Opus 可解码单声道、立体声和带声道映射的多流音频。

- [MP3](../analyzer/decode/src/mp3.rs) 与 [AC-3](../analyzer/decode/src/ac3.rs)　支持音频解码、单元检查与试听。MP3 解码会回查前序帧借用的字节，AC-3 可将 `dac3` 配置与同步帧对照。

- [E-AC-3](../analyzer/decode/src/ac3/enhanced.rs)　支持 MP4 的 `ec-3` 和 `dec3`、Matroska 的 `A_EAC3` 以及 `.ec3` / `.eac3` 裸流。按同步帧累加实际块数，检查附加子流，解码独立子流 0。依赖子流、其他节目和对象音频不参与 PCM 合成。遇到尚未支持的增强耦合、频谱扩展、自适应混合变换或瞬态处理时，会报告解码限制。

- [VP8 画面](../analyzer/decode/src/vp8.rs)　支持 8 位 4:2:0，MP4 的 vpcC 限 Profile 0。IVF 不可见帧更新参考槽，不生成缩略图。锁定像素可查看分区、运动、量化和分量重建，定位到所属宏块的控制位。整帧样本超出采集预算时仍保留预览和宏块图，并按需重放锁定的分量。超过画面分配或重放上限时可继续查看可用的码流语法。

- [VP9 画面](../analyzer/decode/src/vp9.rs)　支持 Profile 0–3 的有效位深和采样组合。原生 VP9 和 IVF 可用 4:4:0，MP4 的 vpcC 无法表示该采样。预览和缩略图使用 8 位，锁定像素可查看原位深的预测、重建及滤波。超帧可选择子帧，重显示可回到原图的编码块和参考槽。超过样本采集预算时保留预览和块图。

- [AV1 画面](../analyzer/decode/src/av1.rs)　支持 Main、High 和 Professional 的有效位深与采样组合，覆盖单色、4:2:0、4:2:2、4:4:4 和最高 12 位。锁定像素可查看原位深的预测、残差、去块滤波、CDEF、超分辨率和环路恢复。胶片颗粒只作用于显示。重显示可追溯到原始隐藏图与对应的 OBU。超出整帧样本采集预算时保留预览和块图。

```bash
./yams-probe doctor --demo --format json
./yams-probe inspect --demo --frame 1 --layer 1
./yams-probe capture "$STREAM_URL" --protocol httpflv --duration 10 --format markdown
```

前两条命令完全离线。[命令行样本](../analyzer/inputs/src/demo.rs) 故意让视频 DTS 从 99 毫秒回退到 90 毫秒，报告包含 `DTS_ROLLBACK`。第二条展开 AVC 配置，可找到 `AVCProfileIndication`。第三条需要设置可用的直播地址，`http://` 与 `https://` 地址必须显式传 `--protocol`（可选 `httpflv`、`httpfmp4`、`httpts`、`hls`、`dash`、`whep`，或 `https://` 下的 `moq`）；桌面端 `yams-analyzer` 在直播栏下拉框中显式选择协议。`capture --duration` 接受整数秒以及带 `s`、`ms` 或 `us` 的正时长。

---

## 3. HTTP 信令、直播与可观测性端点

[示例配置](../config/config.example.ini) 的 HTTP 服务监听 `127.0.0.1:8000`，统一承载直播分发、WebRTC 信令、节点状态与可观测性 API。

只启用 HTTPS 或 HTTP/3 时，`server-info.http_media` 仍列出实际支持的媒体协议。Studio 沿用所选管理端点的协议、主机、端口和代理路径前缀。`gb28181.port` 是实际绑定的 SIP 端口。SRT、RIST 与 GB/T 28181 会话分别使用 `srt_session`、`rist_session` 和 `gb28181_session`，绑定发布后用 `publication_id` 区分同名流的不同代次。订阅确认前该值可为空。

RTSP 组播要求启用普通 RTSP 监听器，禁止使用 `local-development` 准入模式。RTSPS 的组播 SETUP 返回 461。只开启 RTSPS 时请关闭 `rtsp_server.multicast.enable`。

| 分类 | 方法与路径 | 说明 |
| :--- | :--- | :--- |
| **HTTP-FLV 拉流** | `GET /live_stream/v1/{app}/{stream}.flv` | 使用路径中的应用名和流名，末尾的 `.flv` 路由后缀只去除一次 |
| **CMAF 推流** | `POST /cmaf/v1/{app}/{stream}` 或 `PUT /cmaf/v1/{app}/{stream}` | 请求体为分片 MP4，不带播放参数 |
| **HTTP-fMP4 拉流** | `GET /fmp4/v1/{app}/{stream}.mp4` | 持续返回初始化段和媒体分片 |
| **HLS / LL-HLS** | `GET /hls/v1/{app}/{stream}/master.m3u8` | 根据主列表获取媒体列表、初始化段、完整分片或部分分片 |
| **MPEG-TS HLS** | `GET /hls/v1/{app}/{stream}/index-ts.m3u8` | 独立的完整 TS 分片列表，支持 MP3 和单层 VVC，无低延迟 PART 和 CENC |
| **MPEG-DASH** | `GET /dash/v1/{app}/{stream}/manifest.mpd` | 按各轨道的 `SegmentTemplate` 和时间线请求初始化段与媒体分片，使用清单给出的时钟信息校准直播边界 |
| **ISO BMFF Live DASH** | `GET /dash/v1/{app}/{stream}/manifest-isoff.mpd` | 独立的完整分片 MPD，支持 MP3，无低延迟分块和 CENC |
| **WHIP 推流信令** | `POST /webrtc/v1/whip/{app}/{stream}` | 提交 `application/sdp` Offer，成功返回 `201 Created`、Answer SDP 与会话资源 `Location` |
| **WHEP 拉流信令** | `POST /webrtc/v1/whep/{app}/{stream}` | 可提交 `application/sdp` Offer，或让服务端生成 Offer，再向 `Location` 指向的资源 PATCH Answer |
| **WebRTC 会话管理** | `PATCH /webrtc/v1/resource/{session_id}`<br>`DELETE /webrtc/v1/resource/{session_id}` | `PATCH`（`application/trickle-ice-sdpfrag`）注入 Trickle ICE 候选或执行 ICE Restart；`DELETE` 主动销毁会话 |
| **Simulcast 切层** | `PATCH /webrtc/v1/resource/{session_id}/layer`<br>`DELETE /webrtc/v1/resource/{session_id}/layer` | 完成 WHEP 协商后发送 `application/json` 请求体 `{"layer":"h"}` 选择指定 RID。使用 DELETE 恢复自动选层 |
| **服务元信息与健康** | `GET /rest/v1/hello`<br>`GET /rest/v1/server-info` | 查询服务是否存活。`server-info` 返回实际监听端口、`http_media.playback` 和 `http_media.publish` 协议列表、编译特性、MoQ 证书 SHA-256 指纹与外部监控地址 |
| **节点状态与实时同步** | `GET /rest/v1/node`<br>`GET /rest/v1/node/watch` | 查询本次运行的发布、Relay 和资源余量，或从完整快照开始订阅实时变化。关闭观测时仍可用 |
| **实时状态内省** | `GET /rest/v1/overview`<br>`GET /rest/v1/streams`<br>`GET /rest/v1/streams/{app}/{stream}`<br>`GET /rest/v1/sessions`<br>`GET /rest/v1/sessions/{session_id}` | 获取全局聚合概览、活跃流列表、单流全链路拓扑快照及活跃/历史归档会话详情 |
| **实时告警事件流** | `GET /rest/v1/events`<br>`GET /rest/v1/events/stream` | 拉取最近结构化事件快照，或通过 SSE（`text/event-stream`）实时订阅服务事件 |
| **指标与 CPU 剖析** | `GET /metrics`<br>`GET /rest/v1/system/cpu`<br>`GET /debug/pprof/profile?seconds=10&hz=99&format=json` | Prometheus 指标抓取；进程 CPU/RSS 快照（需 `cpu-stats`）；按需采样生成 CPU 火焰图 SVG / JSON（需 `cpu-profiling`） |

### 节点状态与实时同步

本机 Agent 用一个 HTTP 请求就能完成首次同步和持续跟踪。只想查看当前状态时可单独查询 JSON。以下命令适用于示例配置的本机回环地址。

```sh
curl -fsS http://127.0.0.1:8000/rest/v1/node
curl -fsSN http://127.0.0.1:8000/rest/v1/node/watch
```

两个接口只接受 GET，不带查询参数，成功响应均为 `Cache-Control: no-store`。本机开发模式要求真实回环来源，公开播放模式拒绝访问。自定义鉴权需要已认证或内部主体，并分别授予整节点的 `ReadNode` 或 `WatchNode`。单流或观测事件权限不足。HTTP、HTTPS 和 HTTP/3 合计最多 8 条 watch 连接。读取超时、节点未就绪或配额用尽返回 503。嵌入式 HTTP 服务未装配节点读取器时返回 404。

普通查询和 watch 的首条 `snapshot` 共用 32 MiB 编码缓冲预算，按实际申请的缓冲容量计费。持有响应数据的最后一份引用释放后归还额度。编码中额度不足时，在发送响应头前返回 503，不会返回截断快照，也不影响已经同步的 watch。

快照中的 `instance_id` 标识本次运行，服务重启后会改变。`state`、`server_revision`、`started_at` 和 `listeners[]` 给出宿主状态、版本、UTC 启动时间和实际协议端口。MoQ 媒体监听标为 `moq_udp`，启用[对象中继](#moqt-object-relay)时另列 `moq_object_relay_udp`。公开的 `/rest/v1/moq-endpoint` 只公布媒体端口。

| 字段 | 含义 |
| --- | --- |
| `publications.{revision,items}` | 发布目录。每条记录包含 `key`（`app`、`stream`、`publication_id`）、来源 `publisher`、`started_at`、`phase`（`active` 或 `closing`）、`source_revision`、`subscriptions`、`tracks`、`layers` 和取样时的 `subscription_slots`。订阅数包含打包器、转推等内部订阅 |
| `tracks`、`layers` | 音视频轨道状态为 `unknown`、`absent` 或 `present`。已声明轨道带编码和轨道版本。`primary_rid` 表示主层，`audio_sample`、`video_key` 给出已收到可用样本或关键帧的版本，未就绪时为 `null`。分层信息按 RID 索引 |
| `relays` | 未启用 Relay 时为 `null`，启用时为带 `revision` 和 `items` 的任务目录。每条记录含任务 `job`、`state_revision` 和 `state`。任务按 `id` 和 UUID `revision` 区分代次，`admitted_at` 是该代加入目录时的版本。状态含阶段、尝试 ID、发布 ID 和安全错误码，不含远端地址或凭据 |
| `capacity` | `publications`、`subscriptions`、`cache_bytes`、`delivery_bytes` 各自的 `limit` 和 `available`。已预留和还在清理的资源也占用额度，采样值不能保证下一次准入成功 |

`/node/watch` 返回 `text/event-stream`。每条事件的 `data` 都是 JSON。Agent 先用 `snapshot` 建立临时视图，按收到的顺序应用采样期间发生的变化，收到 `synced`（`{}`）后再对外报告已同步。每个目录、发布源、Relay 任务和宿主分别计版本，不能跨作用域比较。具体的[同步边界](design/12-stream-relay-and-clustering.md#65-节点状态与-agent) 由 HTTP 接口维护。

| 事件 | Agent 的处理 |
| --- | --- |
| `published`、`closing`、`unpublished` | 按 `catalog_revision` 和完整 `key` 新增、标记排空或删除该代发布。新发布初始订阅数为 0，下线带 `reason` |
| `tracks_changed`、`subscription_count_changed` | 对相同发布代次按 `source_revision` 替换轨道与分层，或用绝对值 `count` 覆盖订阅数 |
| `relay_changed`、`relay_removed` | 前者包含完整任务和状态，按代次和状态版本更新。后者按 `catalog_revision`、`id`、`revision` 移除对应代次 |
| `server_changed` | 更新 `server_revision` 和 `state`。服务离开 `ready` 后停止用于新调度 |
| `capacity` | 每 5 秒替换节点级余量。单条发布的 `subscription_slots` 仅在快照中取样 |

正常停服会尝试先发送 `server_changed`（`state=draining`），随后结束响应。宿主在原停服期限内最多等待 250 毫秒。收到该状态时立即停止调度，不再等待 `synced` 或 `stopped`。慢连接和异常退出可能只收到断线信号。

空闲时约每 2 秒发送一条 SSE 注释。授权到期、读取失败、慢连接丢失变化或连续 10 秒没有传输进展时结束响应。即使客户端暂停读取，传输层也会独立回收该 watch 的名额。断线或读超时后立即把视图标为不可用，重连时从新的 `snapshot` 开始，重新等候 `synced`。接口不保存历史，不发送事件 ID，也不使用 `Last-Event-ID` 续传。需要诊断历史时使用 `/rest/v1/events`。

### 集群调度 POC

在仓库根目录构建三个进程。安装 Python 3 和带 `libx264`、AAC 的 FFmpeg 后，可运行[双节点回环测试](../tests/cluster_poc.py)。测试自行申请本机端口、推送测试画面和静音音轨、解码返回的 HTTP-FLV 流并清理进程。

```sh
cargo build -p yams --bin yam_server --bin yam_agent --bin yam_scheduler
python3 tests/cluster_poc.py
```

手动试用时，按下面的顺序在三个终端中各运行一行。每台媒体服务器对应一个 Agent。Agent 通过 `/rest/v1/server-info` 发现实际端口和可用协议，通过 [`/rest/v1/node/watch`](#节点状态与实时同步) 跟踪流状态。无需再向 Agent 填写媒体端口或复制服务器配置。

```sh
./target/debug/yam_scheduler --listen 127.0.0.1:9000
YAM_ACCESS_MODE=local-development YAM_RTSP_ENABLE=false ./target/debug/yam_server --http-port 8000 --rtmp-port 1935
./target/debug/yam_agent --server http://127.0.0.1:8000 --scheduler http://127.0.0.1:9000
```

如需第二个节点，再运行一组 Server 和 Agent，把媒体服务器的 HTTP 和 RTMP 端口分别改为 `8001` 和 `1936`，Agent 的 `--server` 改为 `http://127.0.0.1:8001`。两个 Agent 使用同一个调度器。

在推流端先查询地址，将返回的 `url` 原样交给推流工具。开始推流后，在播放端查询同名流并使用返回的 `url` 播放。两端直接连接媒体服务器。

```sh
curl -fsS http://127.0.0.1:9000/v1/nodes
curl -fsS -H 'Content-Type: application/json' -d '{"app":"live","stream":"demo","protocol":"rtmp"}' \
  http://127.0.0.1:9000/v1/publish/resolve
# 推流后执行
curl -fsS http://127.0.0.1:9000/v1/streams
curl -fsS -H 'Content-Type: application/json' -d '{"app":"live","stream":"demo","protocol":"httpflv"}' \
  http://127.0.0.1:9000/v1/playback/resolve
```

| 调度器 HTTP 接口 | 行为 |
| --- | --- |
| `POST /v1/publish/resolve` | 在启用 RTMP 的节点中选择已有流最少的节点，返回如 `{"url":"rtmp://127.0.0.1:1935/live/demo"}`。目录中已占用的名称返回 409 `publication_conflict` |
| `POST /v1/playback/resolve` | 在支持 HTTP-FLV 且已有该流就绪的节点间轮询，返回如 `{"url":"http://127.0.0.1:8000/live_stream/v1/live/demo.flv"}`。无流返回 404 `stream_not_found`，尚未就绪或正在关闭返回 503 `stream_not_ready` |
| `GET /v1/nodes` | `nodes[]` 列出实例、上报对端 IP、媒体端口、HTTP 播放能力与流数 |
| `GET /v1/streams` | `streams[]` 列出实例、应用名、流名、发布代次和就绪状态。以 `instance_id` 和 `publication_id` 区分不同节点及同名重推 |
| `PUT /v1/nodes/{instance_id}` | Agent 用服务器本次启动的 UUID 全量替换该实例的记录，成功返回 204。撤回请求体为 `{"state":"unavailable"}` |

推拉请求使用原始应用名和流名，每段最多 1024 字节，由调度器编码 URL。错误响应为 `{"code":"..."}`。无合适节点返回 503 `no_eligible_node`，协议方向不匹配返回 422 `unsupported_protocol`，未知协议或字段错误返回 400 `invalid_request`。

**单轨播放**　`ready` 表示当前版本已有音频样本或视频关键帧。RTMP 开播时，另一条轨道可能仍为 `unknown`。默认 Enhanced FLV 会为可能晚到的轨道保留标记，FFmpeg 可能长时间等待探测。已知只有音频或只有视频时，在返回的播放地址后分别追加 `?tracks=audio` 或 `?tracks=video`。这些[播放参数](#播放参数和凭据)由媒体服务器处理。

Agent 在首次同步完成、发布变化或就绪变化时上报，平时每 5 秒刷新。以下是一次完整上报的示例。

```json
{
  "state": "ready",
  "protocols": {
    "rtmp": {"enabled": true, "port": 1935},
    "http": {"enabled": true, "port": 8000}
  },
  "http_media": {"playback": ["httpflv"]},
  "streams": [
    {"app": "live", "stream": "demo", "publication_id": "019a421d-04a7-7000-913e-24822d87d5bb", "ready": true}
  ]
}
```

调度器仅在内存中保存最多 64 个实例、共 8192 条流，单次上报上限 4 MiB。距离最后一次成功上报满 15 秒的实例不再参与调度。Agent 发现节点离开就绪状态或 watch 断线时主动撤回。重连后从完整快照恢复。调度器重启后由 Agent 的下一次上报重建目录。

**停机**　在终端按 Ctrl+C，或在 Unix 上向进程发送 `SIGTERM`。Agent 等待在途上报结束，再尝试撤回节点。调度器确认撤回后，新请求立即停止选用该节点，已有媒体连接继续工作。若进程被强制终止或撤回未送达，调度器仍按最后一次成功上报计算 15 秒租约。Scheduler 停止接收新连接，最多等待 5 秒让现有 HTTP 请求结束。

**使用范围**　以上命令在同一台机器上运行多个节点。调度器没有鉴权，默认只监听回环地址。媒体服务器的 `local-development` 模式只允许回环监听，`public-playback` 禁止推流和读取节点状态。跨机部署需要另行提供合适的准入策略，并确保客户端能通过 Agent 上报连接的对端 IP 访问媒体端口。调度器不读取转发头，不预留名称或容量，也不创建 Relay 任务。详情见[选址与失效规则](design/12-stream-relay-and-clustering.md#66-推流与播放调度-poc)。

### 播放参数和凭据

HTTP-FLV、HTTP-fMP4、WHEP、RTSP 和 RTMP 播放共用前三个参数。HLS 和 DASH 按清单窗口播放，不使用 `replayGops`。应用名和流名分别按路径段编码。参数名区分大小写，重复键、未知键及空值均会被拒绝。WHIP 发布只使用路径，不带播放参数。

| 参数 | 可选值 | 默认行为 |
| :--- | :--- | :--- |
| `tracks` | `auto`、`audio`、`video` | `auto` 使用可用且能协商的轨道 |
| `replayGops` | 十进制整数 0–100。0 仅播放直播，仍接收解码配置 | 回放最近 1 个 GOP |
| `layer` | 精确匹配 RID，保留大小写。不能与 `tracks=audio` 同用 | 省略时自动选层，显式的 `layer=auto` 指名为 `auto` 的 RID |
| `flv` | 仅 HTTP-FLV 可用。支持 `standard`、`enhanced`、`enhanced-modex` | `enhanced`。仅 `enhanced-modex` 写入 ModEx |

标准 FLV 不能携带 Opus、AC-3 或 E-AC-3。请求 `?flv=standard` 时，如果响应前已知所选音频不兼容，服务返回 HTTP 406。可改用 `?flv=standard&tracks=video` 只取视频，或用增强 FLV 保留音频。若响应头发出后才收到不兼容的音频，服务会终止该响应。

`cmaf_window_segments` 控制期望的直播窗口段数。移除旧段后，HLS 播放列表仍需保留至少三倍 `EXT-X-TARGETDURATION` 的媒体时长，已公布的旧地址按此前列表的时长和该段时长继续保留。可见与暂存的媒体合计受每窗口 4,096 段、32,768 个 PART 和 256 MiB 的上限约束。

HTTP 和 RTSP 媒体请求通过 `Authorization` 请求头提交凭据。RTMP 的连接默认令牌来自 Connect 的 `app` 参数，当前流可通过自己的 `token` 覆盖该值。显式令牌无效时请求失败，切换目标时不会沿用上一条流的令牌。`tcUrl` 仅描述连接。

---

## 4. Workspace 工程结构

Rust 组件由 Cargo Workspace 管理，前端工程位于 `studio/`。

```text
media-server/
├── Cargo.toml                 # Workspace 根配置、共享依赖、可选特性与 profiling 构建配置
├── config/
│   ├── config.example.ini     # 服务端完整示例配置文件
│   └── monitoring/            # Prometheus + Grafana + Jaeger OTLP 一键本地监控栈
├── src/                       # 命令行二进制入口封装
│   ├── media_client.rs        #   -> yam_client 多协议推拉流客户端
│   ├── media_server.rs        #   -> yam_server 主流媒体服务器
│   ├── yam_agent.rs           #   -> yam_agent 节点发现与上报
│   ├── yam_scheduler.rs       #   -> yam_scheduler 推流和播放地址解析
│   ├── stun_client.rs         #   -> stun_client STUN / NAT 行为探测工具
│   ├── stun_server.rs         #   -> stun_server 独立 STUN 服务器
│   └── turn_server.rs         #   -> turn_server 独立 TURN 中继服务器
├── yam_server/                # 主服务器装配、CLI/环境变量覆盖与端到端集成测试
├── yam_client/                # CLI、合成测试源、推拉流与验证管线
├── cluster/                   # types 共享 HTTP 契约、agent 节点同步、scheduler 内存目录与选址
├── analyzer/                  # 桌面工作台、命令行、直播抓取和共享分析模型
│   ├── gpui/                  #   yams-analyzer 桌面应用与安装包
│   ├── cli/                   #   yams-probe 诊断、逐层检查、抓取与提取
│   ├── core/                  #   本地文件解析、索引、诊断与导出
│   └── live/                  #   直播抓取与传输记录
├── clients/                   # 各协议客户端及共享交付驱动
├── streamcenter/              # 核心流媒体中枢（Pub/Sub、多 GOP 缓存、MixQueue、Simulcast 调度）
├── stream-types/              # 跨协议共享的流标识、轨道选择、回放策略和批准属性
├── observability/             # 全栈可观测性原语（Counter/Rate/HdrHistogram/SSE/Prometheus/OTLP/pprof）
├── adapters/                  # 跨协议媒体帧桥接适配层
│   ├── mp4/                   #   mp4-adapter: MP4 与分片 MP4 的媒体映射与 CMAF 分片
│   ├── flv/                   #   flv-adapter: MediaFrame <-> Legacy & Enhanced FLV Tag 互转
│   ├── rtp/                   #   rtp-adapter: MediaFrame <-> RTP (H.264/HEVC/VP8/VP9/AV1/AAC/Opus) 封包解包
│   └── moq/                   #   moq-adapter: Sans-I/O MediaFrame <-> MSF Catalog + LOC Object 全编码互转
├── wire/                      # wire-codec: 零拷贝字节/位流读写器、单遍长度回填、CICP 码点与 RFC 4571 帧定界
├── codec/                     # 规范级零 I/O 视音频编解码语法与位流库
│   ├── common/                #   codec-common: 通用视音频配置、时间戳与多编码元数据抽象
│   ├── h264/                  #   codec-h264: H.264 NALU / RBSP / SPS / PPS / VUI / HRD / avcC
│   ├── hevc/                  #   codec-hevc: ITU-T H.265 2B NALU / PTL / VPS / SPS / PPS / hvcC / hvc1.*
│   ├── vvc/                   #   codec-vvc: H.266 Annex B / 参数集 / 单层访问单元
│   ├── vp8/                   #   codec-vp8: RFC 6386 布尔熵解码 / 帧头与分区检视 / vpcC v1 & FullBox
│   ├── vp9/                   #   codec-vp9: VP9 §6.2 未压缩头 / Annex B Superframe / vp09.* 参数串
│   ├── av1/                   #   codec-av1: AV1 OBU / leb128 / sequence_header_obu / av1C / av01.* 参数串
│   ├── av2/                   #   codec-av2: AV2 Annex B / 帧头 / 时间单元与参数绑定
│   ├── aac/                   #   codec-aac: MPEG-4 AudioSpecificConfig 全规格解析
│   └── opus/                  #   codec-opus: RFC 6716 TOC & Code 0..3 / SILK LBRR / RFC 7845 OpusHead & OpusTags / RFC 8486 Ambisonics / dOps
├── formats/                   # 纯协议报文格式与 Sans-I/O 编解码层
│   ├── mp4/                   #   mp4-formats: ISO BMFF 结构
│   ├── hls/                   #   hls-formats: HLS 及低延迟播放列表
│   ├── dash/                  #   dash-formats: MPEG-DASH 清单
│   ├── amf/                   #   amf-formats: AMF0 / AMF3 序列化与反序列化
│   ├── flv/                   #   flv-formats: FLV 与 Enhanced FLV Tag（FourCC / Multitrack / ModEx）格式
│   ├── rtmp/                  #   rtmp-formats: RTMP 握手、Chunk 与控制/命令消息
│   ├── rtsp/                  #   rtsp-formats: RTSP 1.0 / 2.0 报文与传输头解析
│   ├── sdp/                   #   sdp-formats: RFC 8866 SDP 核心解析与扩展注册框架
│   ├── rtp/                   #   rtp-formats: RTP / RTCP / 头部扩展 / H.264 / HEVC / VP8 / VP9 / AV1 / AAC / Opus / RTX / TWCC / REMB
│   ├── webrtc/                #   webrtc-formats: WebRTC SDP 扩展（ICE / DTLS / BUNDLE / MSID / RID / Simulcast）
│   ├── stun/                  #   stun-formats: RFC 8489 / RFC 5780 / RFC 8445 STUN 报文与完整性校验
│   ├── turn/                  #   turn-formats: RFC 8656 / RFC 8016 TURN 属性与 ChannelData 报文
│   ├── moq/                   #   moq-formats: MOQT-23 vi64、控制与数据流 / MSF-02 / LOC-05 / HTTP/3、QPACK 与 WebTransport（QUIC VarInt）
│   └── iana/                  #   iana-formats: IANA 地址族与传输协议号定义
├── proto/                     # 双端共享的 Sans-I/O 协议状态机
│   ├── moq/                   #   moq-proto 管理原生 QUIC 和 WebTransport 上的 MOQT 会话
│   ├── rtp/                   #   rtp-session 管理 RTP/RTCP 单轨与复用、NACK/RTX 和时钟锚点
│   └── turn/                  #   turn-proto 管理 TURN 客户端协议状态
├── transport/                 # 客户端与服务端共用的传输驱动
│   ├── net/                   #   yams-net 提供拨号、TLS、DTLS 与 WireTap
│   └── webrtc/                #   webrtc-transport 提供 WebRTC 套接字、候选地址解析与中继传输
├── servers/                   # 异步网络协议服务与 Sans-I/O 会话驱动层
│   ├── rtmp/                  #   rtmp-server: RTMP 推拉流服务
│   ├── rtsp/                  #   rtsp-server: RTSP 推拉流服务（TCP Interleaved & UDP）
│   ├── http/                  #   http-server: Axum HTTP 服务（FLV / fMP4 / CMAF / HLS / DASH / WHIP / WHEP / REST / Metrics）
│   ├── webrtc/                #   webrtc-server: ICE (Lite/Full) + ICE-TCP + DTLS-SRTP + RTX + Simulcast
│   ├── moq/                   #   moq-server: QUIC 端点、准入、发布代次和交付，双端共享 moq-proto 会话引擎
│   ├── stun/                  #   stun-server: Sans-I/O STUN 客户端/服务端引擎与网络服务
│   ├── turn/                  #   turn-server: Sans-I/O TURN 分配/中继引擎与网络服务
│   └── utils/                 #   server-utils: 服务生命周期总线与统一鉴权中间件
├── utils/                     # 乱序/分片重组缓冲特征、加密哈希、随机数与公共基础设施
├── debug_tools/               # 位流与协议报文转储调试辅助工具
├── stun_client/               # 独立 STUN 客户端应用组装层
├── stun_server/               # 独立 STUN 服务端应用组装层
├── turn_server/               # 独立 TURN 服务端应用组装层
├── landing/                   # 中英文官网、下载和在线 Studio 入口
└── studio/                    # YAMS Server 的 Studio 控制台（React 19 + TypeScript + Vite）
```

---

## 5. 快速开始与构建指南

### 用在线 Studio 连接本机

1. 在[官网快速开始](https://yams.zhuwenq.cc/#start)选择 macOS 或 Linux 和处理器架构，下载 `yam_server`。用 `uname -m` 查看架构，`arm64` 或 `aarch64` 对应 Apple Silicon 或 ARM64，`x86_64` 对应 Intel 或 x86_64。可以点击「复制给 Agent」，让本机 Agent 按指令校验、启动和检查端口。
2. 在下载目录执行页面给出的校验和解压命令。在解压出的服务端目录运行 `./yam_server -c config/config.example.ini`，保持终端运行。若 HTTP 端口已占用，可在命令末尾加 `--http-port 18080`。
3. 在同一台电脑上打开[在线 Studio](https://yams.zhuwenq.cc/studio/)，填写 `http://127.0.0.1:8000` 或更改后的 HTTP 地址，选择「连接服务器」。浏览器若询问，请允许该站点访问本地网络。[Chrome 本地网络访问说明](https://developer.chrome.com/blog/local-network-access)
4. 点击「推流 / 拉流」，在「WHIP 推流」选择「测试源」并点击「开始推流」。再切到「浏览器拉流」，选择 WHEP，点击「在流详情页播放」。可在流详情页尝试其他播放器，支持情况取决于浏览器与编码。
5. 结束时在 Studio 断开连接，在服务端终端按 Ctrl+C。关闭网页不会终止本机的 `yam_server` 进程。

若无法连接，先在终端运行 `curl -fsS http://127.0.0.1:8000/rest/v1/server-info`，检查返回的版本和 HTTP 端口。请求成功但网页失败时，检查浏览器站点权限和下方的来源配置。`127.0.0.1` 指向当前浏览器所在设备。浏览器或企业策略限制访问时，可使用本地 Studio，无需把服务暴露到局域网。

如需从源码运行，在仓库根目录执行 `cargo run --release --bin yam_server -- -c config/config.example.ini`，然后从第 3 步继续。

### 下载、校验与发布

在[官网下载区](https://yams.zhuwenq.cc/#downloads)选择产品和系统。可直接复制校验命令，或点「复制给 Agent」让本机 Agent 按步骤操作。每个命令行压缩包解压后都含有同名可执行文件，进入其所在目录再运行命令。按需下载即可。

| 产品 | [GitHub Releases](https://github.com/Leonezz/media-server/releases) 中的文件 | 使用方法 |
| --- | --- | --- |
| Client | `yam_client-vX.Y.Z-<平台>.tar.gz` | `./yam_client --help` |
| Analyzer · macOS 12+ | `yams-analyzer-vX.Y.Z-macos-<架构>.dmg` | 打开磁盘映像，把 YAMS Analyzer 拖入「应用程序」，从那里启动后推出磁盘映像 |
| Analyzer · Linux x86_64 | `yams-analyzer-vX.Y.Z-linux-x86_64.deb` | 在兼容的 Ubuntu 或 Debian 系统使用软件安装器打开，或运行 `sudo apt install ./文件名.deb`。从 X11 桌面的应用菜单启动，升级时安装新版 DEB |
| Analyzer · 便携版 | `yams-analyzer-vX.Y.Z-<平台>.zip` | 供免安装试用、Agent 和应用内更新使用。解压后运行 `YAMS Analyzer.app` 或 `yams-analyzer/yams-analyzer`。Linux 也可以在解压目录运行 `./install.sh`，安装到当前用户的 `~/.local/bin` |
| Analyzer 命令行版 | `yams-probe-vX.Y.Z-<平台>.tar.gz` | `./yams-probe doctor --demo` |
| Server | `yam_server-vX.Y.Z-<平台>.tar.gz` | `./yam_server -c config/config.example.ini`，示例配置只监听本机 |
| Pages | `yams-pages-vX.Y.Z.tar.gz` | 解压到静态站点根目录。中英文首页通过 `#analyzer` 展示桌面产品，`analyzer/` 与 `en/analyzer/` 仅供旧链接跳转，`media/analyzer/` 提供短片、字幕、截图和实拍样片。`studio/` 为在线控制台。通过 HTTP 或 HTTPS 提供访问，保留目录结构和 `.vtt` 的 `text/vtt` 类型 |
| 校验清单 | `SHA256SUMS` | 同一版本的每个安装包和归档各有一条 SHA-256。配置更新密钥时另附 `SHA256SUMS.sig` |

命令行产品提供 `macos-aarch64`、`macos-x86_64`、`linux-aarch64` 和 `linux-x86_64` 四个平台的独立包。桌面版不含 Linux ARM64，可使用 `yams-probe`。用 `uname -s` 和 `uname -m` 查看系统和架构。Apple Silicon 对应 `macos-aarch64`。Linux 的预编译包在 Ubuntu 24.04 上构建，较旧的系统可从源码编译。

从 Release 手动下载时，将安装包或归档和同版本 `SHA256SUMS` 放在同一个目录。下面以 macOS 的 Client 为例，把 `file` 改为实际文件名。Linux 使用 `sha256sum -c -`。校验成功后再按上表安装，只有命令行归档使用下面的 `tar` 命令。

```bash
file=yam_client-v0.1.0-macos-aarch64.tar.gz
awk -v file="$file" '$2 == file' SHA256SUMS | shasum -a 256 -c - &&
  tar -xzf "$file"
```

[发布工作流](../.github/workflows/yams-release.yml) 接受稳定标签 `vMAJOR.MINOR.PATCH` 和预发布标签 `vMAJOR.MINOR.PATCH-alpha.N`（N 为 1–255）。所有产品用同一份工作区版本和锁文件执行[原生平台打包与冒烟测试](../.github/workflows/yams-packages.yml)。Alpha 在 GitHub 标为 Pre-release，不占用 Latest，也不切换官网默认版本。手动运行和相关 PR 仅生成预览产物。标签构建的 Pages 包直接链接同版本的 GitHub Release。预览包将下载文件放在 `downloads/`，命令行归档后缀使用 `.tgz`，避免静态服务器自动解压破坏校验。

桌面端按平台分成编译与打包两个任务。标签构建先校验 PKCS#12 导出密码。签名或公证失败时，在同一次运行选择 **Re-run failed jobs**，可在中间产物保留的 7 天内复用已编译的程序和 ZIP 更新测试程序。打包前会核对编译任务传出的 SHA-256。发布任务照常检查所有安装包、更新签名和标签指向。

[打包用 Rust 工具链](../.github/actions/yams-rust/action.yml) 单独固定 nightly，升级时同时检查四种原生平台。依赖按产品、平台、编译器和依赖清单缓存。手动在 `master` 运行 **YAMS release** 可以预热默认分支的依赖，不会创建 Release。手动预览可对照 Intel Mac 的 3 路与 4 路编译。比较运行时核对各任务摘要中的编译器、锁文件摘要和缓存命中状态。

首个稳定版前，仅改动官网、Studio 或文档时，Pages 会尝试复用同仓库 `master` 上已验证、原生输入未变化的预览包，并再次检查下载内容。手动运行 **GitHub Pages** 可强制重新生成预览包。已有稳定版时官网始终使用稳定版清单。

以 `v0.1.0-alpha.2` 为例，程序和文件名保留完整版本。macOS 的短版本为 `0.1.0`，构建版本为 `0.1.0a2`。DEB 版本为 `0.1.0~alpha.2`，安装稳定版时可正常升级。Analyzer 稳定版仅提示新稳定版。Alpha 还可接收同一主、次、补丁版本的后续 Alpha，升级到稳定版后即回到稳定通道。

Analyzer 有两条独立的签名链。应用内更新使用可选的 Actions secret `ANALYZER_UPDATE_PRIVATE_KEY`（专用 Ed25519 PEM 私钥）。构建流程将公钥编入桌面端，签署最终的 `SHA256SUMS`。更新器只下载匹配平台的 ZIP，验证签名、包名、版本和校验值。未配置时仅支持手动安装，配置无效会阻止发布。通过 DEB 安装到 `/usr/bin` 的程序由系统包管理器负责升级。

macOS 稳定版和 Alpha 都先给 App 做 Developer ID 签名、公证并附加票据，再用同一份 App 生成 ZIP 和 DMG。DMG 另做签名、公证和票据验证。发布标签需要在 GitHub Actions Secrets 配置以下凭据，缺失时停止发布。PR、手动预览及首个稳定版前的 Pages 构建不接收这些凭据，使用临时签名，macOS 可能阻止打开。请保留系统安全检查。

| 用途 | GitHub Actions Secrets |
| --- | --- |
| 应用及 DMG 签名 | `ANALYZER_MAC_CERTIFICATE_BASE64` 为包含 Developer ID Application 证书和私钥的 PKCS#12 文件的 Base64 内容。`ANALYZER_MAC_CERTIFICATE_PASSWORD` 为导出密码 |
| 公证方式一 | `ANALYZER_NOTARY_KEY_BASE64` 为 App Store Connect 团队 API 密钥 `.p8` 的 Base64 内容，另填 `ANALYZER_NOTARY_KEY_ID` 和 `ANALYZER_NOTARY_ISSUER` |
| 公证方式二 | 不配置方式一时，使用 `ANALYZER_NOTARY_APPLE_ID`、`ANALYZER_NOTARY_TEAM_ID` 和 `ANALYZER_NOTARY_APP_PASSWORD`（Apple 账户的 App 专用密码） |

本地打包使用 `python3 analyzer/gpui/packaging/package.py --version X.Y.Z`，版本须与 `target/release/yams-analyzer --version` 一致。两端均需 `rsvg-convert`。Linux 另需 `dpkg-dev`。macOS 需 Xcode，在 Python 3.12 虚拟环境运行 `python3 -m pip install --require-hashes -r analyzer/gpui/packaging/requirements-macos.txt`。需要公证时追加 `--identity <签名身份的 SHA-1> --notary-profile <本机钥匙串配置名>`。使用 `security find-identity -v -p codesigning` 查看签名身份，使用 `xcrun notarytool store-credentials <配置名>` 交互式保存凭据。产物位于 `target/analyzer-dist/`。

### 从源码试用 Client 和 Analyzer

在仓库根目录运行。命令行示例自动退出。桌面版在 macOS 需要本机图形环境和 Xcode 命令行工具，在 Linux 构建时需要 X11、Fontconfig、xkbcommon 和 ALSA 开发库等，完整依赖见[桌面打包流程](../.github/workflows/yams-desktop.yml)。

```bash
cargo run --release --bin yam_client -- --format json pipe -i synthetic -o stats --max-frames 60
cargo run --release -p analyzer-cli --features tui,deep-analysis --bin yams-probe -- doctor --demo --format json
cargo run --release -p analyzer-cli --features deep-analysis -- video pixel landing/media/analyzer/train-passage.mp4 --record 453 --xy 326,325 --format json
# macOS
cargo run --release -p analyzer-gpui --bin yams-analyzer
# Linux X11
cargo run --release -p analyzer-gpui --bin yams-analyzer --features linux-desktop
```

### 环境要求

- **Rust**：Nightly 工具链（仓库根目录 [rust-toolchain.toml](../rust-toolchain.toml) 自动锁定 Rust 2024 Edition 所需版本）
- **cargo-nextest**（推荐本地并行测试运行器）：`brew install cargo-nextest` 或 `cargo install cargo-nextest --locked`
- **Node.js 22**（仅本地开发、构建或测试 Studio 时需要）

### 编译与测试

```bash
# 编译全部 Workspace Crates（推荐使用 --release 以获得完整的 1080p60 / 高码率加解密与转发性能）
cargo build --workspace --release

# 启用全量可观测性特性构建（含进程 CPU/RSS 统计、按需火焰图剖析与 OTLP 链路导出）
RUSTFLAGS="-C force-frame-pointers=yes" cargo build --profile profiling --features full-observability

# 运行全量单元与端到端集成测试（使用 cargo-nextest 跨 crate 并行 + 文档测试；未安装 nextest 时可用 cargo test --workspace）
cargo nextest run --workspace
cargo test --workspace --doc

# 代码静态检查与格式化
cargo clippy --workspace
cargo fmt
```

#### 可选 Cargo Feature Flags（根包 `yams` / `yam_server`）

| Feature 名称 | 默认状态 | 功能说明 |
| :--- | :---: | :--- |
| `cpu-stats` | 关闭 | 采集进程 CPU 使用率和驻留内存，Unix 使用 `getrusage`，Windows 使用进程时间和工作集接口（暴露于 `/rest/v1/system/cpu` 与 Studio 顶栏） |
| `cpu-profiling` | 关闭 | 包含 `cpu-stats`。仅 Unix 支持 `/debug/pprof/profile` 的 `SIGPROF` 采样和 SVG 火焰图 |
| `otlp` | 关闭 | 启用 OpenTelemetry OTLP/HTTP 分布式追踪导出器 |
| `full-observability` | 关闭 | 启用 `cpu-profiling` 和 `otlp`。Windows 可采集进程统计并导出 OTLP，能力报告以 `cpu_profiling_unavailable=unsupported_platform` 标明采样限制 |

### 可选的本地 Studio 开发环境

```bash
# 1. 启动主媒体服务器（读取示例配置）
./target/release/yam_server -c config/config.example.ini

# 2. 在新终端从仓库根目录启动开发服务器
cd studio
npm ci
npm run dev
# 浏览器打开 http://127.0.0.1:5173 即可进行浏览器 WHIP / MoQ 推流、多协议同屏拉流与拓扑诊断
```

在 `studio/` 运行 `npm run build:pages` 会将落地页和静态 Studio 打包到 `dist/pages/`。本地预览用 `npm run preview -- --outDir dist/pages`，打开 `http://127.0.0.1:4173/`。本地和 PR 预览默认提供源码启动指引。[Pages 工作流](../.github/workflows/pages.yml) 在首个正式 Release 前提供与站点同时构建的预览包，后续读取最近正式版的校验清单并固定下载版本。自托管时请将自己的页面来源精确加入 `local_browser_origins`，并在同一来源保留 `studio/`。

在仓库根目录用 `cargo build -p yams --bin yam_server` 构建调试服务端。在 `studio/` 执行 `npm ci` 后，按需安装对应版本的 Playwright 浏览器。例如在 Ubuntu 上运行 `npx playwright install --with-deps webkit` 可同时安装 WebKit 和系统依赖，安装系统包可能需要管理员权限。已有浏览器时也可单独运行 `npx playwright install-deps webkit`。启动失败时检查浏览器安装和运行库，单凭退出码 127 无法判定缺少哪个库。

回到仓库根目录运行以下握手检查。`--moq-handshake` 省略引擎时使用 Chromium。浏览器启动后，测试会在临时本机服务上检查安全上下文、`WebTransport` 构造器和 `WebTransport.prototype.protocol`。同一浏览器引擎在不同平台上的 API 可能不同。缺少任何一项都会在发起 CONNECT 前报错。只有实际协商到 `moqt-23`、拒绝错误证书指纹并成功重连才会通过。

```sh
npm --prefix studio run test:browser -- --moq-handshake=chromium
npm --prefix studio run test:browser -- --moq-handshake=firefox
npm --prefix studio run test:browser -- --moq-handshake=webkit
```

Chromium 检查可加环境变量 `STUDIO_CHROME_CHANNEL=chrome` 使用已安装的 Chrome。以下推拉检查还会验证来源与应用协议拒绝，并用两个页面验证实际音视频解码和会话回收。Chromium 走本机托管的 HTTPS Pages 测试页面，Firefox 和 WebKit 走回环地址。推拉检查要求浏览器支持相应的 WebCodecs 编解码器，Chromium 和 WebKit 使用 H.264，Firefox 使用 VP8，音频均为 Opus。CI 的 `--pages` 检查包含 Chrome 推拉，协商失败即报错。

```sh
npm --prefix studio run build:pages
npm --prefix studio run test:browser -- --moq
npm --prefix studio run test:browser -- --moq=firefox
npm --prefix studio run test:browser -- --moq=webkit
```

如果当前页面缺少 `WebTransport` 构造器，Studio 会提示并阻止启动 MoQ 推流，保留已有推流会话且不申请新的媒体源。即使具备该 API，仍需实际协商到 `moqt-23`。

WHIP 与 MoQ 共用浏览器推流会话。切换页签会保留正在推送的流。要改用另一种协议推送同一应用下的同名流，请先在抽屉顶部核对当前协议和流名，停止这次推流，再启动新协议。原协议页签也可以停止自己的推流。

Studio 按所选分辨率、帧率和码率探测视频编码器。H.264 会试编码一帧合成画面。明确失败时，界面默认选择首个可用的视频编码，已经手选的编码不会自动更换。探测等候 3 秒后仍未得到结果时，H.264 仍可选择。启动 H.264 推流时，编码器必须在 12 秒建会总时限内、连接前成功输出测试关键帧。

推流前，Studio 用实际音轨选择采集方式。如果浏览器的 `MediaStreamTrackProcessor` 只支持视频，或音轨需要转换采样率和声道数，Studio 从同源静态资源加载 AudioWorklet，以 48 kHz 双声道采集音频。采集缓冲最多容纳 1 秒音频（384 kB），编码队列最多容纳 50 块。超限或音轨意外结束时会停止推流并报告原因。

### 常用推拉流命令示例

如已获取 `yam_client`，可在另一个终端启动两分钟合成测试流，在 Studio 中选择 `live/demo` 播放。

```bash
./yam_client push http://127.0.0.1:8000/cmaf/v1/live/demo --protocol cmaf --size 640x360 --fps 25 --gop 50 --duration 2m
```

```bash
# 1. FFmpeg RTMP 推流（H.264 + AAC）
ffmpeg -re -f lavfi -i testsrc2=size=1280x720:rate=30 -f lavfi -i sine=frequency=1000:sample_rate=48000 \
  -c:v libx264 -pix_fmt yuv420p -profile:v baseline -g 60 -b:v 2500k \
  -c:a aac -ar 48000 -ac 2 -b:a 128k \
  -f flv rtmp://127.0.0.1:1935/live/camera_01

# 2. FFmpeg Enhanced RTMP 多编码推流（例如 HEVC / AV1 + Opus）
ffmpeg -re -f lavfi -i testsrc2=size=1280x720:rate=30 -f lavfi -i sine=frequency=1000:sample_rate=48000 \
  -c:v libx265 -pix_fmt yuv420p -g 60 -b:v 2000k \
  -c:a libopus -ar 48000 -ac 2 -b:a 128k \
  -f flv rtmp://127.0.0.1:1935/live/hevc_01

# 3. FFmpeg RTSP (TCP Interleaved) 推流（支持 H.264 / HEVC / VP8 / VP9 / AV1 + Opus / AAC）
ffmpeg -re -f lavfi -i testsrc2=size=1280x720:rate=30 -f lavfi -i sine=frequency=1000:sample_rate=48000 \
  -c:v libx264 -pix_fmt yuv420p -profile:v baseline -g 60 \
  -c:a libopus -ar 48000 -ac 2 \
  -f rtsp -rtsp_transport tcp rtsp://127.0.0.1:8554/live/camera_01

# 4. FFplay 多协议拉流验证
ffplay "http://127.0.0.1:8000/live_stream/v1/live/camera_01.flv?tracks=auto&replayGops=1&flv=enhanced"
ffplay rtmp://127.0.0.1:1935/live/camera_01                     # RTMP / Enhanced RTMP 拉流
ffplay -rtsp_transport tcp rtsp://127.0.0.1:8554/live/camera_01 # RTSP 拉流
```

### 独立 NAT 穿透工具（`stun_client` / `stun_server` / `turn_server`）

```bash
# 运行 STUN 客户端探测公网反射地址
cargo run --release --bin stun_client -- --server stun.l.google.com:19302 --protocol udp --family v4 --loglevel info

# 启动独立 STUN 服务器
cargo run --release --bin stun_server -- --protocol udp --family v4 --localaddr 0.0.0.0 --localport 3478 --loglevel info

# 启动独立 TURN 中继服务器前，设置 YAM_TURN_USERNAME 和 YAM_TURN_PASSWORD
cargo run --release --bin turn_server
```

独立的 `turn_server` 监听本机回环地址，默认使用 `RelayPeerPolicy::PublicOnly` 限制中继对端。`yam_client turn` 省略 `--peer` 时会在本机启动回显服务，因此直接配对时，即使分配已成功，`ChannelBind` 仍可能收到 403。排查时先核对对端策略和可达性。要在本机验证分配、回显和释放，可执行 `cargo test -p yam_client --test e2e turn_command_verifies_allocation_and_udp_echo`，该测试使用独立的回环服务，不修改部署策略。

---

## 6. 配置文件参考

启动前必须在配置文件的 `[access]` 段设置 `mode`，或设置环境变量 `YAM_ACCESS_MODE`。本地开发可选 `local-development`，所有监听地址都必须是回环地址。公开播放可选 `public-playback`，并用 `streams = live/demo,live/camera` 指定允许的流。公开播放不开放推流和管理接口。嵌入应用通过 `AppConfig::with_admission` 注入自己的身份和策略服务。CPU 性能剖析还需要明确授权。

**本机网页来源**　在 `local-development` 模式下，本机 Studio 的默认开发和预览来源（`http://127.0.0.1`、`http://localhost` 或 `http://[::1]`，端口 5173、4173）可用。示例通过 `local_browser_origins = https://yams.zhuwenq.cc` 额外信任官网。删除该行就只保留本地 Studio 来源。自托管时填入自己信任的完整来源，用逗号分隔，不带路径、尾部斜杠、凭据或通配符。可用 `YAM_ACCESS_LOCAL_BROWSER_ORIGINS` 或 `--local-browser-origins` 覆盖该列表。

这些来源可以访问本机开发模式允许的管理和媒体能力，请只填写可信站点。HTTP 请求和预检以及 MoQ WebTransport 建连都会检查浏览器来源。无 Origin 的原生客户端仍走协议鉴权。RTMP、RTSP 和原生 QUIC 无 HTTP CORS 预检。公开播放模式仍按允许的流授权，不能用来访问完整管理台。

未指定文件时，`yam_server` 默认开启 RTMP、RTSP 和 HTTP，关闭 WebRTC 与 MoQ。通过 `--config` 或 `YAM_CONFIG` 指定的 `.ini` 或 `.toml` 文件必须可读。未知配置项和非法值会阻止启动。

显式命令行参数优先于环境变量，环境变量优先于文件，缺省字段采用内置默认值。协议环境变量使用 `YAM_<协议>_<字段>`，例如 `YAM_RTMP_PORT=0` 让系统分配端口。MoQ 的会话数和待发送视频组数必须大于零。[示例配置](../config/config.example.ini)默认开启 RTMP、HTTP、RTSP、WebRTC 和 MoQ。其他监听器需要单独启用。

### 6.1 可选监听与存档

[完整示例](../config/config.example.ini)把新增监听绑定在回环地址并默认关闭。下面的端口是示例值。先选择需要的入口，再把对应段的 `enable` 改为 `true`。配置文件中不要保存实际口令或内容密钥。

| 配置段 | 示例值与使用条件 |
| --- | --- |
| `[rtmps_server]`、`[rtsps_server]` | 分别使用 TCP 1936、322。配置自己的证书时，`cert_path` 与 `key_path` 必须同时提供 |
| `[https_server]` | HTTPS 使用 TCP 8443。打开 `http3_enable` 后还需开放同端口 UDP。TLS 文件沿用同一对路径 |
| `[rtsp_server]` | 明文 RTSP 可配置 `multicast.enable`、`multicast.base_group`、`multicast.group_count`、`multicast.base_port`、`multicast.interface`、`multicast.ttl` 和 `multicast.loopback`。本机开发模式禁用组播 |
| `[srt_server]` | UDP 9000。`default_app` 与可选的 `default_stream` 补全路由。可调 `latency_ms`、`tlpktdrop`、`max_sessions` 和 `idle_timeout_ms`。启用 `require_encryption` 前通过 `YAM_SRT_PASSPHRASE` 提供口令，`pbkeylen` 的单位为字节 |
| `[rist_server]` | 默认 `profile = main` 只占用一个 UDP 端口（1968）。`profile = simple` 用 `port` 收发 RTP，用 `port + 1` 收发 RTCP。沿用示例端口时需同时预留并放行 UDP 1968、1969。`mode` 取 `ingest` 或 `egress`，用 `app` 与 `stream` 指定目标。另有 `buffer_ms`、`virt_dst_port`、`max_sessions` 和 `idle_timeout_ms` |
| `[gb28181_server]` | SIP 5060。设置 `server_id`、`domain`、`realm` 与 `auto_invite_channels`，通过 `YAM_GB28181_PASSWORD` 注入口令。`media_transport` 可选 `udp` 或 `tcp-passive`。设备端默认使用 SIP 服务器的 IP 作为媒体地址。若服务端用 `announced_media_ip` 在 SDP 中公布了另一个 IP，在设备推流 URL 中用 `mediaIp` 指定该单播 IP，地址族须与 SIP 服务器相同，例如 `sip://192.0.2.1:5060?mediaIp=192.0.2.2` |
| `[relay]` | `jobs` 是 JSON 数组，`YAM_RELAY_JOBS` 替换整份列表。`activation` 可选 `always`、`manual` 或仅拉流支持的 `on-demand`。`idle_timeout_ms` 控制最后一位消费者离开后的保留时间 |
| `[http_server]` 的 VOD 字段 | 先配置已有目录 `vod_root_dir`，再设置 `vod_record_live_cmaf`、`vod_max_recording_bytes` 和 `vod_max_total_bytes`。归档通过 `/vod/v1/{app}/{stream}/{file}` 读取 |
| `[http_server]` 的 CMAF 保护字段 | `cmaf_cenc_scheme` 取 `cenc` 或 `cbcs`。设置 `cmaf_cenc_kid` 和 `YAM_HTTP_CMAF_CENC_KEY_HEX`，按需提供 `cmaf_cenc_key_uri`。`cbcs` 还需要 `cmaf_cenc_constant_iv_hex`，`cenc` 禁止该字段 |

ONVIF 由客户端发起，DataChannel 与 SFrame 属于库接口。它们在服务端没有单独的 INI 段。

### 6.2 本机示例

```ini
[access]
mode = local-development
local_relay_control = false
local_browser_origins = https://yams.zhuwenq.cc

[relay]
jobs = []

[logger]
level = info
dir = ./logs/

[rtmp_server]
enable = true
address = 127.0.0.1
port = 1935
chunk_size = 60000
write_timeout_ms = 10000
read_timeout_ms = 10000

[rtmps_server]
enable = false
address = 127.0.0.1
port = 1936

[http_server]
enable = true
address = 127.0.0.1
port = 8000
fmp4_fragment_mode = low-latency
fmp4_max_fragment_duration_ms = 200
cmaf_window_segments = 6
cmaf_target_segment_duration_ms = 2000
cmaf_part_target_duration_ms = 250
cmaf_idle_timeout_ms = 30000
cmaf_eos_grace_ms = 15000

[https_server]
enable = false
address = 127.0.0.1
port = 8443
http3_enable = false

[rtsp_server]
enable = true
address = 127.0.0.1
port = 8554

[rtsps_server]
enable = false
address = 127.0.0.1
port = 322

[srt_server]
enable = false
address = 127.0.0.1
port = 9000
default_app = live
pbkeylen = 16
tlpktdrop = true

[rist_server]
enable = false
address = 127.0.0.1
port = 1968
profile = main
mode = ingest
app = live
stream = rist

[gb28181_server]
enable = false
address = 127.0.0.1
port = 5060
server_id = 34020000002000000001
domain = 3402000000
media_transport = udp
auto_invite_channels = true

[webrtc_server]
enable = true
address = 127.0.0.1
port = 8080
candidate_ips = 127.0.0.1
announced_ips =
ice_mode = lite
ice_tcp = best-effort
allow_tcp_fallback = true
require_dual_stack = false
ice_timeout_ms = 30000
ice_servers =

[moq_server]
enable = true
address = 127.0.0.1
port = 4443
webtransport_path = /moq
max_concurrent_sessions = 2048
max_pending_video_groups = 2
setup_timeout_ms = 5000
idle_timeout_ms = 30000

[observability]
otlp_enable = true
otlp_endpoint = http://127.0.0.1:4318/v1/traces
service_name = yam_server
prometheus_url = http://127.0.0.1:9090
grafana_url = http://127.0.0.1:3000
grafana_embed_url = http://127.0.0.1:3000/d/yams-overview/yams-media-server?orgId=1&kiosk
jaeger_url = http://127.0.0.1:16686
```

---

## 7. 标准文献与技术规范索引

下表汇总了 YAMS 代码库各模块直接实现或遵循的标准文献：

### IETF RFC 正式标准

| 标准编号 | 标准名称 | 对应模块 |
| :--- | :--- | :--- |
| [RFC 2104](https://www.rfc-editor.org/rfc/rfc2104) | HMAC: Keyed-Hashing for Message Authentication | `stun-formats`, `turn-formats` |
| [RFC 2326](https://www.rfc-editor.org/rfc/rfc2326) | Real Time Streaming Protocol (RTSP 1.0) | `rtsp-formats`, `rtsp-server` |
| [RFC 2630](https://www.rfc-editor.org/rfc/rfc2630) | Cryptographic Message Syntax | `flv-formats` |
| [RFC 3550](https://www.rfc-editor.org/rfc/rfc3550) | RTP: A Transport Protocol for Real-Time Applications | `rtp-formats`, `rtp-session`, `webrtc-server` |
| [RFC 3640](https://www.rfc-editor.org/rfc/rfc3640) | RTP Payload Format for Transport of MPEG-4 Elementary Streams | `rtp-formats`, `rtp-adapter` |
| [RFC 3711](https://www.rfc-editor.org/rfc/rfc3711) | The Secure Real-time Transport Protocol (SRTP) | `webrtc-server` |
| [RFC 3986](https://www.rfc-editor.org/rfc/rfc3986) | Uniform Resource Identifier (URI): Generic Syntax | `rtsp-formats` |
| [RFC 4571](https://www.rfc-editor.org/rfc/rfc4571) | Framing RTP and RTCP Packets over Connection-Oriented Transport | [`wire-codec`](../wire/src/rfc4571.rs)、`webrtc-client`、`webrtc-server`、`gb28181-client`、`gb28181-server` |
| [RFC 4585](https://www.rfc-editor.org/rfc/rfc4585) | Extended RTP Profile for RTCP-Based Feedback (RTP/AVPF) | `rtp-formats`, `webrtc-formats`, `webrtc-server` |
| [RFC 4588](https://www.rfc-editor.org/rfc/rfc4588) | RTP Retransmission Payload Format (RTX) | `rtp-formats`, `webrtc-server` |
| [RFC 5104](https://www.rfc-editor.org/rfc/rfc5104) | Codec Control Messages in the RTP Audio-Visual Profile with Feedback (CCM) | `rtp-formats`, `webrtc-server` |
| [RFC 5234](https://www.rfc-editor.org/rfc/rfc5234) | Augmented BNF for Syntax Specifications: ABNF | `rtsp-formats`, `sdp-formats` |
| [RFC 5322](https://www.rfc-editor.org/rfc/rfc5322) | Internet Message Format | `rtsp-formats` |
| [RFC 5576](https://www.rfc-editor.org/rfc/rfc5576) | Source-Specific Media Attributes in the Session Description Protocol (SDP) | `webrtc-formats`, `webrtc-server` |
| [RFC 5761](https://www.rfc-editor.org/rfc/rfc5761) | Multiplexing RTP Data and Control Packets on a Single Port (`rtcp-mux`) | `webrtc-formats`, `webrtc-server` |
| [RFC 5764](https://www.rfc-editor.org/rfc/rfc5764) | Datagram Transport Layer Security (DTLS) Extension to Establish Keys for SRTP | `webrtc-server` |
| [RFC 5780](https://www.rfc-editor.org/rfc/rfc5780) | NAT Behavior Discovery Using Session Traversal Utilities for NAT (STUN) | `stun-formats`, `stun-server`, `stun_client` |
| [RFC 6184](https://www.rfc-editor.org/rfc/rfc6184) | RTP Payload Format for H.264 Video | `rtp-formats`, `rtp-adapter`, `webrtc-server`, `rtsp-server` |
| [RFC 6347](https://www.rfc-editor.org/rfc/rfc6347) | Datagram Transport Layer Security Version 1.2 (DTLS 1.2) | `webrtc-server` |
| [RFC 6381](https://www.rfc-editor.org/rfc/rfc6381) | The `'Codecs'` and `'Profiles'` Parameters for `"Bucket"` Media Types | `codec-hevc`, `codec-vp9`, `codec-av1`, `moq-formats` |
| [RFC 6386](https://www.rfc-editor.org/rfc/rfc6386) | VP8 Data Format and Decoding Guide | `codec-vp8` |
| [RFC 6464](https://www.rfc-editor.org/rfc/rfc6464) | A Real-time Transport Protocol (RTP) Header Extension for Client-to-Mixer Audio Level Indication | `moq-formats` (LOC header extension) |
| [RFC 6544](https://www.rfc-editor.org/rfc/rfc6544) | TCP Candidates with Interactive Connectivity Establishment (ICE) | `webrtc-formats`, `webrtc-server` |
| [RFC 6716](https://www.rfc-editor.org/rfc/rfc6716) | Definition of the Opus Audio Codec | `codec-opus`, `codec-common`, `rtp-adapter`, `moq-adapter` |
| [RFC 6750](https://www.rfc-editor.org/rfc/rfc6750) | The OAuth 2.0 Authorization Framework: Bearer Token Usage | `server-utils` |
| [RFC 7541](https://www.rfc-editor.org/rfc/rfc7541) | HPACK: Header Compression for HTTP/2 (Canonical Huffman Table reused by QPACK) | `moq-formats` |
| [RFC 7587](https://www.rfc-editor.org/rfc/rfc7587) | RTP Payload Format for the Opus Speech and Audio Codec | `rtp-formats`, `rtp-adapter`, `webrtc-server`, `rtsp-server` |
| [RFC 7617](https://www.rfc-editor.org/rfc/rfc7617) | The 'Basic' HTTP Authentication Scheme | `server-utils` |
| [RFC 7675](https://www.rfc-editor.org/rfc/rfc7675) | Session Traversal Utilities for NAT (STUN) Usage for Consent Freshness | `webrtc-server` |
| [RFC 7714](https://www.rfc-editor.org/rfc/rfc7714) | AES-GCM Authenticated Encryption in the Secure Real-time Transport Protocol (SRTP) | `webrtc-server` |
| [RFC 7741](https://www.rfc-editor.org/rfc/rfc7741) | RTP Payload Format for VP8 Video | `rtp-formats`, `rtp-adapter`, `webrtc-server`, `rtsp-server` |
| [RFC 7798](https://www.rfc-editor.org/rfc/rfc7798) | RTP Payload Format for High Efficiency Video Coding (HEVC) | `rtp-formats`, `rtp-adapter`, `webrtc-server`, `rtsp-server` |
| [RFC 7826](https://www.rfc-editor.org/rfc/rfc7826) | Real-Time Streaming Protocol Version 2.0 (RTSP 2.0) | `rtsp-formats`, `rtsp-server` |
| [RFC 7845](https://www.rfc-editor.org/rfc/rfc7845) | Ogg Encapsulation for the Opus Audio Codec (`OpusHead` & `OpusTags`) | `codec-opus`, `flv-adapter`, `moq-adapter` |
| [RFC 7983](https://www.rfc-editor.org/rfc/rfc7983) | Multiplexing Scheme Updates for Secure Real-time Transport Protocol (SRTP) Extension for DTLS | `webrtc-server` |
| [RFC 8016](https://www.rfc-editor.org/rfc/rfc8016) | Mobility with Traversal Using Relays around NAT (TURN) | `turn-formats`, `turn-server` |
| [RFC 8122](https://www.rfc-editor.org/rfc/rfc8122) | Connection-Oriented Media Transport over the Transport Layer Security (TLS) Protocol in SDP | `webrtc-formats`, `webrtc-server` |
| [RFC 8285](https://www.rfc-editor.org/rfc/rfc8285) | A General Mechanism for RTP Header Extensions | `rtp-formats`, `webrtc-formats`, `webrtc-server` |
| [RFC 8445](https://www.rfc-editor.org/rfc/rfc8445) | Interactive Connectivity Establishment (ICE): A Protocol for Network Address Translator (NAT) Traversal | `stun-formats`, `webrtc-formats`, `webrtc-server` |
| [RFC 8446](https://www.rfc-editor.org/rfc/rfc8446) | The Transport Layer Security (TLS) Protocol Version 1.3 | `moq-server` |
| [RFC 8486](https://www.rfc-editor.org/rfc/rfc8486) | Ambisonics in an Ogg Opus Container (Channel Mapping Families 2 & 3) | `codec-opus` |
| [RFC 8489](https://www.rfc-editor.org/rfc/rfc8489) | Session Traversal Utilities for NAT (STUN) *(obsoletes RFC 5389)* | `stun-formats`, `stun-server`, `stun_client` |
| [RFC 8656](https://www.rfc-editor.org/rfc/rfc8656) | Traversal Using Relays around NAT (TURN): Relay Extensions to STUN *(obsoletes RFC 5766 & RFC 6156)* | `turn-formats`, `turn-server`, `turn_server` |
| [RFC 8829](https://www.rfc-editor.org/rfc/rfc8829) | JavaScript Session Establishment Protocol (JSEP) | `webrtc-formats`, `webrtc-server`, `http-server` |
| [RFC 8830](https://www.rfc-editor.org/rfc/rfc8830) | WebRTC MediaStream Identification in the Session Description Protocol (`msid`) | `webrtc-formats`, `webrtc-server`, `stream-center` |
| [RFC 8840](https://www.rfc-editor.org/rfc/rfc8840) | SIP Usage for Trickle ICE (`application/trickle-ice-sdpfrag`) | `webrtc-formats`, `webrtc-proto`, `webrtc-client`, `webrtc-server`, `http-server` |
| [RFC 8843](https://www.rfc-editor.org/rfc/rfc8843) | Negotiating Media Multiplexing Using the Session Description Protocol (`BUNDLE`) | `webrtc-formats`, `webrtc-server` |
| [RFC 8851](https://www.rfc-editor.org/rfc/rfc8851) | RTP Payload Format Restrictions (`a=rid`) | `webrtc-formats`, `webrtc-server` |
| [RFC 8852](https://www.rfc-editor.org/rfc/rfc8852) | RTP Stream Identifier Source Description (SDES `rtp-stream-id`) | `rtp-formats`, `webrtc-server` |
| [RFC 8853](https://www.rfc-editor.org/rfc/rfc8853) | Using Simulcast in Session Description Protocol (SDP) and RTP Sessions (`a=simulcast`) | `webrtc-formats`, `webrtc-server`, `stream-center` |
| [RFC 8866](https://www.rfc-editor.org/rfc/rfc8866) | SDP: Session Description Protocol *(obsoletes RFC 4566)* | `sdp-formats` |
| [RFC 9000](https://www.rfc-editor.org/rfc/rfc9000) | QUIC: A UDP-Based Multiplexed and Secure Transport | `moq-formats`, `moq-server` |
| [RFC 9110](https://www.rfc-editor.org/rfc/rfc9110) | HTTP Semantics | `http-server` |
| [RFC 9112](https://www.rfc-editor.org/rfc/rfc9112) | HTTP/1.1 | `http-server` |
| [RFC 9114](https://www.rfc-editor.org/rfc/rfc9114) | HTTP/3 | `moq-formats`, `moq-server` |
| [RFC 9204](https://www.rfc-editor.org/rfc/rfc9204) | QPACK: Field Compression for HTTP/3 | `moq-formats` |
| [RFC 9297](https://www.rfc-editor.org/rfc/rfc9297) | HTTP Datagrams and the Capsule Protocol | `moq-formats`, `moq-server` |
| [RFC 9328](https://www.rfc-editor.org/rfc/rfc9328) | RTP Payload Format for Versatile Video Coding (VVC) | `rtp-formats` |
| [RFC 9626](https://www.rfc-editor.org/rfc/rfc9626) | Video Frame Marking RTP Header Extension | `moq-formats` (LOC header extension) |
| [RFC 9628](https://www.rfc-editor.org/rfc/rfc9628) | RTP Payload Format for VP9 Video | `rtp-formats`, `rtp-adapter`, `webrtc-server`, `rtsp-server` |
| [RFC 9725](https://www.rfc-editor.org/rfc/rfc9725) | WebRTC-HTTP Ingestion Protocol (WHIP) | `http-server`, `ice-formats`, `webrtc-client`, `webrtc-server` |

### IETF Internet-Drafts

| 草案标识 | 草案名称 | 对应模块 |
| :--- | :--- | :--- |
| [`draft-ietf-wish-whep-05`](https://www.ietf.org/archive/id/draft-ietf-wish-whep-05.html) | WebRTC HTTP Egress Protocol (WHEP) | `http-server`, `ice-formats`, `webrtc-client`, `webrtc-server`, `studio` |
| [`draft-ietf-moq-transport-23`](https://www.ietf.org/archive/id/draft-ietf-moq-transport-23.html) | Media over QUIC Transport (MOQT `draft-23`) | `moq-formats`, `moq-adapter`, `moq-server`, `studio` |
| [`draft-ietf-moq-msf-02`](https://www.ietf.org/archive/id/draft-ietf-moq-msf-02.html) | Media over QUIC Streaming Format (MSF) | `moq-formats`, `moq-adapter`, `studio` |
| [`draft-ietf-moq-loc-05`](https://www.ietf.org/archive/id/draft-ietf-moq-loc-05.html) | Low Overhead Media Container (LOC) | `moq-formats`, `moq-adapter`, `studio` |
| [`draft-ietf-webtrans-http3-02`](https://www.ietf.org/archive/id/draft-ietf-webtrans-http3-02.html) | 浏览器 SETTINGS 与 CONNECT 协商 | `moq-formats`, `moq-proto` |
| [`draft-ietf-webtrans-http3-07`](https://www.ietf.org/archive/id/draft-ietf-webtrans-http3-07.html) | 浏览器 SETTINGS 与 CONNECT 协商 | `moq-formats`, `moq-proto` |
| [`draft-ietf-webtrans-http3-17`](https://www.ietf.org/archive/id/draft-ietf-webtrans-http3-17.html) | WebTransport over HTTP/3 | `moq-formats`, `moq-proto`, `studio` |
| [`draft-ietf-quic-reliable-stream-reset-11`](https://www.ietf.org/archive/id/draft-ietf-quic-reliable-stream-reset-11.html) | Reliable QUIC Stream Resets | `moq-proto` |
| [`draft-holmer-rmcat-transport-wide-cc-extensions-01`](https://datatracker.ietf.org/doc/html/draft-holmer-rmcat-transport-wide-cc-extensions-01) | RTP Extensions for Transport-Wide Congestion Control (TWCC) | `rtp-formats`, `webrtc-server` |
| [`draft-alvestrand-rmcat-remb-03`](https://datatracker.ietf.org/doc/html/draft-alvestrand-rmcat-remb-03) | RTCP Message for Receiver Estimated Maximum Bitrate (REMB) | `rtp-formats`, `webrtc-server` |

### ITU-T、ISO/IEC、AOMedia、W3C、CNCF 与行业规范

| 规范机构与编号 | 规范名称 | 对应模块 |
| :--- | :--- | :--- |
| **ITU-T Rec. H.264** / **ISO/IEC 14496-10** | Advanced Video Coding for Generic Audiovisual Services (AVC) | `codec-h264`, `codec-common` |
| **ITU-T Rec. H.265** / **ISO/IEC 23008-2** | High Efficiency Video Coding (HEVC) | `codec-hevc`, `codec-common` |
| [ITU-T H.222.0 (08/2023)](https://www.itu.int/rec/T-REC-H.222.0-202308-S/en) | Systems, Table 2-34 and §§2.6.129–132, 2.23 | `mpegts-formats`, `mpegts-adapter` |
| [Matroska Codec Mappings draft 22](https://www.ietf.org/archive/id/draft-ietf-cellar-codec-22.html#section-3.3.10) | VVC CodecID | `matroska-formats`, `analyzer-inputs` |
| [MP4RA Codecs](https://mp4ra.org/registered-types/codecs) / [Sample Entry Boxes](https://mp4ra.org/registered-types/sample-entry-boxes) | VVC sample entry and box identifiers | `mp4-formats` |
| [AV2-ISOBMFF draft 5e2d7a3](https://github.com/AOMediaCodec/av2-isobmff/blob/5e2d7a346571ab0474b4a8a72ceb4d7378e876a2/index.bs) | AV2 Codec ISO Media File Format Binding | `mp4-formats` |
| [MPEG w25891](https://www.mpeg.org/wp-content/uploads/mpeg_meetings/153_OnLine/w25891.zip) | Proposed extended PixelInformationBox syntax (§12.1.10) | `mp4-formats` |
| [ITU-T H.266 (01/2026)](https://www.itu.int/rec/T-REC-H.266-202601-I/en) | Versatile video coding (Annex B, parameter sets and picture assembly) | `codec-vvc`, `codec-h26x` |
| **ITU-T Rec. H.273** / **ISO/IEC 23091-2** | Coding-Independent Code Points (CICP) for Video Signal Type Identification | `wire-codec`, `codec-vp8`, `codec-vp9`, `codec-av1` |
| **ISO/IEC 14496-15** | Carriage of NAL Unit Structured Video in the ISO Base Media File Format (`avcC`, `hvcC`, Annex E.3) | `codec-h264`, `codec-hevc`, `flv-adapter`, `moq-adapter` |
| **ISO/IEC 14496-3** | Coding of Audio-Visual Objects — Part 3: Audio (MPEG-4 AAC) | `codec-aac`, `codec-common` |
| **AOMedia AV1 v1.0.0** | AV1 Bitstream & Decoding Process Specification (`OBU`, `sequence_header_obu`) | `codec-av1`, `codec-common` |
| [AOMedia AV2 v1.0.0](https://av2.aomedia.org/v1.0.0/index.html) | AV2 Bitstream & Decoding Process Specification (Annex B, OBU and sequence headers) | `codec-av2` |
| [AOMedia AV1-ISOBMFF v1.3.0](https://aomediacodec.github.io/av1-isobmff/v1.3.0.html) | AV1 Codec ISO Media File Format Binding (`AV1CodecConfigurationRecord` / `av1C` & `av01.*`) | `codec-av1`, `flv-adapter`, `mp4-adapter`, `moq-adapter` |
| **AOMedia RTP AV1 v1.0** | RTP Payload Format for AV1 (Aggregation Header, OBU Elements & `fmtp`) | `rtp-formats`, `rtp-adapter`, `webrtc-server`, `rtsp-server` |
| **WebM VP9 v0.6** | VP9 Bitstream & Decoding Process Specification (§6.2 Uncompressed Header & Annex B Superframes) | `codec-vp9`, `codec-common` |
| **WebM VP-ISOBMFF** | VP Codec ISO Media File Format Binding (`VPCodecConfigurationRecord` / `vpcC` v1 & `vp09.*`) | `codec-vp8`, `codec-vp9`, `flv-adapter`, `moq-adapter` |
| **Xiph.Org Opus-ISOBMFF** | Encapsulation of Opus in ISO Base Media File Format (`OpusSpecificBox` / `dOps`) | `codec-opus` |
| **Adobe RTMP v1.0** | Real-Time Messaging Protocol Specification | `rtmp-formats`, `rtmp-server` |
| **Adobe AMF0 / AMF3** | Action Message Format — AMF 0 & AMF 3 Specifications | `amf-formats`, `rtmp-formats`, `flv-formats` |
| **Adobe FLV v10.1** | Adobe Flash Video File Format Specification Version 10.1 | `flv-formats`, `flv-adapter`, `http-server` |
| **Veovera Enhanced RTMP v1 / v2** | Enhanced RTMP & Enhanced FLV Specification (FourCC Video/Audio, Multitrack & `ModEx`) | `flv-formats`, `flv-adapter`, `rtmp-formats`, `rtmp-server` |
| **W3C WebTransport** | WebTransport API Specification | `moq-server`, `studio` |
| **W3C WebCodecs** | WebCodecs API & WebCodecs Codec Registry | `moq-formats`, `moq-adapter`, `studio` |
| **W3C Media Source Extensions** | Media Source Extensions (MSE) | `studio` (HTTP-FLV / HTTP-fMP4 / HLS / DASH playback) |
| **W3C Server-Sent Events** | Server-Sent Events (`text/event-stream`) | `http-server`, `studio` |
| **W3C Trace Context** | Trace Context (`traceparent`) | `observability`, `http-server` |
| **CNCF OpenTelemetry** | OpenTelemetry Protocol (OTLP/HTTP Traces Specification) | `observability` |
| **CNCF OpenMetrics 1.0** | OpenMetrics / Prometheus Text Exposition Format | `observability`, `http-server` |

---

## 8. License

工作区在 [Cargo.toml](../Cargo.toml) 中声明使用 MIT 许可证。
