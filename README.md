# YAMS

**English** · [简体中文](README.zh-CN.md)　|　[Website](https://yams.zhuwenq.cc/en/) · [Downloads](https://yams.zhuwenq.cc/en/#downloads) · [GitHub Releases](https://github.com/Leonezz/media-server/releases) · [Open Studio](https://yams.zhuwenq.cc/studio/)

[![CI](https://github.com/Leonezz/media-server/actions/workflows/ci.yml/badge.svg?branch=master)](https://github.com/Leonezz/media-server/actions/workflows/ci.yml)
[![GitHub Pages](https://github.com/Leonezz/media-server/actions/workflows/pages.yml/badge.svg?branch=master)](https://github.com/Leonezz/media-server/actions/workflows/pages.yml)
[![Rust 2024 · nightly](https://img.shields.io/badge/Rust-2024%20%C2%B7%20nightly-b7410e?logo=rust&logoColor=white)](rust-toolchain.toml)
[![macOS · Linux](https://img.shields.io/badge/platform-macOS%20%C2%B7%20Linux-2563a6)](https://github.com/Leonezz/media-server/releases)
[![MIT License](https://img.shields.io/badge/license-MIT-087858)](Cargo.toml)

**YAMS (Yet Another Media Server)** is a Rust toolkit for live streaming. Publish one feed, deliver it over several protocols, and trace a playback problem from the server session down to the bits of a single frame.

| What do you want to do? | Start with |
| --- | --- |
| Route a camera or encoder feed to browsers and players without transcoding | [YAMS Server](#yams-server) · `yam_server` |
| Publish a file, record a stream or test a set of protocol pairs in CI | [YAMS Client](#yams-client) · `yam_client` |
| Compare players and follow a stream from its publisher to each subscriber | [YAMS Studio](#yams-studio) · browser |
| Inspect the timing, reference pictures, bitstream and audio at one instant | [YAMS Analyzer](#yams-analyzer) · desktop |
| Capture a live stream, produce a JSON report or extract a reproducible clip | [yams-probe](#yams-probe) · Analyzer CLI |

[![Studio shows an RTMP publisher, StreamCenter and two subscribers using RTSP and HTTP-FLV.](landing/studio.webp)](https://yams.zhuwenq.cc/en/#studio)

## Quick start

[Download the tools](https://yams.zhuwenq.cc/en/#downloads) you need or [build from source](#build-from-source). The CLI archives cover macOS and Linux on Arm64 and x86-64. For a tagged build, check each file against `SHA256SUMS` from the same [release](https://github.com/Leonezz/media-server/releases). The desktop app runs on macOS and x86-64 Linux with X11.

Run each command in the directory containing that executable. Client and both Analyzer tools can work without a YAMS server.

### YAMS Server

Start [YAMS Server](https://yams.zhuwenq.cc/en/#server) with the [loopback-only configuration](config/config.example.ini) included in the server archive. Keep this terminal open.

```sh
./yam_server -c config/config.example.ini
```

### YAMS Client

In a second terminal, run a cross-protocol check. [YAMS Client](https://yams.zhuwenq.cc/en/#client) discovers the local server's ports at `http://127.0.0.1:8000`, publishes a test stream over RTMP, then receives it over HTTP-FLV and RTSP.

```sh
./yam_client --format json matrix --ingest rtmp --egress httpflv,rtsp
```

Look for `"passed": 2` and `"failed": 0`. Each case reports the codecs, frame counts, time to first media frame and cleanup status. A failed case produces a nonzero exit code. These checks measure delivery. To inspect the decoded picture, open a recording in Analyzer.

<details>
<summary>Check WebRTC, try Client offline or test an existing URL</summary>

With the same server running, use `./yam_client --format json matrix --ingest whip --egress whep` to check WebRTC. Add `--include-advanced` to also exercise simulcast layer switching, ICE restart, ICE over TCP and MoQ FETCH.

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

</details>

### YAMS Studio

Try the same workflow with real footage. Download the [train clip](landing/media/analyzer/train-passage.mp4?raw=1) next to `yam_client`, then publish it on a loop.

```sh
./yam_client push rtmp://127.0.0.1:1935/live/demo --source mp4 --input train-passage.mp4 --loop
```

[Open Studio](https://yams.zhuwenq.cc/studio/) on the server computer and confirm `http://127.0.0.1:8000`. Allow local network access if prompted. Open `live/demo` to see the publisher, bitrate and frame rate. Compare playback over HTTP-FLV and HTTP-fMP4 in a compatible browser. The hosted console connects to a local server you confirm. For remote administration, [run Studio locally](docs/reference.md#可选的本地-studio-开发环境).

In a third terminal, record five seconds of the stream to a new file. The recording can include an earlier keyframe and the frames that follow it.

```sh
./yam_client --format json pull http://127.0.0.1:8000/live_stream/v1/live/demo.flv \
  --protocol httpflv --duration 5s --expect-video h264 --expect-audio aac \
  --min-video-frames 1 --min-audio-frames 1 -o capture.flv
```

Check `assertions_passed` and the audio and video counts. Press **Ctrl+C** in the publisher terminal, then in the server terminal.

### YAMS Analyzer

Open `capture.flv` to inspect what came back. To follow the film exactly, open the **original** [train-passage.mp4](landing/media/analyzer/train-passage.mp4?raw=1). Recording or remuxing changes the record numbers and byte offsets.

[![Compare a train windshield in picture 453 and its reference. Watch the 36-second Analyzer film.](landing/media/analyzer/en/preview.webp)](https://yams.zhuwenq.cc/en/#analyzer)

**[Watch the 36-second film](https://yams.zhuwenq.cc/en/#analyzer)** · [Try the five views](https://yams.zhuwenq.cc/en/#analyzer-reference) · [Download Analyzer](https://yams.zhuwenq.cc/en/#download-analyzer) · [Press kit](https://yams.zhuwenq.cc/en/#analyzer-press)

1. Press **G**, enter **453** and press Return. Press **4** for Video and select **#451** in the reference graph. Compare the windshield in both pictures.
2. Press **2** for Timing. Picture #451 decodes first but appears about 67 ms after #453. This is normal B-frame reordering.
3. Press **3** for Bitstream and **J** to go to `0x2E7BEB`. Select `slice_type` under `slice_header`. The five highlighted bits `00111` decode to 6, identifying a B slice.

Use Audio to listen to the same interval, or export a clip starting at the previous keyframe. Picture previews and block-level detail depend on the codec and profile. See [Analyzer architecture and limits](analyzer/ARCHITECTURE.md).

**In builds from `master`**, select a track in Video or Audio. With a single video picture open, press **Space** for a silent preview in presentation order. Press **Space** again to inspect the picture on screen.

### yams-probe

Run the [CLI](https://yams.zhuwenq.cc/en/#download-probe) beside the original sample. Use a fresh filename for the output.

```sh
./yams-probe doctor train-passage.mp4 --format json
./yams-probe inspect train-passage.mp4 --frame 453
./yams-probe extract train-passage.mp4 --start 428 --end 570 --output train-clip.mp4
```

The original clip has 927 records and six keyframes. The report shows zero errors and warnings. The export starts at keyframe #310. To see an intentional timestamp regression, run `./yams-probe doctor --demo --format json` and look for `DTS_ROLLBACK`.

For a build from this branch, check the [available analysis commands](docs/reference.md#从命令行查询索引) on a specific record. The source build below enables `deep-analysis`. Omit that feature for a smaller build with indexing, syntax inspection and diagnostics.

```sh
./yams-probe capabilities train-passage.mp4 --record 453 --format json
./yams-probe inspect train-passage.mp4 --record 453 --layer all --deep --format json
./yams-probe video pixel train-passage.mp4 --record 453 --xy 326,325 --format json
./yams-probe audio sample train-passage.mp4 --record 452 --channel 0 --sample 512 --format json
```

On this sample, the native Y value at (326, 325) is 80. The audio command reads sample 512 from the first channel of record #452.

The [film](landing/media/analyzer/en/promo.mp4?raw=1) shows [v0.1.0-alpha.2](https://github.com/Leonezz/media-server/releases/tag/v0.1.0-alpha.2) on macOS. The 12.012-second H.264/AAC sample and field sound are adapted from [Benoît Prieur’s train footage](https://commons.wikimedia.org/wiki/File:Passage_d%27un_train_%C3%A0_Saint-Maurice-de-Beynost.webm) under [CC0 1.0](https://creativecommons.org/publicdomain/zero/1.0/).

## Protocol support

| Protocol | Server | Client | Analyzer live capture | Studio |
| --- | --- | --- | --- | --- |
| RTMP / Enhanced RTMP | Ingest, serve | Push, pull | Yes | Inspect sessions, generate commands |
| RTSP | Ingest, serve | Push, pull | Yes | Inspect sessions, generate commands |
| WebRTC · WHIP | Ingest | Push | — | Publish |
| WebRTC · WHEP | Serve | Pull | — | Play, switch layers |
| Media over QUIC | Ingest, serve | Push, pull | Yes | Publish and play via WebTransport |
| CMAF | Ingest | Push | — | Upload fragmented MP4 |
| HTTP-FLV / HTTP-fMP4 | Serve | Pull | Yes | Play |
| HLS / MPEG-DASH | Serve | Pull | Yes | Play |

**Server repackages encoded frames without transcoding.** HLS and DASH share a CMAF segment window. A route works when the source codecs fit the destination protocol, container and player. For example, HTTP-fMP4 can carry both tracks of the H.264/AAC train clip. WHEP negotiates Opus audio, so the same source plays with video only over WHEP.

The workspace supports H.264, HEVC, VP8, VP9 and AV1 video, plus AAC, Opus, MP3 and AC-3 audio on selected paths. Analyzer also opens [local recordings and elementary streams](docs/reference.md#analyzer), including MP4, FLV, IVF, MP3, AC-3 and local HLS/DASH recordings. [Explore endpoints](https://yams.zhuwenq.cc/en/#protocols) · [Codec and protocol matrix (中文)](docs/reference.md#跨协议实时互转支持矩阵)

## How it fits together

- [Servers](servers/) and [clients](clients/) drive protocol sessions. [Adapters](adapters/) map packets and container samples to [media frames](media-core/). [StreamCenter](streamcenter/) owns stream registration, subscriptions, keyframe replay and simulcast layer selection.
- [Wire](wire/) supplies byte and bit cursors. [Formats](formats/) and [codecs](codec/) describe the syntax. For example, the [FLV tag reader](formats/flv/src/tag/reader.rs) uses one parser for ordinary decoding and field inspection, so Analyzer can map a field back to the bytes consumed.
- [Studio](studio/) reads live state, events and metrics from the server. [Analyzer and yams-probe](analyzer/ARCHITECTURE.md) share a model for files and captures, independent of a running server.
- For WebRTC connectivity work, the workspace also includes a [STUN client](src/stun_client.rs), a [STUN server](src/stun_server.rs) and a [local TURN relay](src/turn_server.rs). Build these separately from source with `cargo build -p yams --bin stun_client --bin stun_server --bin turn_server`.

## Build from source

Use the repository’s [Rust nightly toolchain](rust-toolchain.toml). Build the three CLI tools distributed in [Releases](https://github.com/Leonezz/media-server/releases) from the workspace root.

```sh
cargo build --release -p yams --bin yam_server --bin yam_client
cargo build --release -p analyzer-cli --features deep-analysis --bin yams-probe
```

Cargo writes the binaries to `target/release/`. The [example configuration](config/config.example.ini) is in the repository’s `config/` directory. For the desktop, install the [platform dependencies](.github/workflows/yams-desktop.yml) and run `cargo run --release -p analyzer-gpui --bin yams-analyzer`. On Linux, add `--features linux-desktop`.

Run `npm ci` and `npm run build:pages` in `studio/` with Node.js 22 to build the bilingual website and Studio into `studio/dist/pages/`. You can also self-host the `yams-pages` archive from [Releases](https://github.com/Leonezz/media-server/releases).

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
