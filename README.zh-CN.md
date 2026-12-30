# YAMS

[English](README.md) · **简体中文**　|　[项目官网](https://yams.zhuwenq.cc/) · [下载工具](https://yams.zhuwenq.cc/#downloads) · [GitHub Releases](https://github.com/Leonezz/media-server/releases)

[![CI](https://github.com/Leonezz/media-server/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/Leonezz/media-server/actions/workflows/ci.yml)
[![GitHub Pages](https://github.com/Leonezz/media-server/actions/workflows/pages.yml/badge.svg?branch=master)](https://github.com/Leonezz/media-server/actions/workflows/pages.yml)
[![Rust 2024 · nightly](https://img.shields.io/badge/Rust-2024%20%C2%B7%20nightly-b7410e?logo=rust&logoColor=white)](rust-toolchain.toml)
[![macOS · Linux](https://img.shields.io/badge/platform-macOS%20%C2%B7%20Linux-2563a6)](https://github.com/Leonezz/media-server/releases)
[![MIT License](https://img.shields.io/badge/license-MIT-087858)](Cargo.toml)

**YAMS（Yet Another Media Server）** 是用 Rust 编写的开源流媒体工具箱。把一路直播分发到不同协议的播放器。遇到播放异常时，可以沿着服务端会话找到对应的录制片段，再逐帧检查画面、声音和原始比特。

| 你想做什么？ | 从哪个工具开始？ |
| --- | --- |
| 接收摄像头或编码器的推流，保留原始编码，分发给浏览器和播放器 | [YAMS Server](#yams-server) · `yam_server`（可选用 [Studio 控制台](#yams-studio)） |
| 在两个节点间验证 RTMP 推流与 HTTP-FLV 播放调度 | [集群调度 POC](docs/reference.md#集群调度-poc) · 从源码构建 `yam_agent` 和 `yam_scheduler` |
| 用文件推流、录制直播，或在 CI 里验证多种推拉流组合 | [YAMS Client](#yams-client) · `yam_client` |
| 对照同一时刻的时序、参考画面、码流和声音 | [YAMS Analyzer](#yams-analyzer) · 桌面应用 |
| 在终端里逐帧检查、抓取直播或生成 JSON 诊断报告 | [yams-probe](#yams-probe) · CLI 和 TUI |

## 快速上手

按需[下载工具](https://yams.zhuwenq.cc/#downloads)或[从源码构建](#从源码构建)。命令行工具提供 macOS 和 Linux 的 Arm64、x86-64 版本。从 [GitHub Releases](https://github.com/Leonezz/media-server/releases) 下载时，请用同一版本的 `SHA256SUMS` 校验各个文件。桌面版支持 macOS 和使用 X11 的 x86-64 Linux。

解压后，在各自可执行文件所在的目录运行命令。Client、桌面版 Analyzer 和 yams-probe 均可独立使用，无需先启动 YAMS Server。

### YAMS Server

用压缩包里的[示例配置](config/config.example.ini)启动 [YAMS Server](https://yams.zhuwenq.cc/#server)。默认只监听本机回环地址。保留这个终端。

```sh
./yam_server -c config/config.example.ini
```

本机 Agent 可以通过 `GET /rest/v1/node` [读取节点状态](docs/reference.md#节点状态与实时同步)，或通过 `GET /rest/v1/node/watch` 订阅发布、订阅数与中继任务的实时变化。

在本机验证调度链路时，先执行 `cargo build -p yams --bin yam_server --bin yam_agent --bin yam_scheduler`，安装 FFmpeg 后运行 `python3 tests/cluster_poc.py`。每个 Agent 通过 HTTP 自动发现媒体端口，客户端向调度器获取地址后直连选中的媒体服务器。调度器没有鉴权，仅限可信测试网络。

<a id="yams-studio"></a>

#### 用 Studio 查看服务端的直播链路（可选）

Studio 是 YAMS Server 的浏览器控制台。服务启动后，在同一台电脑上进入[服务端控制台介绍](https://yams.zhuwenq.cc/#studio)，点击「打开控制台」。确认 `http://127.0.0.1:8000`，点击「连接服务器」。浏览器若询问，请允许访问本地网络。管理远程实例时，请[在本地运行 Studio](docs/reference.md#可选的本地-studio-开发环境)。

[![YAMS Server 的 Studio 控制台展示一路 RTMP 推流经 StreamCenter 分发给 RTSP 和 HTTP-FLV 订阅端](landing/studio.webp)](https://yams.zhuwenq.cc/#studio)

### YAMS Client

另开一个终端，测试跨协议分发。[YAMS Client](https://yams.zhuwenq.cc/#client) 通过 `http://127.0.0.1:8000` 查询本机服务的端口，用 RTMP 推送测试流，再分别用 HTTP-FLV 和 RTSP 拉流。

```sh
./yam_client --format json matrix --ingest rtmp --egress httpflv,rtsp
```

报告中应看到 `"passed": 2` 和 `"failed": 0`。每组结果都列出编码、帧数、首帧到达时间以及测试流是否已清理。任一组失败时，命令以非零状态退出。这一步验证媒体帧能否送达。要检查解码后的画面，可以用 Analyzer 打开录制文件。

<details>
<summary>测试 WebRTC、离线试用 Client 或检查已有直播地址</summary>

保持服务端运行，执行 `./yam_client --format json matrix --ingest whip --egress whep` 验证 WebRTC 推拉流。追加 `--include-advanced` 还会测试 Simulcast 切层、ICE 重启、ICE over TCP 和 MoQ FETCH。

MoQ 推流端、服务端和播放端请一起升级。Rust 与 Studio 改用 MSF `draft-02` 目录、`initRef` 初始化引用和有序增量，拒绝旧的数字版本 1。目录格式与 FETCH 互通范围见[技术参考](docs/reference.md)。

排查 MoQ 直播拉流时，先看矩阵中每个用例的 `playback.moq.setup_progress`，再用 `stats.video_frames` 和 `stats.audio_frames` 确认媒体是否到达。收发字节包含握手和控制报文。矩阵还会检查合成源的轨内 PTS 回退和较旧组的迟到对象丢弃数 `playback.moq.late_objects`。

在本机生成合计 60 帧的音视频。JSON 报告中的 `frames_forwarded` 应为 60。

```sh
./yam_client --format json pipe -i synthetic -o stats --max-frames 60
```

把 `STREAM_URL` 设为 HTTP-FLV 视频流地址。下面的检查要求首个媒体帧在 3 秒内到达，且 10 秒内至少收到一个视频帧。

```sh
./yam_client --format json pull "$STREAM_URL" --protocol httpflv \
  --duration 10s --min-video-frames 1 --max-ttff-ms 3000
```

HTTP 和 HTTPS 地址需要显式指定协议。拉流时还可按实际情况选用 `httpfmp4`、`hls`、`dash`、`whep` 或 `moq-wt`。

要追查一帧来自哪些传输单元，可在上面的拉流命令中加 `--tap-out trace.jsonl`，选一个新文件名。拉流结束后运行 `./yams-probe tap trace.jsonl --session 1 --frame-seq 0 --format json` 查看[脱敏的客户端事件](docs/reference.md#反查客户端交付事件)。归档不含媒体载荷。

</details>

#### 用实拍样片推流和录制

用实拍视频看看整条链路。把[列车样片](landing/media/analyzer/train-passage.mp4?raw=1)放到 `yam_client` 所在目录，循环推流。

```sh
./yam_client push rtmp://127.0.0.1:1935/live/demo --source mp4 --input train-passage.mp4 --loop
```

如果已连接 [Studio 控制台](#yams-studio)，打开 `live/demo` 就能看到推流端、码率和帧率。浏览器支持相应编码时，还能同屏对比 HTTP-FLV 和 HTTP-fMP4 的播放效果。

在第三个终端拉流 5 秒，保存到一个新文件。为保证能从关键帧开始解码，文件里还可能包含稍早的关键帧及其后的部分画面。

```sh
./yam_client --format json pull http://127.0.0.1:8000/live_stream/v1/live/demo.flv \
  --protocol httpflv --duration 5s --expect-video h264 --expect-audio aac \
  --min-video-frames 1 --min-audio-frames 1 -o capture.flv
```

检查 `assertions_passed` 和音视频帧数。保持 `live/demo` 推流，还可以通过原生 QUIC 读取最新一组视频。客户端从本机服务端获取证书指纹，用 `TRACK_STATUS` 查询轨道的最大对象位置，独立 FETCH 只读取该组至此位置。指定 `--moq-start GROUP:OBJECT` 可从指定位置开始读取。请求范围存在历史缺口时会报告 FETCH 不完整。

```sh
./yam_client --moq-server-info http://127.0.0.1:8000 pull moqt://127.0.0.1:4443/moq/live/demo --moq-fetch standalone
```

体验结束后，先在推流终端按 **Ctrl+C**，再停止服务端。

### YAMS Analyzer

打开 `capture.flv`，检查实际收到的音视频。想看 Analyzer 如何定位时序异常？我们改了测试用 FLV 文件中时间戳的一个字节。macOS、Windows 11 和 Ubuntu 都在记录 #464 检出了 50 毫秒的解码时间回退。片中的 Windows 版为测试构建。

| [三端实测，追查一个字节的改动 · 0:48](https://yams.zhuwenq.cc/#analyzer-three-platforms) | [从一个像素找到参考帧 · 0:36](https://yams.zhuwenq.cc/#analyzer-film) |
| --- | --- |
| [![观看三个系统定位到同一处时间回退](landing/media/analyzer/three-platforms.jpg)](https://yams.zhuwenq.cc/#analyzer-three-platforms) | [![对照当前帧和参考帧中的列车挡风玻璃](landing/media/analyzer/zh/preview.webp)](https://yams.zhuwenq.cc/#analyzer-film) |

[三端实测 MP4](landing/media/analyzer/three-platforms.mp4?raw=1) · [查看五个分析视图](https://yams.zhuwenq.cc/#analyzer-reference) · [下载 Analyzer](https://yams.zhuwenq.cc/#download-analyzer) · [媒体素材](https://yams.zhuwenq.cc/#analyzer-press)

要跟着 **36 秒短片** 操作，请打开[原始列车样片](landing/media/analyzer/train-passage.mp4?raw=1)。录制或重新封装会改变记录号和字节偏移。

1. 按 **G**，输入 **453** 并回车。按 **4** 进入视频视图，在引用图里选中 **#451**，对照两帧中挡风玻璃的位置。
2. 按 **2** 查看时序。#451 先解码，显示时间却比 #453 晚约 67 毫秒。这是正常的 B 帧重排。
3. 按 **3** 打开码流，按 **J** 跳到 `0x2E7BEB`。在 `slice_header` 下选中 `slice_type`。高亮的 5 个比特 `00111` 解码为 6，表示 B 切片。

还可以切到音频视图试听同一时段，或从前一个关键帧开始导出片段。画面预览和块级分析能力取决于编码与档次。详见[操作示例与支持范围](docs/reference.md#analyzer)。

**从 `master` 构建的版本**可以在视频和音频视图中分别选轨。在视频单画面下，按 **空格** 开始静音预览。画面按显示顺序播放，再按一次空格即可暂停并检查当前帧。

### yams-probe

运行 `./yams-probe tui --demo` 打开[终端工作区](docs/reference.md#在终端交互分析)。按 `i` 浏览问题，`Enter` 选中，`?` 查看快捷键。

[![yams-probe 终端界面并排显示记录 #453、H.264 语法树中选中的 slice_type = 6 和字节 0x9E 中对应的 5 个比特](landing/media/analyzer/tui-bitstream.webp)](landing/media/analyzer/tui-bitstream.webp?raw=1)

在原始[列车样片](landing/media/analyzer/train-passage.mp4?raw=1)所在目录运行下方命令。按 `g`，输入 `0x2E7BEB.1` 后回车，即可看到图中的高亮位置。这里的 5 个比特 `00111` 表示 `slice_type = 6`。

```sh
./yams-probe tui train-passage.mp4 --record 453 --view bitstream
```

按 `4` 查看[视频与参考帧](landing/media/analyzer/tui-video.webp?raw=1)。用 `g` 跳到 `pixel:326,325`，按 `r` 查看像素重建过程。按 `5` 查看[音频波形](landing/media/analyzer/tui-audio.webp?raw=1)，用 `g` 跳到 `sample:512,0`。按 `y` 查看当前选择对应的 CLI 命令。

把[命令行工具](https://yams.zhuwenq.cc/#download-probe)和原始样片放在同一目录。导出时请使用尚不存在的文件名。

```sh
./yams-probe doctor train-passage.mp4 --format json
./yams-probe inspect train-passage.mp4 --frame 453
./yams-probe query units train-passage.mp4 --record 453 --format json
./yams-probe extract train-passage.mp4 --start 428 --end 570 --output train-clip.mp4
```

原始样片包含 927 条记录和 6 个关键帧，诊断结果为零错误、零警告。导出片段从关键帧 #310 开始。想看看时间戳异常如何呈现，可以运行 `./yams-probe doctor --demo --format json`。内置测试样本故意让时间戳回退，报告中会出现 `DTS_ROLLBACK`。

内置样本的记录 #11 还有一处独立的长度异常。运行 `./yams-probe inspect --demo --record 11 --layer frame --path nalu_length --explain --format json`，可以看到字段声明了 64 字节，样本正文只剩 4 字节。运行 `./yams-probe query framing --demo --declared-by 1`，可反查哪些样本使用了记录 #1 声明的长度字段宽度。

可按记录检查[可用的分析能力](docs/reference.md#从命令行查询索引)。打包流程与下方的源码构建命令同时启用 `tui` 和 `deep-analysis`。旧版二进制请先用 `./yams-probe --help` 检查可用命令。源码构建时两个特性可以独立选择，只启用 `tui` 仍能浏览记录、检查语法和导出报告。

```sh
./yams-probe capabilities train-passage.mp4 --record 453 --format json
./yams-probe inspect train-passage.mp4 --record 453 --layer all --deep --format json
./yams-probe video pixel train-passage.mp4 --record 453 --xy 326,325 --format json
./yams-probe audio sample train-passage.mp4 --record 452 --channel 0 --sample 512 --format json
```

在这份样片中，坐标 (326, 325) 的原始 Y 值为 80。音频命令读取记录 #452 第一个声道中序号为 512 的采样。

直播采集默认保留完整的有序前缀。要观察 RTSP 丢包后的恢复过程，可将 `RTSP_URL` 设为流地址，运行 `./yams-probe capture "$RTSP_URL" --delivery live --duration 10s --follow`。WHEP 也支持这种模式，需指定 `--protocol whep`。用[直播分析计划](docs/reference.md#跟踪直播与分析最终快照)可以反查队列决定和 AVC、HEVC 参数集的来源。

[36 秒短片](landing/media/analyzer/zh/promo.mp4?raw=1)录自 macOS 上的 [v0.1.0-alpha.2](https://github.com/Leonezz/media-server/releases/tag/v0.1.0-alpha.2)。12.012 秒的 H.264/AAC 样片及现场声节选自 [Benoît Prieur 拍摄的列车视频](https://commons.wikimedia.org/wiki/File:Passage_d%27un_train_%C3%A0_Saint-Maurice-de-Beynost.webm)，采用 [CC0 1.0](https://creativecommons.org/publicdomain/zero/1.0/)。

## 协议支持矩阵

| 协议 | Server | Client | Analyzer 直播抓取 |
| --- | --- | --- | --- |
| RTMP / Enhanced RTMP / RTMPS | 接收、分发 | 推流、拉流 | 支持 |
| RTSP / RTSPS | 接收、分发 | 推流、拉流 | 支持 |
| WebRTC · WHIP | 接收 | 推流 | — |
| WebRTC · WHEP | 分发 | 拉流 | 支持 |
| Media over QUIC | 接收、分发 | 推流、拉流 | 支持 |
| CMAF | 接收 | 推流 | — |
| HTTP-FLV / HTTP-fMP4 | 分发 | 拉流 | 支持 |
| HLS / MPEG-DASH | 分发 | 拉流 | 支持 |
| SRT | 接收、分发 | 推流、拉流 | 支持 |
| RIST Simple / Main | 每个监听端选择接收或分发 | 推流、拉流 | 支持 |
| MPEG-TS over HTTP(S) | — | 拉流 | 支持 |
| MPEG-TS over UDP / RTP | — | 接收 | — |
| GB/T 28181 | 设备注册、邀请 PS over RTP | 以 SIP 设备身份推流 | — |
| ONVIF | — | 解析摄像机配置并通过 RTSP 拉流 | — |

抓取 HTTP(S) 直播时需显式指定协议，例如 `--protocol whep` 或 `--protocol httpts`。[示例配置](config/config.example.ini)默认关闭可选监听。一起启用 HTTPS 和 HTTP/3（H3）后，同一端口可通过 TCP 和 QUIC 提供 HTTP 路由。WebSocket 播放可通过 WS 或 WSS 传送 FLV 和分片 MP4。

- **分发与存档**。Relay 支持拉流回源和转推，拉流任务可以按需启动。VOD 支持按字节范围读取 CMAF 归档。CMAF 的 CENC 保护支持 `cenc` 和 `cbcs` 两种方案。
- **文件分析**。Analyzer 可读 MPEG-TS、MPEG-PS、Matroska（MKV/WebM）和 Ogg 录制文件。编解码库覆盖 G.711 A 律和 μ 律、G.722 与 ProRes。容器解析与样本解码各有支持范围。
- **应用接口**。WebRTC 客户端提供 DataChannel 消息接口。SFrame 库可解析受保护帧，并提供可选的 `crypto` 特性。各工具的能力边界见[技术参考](docs/reference.md#media-capabilities)。

MoQ 使用 MOQT-23、MSF-02 轨道目录和 LOC-05 媒体对象。原生 QUIC 只接受 TLS ALPN `moqt-23`。通过 HTTP/3（`h3`）连接时，WebTransport 必须选定 `moqt-23` 作为应用协议。Rust 客户端使用要求可靠流重置（`RESET_STREAM_AT`）的 WebTransport 草案 17。服务端也接受明确声明草案 02 或 07 且来源获准的浏览器。获准的订阅者可按应用或完整流名发现本机命名空间和轨道。枚举前缀需要单独授权。

需要转发原始 MOQT 对象时，在 `[moq_server]` 下设置 `object_relay_port = 4444`，启用实验性的[对象中继](docs/reference.md#moqt-object-relay)。它使用独立 UDP 端口，保留二进制轨道名、对象属性和载荷。Studio 和跨协议推拉流继续使用媒体端口。对象中继默认关闭。

在[服务端的 Studio 控制台](#yams-studio)中，可以查看 RTMP 和 RTSP 会话、生成客户端命令，通过 WHIP 推流，上传 CMAF 分片 MP4。推拉 MoQ 流需要浏览器支持上述 WebTransport 特性和相应的 WebCodecs 编码器或解码器。播放器支持 WHEP 选层，以及 HTTP-FLV、HTTP-fMP4、HLS 和 DASH 播放。

**Server 重新封装已编码的媒体帧，不做转码。** 列车样片经 HTTP-fMP4 可以保留 H.264 和 AAC 两轨。若 WHEP 播放器只为音频提供 Opus，播放这份样片时只有视频。原生 WHIP 和 WHEP 两端还可以协商参数匹配的 AAC-LC。浏览器互通建议使用 Opus。

HLS 和 DASH 默认共享 CMAF 分片窗口。明文流含 MP3 时，可单独请求 MPEG-TS 播放列表 `index-ts.m3u8` 或 ISO BMFF 清单 `manifest-isoff.mpd`。这两个入口都提供完整分片，选用前请确认播放器支持源编码。

项目支持 H.264、HEVC、VP8、VP9 和 AV1 视频，各链路按封装支持 AAC、Opus、MP3、AC-3 和 E-AC-3 音频。Analyzer 还能打开 MP4、FLV、IVF、MP3、AC-3、E-AC-3 和本地 HLS/DASH 录制等[文件和裸码流](docs/reference.md#analyzer)。

| 视频 | 接入与分发 | Analyzer 输入与限制 |
| --- | --- | --- |
| H.266 / VVC | 单层 VVC 可通过 RTSP 推拉，支持 RTP 交织收发。也可用 SRT 或 RIST（Simple 和 Main）传输 MPEG-TS。用 `push --source ts` 或 `pipe --in-format ts` 读取录像，录制选 `.ts`。对 Annex B 文件，用 `--source vvc` 或 `--in-format vvc`，并指定实际帧率，例如 `--input-rate 30000/1001`。客户端会在发布前核对该帧率与 VVC 码流中的时序声明。MPEG-TS 支持用多个 PID 传输不同时间层。客户端也能从外部 HLS 媒体清单拉取 TS 分片和低延迟部分分片。服务端用 `index-ts.m3u8` 向兼容播放器提供 TS 分片。 | 可预览 Annex B、MPEG-TS 和 RTSP 抓取中受支持的画面。测试样本覆盖单色、4:2:0、4:2:2 和 4:4:4 各自的 8、10、12 位组合。MP4 和 Matroska 仅提供轨道与样本信息。 |
| AV2（[实验性 MP4 封装](docs/reference.md#av2-isobmff)） | 可从 MP4、明确指定解码时序的 `AV02` IVF 或带长度前缀的 OBU 文件通过 CMAF 发布一条纹理流，用 HTTP-fMP4、HLS 或 DASH 拉流。OBU 文件用 `--source av2` 或 `--in-format av2`，并用 `--input-rate` 指定每秒的时间单元数。同一时间单元内的嵌入层共用一个时间戳。声明的显示时间须与输入时钟一致。HLS 和 DASH 所选清单条目的编码声明必须与视频轨匹配。 | 可打开带长度前缀的 OBU 流、`AV02` IVF 以及使用 `av02` 或 `au02` 的 MP4/fMP4。可预览受支持的 8 位或 10 位单色、4:2:0、4:2:2 和 4:4:4 码流，包括多个扩展层和嵌入层。按显示事件查看时会应用胶片颗粒。Analyzer 可预览带内嵌透明度层或独立透明度轨的 MP4。导出 MP4 片段时可保留受支持的多层样本。若透明度来自关联轨，会同时保留两条轨道。 |

项目尚未取得 ISO/IEC 14496-15:2024 正文，暂不支持将 VVC 封装到 MP4 或从 MP4 解码 VVC。YAMS 尚未采用 AV2 的 RTP 载荷标准。

桌面 Analyzer 和启用 `deep-analysis` 的 `yams-probe` 均可用原生 Rust 解码器重建这两种视频。命令行用 `--picture` 选编码画面，用 `--display` 选某次显示。对 AV2 裸流、AV02 IVF 或 AV2 MP4 录制文件，可用 `--av2-operating-point X:OPS:INDEX` 选择码流声明的操作点，X=31 表示全局操作点集。若初始化段与媒体段分开，给 `yams-probe` 传入媒体文件和 `--init init.mp4`，或在桌面端一起打开两个文件。确认录制文件包含完整 AV2 码流时，可给 `yams-probe` 或 `yams-analyzer` 加上 `--av2-complete-stream`，显示结尾仍在等待的画面。对截取的片段保留默认设置。AV2 预览可从参数齐全的开环关键帧或随机访问切换帧（RAS）起播。若起播画面声明了长期参考，同一时间单元须在它之前以隐藏关键帧提供这些参考。只有从开环关键帧起播的流会跳过前导画面。这两类起点都不算闭环关键帧。对本地 VVC Annex B 文件，可在 `yams-probe` 命令或 `yams-analyzer` 启动时加上 `--vvc-operating-point OLS:HTID`，指定输出层集和最高时间层。可检查层间参考，预览符合条件的多层画面，包括引用低分辨率层的画面。两种编码都能查看像素值和直方图、核对受支持的画面哈希。用 `video trace` 可追踪受支持的 VVC 无残差平移预测、AV2 整帧复制（BRU）和平移预测。双参考等权平均时，还可分别查看最终舍入前的两路输入和滤波系数。还可检查受支持 AV2 和 VVC 画面的亮度块与运动矢量。AV2 显示刷新前的参考槽位和缩放前的矢量，VVC 显示编码单元和解码端细化前的矢量，包括仿射预测和 SbTMVP 的 4×4 运动格点。用 `video refs --mode used` 查看实际引用的画面，加上 `--direction users` 可反查哪些画面引用了当前画面。

用 `yams-probe query picture-hashes input.vvc` 查看选层前后各画面或子画面适用的哈希声明。查询会按 SPS 核对声明的分量数。要用重建样本核验支持的哈希，请运行 `yams-probe doctor input.vvc --decode`。

用 `yams-probe query annotations input.vvc` 追溯对象遮罩和边界框的来源。用 `yams-probe query text-descriptions input.vvc` 查看每幅画面生效的文字描述 ID。用 `yams-probe query processing-orders input.vvc` 对照选层前后的处理顺序声明。用 `yams-probe query signed-content input.vvc` 查看签名声明，查询不验证签名。用 `yams-probe query neural-filters input.vvc` 追溯已激活的滤镜及其声明，无需加载模型。用 `yams-probe query face-video input.vvc` 对照解码时的预测参数来源与显示时生效的人脸基图。用 `yams-probe query displays input.vvc` 按显示顺序检查旋转、镜像和样本宽高比。对于 MP4 中的 AV2，`query displays` 会在 `mp4_visual_groups` 中列出逐样本的像素宽高比和净孔径。要保留这些分组，请选 MP4 导出。如果片段只使用一个样本项、未加密、没有关联透明度轨且无需保留画幅分组，可用桌面导出对话框或 [`yams-probe extract --av2-annex-b`](docs/reference.md#av2-annex-b) 提取 AV2 裸流。

提取所选 AV2 层时，同时指定 `--av2-annex-b`、`--av2-operating-point X:OPS:INDEX` 和 `--av2-complete-stream`。输入须是完整的 AV2 裸流、AV02 IVF 文件或 MP4 视频轨。选区按完整时间单元截取，首个单元须能独立解码。若选区末尾没有等待显示的保留画面，选区可以在源结束前截止。写出前会核对结果能否独立起播，以及每幅保留画面的有效元数据是否与原图一致。

检查 MP4 中的 AV2 画面时，若声明的通道无法映射到 RGB，`video pixel` 仍会报告原始采样值，`preview.rgb` 为 `null`。

[查看端点](https://yams.zhuwenq.cc/#protocols) · [各协议的编码限制](docs/reference.md#跨协议实时互转支持矩阵) · [Analyzer 输入与示例](docs/reference.md#vvc-av2)

## 模块如何协作

- [服务端](servers/)和[客户端](clients/)驱动协议会话。[适配器](adapters/)负责报文、容器样本与[媒体帧](media-core/)之间的转换。[StreamCenter](streamcenter/)负责注册、订阅、关键帧回放和 Simulcast 选层。服务端的 [Studio 控制台](studio/) 读取实时状态、事件和指标。
- [Wire](wire/) 提供字节和比特游标，[格式库](formats/)和[编码库](codec/)描述语法。以 [FLV 标签读取](formats/flv/src/tag/reader.rs)为例，普通解析和字段检查共用一份语法，Analyzer 因此能把字段定位到实际读取的原始字节。
- [Analyzer 与 yams-probe](analyzer/ARCHITECTURE.md) 共用文件和直播抓取的分析模型，独立于服务端运行。
- 调试 WebRTC 连通性时，还可以使用 [STUN 客户端](src/stun_client.rs)、[STUN 服务端](src/stun_server.rs)和[本机 TURN 中继](src/turn_server.rs)。这三个工具可从源码单独构建，执行 `cargo build -p yams --bin stun_client --bin stun_server --bin turn_server`。

## 从源码构建

在仓库根目录使用项目指定的 [Rust nightly 工具链](rust-toolchain.toml)构建 [Releases](https://github.com/Leonezz/media-server/releases) 提供的三个命令行工具。

```sh
cargo build --release -p yams --bin yam_server --bin yam_client
cargo build --release -p analyzer-cli --features tui,deep-analysis --bin yams-probe
```

可执行文件输出到 `target/release/`，[示例配置](config/config.example.ini)在仓库的 `config/` 目录。桌面端需先安装[平台依赖](.github/workflows/yams-desktop.yml)，再运行 `cargo run --release -p analyzer-gpui --bin yams-analyzer`。Linux 需追加 `--features linux-desktop`。

使用 Node.js 22，在 `studio/` 中依次执行 `npm ci` 和 `npm run build:pages`，即可在 `studio/dist/pages/` 得到中英文官网和服务端的 Studio 控制台。也可直接部署 [Releases](https://github.com/Leonezz/media-server/releases) 中的 `yams-pages` 压缩包。

[设计文档](docs/design/) · [使用与技术参考](docs/reference.md) · [监控配置](config/monitoring/) · [反馈问题](https://github.com/Leonezz/media-server/issues)

[工作区清单](Cargo.toml)声明 MIT 许可证。

<details>
<summary>项目 Token 用量</summary>

<p>
  <img alt="leonezz/media-server top model" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=model&theme=auto" height="24" />
  <img alt="leonezz/media-server turns" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=messages&theme=auto" height="24" />
  <img alt="leonezz/media-server spend" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=cost&theme=auto" height="24" />
  <img alt="leonezz/media-server built with" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=tokens&label=built%20with&theme=auto" height="24" />
</p>

<img alt="leonezz/media-server project card" src="https://tokens.zhuwenq.cc/u/leonezz/card.svg?project=leonezz%2Fmedia-server&theme=auto" width="520" height="240" />

</details>
