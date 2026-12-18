# YAMS — Yet Another Media Server

**YAMS** 是一个基于 **Rust 2024 Edition** 构建的高性能、模块化、全协议实时流媒体服务器。项目以 **Sans-I/O 协议状态机**、**协议无关中心化媒体总线（`StreamCenter`）** 与 **零锁热路径全栈可观测性** 为核心设计理念，原生支持 **H.264/AVC、H.265/HEVC、VP8、VP9、AV1** 五种视频编码与 **AAC、Opus** 两种音频编码的规范级零拷贝位流解析，全面打通传统直播协议（**RTMP / Enhanced RTMP / HTTP-FLV / RTSP**）、超低延迟实时通信协议（**WebRTC WHIP/WHEP / ICE / DTLS-SRTP / Simulcast / RTX**）、下一代 **IETF Media over QUIC（MOQT / MSF / LOC / WebTransport）** 以及完整的 **STUN / TURN** NAT 穿透基础设施，并配套实时可视化调试与剖析控制台 **YAMS Studio**。

---

## 目录

- [1. 系统架构全景](#1-系统架构全景)
- [2. 功能全景与标准文献映射](#2-功能全景与标准文献映射)
  - [2.1 媒体接入与分发协议](#21-媒体接入与分发协议)
  - [2.2 实时传输、安全加密与拥塞丢包恢复](#22-实时传输安全加密与拥塞丢包恢复)
  - [2.3 NAT 穿透、连通性检测与中继基础设施](#23-nat-穿透连通性检测与中继基础设施)
  - [2.4 视音频编解码器与容器元数据规范](#24-视音频编解码器与容器元数据规范)
  - [2.5 流媒体中枢与跨协议互转矩阵](#25-流媒体中枢与跨协议互转矩阵)
  - [2.6 接入鉴权、全栈可观测性与性能剖析](#26-接入鉴权全栈可观测性与性能剖析)
  - [2.7 YAMS Studio 实时流媒体控制台](#27-yams-studio-实时流媒体控制台)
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
│  │ RTMP / eRTMP │  │ RTSP 1.0/2.0 │  │ • HTTP-FLV         │  │ • Native QUIC (moqt)    │  │
│  └──────┬───────┘  └──────┬───────┘  │ • WHIP / WHEP / ICE│  │ • WebTransport / HTTP/3 │  │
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
│ │ • MOQT / MSF / LOC   │       │ • ICE Lite/Full & TCP   │       │ • YAMS Studio (:5173)│ │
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
| **RTSP 1.0 / 2.0 推流与拉流** | `rtsp-formats`<br>`rtsp-server`<br>`TCP :8554` | • 推流：`OPTIONS` → `ANNOUNCE`（SDP 解析）→ `SETUP` → `RECORD` → `TEARDOWN`<br>• 拉流：`OPTIONS` → `DESCRIBE`（SDP 生成）→ `SETUP` → `PLAY` → `TEARDOWN`<br>• 全编码 SDP `a=rtpmap` / `a=fmtp` 协商与 RTP 收发：覆盖 `H264`、`H265`、`VP8`、`VP9`、`AV1`、`mpeg4-generic`（`AAC-hbr`）与 `opus`<br>• 同时支持 **TCP Interleaved（`$` 通道交织）** 与 **UDP 单播** 双模式承载 RTP/RTCP，支持 `Range`（`NPT` / `SMPTE` / `UTC`）与 `RTP-Info` 头解析 | • **IETF RFC 2326** (*Real Time Streaming Protocol — RTSP 1.0*)<br>• **IETF RFC 7826** (*Real-Time Streaming Protocol Version 2.0*)<br>• **IETF RFC 3986** (*URI Generic Syntax*) |
| **WebRTC HTTP 信令接入（WHIP）与拉流（WHEP）** | `http-server`<br>`webrtc-server`<br>`TCP :8000`（信令）<br>`UDP/TCP :8080`（媒体） | • 标准 HTTP `POST` SDP Offer/Answer 协商，返回 `201 Created`、会话资源 `Location`、`ETag` 与 `Link: <turn/stun>; rel="ice-server"` 头<br>• 支持 `H264`、`H265`、`VP8`、`VP9`、`AV1` 全视频编码与 `opus` 音频动态 Payload Type、`fmtp` 参数匹配及带内序列参数集实时提取<br>• 通过路径定位流（`/webrtc/v1/whip/{app}/{stream}`、`/webrtc/v1/whep/{app}/{stream}`）<br>• 支持 `PATCH`（`application/trickle-ice-sdpfrag`）增量候选注入、零中断 **ICE Restart** 及 `DELETE` 会话销毁 | • **IETF RFC 9725** (*WebRTC-HTTP Ingestion Protocol — WHIP*)<br>• **IETF `draft-ietf-wish-whep`** (*WebRTC HTTP Egress Protocol — WHEP*)<br>• **IETF RFC 8829** (*JSEP: JavaScript Session Establishment Protocol*)<br>• **IETF RFC 8840** (*Trickle ICE SDP Fragmentation*) |
| **IETF Media over QUIC（MoQ）原生 QUIC 与 WebTransport 推拉流** | `moq-formats`<br>`moq-adapter`<br>`moq-server`<br>`UDP :4443` | • 单 UDP 端口双栈复用 **Native QUIC**（ALPN `moqt` / `moqt-23`）与浏览器 **HTTP/3 WebTransport**（ALPN `h3`，默认连接路径 `/moq`，流由 Track Namespace 指定）<br>• 完整实现 MOQT 控制流（`CLIENT_SETUP` / `SERVER_SETUP` / `GOAWAY` / `MAX_REQUEST_ID` / `REQUESTS_BLOCKED`）与每请求独立双向流（`SUBSCRIBE` / `PUBLISH` / `PUBLISH_NAMESPACE` / `SUBSCRIBE_NAMESPACE` / `FETCH` / `TRACK_STATUS` / `REQUEST_UPDATE`）<br>• MSF Catalog 与 LOC 媒体桥接全面支持 `avc1.*`/`avc3.*`、`hvc1.*`/`hev1.*`、`vp8`、`vp09.*`、`av01.*`、`opus`（含 Base64 `OpusHead` `initData`）与 `mp4a.40.*`<br>• 数据面支持单向流 `SUBGROUP_HEADER`（Video GOP-per-Group / Audio Frame-per-Group）与 `OBJECT_DATAGRAM`，支持 Standalone 及 Relative/Absolute Joining `FETCH` 追帧<br>• 自动生成并热轮换 `<= 14` 天有效期 ECDSA P-256 自签证书，通过 `/rest/v1/server-info` 下发 SHA-256 指纹供浏览器 `WebTransport` `serverCertificateHashes` 免 CA 直连 | • **IETF `draft-ietf-moq-transport`** (*Media over QUIC Transport — MOQT draft-23*)<br>• **IETF `draft-ietf-moq-msf`** (*MOQ Streaming Format — MSF Catalog*)<br>• **IETF `draft-ietf-moq-loc`** (*Low Overhead Media Container — LOC*)<br>• **IETF RFC 9000** (*QUIC: A UDP-Based Multiplexed and Secure Transport*)<br>• **IETF RFC 9114** (*HTTP/3*)<br>• **IETF RFC 9204** (*QPACK: Field Compression for HTTP/3*)<br>• **IETF RFC 9297** (*HTTP Datagrams and the Capsule Protocol*)<br>• **IETF `draft-ietf-webtrans-http3`** (*WebTransport over HTTP/3*)<br>• **W3C WebTransport API** |

---

### 2.2 实时传输、安全加密与拥塞丢包恢复

| 功能模块 | 所属 Crate | 核心能力描述 | 涉及标准与技术规范 |
| :--- | :--- | :--- | :--- |
| **RTP / RTCP 核心会话与传输统计** | `rtp-formats`<br>`rtp-session` | • RTP 固定头、CSRC、扩展头、Padding 编解码，16-bit 序列号回绕（ROC）与扩展序列号解算<br>• RTCP 复合包解析与生成：`SR`（Sender Report，含 NTP↔RTP 时间戳映射）、`RR`（Receiver Report）、`SDES`（`CNAME`）、`BYE`、`APP`<br>• 精确实现区间丢包率计算、到达间隔抖动（Interarrival Jitter）平滑估算及 RTCP 发送定时器重评估（Timer Reconsideration）<br>• 支持单端口 RTP/RTCP 复用（`a=rtcp-mux`）与 `SSRC` / `ssrc-group`（`FID` / `SIM`）源属性协商 | • **IETF RFC 3550** (*RTP: A Transport Protocol for Real-Time Applications*, §6.3, Appendix A.1 / A.3 / A.8)<br>• **IETF RFC 5761** (*Multiplexing RTP Data and Control Packets on a Single Port*)<br>• **IETF RFC 5576** (*Source-Specific Media Attributes in SDP*) |
| **RTP 头部扩展体系** | `rtp-formats`<br>`webrtc-formats` | • 同时支持 One-Byte（`0xBEDE`）与 Two-Byte（`0x1000`）RTP 头部扩展读写与动态 `a=extmap` URI 映射<br>• 已内置 `sdes:mid`、`sdes:rtp-stream-id`（RID）、`sdes:repaired-rtp-stream-id`（RTX 修复流关联）、`transport-wide-cc` 包级传输序号及 `abs-send-time`（6.18 固定点绝对发送时间） | • **IETF RFC 8285** (*A General Mechanism for RTP Header Extensions*)<br>• **IETF RFC 8843** (*BUNDLE — `sdes:mid`*)<br>• **IETF RFC 8852** (*RTP Stream Identifier Source Description — `rtp-stream-id`*)<br>• **IETF `draft-holmer-rmcat-transport-wide-cc-extensions-01`** |
| **RTP 视音频净荷封装与解封装** | `rtp-formats`<br>`rtp-adapter` | • **H.264**：完整支持 Single NALU、聚合包（`STAP-A`、`STAP-B`、`MTAP16`、`MTAP24`）与分片单元（`FU-A`、`FU-B`），支持 `profile-level-id`、`packetization-mode` 与 `sprop-parameter-sets` 解析生成<br>• **H.265 / HEVC**：完整支持 Single NALU（`0..=47`）、聚合包（`AP`, Type `48`）、分片单元（`FU`, Type `49`）与 `PACI`（Type `50`），支持 `profile-space` / `profile-id` / `tier-flag` / `level-id` / `sprop-vps` / `sprop-sps` / `sprop-pps` SDP `fmtp` 编解码<br>• **VP8**：完整支持 1–6 字节扩展载荷描述符（`X` / `N` / `S` / `PID`、7/15-bit `PictureID`、`TL0PICIDX`、`TID`/`Y`/`KEYIDX`）、分片重组与丢包帧边界保护，支持 `max-fr` / `max-fs` `fmtp` 参数<br>• **VP9**：完整支持 Non-Flexible（`F=0`）与 Flexible（`F=1`，`1..=3` 项 `P_DIFF`）双模式描述符、时空层头（`TID`/`U`/`SID`/`D`）与 Scalability Structure（`SS`）编解码，支持 `profile-id` / `max-fr` / `max-fs` `fmtp` 参数<br>• **AV1**：完整支持 1 字节 `Aggregation Header`（`Z | Y | W | N`）、显式计数（`W=1..=3`）与 `leb128()` 动态长度（`W=0`）多 OBU 聚合及跨 RTP 包 OBU 分片重组，支持 `profile` / `level-idx` / `tier` `fmtp` 参数<br>• **AAC**：支持 `mpeg4-generic`（`AAC-hbr` 高码率模式）AU-headers-length / AU-header 多帧聚合与分片解封装<br>• **Opus**：支持 Opus RTP 载荷打包检视及全量 RFC 7587 `fmtp` 强类型双向协商（`maxplaybackrate`、`sprop-maxcapturerate`、`maxaveragebitrate`、`ptime`/`minptime`/`maxptime`、`stereo`/`sprop-stereo`、`cbr`、`useinbandfec`、`usedtx`） | • **IETF RFC 6184** (*RTP Payload Format for H.264 Video*)<br>• **IETF RFC 7798** (*RTP Payload Format for High Efficiency Video Coding — HEVC*)<br>• **IETF RFC 7741** (*RTP Payload Format for VP8 Video*)<br>• **IETF RFC 9628** (*RTP Payload Format for VP9 Video*)<br>• **AOMedia RTP Payload Format for AV1 v1.0**<br>• **IETF RFC 3640** (*RTP Payload Format for Transport of MPEG-4 Elementary Streams*)<br>• **IETF RFC 7587** (*RTP Payload Format for the Opus Speech and Audio Codec*) |
| **丢包检测、乱序重排与重传恢复（NACK / RTX / PLI / FIR）** | `rtp-formats`<br>`webrtc-server` | • **上行入站（WHIP）**：基于 `RtpTrivialSequencer` 乱序重排缓冲与 `LossDetector` 间隙追踪生成周期性 RTCP Generic `NACK` 位图；支持 `video/rtx` 关联流（`a=fmtp:... apt=<pt>` + `a=ssrc-group:FID` 或 `repaired-rtp-stream-id`）OSN 原包恢复；遇关键帧丢失或首帧缺失主动发送 `PLI` / `FIR`<br>• **下行出站（WHEP）**：维护每轨道 RTP 历史发送环形缓存，收到客户端 `NACK` 后优先通过协商的 `RTX` SSRC/PT 重传，未协商 RTX 时自动回退原流重传 | • **IETF RFC 4585** (*Extended RTP Profile for RTCP-Based Feedback — RTP/AVPF: Generic NACK & PLI*)<br>• **IETF RFC 4588** (*RTP Retransmission Payload Format — RTX*)<br>• **IETF RFC 5104** (*Codec Control Messages in RTP/AVPF — FIR*) |
| **带宽评估反馈（TWCC / REMB）与 MoQ 慢消费者防堆积控制** | `rtp-formats`<br>`webrtc-server`<br>`moq-server` | • **WebRTC 上行**：记录每个入站 RTP 包的传输层序号与微秒级到达时刻，周期构造 **TWCC**（Run Length Chunk / 1-bit & 2-bit Status Vector Chunk + Recv Delta）及 **REMB** 反馈包驱动推流端拥塞控制器<br>• **WebRTC 下行**：解析拉流端发回的 TWCC / REMB 反馈实时提取对端带宽估计并暴露至监控面板<br>• **MoQ 下行**：严格按 QUIC 流优先级调度（Control `0` > Audio `16` > Video `64+`），结合底层 `quinn-proto` 流发送缓冲排空回调追踪真实未确认视频 Group 数，超阈值时主动对陈旧 GOP 发出 `RESET_STREAM` 实现跳帧追赶零堆积 | • **IETF `draft-holmer-rmcat-transport-wide-cc-extensions-01`** (*Transport-Wide Congestion Control*)<br>• **IETF `draft-alvestrand-rmcat-remb-03`** (*RTCP Message for Receiver Estimated Maximum Bitrate*)<br>• **IETF RFC 9000** (*QUIC Stream Prioritization & `RESET_STREAM`*, §2.3, §4.5, §19.4) |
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
| **H.265 / HEVC 视频语法与配置记录** | `codec-hevc`<br>`codec-common` | • 2 字节 NAL Unit Header（6-bit `HevcNaluType`、`HevcLayerId`、非零 3-bit `HevcTemporalIdPlus1`）与零拷贝 `HevcNalUnit` RBSP 解转义<br>• 完整解析与生成 `profile_tier_level()`、`HevcVps`、`HevcSps`（含 `conformance_window` 裁剪宽高换算与 `HevcBitDepth` 校验）及 `HevcPps`<br>• 完整实现 `HEVCDecoderConfigurationRecord`（`hvcC`）及 ISO/IEC 14496-15 Annex E.3 `hvc1.*` / `hev1.*` RFC 6381 参数串双向解析 | • **ITU-T Rec. H.265** / **ISO/IEC 23008-2** (*High Efficiency Video Coding*)<br>• **ISO/IEC 14496-15 §8.3.3.1.2 & Annex E.3**<br>• **IETF RFC 6381** |
| **VP8 视频帧头、算术熵解码与 `vpcC`** | `codec-vp8`<br>`codec-common` | • RFC 6386 §7.3 布尔算术熵解码器（`Vp8BoolDecoder`）、§9.1–§9.2 3 字节未压缩帧标签、关键帧起始码（`0x9D 0x01 0x2A`）、14-bit 尺寸与上采样比例、`color_space` / `clamping_type` O(1) 零分配检视与零拷贝 `Vp8Frame` 分区切片<br>• 完整实现 WebM / ISO-BMFF `VPCodecConfigurationRecord`（8 字节裸 `vpcC` 与 12 字节 `VpcCFullBox` 自适应解析生成） | • **IETF RFC 6386** (*VP8 Data Format and Decoding Guide*)<br>• **WebM VP Codec ISO Media File Format Binding (`vpcC` v1)** |
| **VP9 未压缩头、Superframe 与 `vp09.*`** | `codec-vp9`<br>`codec-common` | • VP9 Bitstream Spec §6.2 未压缩帧头解析与生成（Profile 0–3、8/10/12-bit、`ShowExistingFrame` / `KeyFrame` / `IntraOnly` / `InterFrame`、色彩空间至 CICP 三元组映射、编码尺寸与渲染尺寸）<br>• Annex B Superframe 索引零拷贝拆包（`split_superframe`）与打包（`pack_superframe`），以及 `vp09.PP.LL.DD...` WebCodecs 参数串双向解析 | • **WebM VP9 Bitstream & Decoding Process Specification (v0.6)**<br>• **WebM VP Codec ISO Media File Format Binding**<br>• **IETF RFC 6381** |
| **AV1 OBU 流、序列头与 `av1C`** | `codec-av1`<br>`codec-common` | • AV1 §5.3 Open Bitstream Unit（`Av1ObuHeader`、可选扩展头 `temporal_id`/`spatial_id`、`leb128()` 长度定界）零拷贝流式切分与重封装<br>• AV1 §5.5 `sequence_header_obu()` 与 `color_config()` 跨字段规范校验解析与生成，Temporal Unit 关键帧快速检视<br>• 完整实现 AV1-ISOBMFF v1.2.0 `AV1CodecConfigurationRecord`（`av1C`）及 `av01.<profile>.<level><tier>.<bitDepth>...` RFC 6381 参数串双向解析 | • **AOMedia AV1 Bitstream & Decoding Process Specification v1.0.0**<br>• **AOMedia AV1 Codec ISO Media File Format Binding v1.2.0**<br>• **IETF RFC 6381** |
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

记全视频编码集合 **`V_ALL = {H.264, HEVC, VP8, VP9, AV1}`**：

| 推流协议 (Ingest) ＼ 拉流协议 (Egress) | **HTTP-FLV / Enhanced FLV** | **RTMP / Enhanced RTMP** | **RTSP** | **WebRTC (WHEP)** | **MoQ (QUIC / WT)** |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **RTMP / Enhanced RTMP** (`V_ALL + AAC / Opus`) | ✅ *(V_ALL + AAC / Opus²)* | ✅ *(V_ALL + AAC / Opus)* | ✅ *(V_ALL + AAC / Opus)* | ✅ *(V_ALL + Opus¹)* | ✅ *(V_ALL + AAC / Opus)* |
| **RTSP** (`V_ALL + AAC / Opus`) | ✅ *(V_ALL + AAC / Opus²)* | ✅ *(V_ALL + AAC / Opus)* | ✅ *(V_ALL + AAC / Opus)* | ✅ *(V_ALL + Opus¹)* | ✅ *(V_ALL + AAC / Opus)* |
| **WebRTC (WHIP)** (`V_ALL + Opus`, 含 Simulcast) | ✅ *(V_ALL + Opus²)* | ✅ *(V_ALL + Opus)* | ✅ *(V_ALL + Opus)* | ✅ *(V_ALL + Opus，含 Simulcast 切层)* | ✅ *(V_ALL + Opus)* |
| **MoQ (QUIC / WebTransport)** (`V_ALL + Opus / AAC`) | ✅ *(V_ALL + Opus / AAC²)* | ✅ *(V_ALL + Opus / AAC)* | ✅ *(V_ALL + Opus / AAC)* | ✅ *(V_ALL + Opus¹)* | ✅ *(V_ALL + Opus / AAC)* |

> **说明**（当前无服务端视音频转码，保持零转码超低延迟直通）：
> 1. 浏览器标准 WebRTC `WHEP` 音频仅协商 `Opus`（RFC 7587）；当上游推流音频为 `AAC` 时，WHEP 正常下发 `V_ALL` 任意协商视频轨并自动跳过不兼容的 `AAC` 音频轨。
> 2. HTTP-FLV 默认使用 Enhanced FLV。仅支持传统 FLV 的播放器可指定 `flv=standard`。此模式只输出能用标准 FLV 封装的轨道。

---

### 2.6 接入鉴权、全栈可观测性与性能剖析

| 功能模块 | 所属 Crate / 编译特性 | 核心能力描述 | 涉及标准与技术规范 |
| :--- | :--- | :--- | :--- |
| **协议准入与授权** | `server-utils` | `AdmissionService` 统一验证身份与动作范围。RTMP、RTSP、HTTP-FLV、WHIP/WHEP 与 MoQ 在各自入口解析凭据，播放、发布、资源控制和管理操作独立授权。 | [准入设计](docs/design/05-admission-and-middleware.md) |
| **Prometheus / OpenMetrics 指标导出** | `observability`<br>`http-server` (`GET /metrics`) | • 导出全量活跃流数、协议级会话计数、上下行字节/帧吞吐、重传/丢包计数、TURN 分配统计及进程级 CPU/内存指标，可直接接入 Prometheus 与 Grafana | • **CNCF OpenMetrics 1.0** / **Prometheus Text Exposition Format 0.0.4** |
| **OpenTelemetry 分布式链路追踪** | `observability` · `--features otlp` | 通过 OpenTelemetry SDK 批量导出 OTLP/HTTP Protobuf。跨任务保留父 Span，订阅与发布用 Span Link 关联。导出队列有容量上限。 | [观测设计](docs/design/06-observability.md) |
| **REST 实时内省与 SSE 事件总线** | `observability`<br>`http-server` | • 所有协议会话（WebRTC / MoQ / RTMP / RTSP / HTTP-FLV / TURN / StreamCenter）实现 `Introspectable` 特征输出强类型 JSON 诊断快照，并保留最近关闭会话环形归档<br>• `EventRingLayer` 拦截结构化告警、握手里程碑、卡顿恢复与断流事件，通过 **Server-Sent Events** 实时流式推送给前端控制台 | • **W3C Server-Sent Events (SSE)** (`text/event-stream`) |
| **进程资源监控与按需 CPU 火焰图剖析** | `observability`<br>`--features cpu-stats`<br>`--features cpu-profiling` | • `cpu-stats`：基于 `getrusage` 后台采样进程 User/Sys CPU 使用率、物理常驻内存（RSS）与上下文切换次数<br>• `cpu-profiling`：通过 `GET /debug/pprof/profile?seconds=10&hz=99` 按需触发 `SIGPROF` 栈回溯采样（单实例互斥保护），同时返回交互式 **Flamegraph SVG**、按子系统归类的 Self/Total CPU 热点排行以及兼容 **Firefox Profiler / speedscope** 的标准 Profile JSON | • **IEEE Std 1003.1 (POSIX.1)** `getrusage(2)` / `setitimer(2)` `SIGPROF` |

---

### 2.7 YAMS Studio 实时流媒体控制台

`studio/` 是基于 **React 19 + TypeScript + Vite + Tailwind CSS v4 + XYFlow + uPlot** 打造的现代化全链路可观测性与浏览器原生推拉流实验台（默认运行于 `http://127.0.0.1:5173`）：

- **Overview 全局态势与在线性能剖析**：实时展示全服上下行总吞吐、活跃流/会话分布、60s 滚动告警流、外链监控跳转（Grafana / Jaeger / Prometheus）以及可视化一键 **CPU 火焰图采样器**。
- **Stream 实时流拓扑与协议深度检视**：
  - 自动绘制 `推流端 → StreamCenter 中枢 → 多协议拉流端` 动态有向拓扑图，直观呈现每条链路的码率、帧率、AV Sync 偏移、队列水位与卡顿率。
  - 点击任意节点展开协议与编码深度检视器（`StreamCenter` 全编码 Profile / Level / Tier / BitDepth / Chroma / CICP 色彩空间与 `AAC` / `Opus` 音频参数、WebRTC ICE 候选对 / DTLS 指纹 / SRTP 套件 / NACK & RTX 效率 / TWCC 延迟、MoQ ALPN / Subgroup 统计 / `RESET_STREAM` 计数、RTMP Chunk 流控、RTSP 传输通道、HTTP-FLV 首帧耗时等）。
  - **内置多编码多源浏览器推流器**：支持 **WHIP (WebRTC，可选 `H.264` / `HEVC` / `VP8` / `VP9` / `AV1` + `Opus`)** 与 **MoQ (WebTransport + WebCodecs，可选 `H.264` / `HEVC` / `VP8` / `VP9` / `AV1` + `Opus` / `AAC` → MSF + LOC)** 两种浏览器直推协议，自动探测浏览器硬件/软件编码能力，内置 **合成彩条毫秒表 + 1kHz 整秒蜂鸣同步源**、摄像头麦克风、桌面屏幕共享与本地 MP4 文件循环推流四种信号源。
  - **同屏多协议播放器** 并排播放 WHEP、MoQ 与 HTTP-FLV，支持切换 Simulcast 视频层、选择音视频轨道并生成 FFmpeg 或 OBS 接入配置。HTTP-FLV 使用 `mpegts.js` 和浏览器 MSE，实际可用编码取决于播放器及浏览器。
- **Compare 多协议横向对比**：在同一测试流下对齐采样各协议的首帧时间（TTFF）、转发延迟（均值 / P95）、卡顿占比与恢复开销。
- **TURN 中继专题页** 与 **History 历史会话归档**：监控 TURN 分配池、通道绑定与中继流量，回溯已断开推拉流会话的退出原因与生命周期指标。

---

## 3. HTTP 信令、直播与可观测性端点

HTTP 服务默认监听 `0.0.0.0:8000`，统一承载直播分发、WebRTC 信令与可观测性 API：

| 分类 | 方法与路径 | 说明 |
| :--- | :--- | :--- |
| **HTTP-FLV 拉流** | `GET /live_stream/v1/{app}/{stream}.flv` | 使用路径中的应用名和流名，末尾的 `.flv` 路由后缀只去除一次 |
| **WHIP 推流信令** | `POST /webrtc/v1/whip/{app}/{stream}` | 提交 `application/sdp` Offer，成功返回 `201 Created`、Answer SDP 与会话资源 `Location` |
| **WHEP 拉流信令** | `POST /webrtc/v1/whep/{app}/{stream}` | 可提交 `application/sdp` Offer，或让服务端生成 Offer，再向 `Location` 指向的资源 PATCH Answer |
| **WebRTC 会话管理** | `PATCH /webrtc/v1/resource/{session_id}`<br>`DELETE /webrtc/v1/resource/{session_id}` | `PATCH`（`application/trickle-ice-sdpfrag`）注入 Trickle ICE 候选或执行 ICE Restart；`DELETE` 主动销毁会话 |
| **Simulcast 切层** | `PATCH /webrtc/v1/resource/{session_id}/layer`<br>`DELETE /webrtc/v1/resource/{session_id}/layer` | 完成 WHEP 协商后发送 `application/json` 请求体 `{"layer":"h"}` 选择指定 RID。使用 DELETE 恢复自动选层 |
| **服务元信息与健康** | `GET /rest/v1/hello`<br>`GET /rest/v1/server-info` | 存活探针；查询各协议监听端口、编译特性开关、MoQ WebTransport 证书 SHA-256 指纹与外部监控地址 |
| **实时状态内省** | `GET /rest/v1/overview`<br>`GET /rest/v1/streams`<br>`GET /rest/v1/streams/{app}/{stream}`<br>`GET /rest/v1/sessions`<br>`GET /rest/v1/sessions/{session_id}` | 获取全局聚合概览、活跃流列表、单流全链路拓扑快照及活跃/历史归档会话详情 |
| **实时告警事件流** | `GET /rest/v1/events`<br>`GET /rest/v1/events/stream` | 拉取最近结构化事件快照，或通过 SSE（`text/event-stream`）实时订阅服务事件 |
| **指标与 CPU 剖析** | `GET /metrics`<br>`GET /rest/v1/system/cpu`<br>`GET /debug/pprof/profile?seconds=10&hz=99&format=json` | Prometheus 指标抓取；进程 CPU/RSS 快照（需 `cpu-stats`）；按需采样生成 CPU 火焰图 SVG / JSON（需 `cpu-profiling`） |

### 播放参数和凭据

HTTP-FLV、WHEP、RTSP 和 RTMP 播放共用前三个参数。应用名和流名分别按路径段编码。参数名区分大小写，重复键、未知键及空值均会被拒绝。WHIP 发布只使用路径，不带播放参数。

| 参数 | 可选值 | 默认行为 |
| :--- | :--- | :--- |
| `tracks` | `auto`、`audio`、`video` | `auto` 使用可用且能协商的轨道 |
| `replayGops` | 十进制整数 0–100。0 仅播放直播，仍接收解码配置 | 回放最近 1 个 GOP |
| `layer` | 精确匹配 RID，保留大小写。不能与 `tracks=audio` 同用 | 省略时自动选层，显式的 `layer=auto` 指名为 `auto` 的 RID |
| `flv` | 仅 HTTP-FLV 可用。支持 `standard`、`enhanced`、`enhanced-modex` | `enhanced`。仅 `enhanced-modex` 写入 ModEx |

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
├── src/                       # 四个命令行二进制入口封装
│   ├── media_server.rs        #   -> yam_server 主流媒体服务器
│   ├── stun_client.rs         #   -> stun_client STUN / NAT 行为探测工具
│   ├── stun_server.rs         #   -> stun_server 独立 STUN 服务器
│   └── turn_server.rs         #   -> turn_server 独立 TURN 中继服务器
├── yam_server/                # 主服务器装配、CLI/环境变量覆盖与端到端集成测试
├── streamcenter/              # 核心流媒体中枢（Pub/Sub、多 GOP 缓存、MixQueue、Simulcast 调度）
├── stream-types/              # 跨协议共享的流标识、轨道选择、回放策略和批准属性
├── observability/             # 全栈可观测性原语（Counter/Rate/HdrHistogram/SSE/Prometheus/OTLP/pprof）
├── adapters/                  # 跨协议媒体帧桥接适配层（3 个 Crates）
│   ├── flv/                   #   flv-adapter: MediaFrame <-> Legacy & Enhanced FLV Tag 互转
│   ├── rtp/                   #   rtp-adapter: MediaFrame <-> RTP (H.264/HEVC/VP8/VP9/AV1/AAC/Opus) 封包解包
│   └── moq/                   #   moq-adapter: Sans-I/O MediaFrame <-> MSF Catalog + LOC Object 全编码互转
├── wire/                      # wire-codec: 零拷贝字节/位流读写器、单遍长度回填、CICP 码点与 UDP/TCP 统一帧定界
├── codec/                     # 规范级零 I/O 视音频编解码语法与位流库（8 个 Crates）
│   ├── common/                #   codec-common: 通用视音频配置、时间戳与多编码元数据抽象
│   ├── h264/                  #   codec-h264: H.264 NALU / RBSP / SPS / PPS / VUI / HRD / avcC
│   ├── hevc/                  #   codec-hevc: ITU-T H.265 2B NALU / PTL / VPS / SPS / PPS / hvcC / hvc1.*
│   ├── vp8/                   #   codec-vp8: RFC 6386 布尔熵解码 / 帧头与分区检视 / vpcC v1 & FullBox
│   ├── vp9/                   #   codec-vp9: VP9 §6.2 未压缩头 / Annex B Superframe / vp09.* 参数串
│   ├── av1/                   #   codec-av1: AV1 OBU / leb128 / sequence_header_obu / av1C / av01.* 参数串
│   ├── aac/                   #   codec-aac: MPEG-4 AudioSpecificConfig 全规格解析
│   └── opus/                  #   codec-opus: RFC 6716 TOC & Code 0..3 / SILK LBRR / RFC 7845 OpusHead & OpusTags / RFC 8486 Ambisonics / dOps
├── formats/                   # 纯协议报文格式与 Sans-I/O 编解码层（11 个 Crates）
│   ├── amf/                   #   amf-formats: AMF0 / AMF3 序列化与反序列化
│   ├── flv/                   #   flv-formats: FLV 与 Enhanced FLV Tag（FourCC / Multitrack / ModEx）格式
│   ├── rtmp/                  #   rtmp-formats: RTMP 握手、Chunk 与控制/命令消息
│   ├── rtsp/                  #   rtsp-formats: RTSP 1.0 / 2.0 报文与传输头解析
│   ├── sdp/                   #   sdp-formats: RFC 8866 SDP 核心解析与扩展注册框架
│   ├── rtp/                   #   rtp-formats: RTP / RTCP / 头部扩展 / H.264 / HEVC / VP8 / VP9 / AV1 / AAC / Opus / RTX / TWCC / REMB
│   ├── webrtc/                #   webrtc-formats: WebRTC SDP 扩展（ICE / DTLS / BUNDLE / MSID / RID / Simulcast）与 RFC 4571
│   ├── stun/                  #   stun-formats: RFC 8489 / RFC 5780 / RFC 8445 STUN 报文与完整性校验
│   ├── turn/                  #   turn-formats: RFC 8656 / RFC 8016 TURN 属性与 ChannelData 报文
│   ├── moq/                   #   moq-formats: QUIC VarInt / MOQT 控制与数据流 / MSF / LOC / HTTP/3 / QPACK / WebTransport
│   └── iana/                  #   iana-formats: IANA 地址族与传输协议号定义
├── servers/                   # 异步网络协议服务与 Sans-I/O 会话驱动层（9 个 Crates）
│   ├── rtmp/                  #   rtmp-server: RTMP 推拉流服务
│   ├── rtsp/                  #   rtsp-server: RTSP 推拉流服务（TCP Interleaved & UDP）
│   ├── http/                  #   http-server: Axum HTTP 服务（HTTP-FLV / WHIP / WHEP / REST / Metrics）
│   ├── webrtc/                #   webrtc-server: ICE (Lite/Full) + ICE-TCP + DTLS-SRTP + RTX + Simulcast
│   ├── moq/                   #   moq-server: quinn-proto QUIC + WebTransport H3 + MOQT 会话引擎
│   ├── rtp/                   #   rtp-session: Sans-I/O RTP/RTCP 单轨与复用状态机、NACK/RTX 与单调时钟锚点
│   ├── stun/                  #   stun-server: Sans-I/O STUN 客户端/服务端引擎与网络服务
│   ├── turn/                  #   turn-server: Sans-I/O TURN 分配/中继引擎与网络服务
│   └── utils/                 #   server-utils: 服务生命周期总线与统一鉴权中间件
├── utils/                     # 乱序/分片重组缓冲特征、加密哈希、随机数与公共基础设施
├── debug_tools/               # 位流与协议报文转储调试辅助工具
├── stun_client/               # 独立 STUN 客户端应用组装层
├── stun_server/               # 独立 STUN 服务端应用组装层
├── turn_server/               # 独立 TURN 服务端应用组装层
└── studio/                    # YAMS Studio 前端控制台（React 19 + TypeScript + Vite）
```

---

## 5. 快速开始与构建指南

### 使用预编译的服务端和客户端

在 [GitHub Releases](https://github.com/Leonezz/media-server/releases) 打开形如 `v1.2.3` 的版本，按需下载 `yam_server` 或 `yam_client`。文件名标明了系统（Linux 或 macOS）和架构（`x86_64` 或 `aarch64`）。用同一版本的 `SHA256SUMS` 校验后解压，在各自的目录中运行以下命令。

```bash
./yam_server -c config/config.example.ini  # 示例仅监听本机
./yam_client --help
```

推送 `vMAJOR.MINOR.PATCH` 标签会触发[发布工作流](.github/workflows/yams-release.yml)。每个平台都会解压两个程序，核对版本，并用客户端向本机服务端推送 8 帧合成音视频。四个平台全部通过且校验值与构建时一致后，工作流将 8 个压缩包和 `SHA256SUMS` 发布到同一份 Release。

修改工作流的分支推送和手动运行只生成预览包。从 Actions 下载对应平台的产物，解压后进入该目录，运行 `shasum -a 256 -c SHA256SUMS-*` 校验两个压缩包。桌面端继续使用独立的 `analyzer-v*` 标签。

### 环境要求

- **Rust**：Nightly 工具链（仓库根目录 [rust-toolchain.toml](rust-toolchain.toml) 自动锁定 Rust 2024 Edition 所需版本）
- **cargo-nextest**（推荐本地并行测试运行器）：`brew install cargo-nextest` 或 `cargo install cargo-nextest --locked`
- **Node.js**（可选，运行 `studio/` 控制台）：Node.js `>= 20`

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
| `cpu-stats` | 关闭 | 启用基于 `getrusage` 的进程实时 CPU%（User/Sys）与 RSS 内存采集（暴露于 `/rest/v1/system/cpu` 与 Studio 顶栏） |
| `cpu-profiling` | 关闭 | 自动包含 `cpu-stats`，启用 `/debug/pprof/profile` 按需 `SIGPROF` 采样与 SVG 火焰图生成 |
| `otlp` | 关闭 | 启用 OpenTelemetry OTLP/HTTP 分布式追踪导出器 |
| `full-observability` | 关闭 | 一键启用 `cpu-profiling` + `otlp` 全套可观测性能力 |

### 启动 `yam_server` 与 `YAMS Studio`

```bash
# 1. 启动主媒体服务器（读取示例配置）
./target/release/yam_server -c config/config.example.ini

# 2. （新终端）启动 YAMS Studio Web 控制台
cd studio
npm install
npm run dev
# 浏览器打开 http://127.0.0.1:5173 即可进行浏览器 WHIP / MoQ 推流、多协议同屏拉流与拓扑诊断
```

### 常用推拉流命令示例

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

---

## 6. 配置文件参考

启动前必须在配置文件的 `[access]` 段设置 `mode`，或设置环境变量 `YAM_ACCESS_MODE`。本地开发可选 `local-development`，所有监听地址都必须是回环地址。公开播放可选 `public-playback`，并用 `streams = live/demo,live/camera` 指定允许的流。公开播放不开放推流和管理接口。嵌入应用通过 `AppConfig::with_admission` 注入自己的身份和策略服务。CPU 性能剖析还需要明确授权。

未指定文件时，`yam_server` 默认开启 RTMP、RTSP 和 HTTP，关闭 WebRTC 与 MoQ。通过 `--config` 或 `YAM_CONFIG` 指定的 `.ini` 或 `.toml` 文件必须可读。未知配置项和非法值会阻止启动。

显式命令行参数优先于环境变量，环境变量优先于文件，缺省字段采用内置默认值。协议环境变量使用 `YAM_<协议>_<字段>`，例如 `YAM_RTMP_PORT=0` 让系统分配端口。MoQ 的会话数和待发送视频组数必须大于零。下方[示例配置](config/config.example.ini)启用了所有协议。

```ini
[access]
# Local development allows loopback listeners only.
# For anonymous playback use mode = public-playback and list the allowed app/stream pairs.
mode = local-development
# streams = live/demo,live/camera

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

[http_server]
enable = true
address = 127.0.0.1
port = 8000

[rtsp_server]
enable = true
address = 127.0.0.1
port = 8554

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
# OTLP trace export is active when compiled with `--features otlp` or `--features full-observability`
otlp_enable = true
otlp_endpoint = http://127.0.0.1:4318/v1/traces
service_name = yam_server
# External monitoring URLs surfaced to YAMS Studio (`GET /rest/v1/server-info`)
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
| [RFC 4571](https://www.rfc-editor.org/rfc/rfc4571) | Framing RTP and RTCP Packets over Connection-Oriented Transport | `webrtc-formats`, `webrtc-server` |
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
| [RFC 8840](https://www.rfc-editor.org/rfc/rfc8840) | A Session Description Protocol (SDP) Offer/Answer Mechanism to Enable File Transfer / Trickle ICE (`sdpfrag`) | `webrtc-formats`, `webrtc-server`, `http-server` |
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
| [RFC 9626](https://www.rfc-editor.org/rfc/rfc9626) | Video Frame Marking RTP Header Extension | `moq-formats` (LOC header extension) |
| [RFC 9628](https://www.rfc-editor.org/rfc/rfc9628) | RTP Payload Format for VP9 Video | `rtp-formats`, `rtp-adapter`, `webrtc-server`, `rtsp-server` |
| [RFC 9725](https://www.rfc-editor.org/rfc/rfc9725) | WebRTC-HTTP Ingestion Protocol (WHIP) | `http-server`, `webrtc-server` |

### IETF Internet-Drafts

| 草案标识 | 草案名称 | 对应模块 |
| :--- | :--- | :--- |
| [`draft-ietf-wish-whep`](https://datatracker.ietf.org/doc/draft-ietf-wish-whep/) | WebRTC HTTP Egress Protocol (WHEP) | `http-server`, `webrtc-server`, `studio` |
| [`draft-ietf-moq-transport`](https://datatracker.ietf.org/doc/draft-ietf-moq-transport/) | Media over QUIC Transport (MOQT `draft-23`) | `moq-formats`, `moq-adapter`, `moq-server`, `studio` |
| [`draft-ietf-moq-msf`](https://datatracker.ietf.org/doc/draft-ietf-moq-msf/) | Media over QUIC Streaming Format (MSF) | `moq-formats`, `moq-adapter`, `studio` |
| [`draft-ietf-moq-loc`](https://datatracker.ietf.org/doc/draft-ietf-moq-loc/) | Low Overhead Media Container (LOC) | `moq-formats`, `moq-adapter`, `studio` |
| [`draft-ietf-webtrans-http3`](https://datatracker.ietf.org/doc/draft-ietf-webtrans-http3/) | WebTransport over HTTP/3 | `moq-formats`, `moq-server`, `studio` |
| [`draft-holmer-rmcat-transport-wide-cc-extensions-01`](https://datatracker.ietf.org/doc/html/draft-holmer-rmcat-transport-wide-cc-extensions-01) | RTP Extensions for Transport-Wide Congestion Control (TWCC) | `rtp-formats`, `webrtc-server` |
| [`draft-alvestrand-rmcat-remb-03`](https://datatracker.ietf.org/doc/html/draft-alvestrand-rmcat-remb-03) | RTCP Message for Receiver Estimated Maximum Bitrate (REMB) | `rtp-formats`, `webrtc-server` |

### ITU-T、ISO/IEC、AOMedia、W3C、CNCF 与行业规范

| 规范机构与编号 | 规范名称 | 对应模块 |
| :--- | :--- | :--- |
| **ITU-T Rec. H.264** / **ISO/IEC 14496-10** | Advanced Video Coding for Generic Audiovisual Services (AVC) | `codec-h264`, `codec-common` |
| **ITU-T Rec. H.265** / **ISO/IEC 23008-2** | High Efficiency Video Coding (HEVC) | `codec-hevc`, `codec-common` |
| **ITU-T Rec. H.273** / **ISO/IEC 23091-2** | Coding-Independent Code Points (CICP) for Video Signal Type Identification | `wire-codec`, `codec-vp8`, `codec-vp9`, `codec-av1` |
| **ISO/IEC 14496-15** | Carriage of NAL Unit Structured Video in the ISO Base Media File Format (`avcC`, `hvcC`, Annex E.3) | `codec-h264`, `codec-hevc`, `flv-adapter`, `moq-adapter` |
| **ISO/IEC 14496-3** | Coding of Audio-Visual Objects — Part 3: Audio (MPEG-4 AAC) | `codec-aac`, `codec-common` |
| **AOMedia AV1 v1.0.0** | AV1 Bitstream & Decoding Process Specification (`OBU`, `sequence_header_obu`) | `codec-av1`, `codec-common` |
| **AOMedia AV1-ISOBMFF v1.2.0** | AV1 Codec ISO Media File Format Binding (`AV1CodecConfigurationRecord` / `av1C` & `av01.*`) | `codec-av1`, `flv-adapter`, `moq-adapter` |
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
| **W3C Media Source Extensions** | Media Source Extensions (MSE) | `studio` (`mpegts.js` HTTP-FLV playback) |
| **W3C Server-Sent Events** | Server-Sent Events (`text/event-stream`) | `http-server`, `studio` |
| **W3C Trace Context** | Trace Context (`traceparent`) | `observability`, `http-server` |
| **CNCF OpenTelemetry** | OpenTelemetry Protocol (OTLP/HTTP Traces Specification) | `observability` |
| **CNCF OpenMetrics 1.0** | OpenMetrics / Prometheus Text Exposition Format | `observability`, `http-server` |

---

## 8. License

本项目基于 [MIT License](LICENSE) 开源发布。
