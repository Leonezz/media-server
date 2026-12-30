# YAMS

**English** · [简体中文](README.zh-CN.md)　|　[Website](https://yams.zhuwenq.cc/en/) · [Downloads](https://yams.zhuwenq.cc/en/#downloads) · [GitHub Releases](https://github.com/Leonezz/media-server/releases)

[![CI](https://github.com/Leonezz/media-server/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/Leonezz/media-server/actions/workflows/ci.yml)
[![GitHub Pages](https://github.com/Leonezz/media-server/actions/workflows/pages.yml/badge.svg?branch=master)](https://github.com/Leonezz/media-server/actions/workflows/pages.yml)
[![Rust 2024 · nightly](https://img.shields.io/badge/Rust-2024%20%C2%B7%20nightly-b7410e?logo=rust&logoColor=white)](rust-toolchain.toml)
[![macOS · Linux](https://img.shields.io/badge/platform-macOS%20%C2%B7%20Linux-2563a6)](https://github.com/Leonezz/media-server/releases)
[![MIT License](https://img.shields.io/badge/license-MIT-087858)](Cargo.toml)

**YAMS (Yet Another Media Server)** is a Rust toolkit for live streaming. Publish one feed, deliver it over several protocols, and trace a playback problem from the server session down to the bits of a single frame.

| What do you want to do? | Start with |
| --- | --- |
| Route a camera or encoder feed to browsers and players without transcoding | [YAMS Server](#yams-server) · `yam_server` with the optional [Studio console](#yams-studio) |
| Try RTMP publish and HTTP-FLV playback scheduling on two nodes | [Cluster PoC](docs/reference.md#集群调度-poc) · build `yam_agent` and `yam_scheduler` from source |
| Publish a file, record a stream or test a set of protocol pairs in CI | [YAMS Client](#yams-client) · `yam_client` |
| Inspect the timing, reference pictures, bitstream and audio at one instant | [YAMS Analyzer](#yams-analyzer) · desktop |
| Inspect a frame in the terminal, capture a live stream or generate a JSON report | [yams-probe](#yams-probe) · CLI and TUI |

## Quick start

[Download the tools](https://yams.zhuwenq.cc/en/#downloads) you need or [build from source](#build-from-source). The CLI archives cover macOS and Linux on Arm64 and x86-64. For a tagged build, check each file against `SHA256SUMS` from the same [release](https://github.com/Leonezz/media-server/releases). The desktop app runs on macOS and x86-64 Linux with X11.

Run each command in the directory containing that executable. Client and both Analyzer tools can work without a YAMS server.

### YAMS Server

Start [YAMS Server](https://yams.zhuwenq.cc/en/#server) with the [loopback-only configuration](config/config.example.ini) included in the server archive. Keep this terminal open.

```sh
./yam_server -c config/config.example.ini
```

A local agent can [read node state](docs/reference.md#节点状态与实时同步) at `GET /rest/v1/node` or follow publications, subscriptions and relay jobs over SSE at `GET /rest/v1/node/watch`.

To test scheduling locally, run `cargo build -p yams --bin yam_server --bin yam_agent --bin yam_scheduler` followed by `python3 tests/cluster_poc.py` with FFmpeg installed. Each agent discovers the media ports over HTTP. Clients ask the scheduler for a URL and stream directly to or from the selected server. The scheduler has no authentication. Use it only on a trusted test network.

<a id="yams-studio"></a>

#### Monitor the server with Studio (optional)

Studio is the browser console for YAMS Server. On the computer running the server, go to the [console section](https://yams.zhuwenq.cc/en/#studio) and select **Open console**. Confirm `http://127.0.0.1:8000` and select **Connect to server**. Allow local network access if prompted. For remote administration, [run Studio locally](docs/reference.md#可选的本地-studio-开发环境).

[![The Studio console for YAMS Server shows an RTMP feed reaching RTSP and HTTP-FLV subscribers through StreamCenter.](landing/studio.webp)](https://yams.zhuwenq.cc/en/#studio)

### YAMS Client

In a second terminal, run a cross-protocol check. [YAMS Client](https://yams.zhuwenq.cc/en/#client) discovers the local server's ports at `http://127.0.0.1:8000`, publishes a test stream over RTMP, then receives it over HTTP-FLV and RTSP.

```sh
./yam_client --format json matrix --ingest rtmp --egress httpflv,rtsp
```

Look for `"passed": 2` and `"failed": 0`. Each case reports the codecs, frame counts, time to first media frame and cleanup status. A failed case produces a nonzero exit code. These checks measure delivery. To inspect the decoded picture, open a recording in Analyzer.

<details>
<summary>Check WebRTC, try Client offline or test an existing URL</summary>

With the same server running, use `./yam_client --format json matrix --ingest whip --egress whep` to check WebRTC. Add `--include-advanced` to also exercise simulcast layer switching, ICE restart, ICE over TCP and MoQ FETCH.

Upgrade MoQ publishers, servers and players together. Rust and Studio now use the MSF `draft-02` catalog with `initRef` and ordered updates. Numeric version 1 catalogs are rejected. See [catalog and transport interoperability](docs/reference.md) for the current FETCH limitations.

To diagnose live MoQ playback, check each case's `playback.moq.setup_progress` in the matrix report. Use `stats.video_frames` and `stats.audio_frames` to confirm media delivery. Byte counts include handshake and control traffic. The matrix also checks for PTS regressions within each synthetic track and counts objects discarded from earlier groups in `playback.moq.late_objects`.

Generate 60 frames in total across both tracks. The JSON report should show `frames_forwarded` equal to 60.

```sh
./yam_client --format json pipe -i synthetic -o stats --max-frames 60
```

Set `STREAM_URL` to an HTTP-FLV video stream. Require the first media frame within three seconds and at least one video frame during the ten-second check.

```sh
./yam_client --format json pull "$STREAM_URL" --protocol httpflv \
  --duration 10s --min-video-frames 1 --max-ttff-ms 3000
```

For HTTP and HTTPS, specify the protocol explicitly. Other playback choices include `httpfmp4`, `hls`, `dash`, `whep` and `moq-wt`.

To trace a frame back to its transport units, add `--tap-out trace.jsonl` to the pull command. Use a new filename. Once the run finishes, read the [redacted client events](docs/reference.md#反查客户端交付事件) with `./yams-probe tap trace.jsonl --session 1 --frame-seq 0 --format json`. The archive contains no media payload.

</details>

#### Publish and record a real stream

Try the same workflow with real footage. Download the [train clip](landing/media/analyzer/train-passage.mp4?raw=1) next to `yam_client`, then publish it on a loop.

```sh
./yam_client push rtmp://127.0.0.1:1935/live/demo --source mp4 --input train-passage.mp4 --loop
```

If you connected the [Studio console](#yams-studio), open `live/demo` to see the publisher, bitrate and frame rate. In a compatible browser you can compare HTTP-FLV and HTTP-fMP4 playback side by side.

In a third terminal, record five seconds of the stream to a new file. The recording can include an earlier keyframe and the frames that follow it.

```sh
./yam_client --format json pull http://127.0.0.1:8000/live_stream/v1/live/demo.flv \
  --protocol httpflv --duration 5s --expect-video h264 --expect-audio aac \
  --min-video-frames 1 --min-audio-frames 1 -o capture.flv
```

Check `assertions_passed` and the audio and video counts. While `live/demo` is still publishing, you can also fetch the latest video group over native QUIC. The client gets the certificate fingerprint from the local server, reads the track’s largest object with `TRACK_STATUS` and fetches that group through the reported object. Set `--moq-start GROUP:OBJECT` to request a specific position. A gap in the requested history is reported as an incomplete FETCH.

```sh
./yam_client --moq-server-info http://127.0.0.1:8000 pull moqt://127.0.0.1:4443/moq/live/demo --moq-fetch standalone
```

Press **Ctrl+C** in the publisher terminal, then in the server terminal.

### YAMS Analyzer

Open `capture.flv` to inspect what came back. To see how Analyzer pinpoints a timing error, watch the same test on macOS, Windows 11 and Ubuntu. We changed one timestamp byte in a test FLV. All three found a 50 ms rollback at record #464. The Windows recording uses a test build.

| [Three platforms, one changed byte · 0:48](https://yams.zhuwenq.cc/en/#analyzer-three-platforms) | [Follow a pixel to its reference · 0:36](https://yams.zhuwenq.cc/en/#analyzer-film) |
| --- | --- |
| [![Watch the same timing error appear on three platforms with English subtitles](landing/media/analyzer/three-platforms.jpg)](https://yams.zhuwenq.cc/en/#analyzer-three-platforms) | [![Compare the windshield in picture 453 and its reference](landing/media/analyzer/en/preview.webp)](https://yams.zhuwenq.cc/en/#analyzer-film) |

[48-second MP4](landing/media/analyzer/three-platforms.mp4?raw=1) · [Try the five views](https://yams.zhuwenq.cc/en/#analyzer-reference) · [Download Analyzer](https://yams.zhuwenq.cc/en/#download-analyzer) · [Press kit](https://yams.zhuwenq.cc/en/#analyzer-press)

To follow the **36-second** walkthrough, open the original [train-passage.mp4](landing/media/analyzer/train-passage.mp4?raw=1). Recording or remuxing changes the record numbers and byte offsets.

1. Press **G**, enter **453** and press Return. Press **4** for Video and select **#451** in the reference graph. Compare the windshield in both pictures.
2. Press **2** for Timing. Picture #451 decodes first but appears about 67 ms after #453. This is normal B-frame reordering.
3. Press **3** for Bitstream and **J** to go to `0x2E7BEB`. Select `slice_type` under `slice_header`. The five highlighted bits `00111` decode to 6, identifying a B slice.

Use Audio to listen to the same interval, or export a clip starting at the previous keyframe. Picture previews and block-level detail depend on the codec and profile. See [Analyzer architecture and limits](analyzer/ARCHITECTURE.md).

**In builds from `master`**, select a track in Video or Audio. With a single video picture open, press **Space** for a silent preview in presentation order. Press **Space** again to inspect the picture on screen.

### yams-probe

Open the [terminal workspace](docs/reference.md#在终端交互分析) with `./yams-probe tui --demo`. Press `i` to browse issues, `Enter` to select one and `?` for help.

[![yams-probe TUI showing record #453, the H.264 syntax tree with slice_type = 6 selected, and the five matching bits in byte 0x9E](landing/media/analyzer/tui-bitstream.webp)](landing/media/analyzer/tui-bitstream.webp?raw=1)

To reproduce this view, run the command below next to the original [train clip](landing/media/analyzer/train-passage.mp4?raw=1). Press `g`, type `0x2E7BEB.1` and press `Enter`. The five highlighted bits `00111` encode `slice_type = 6`.

```sh
./yams-probe tui train-passage.mp4 --record 453 --view bitstream
```

Press `4` for [video and reference pictures](landing/media/analyzer/tui-video.webp?raw=1). Use `g` to jump to `pixel:326,325`, then press `r` to inspect its reconstruction. Press `5` for the [audio waveform](landing/media/analyzer/tui-audio.webp?raw=1) and use `g` to jump to `sample:512,0`. Press `y` to review a CLI command for the current selection.

Run the [CLI](https://yams.zhuwenq.cc/en/#download-probe) beside the original sample. Use a fresh filename for the output.

```sh
./yams-probe doctor train-passage.mp4 --format json
./yams-probe inspect train-passage.mp4 --frame 453
./yams-probe query units train-passage.mp4 --record 453 --format json
./yams-probe extract train-passage.mp4 --start 428 --end 570 --output train-clip.mp4
```

The original clip has 927 records and six keyframes. The report shows zero errors and warnings. The export starts at keyframe #310. To see an intentional timestamp regression, run `./yams-probe doctor --demo --format json` and look for `DTS_ROLLBACK`.

To trace the separate length error in demo record #11, run `./yams-probe inspect --demo --record 11 --layer frame --path nalu_length --explain --format json`. The field declares 64 bytes and the sample contains four. Use `./yams-probe query framing --demo --declared-by 1` to list samples that used the prefix width from record #1.

Check the [available analysis commands](docs/reference.md#从命令行查询索引) on a specific record. The packaging workflow and the source build below enable both `tui` and `deep-analysis`. Check `./yams-probe --help` for features in an older binary. With `--features tui` alone you can browse records, inspect syntax and export reports without the decoders.

```sh
./yams-probe capabilities train-passage.mp4 --record 453 --format json
./yams-probe inspect train-passage.mp4 --record 453 --layer all --deep --format json
./yams-probe video pixel train-passage.mp4 --record 453 --xy 326,325 --format json
./yams-probe audio sample train-passage.mp4 --record 452 --channel 0 --sample 512 --format json
```

On this sample, the native Y value at (326, 325) is 80. The audio command reads sample 512 from the first channel of record #452.

Live capture preserves the ordered prefix by default. To see how RTSP recovers after packet loss, set `RTSP_URL` to your stream address and run `./yams-probe capture "$RTSP_URL" --delivery live --duration 10s --follow`. WHEP also supports this mode with `--protocol whep`. Use a [capture plan](docs/reference.md#跟踪直播与分析最终快照) to trace queue decisions and AVC or HEVC parameter sets back to their sources.

The [36-second film](landing/media/analyzer/en/promo.mp4?raw=1) shows [v0.1.0-alpha.2](https://github.com/Leonezz/media-server/releases/tag/v0.1.0-alpha.2) on macOS. The 12.012-second H.264/AAC sample and field sound are adapted from [Benoît Prieur’s train footage](https://commons.wikimedia.org/wiki/File:Passage_d%27un_train_%C3%A0_Saint-Maurice-de-Beynost.webm) under [CC0 1.0](https://creativecommons.org/publicdomain/zero/1.0/).

## Protocol support

| Protocol | Server | Client | Analyzer live capture |
| --- | --- | --- | --- |
| RTMP / Enhanced RTMP / RTMPS | Ingest, serve | Push, pull | Yes |
| RTSP / RTSPS | Ingest, serve | Push, pull | Yes |
| WebRTC · WHIP | Ingest | Push | — |
| WebRTC · WHEP | Serve | Pull | Yes |
| Media over QUIC | Ingest, serve | Push, pull | Yes |
| CMAF | Ingest | Push | — |
| HTTP-FLV / HTTP-fMP4 | Serve | Pull | Yes |
| HLS / MPEG-DASH | Serve | Pull | Yes |
| SRT | Ingest, serve | Push, pull | Yes |
| RIST Simple / Main | Ingest or serve per listener | Push, pull | Yes |
| MPEG-TS over HTTP(S) | — | Pull | Yes |
| MPEG-TS over UDP / RTP | — | Receive | — |
| GB/T 28181 | Register devices and invite PS over RTP | Publish as a SIP device | — |
| ONVIF | — | Resolve a camera profile and pull RTSP | — |

For live HTTP(S) input, pass the protocol explicitly, for example `--protocol whep` or `--protocol httpts`. The [example configuration](config/config.example.ini) keeps the optional listeners off. Enable HTTPS and HTTP/3 (H3) together to serve HTTP routes over TCP and QUIC on the same port. WebSocket playback uses WS or WSS for FLV and fragmented MP4.

- **Distribution.** Relay pulls from an origin or pushes to a destination. A pull job can start on demand. VOD serves archived CMAF files with byte ranges. CMAF supports CENC protection with the `cenc` and `cbcs` schemes.
- **Inspection.** Analyzer reads MPEG-TS, MPEG-PS, Matroska (MKV/WebM) and Ogg recordings. The codec libraries include G.711 A-law and μ-law, G.722 and ProRes. Container parsing and sample decoding have separate support limits.
- **Application APIs.** The WebRTC client exposes DataChannel messages. The SFrame library parses protected frames and has an optional `crypto` feature. See the [technical reference](docs/reference.md#media-capabilities) for the scope of each tool.

MoQ uses MOQT-23 with MSF-02 catalogs and LOC-05 media objects. Native QUIC accepts only `moqt-23` as the TLS ALPN. Over HTTP/3 (`h3`), WebTransport must select `moqt-23`. The Rust client uses WebTransport draft 17 with reliable stream resets (`RESET_STREAM_AT`). The server also accepts browsers that explicitly advertise draft 02 or 07 and send a trusted Origin. Authorized subscribers can discover local namespaces and tracks by application or by full stream name. Enumerating a prefix requires a separate grant.

For applications that publish opaque MOQT objects, set `object_relay_port = 4444` under `[moq_server]` to enable the experimental [object relay](docs/reference.md#moqt-object-relay). It uses a separate UDP port and preserves binary track names, object properties and payloads. Studio and cross-protocol playback continue to use the media port. The relay is disabled by default.

In the [server’s Studio console](#yams-studio), you can inspect RTMP and RTSP sessions, generate client commands, publish over WHIP and upload fragmented MP4 for CMAF. To publish or play MoQ, the browser must support the WebTransport features above and the relevant WebCodecs encoders or decoders. The players support WHEP layer switching, HTTP-FLV, HTTP-fMP4, HLS and DASH.

**Server repackages encoded frames without transcoding.** The H.264/AAC train clip keeps both tracks over HTTP-fMP4. A WHEP player offering Opus alone for audio receives only video from that source. Native WHIP and WHEP peers can also negotiate matching AAC-LC parameters. Use Opus for browser interoperability.

HLS and DASH share a CMAF window by default. For MP3, request the separate MPEG-TS playlist `index-ts.m3u8` or the ISO BMFF manifest `manifest-isoff.mpd` on a clear stream. Both use complete segments. Check the player's codec support before selecting a route.

The workspace supports H.264, HEVC, VP8, VP9 and AV1 video, plus AAC, Opus, MP3, AC-3 and E-AC-3 audio on selected paths. Analyzer also opens [local recordings and elementary streams](docs/reference.md#analyzer), including MP4, FLV, IVF, MP3, AC-3, E-AC-3 and local HLS/DASH recordings.

| Video | Ingest and delivery | Analyzer inputs and limits |
| --- | --- | --- |
| H.266 / VVC | Publish or pull single-layer VVC over RTSP (RTP with optional interleaving) or in MPEG-TS over SRT or RIST (Simple and Main). Read a recording with `push --source ts` or `pipe --in-format ts` and record to `.ts`. For Annex B files use `--source vvc` or `--in-format vvc` with `--input-rate 30000/1001` (or the actual rate). The client checks this rate against signalled VVC timing before publishing. MPEG-TS can split temporal layers across PIDs. The client also reads TS segments and low-latency parts from external HLS media playlists. For server playback with a compatible player, use `index-ts.m3u8`. | Preview supported pictures from Annex B, MPEG-TS and RTSP captures. Test fixtures cover monochrome, 4:2:0, 4:2:2 and 4:4:4 at 8, 10 and 12 bits. MP4 and Matroska expose only track and sample information. |
| AV2 ([experimental MP4 binding](docs/reference.md#av2-isobmff)) | Publish one AV2 texture stream from MP4, `AV02` IVF or a length-delimited OBU file via CMAF and pull via HTTP-fMP4, HLS or DASH. Embedded layers share one timestamp per temporal unit. Declared presentation times must agree with the input clock. IVF requires explicit decode timing. For OBUs specify `--source av2` or `--in-format av2` and set `--input-rate` in temporal units per second. HLS and DASH require a matching codec declaration in the selected manifest entry. | Open length-prefixed OBU streams, `AV02` IVF or MP4/fMP4 with `av02` or `au02`. Preview supported 8- or 10-bit monochrome, 4:2:0, 4:2:2 and 4:4:4 streams, including multiple extended and embedded layers. Display selection applies film grain. Analyzer previews MP4 with an embedded opacity layer or a linked AV2 alpha track. MP4 clips preserve supported multilayer samples and keep both tracks when alpha is linked. |

YAMS cannot mux or decode VVC in MP4 because the project has not obtained ISO/IEC 14496-15:2024. YAMS has not adopted an RTP payload standard for AV2.

Desktop Analyzer and `yams-probe` with `deep-analysis` use native Rust decoders for both codecs. Use `--picture` for a coded picture or `--display` for a particular presentation. For AV2 Annex B, AV02 IVF or an AV2 MP4 recording, pass `--av2-operating-point X:OPS:INDEX` to select a declared operating point. Use X=31 for a global set. For split MP4, pass the media file with `--init init.mp4` to `yams-probe` or open the two files together in the desktop Analyzer. For a complete AV2 recording, pass `--av2-complete-stream` to `yams-probe` or `yams-analyzer` to show pictures still waiting at the end. Omit this option for a partial capture. AV2 preview can start at an open-loop key or a random access switch (RAS) when all required headers are available. If the entry declares long-term references, its temporal unit must supply them as hidden keys before the entry picture. Only a stream starting at an open-loop key skips its leading pictures. Neither entry counts as a closed key. For local VVC Annex B files, pass `--vvc-operating-point OLS:HTID` to `yams-probe` or launch `yams-analyzer` with it to select an output layer set and its highest temporal ID. Inspect inter-layer references and preview supported layered pictures, including pictures predicted from a lower-resolution layer. Both codecs support pixel values, histograms and verification of supported picture hashes. Use `video trace` to follow a pixel through supported VVC translation without residuals, AV2 frame copies (BRU) or AV2 translation. For supported two-reference averages, inspect each input and its filter taps before final rounding. Inspect luma blocks and reference motion on supported AV2 and VVC pictures. AV2 reports reference slots before refresh and vectors before scaling. VVC reports coding units and vectors before decoder-side refinement, including 4×4 motion cells for affine prediction and SbTMVP. Use `video refs --mode used` to see which pictures supplied prediction data or add `--direction users` to see which pictures used the selection.

Run `yams-probe query picture-hashes input.vvc` to see which hashes apply to a picture or subpicture before and after layer selection. This checks the declared component count against the SPS. Use `yams-probe doctor input.vvc --decode` to compare supported hashes with the reconstructed samples.

Use `yams-probe query annotations input.vvc` to trace object masks and bounding boxes to their source messages. Run `yams-probe query text-descriptions input.vvc` to see which text IDs apply to each picture. Use `yams-probe query processing-orders input.vvc` to compare processing instructions before and after layer selection. Inspect signature declarations with `yams-probe query signed-content input.vvc`. The query does not verify signatures. Use `yams-probe query neural-filters input.vvc` to trace active filters to their declarations without loading models. Use `yams-probe query face-video input.vvc` to compare the predictor used in decoding order with the base picture active at display time. Use `yams-probe query displays input.vvc` to check rotation, mirroring and sample aspect ratio in display order. For AV2 in MP4, `query displays` shows per-sample pixel aspect ratios and clean apertures in `mp4_visual_groups`. Export as MP4 to keep those groups. To extract a clear AV2 video track with one sample entry, no linked alpha and no required visual groups, use the desktop export dialog or [`yams-probe extract --av2-annex-b`](docs/reference.md#av2-annex-b).

To extract selected AV2 layers, combine `--av2-annex-b`, `--av2-operating-point X:OPS:INDEX` and `--av2-complete-stream`. The source must be complete. Select whole temporal units from the OBU stream, AV02 IVF file or MP4 video track. The first unit must decode independently. An interval can end before the source does if no retained picture is waiting for display. The probe checks that the result stands alone and preserves the effective metadata of each retained picture.

For AV2 in MP4, `video pixel` reports native samples with `preview.rgb` set to `null` when the declared channels have no RGB mapping.

[Explore endpoints](https://yams.zhuwenq.cc/en/#protocols) · [Codec and protocol matrix (中文)](docs/reference.md#跨协议实时互转支持矩阵) · [Analyzer inputs and examples (中文)](docs/reference.md#vvc-av2)

## How it fits together

- [Servers](servers/) and [clients](clients/) drive protocol sessions. [Adapters](adapters/) map packets and container samples to [media frames](media-core/). [StreamCenter](streamcenter/) owns stream registration, subscriptions, keyframe replay and simulcast layer selection. The server’s [Studio console](studio/) reads live state, events and metrics.
- [Wire](wire/) supplies byte and bit cursors. [Formats](formats/) and [codecs](codec/) describe the syntax. For example, the [FLV tag reader](formats/flv/src/tag/reader.rs) uses one parser for ordinary decoding and field inspection, so Analyzer can map a field back to the bytes consumed.
- [Analyzer and yams-probe](analyzer/ARCHITECTURE.md) share a model for files and captures, independent of a running server.
- For WebRTC connectivity work, the workspace also includes a [STUN client](src/stun_client.rs), a [STUN server](src/stun_server.rs) and a [local TURN relay](src/turn_server.rs). Build these separately from source with `cargo build -p yams --bin stun_client --bin stun_server --bin turn_server`.

## Build from source

Use the repository’s [Rust nightly toolchain](rust-toolchain.toml). Build the three CLI tools distributed in [Releases](https://github.com/Leonezz/media-server/releases) from the workspace root.

```sh
cargo build --release -p yams --bin yam_server --bin yam_client
cargo build --release -p analyzer-cli --features tui,deep-analysis --bin yams-probe
```

Cargo writes the binaries to `target/release/`. The [example configuration](config/config.example.ini) is in the repository’s `config/` directory. For the desktop, install the [platform dependencies](.github/workflows/yams-desktop.yml) and run `cargo run --release -p analyzer-gpui --bin yams-analyzer`. On Linux, add `--features linux-desktop`.

Run `npm ci` and `npm run build:pages` in `studio/` with Node.js 22 to build the bilingual website and the server’s Studio console into `studio/dist/pages/`. You can also self-host the `yams-pages` archive from [Releases](https://github.com/Leonezz/media-server/releases).

[Design notes](docs/design/) · [Technical reference (中文)](docs/reference.md) · [Monitoring](config/monitoring/) · [Report an issue](https://github.com/Leonezz/media-server/issues)

The [workspace manifest](Cargo.toml) declares MIT.

<details>
<summary>Project token usage</summary>

<p>
  <img alt="leonezz/media-server top model" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=model&theme=auto" height="24" />
  <img alt="leonezz/media-server turns" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=messages&theme=auto" height="24" />
  <img alt="leonezz/media-server spend" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=cost&theme=auto" height="24" />
  <img alt="leonezz/media-server built with" src="https://tokens.zhuwenq.cc/u/leonezz/badge.svg?project=leonezz%2Fmedia-server&metric=tokens&label=built%20with&theme=auto" height="24" />
</p>

<img alt="leonezz/media-server project card" src="https://tokens.zhuwenq.cc/u/leonezz/card.svg?project=leonezz%2Fmedia-server&theme=auto" width="520" height="240" />

</details>
