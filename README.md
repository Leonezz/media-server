# YAMS · 直播流测试、逐帧诊断与分发

[![CI](https://github.com/Leonezz/media-server/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/Leonezz/media-server/actions/workflows/ci.yml)
[![GitHub Pages](https://github.com/Leonezz/media-server/actions/workflows/pages.yml/badge.svg?branch=master)](https://github.com/Leonezz/media-server/actions/workflows/pages.yml)
[![Rust 2024 · nightly](https://img.shields.io/badge/Rust-2024%20%C2%B7%20nightly-b7410e?logo=rust&logoColor=white)](rust-toolchain.toml)
[![macOS · Linux](https://img.shields.io/badge/platform-macOS%20%C2%B7%20Linux-2563a6)](docs/reference.md#下载校验与发布)
[![MIT License](https://img.shields.io/badge/license-MIT-087858)](Cargo.toml#L60)

<p>
  <img alt="leonezz/media-server top model" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=model&theme=auto" height="24" />
  <img alt="leonezz/media-server turns" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=messages&theme=auto" height="24" />
  <img alt="leonezz/media-server spend" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=cost&theme=auto" height="24" />
  <img alt="leonezz/media-server built with" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=tokens&label=built%20with&theme=auto" height="24" />
</p>

**YAMS（Yet Another Media Server）** 是用 Rust 编写的开源流媒体工具箱。用 **Client** 测试直播源、用 **Analyzer** 检查录制文件，都无需先搭建服务器。需要多协议分发时，运行 **Server**，再用浏览器里的 **Studio** 查看直播链路。

[下载工具](https://yams.zhuwenq.cc/#downloads) · [GitHub Releases](https://github.com/Leonezz/media-server/releases) · [在线 Studio](https://yams.zhuwenq.cc/studio/) · [协议矩阵](#协议支持矩阵) · [快速上手](#怎样测试一条直播流) · [使用与技术参考](docs/reference.md) · [English](README.en.md)

## 核心功能

| 工具 | 能做什么 |
| --- | --- |
| [Client](docs/reference.md#28-yams-client-推拉流与自动化检查) | 用合成信号或文件推流，录制直播，检查首帧耗时和帧数。支持跨协议测试和 JSON 报告。 |
| [Analyzer](docs/reference.md#29-yams-analyzer-文件直播与诊断报告) | 对照时间戳、画面引用、码流字段和声音。导出可复现的片段，用 `yams-probe` 把诊断接入脚本。 |
| [Server](docs/reference.md#25-流媒体中枢与跨协议互转矩阵) | 跨协议分发直播，支持关键帧回放和 Simulcast 选层。HLS 和 DASH 共享 CMAF 分片。 |
| [Studio](docs/reference.md#27-yams-studio-实时流媒体控制台) | 在浏览器里推流、同屏对比播放效果，沿直播拓扑查看帧率、码率和卡顿，回查已结束的会话。 |

## YAMS Analyzer · 从一帧画面追到原始比特

[![列车挡风玻璃在当前帧和参考帧中的位置，点击观看 36 秒产品短片](landing/media/analyzer/zh/preview.webp)](https://yams.zhuwenq.cc/analyzer/#film)

画面里的一个像素用到了哪张参考帧？为什么先解码的帧反而后显示？跟着这趟列车，对照两帧画面、时间戳和原始比特，再导出一段能让同事复现的 MP4。

**[观看 36 秒短片](https://yams.zhuwenq.cc/analyzer/#film)** · [下载短片](landing/media/analyzer/zh/promo.mp4?raw=1) · [English film](https://yams.zhuwenq.cc/en/analyzer/#film) · [下载实拍样片](landing/media/analyzer/train-passage.mp4?raw=1) · [查看五个分析视图](https://yams.zhuwenq.cc/analyzer/#explore) · [下载 Analyzer](https://yams.zhuwenq.cc/#download-analyzer) · [媒体素材](https://yams.zhuwenq.cc/analyzer/#press)

## 系统架构全景

```text
┌───────────────────────────────────────────────────────────────────────────────────────────┐
│                                 YAMS Media Server Workspace                               │
├───────────────────────────────────────────────────────────────────────────────────────────┤
│                                                                                           │
│  ┌──────────────┐  ┌──────────────┐  ┌────────────────────┐  ┌─────────────────────────┐  │
│  │ RTMP Server  │  │ RTSP Server  │  │    HTTP Server     │  │      MoQ Server         │  │
│  │  TCP :1935   │  │  TCP :8554   │  │     TCP :8000      │  │       UDP :4443         │  │
│  │ RTMP / eRTMP │  │ RTSP 1.0/2.0 │  │ • HTTP-FLV / fMP4  │  │ • Native QUIC (moqt)    │  │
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
│ │ • MOQT / MSF / LOC   │       │ • ICE Lite/Full & TCP   │       │ • YAMS Studio (Web)  │ │
│ └──────────────────────┘       └─────────────────────────┘       └──────────────────────┘ │
└───────────────────────────────────────────────────────────────────────────────────────────┘
```

[核心工程设计](docs/reference.md#核心工程设计) · [媒体交付设计](docs/design/04-media-delivery.md) · [Analyzer 内部架构](analyzer/ARCHITECTURE.md)

## 协议支持矩阵

Server 可通过 5 种协议接收推流，通过 8 种协议分发直播。Analyzer 一栏仅指直播抓取，支持的[本地文件格式](docs/reference.md#29-yams-analyzer-文件直播与诊断报告)另列。「—」表示暂不支持。

| 协议 | Server | Client | Analyzer | Studio |
| --- | --- | --- | --- | --- |
| RTMP / Enhanced RTMP | 接收、分发 | 推流、拉流 | 抓取 | 会话观测、生成命令 |
| RTSP | 接收、分发 | 推流、拉流 | 抓取 | 会话观测、生成命令 |
| WebRTC · WHIP | 接收 | 推流 | — | 推流 |
| WebRTC · WHEP | 分发 | 拉流 | — | 播放、选层 |
| MoQ | 接收、分发 | 推流、拉流 | 抓取 | 通过 WebTransport 推流、播放 |
| CMAF | 接收 | 推流 | — | 上传分片 MP4 文件 |
| HTTP-FLV | 分发 | 拉流 | 抓取 | 播放 |
| HTTP-fMP4 | 分发 | 拉流 | 抓取 | 播放 |
| HLS | 分发 | 拉流 | 抓取 | 播放 |
| MPEG-DASH | 分发 | 拉流 | 抓取 | 播放 |

**跨协议分发不转码。** Server 支持 H.264、HEVC、VP8、VP9、AV1 视频和 AAC、Opus 音频，实际可用轨道取决于协议、封装和播放器。例如 H.264 + AAC 的 RTMP 流转为 HTTP-fMP4 时可保留音视频，转为 WHEP 时只能协商视频，因为 YAMS 的 WebRTC 音频使用 Opus。

[各协议的编码限制](docs/reference.md#25-流媒体中枢与跨协议互转矩阵) · [推拉流命令示例](docs/reference.md#常用推拉流命令示例)

## 怎样测试一条直播流？

[下载 YAMS Client](https://yams.zhuwenq.cc/#download-client)，校验并解压后，在可执行文件所在目录运行。没有直播源也能先试，下面的命令会合成 60 个音视频帧并输出 JSON 统计。

```bash
./yam_client --format json pipe -i synthetic -o stats --max-frames 60
```

看到 `frames_forwarded` 为 `60`，说明这些帧已通过管线。要检查已有视频流，把播放地址放进 `STREAM_URL`。以下命令要求 10 秒内收到视频帧，且首个媒体帧在 3 秒内到达。对于 `http://` / `https://` 地址，需要显式传 `--protocol`（如 `--protocol httpflv`、`--protocol hls`、`--protocol whep`、`--protocol moq-wt`）。

```bash
./yam_client --format json pull "$STREAM_URL" --protocol httpflv --duration 10s --min-video-frames 1 --max-ttff-ms 3000
```

## 怎样找到出错的帧？

[桌面版 Analyzer](https://yams.zhuwenq.cc/#download-analyzer) 可以打开 MP4、FLV、H.264 码流和本地 HLS / DASH 录制，也可以连接直播。先用[短片里的列车样片](landing/media/analyzer/train-passage.mp4?raw=1)熟悉一次正常的 B 帧重排。

1. 打开 `train-passage.mp4`，按 **G** 定位到记录 **453**。按 **4** 查看引用图，选择 **#451**，在两帧画面中对照挡风玻璃的位置。
2. 按 **2** 查看 PTS 图。#451 先解码，却在 #453 之后显示。按 **3** 打开码流，在 `slice_header` 下选中 `slice_type`，对照原始字节中高亮的5 个比特。
3. 要和同事一起排查，框选时间轴上的一段，打开「导出」，核对向前对齐关键帧后的实际范围。[完整操作和字段解释](docs/reference.md#analyzer)

[命令行版 yams-probe](https://yams.zhuwenq.cc/#download-probe) 可以检查同一文件。把可执行文件和样片放在同一目录，运行以下命令。

```bash
./yams-probe doctor train-passage.mp4 --format json
./yams-probe inspect train-passage.mp4 --frame 453
```

这份样片的诊断结果为 0 个错误、0 个警告。要验证错误报告，用 `./yams-probe doctor --demo --format json` 检查[故意插入时间戳回退的测试样本](analyzer/inputs/src/demo.rs)。报告中的 `DTS_ROLLBACK` 对应视频 DTS 从 99 毫秒退到 90 毫秒。

## 怎样在本机开播？

[下载 YAMS Server](https://yams.zhuwenq.cc/#start)，也可在官网点「复制给 Agent」获取校验和启动指令。解压后进入服务端目录运行。

```bash
./yam_server -c config/config.example.ini
```

在同一台电脑上打开[在线 Studio](https://yams.zhuwenq.cc/studio/)，确认 `http://127.0.0.1:8000` 并连接。浏览器若询问，请允许该站点访问本地网络。选择「推流 / 拉流」→「WHIP 推流」→「测试源」开始推流，再用 WHEP 播放同一路流。无需启动本地 Web 项目。试用结束后按 Ctrl+C 停止服务。

## 构建与参考

在仓库根目录使用 [Rust nightly](rust-toolchain.toml)。下方命令只构建三个命令行工具，桌面端和网站的依赖见[构建指南](docs/reference.md#5-快速开始与构建指南)。

```bash
cargo build --release -p yams -p analyzer-cli --bin yam_client --bin yams-probe --bin yam_server
```

需要自托管网页时，可从 [GitHub Releases](https://github.com/Leonezz/media-server/releases) 下载 `yams-pages` 压缩包。它包含中英文官网、Analyzer 产品页、短片、实拍样片和 Studio。[查看静态部署与校验方法](docs/reference.md#下载校验与发布)

[HTTP 接口](docs/reference.md#3-http-信令直播与可观测性端点) · [配置与排障](docs/reference.md#6-配置文件参考) · [架构设计](docs/design)

## 项目 Token 用量

<img alt="leonezz/media-server project card" src="https://tokens.zhuwenq.cc/u/leonezz/card.svg?project=leonezz%2Fmedia-server&theme=auto" width="520" height="240" />
