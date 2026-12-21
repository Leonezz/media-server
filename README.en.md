# YAMS · Test live streams and inspect media frame by frame

[简体中文](README.md) · [Website](https://yams.zhuwenq.cc/en/) · [Downloads](https://yams.zhuwenq.cc/en/#downloads) · [Releases](https://github.com/Leonezz/media-server/releases)

YAMS is an open-source media toolkit written in Rust. Use **Client** to check a stream and **Analyzer** to investigate a recording. Both work independently. Run **Server** when you need to distribute a stream, then connect **Studio** in a browser to see the live pipeline.

## YAMS Analyzer · Trace a frame back to its bits

[![YAMS Analyzer compares the train windshield in a B picture and its reference. Watch the 36-second film.](landing/media/analyzer/en/preview.webp)](https://yams.zhuwenq.cc/en/analyzer/#film)

**[Watch the 36-second film](https://yams.zhuwenq.cc/en/analyzer/#film)** · [Download the film](landing/media/analyzer/en/promo.mp4?raw=1) · [Try the same MP4](landing/media/analyzer/train-passage.mp4?raw=1) · [Get the desktop app](https://yams.zhuwenq.cc/en/#download-analyzer) · [Press kit](https://yams.zhuwenq.cc/en/analyzer/#press)

One frame of a passing train raises a useful question. How can a decoder use a picture you have yet to see? Open `train-passage.mp4` in Analyzer. Press **G**, enter record **453** and press Return. The record numbers and offsets below apply to this file.

| Question | What to try |
| --- | --- |
| [Which picture did the decoder use?](landing/media/analyzer/en/reference.webp) | Press **4** for Video. In Reference graph, select **#451**. Compare the windshield in both pictures. The decoder used #451 for 73.8% of the visible luma positions in #453. Some positions use both reference lists. |
| [Why is it available already?](landing/media/analyzer/en/timing.webp) | Press **2** for Timing and follow the PTS lines. #451 decodes before #453 but appears about 67 ms later. This is normal B-frame reordering. |
| [What do the original bits say?](landing/media/analyzer/en/bitstream.webp) | Press **3** for Bitstream, then **J** to go to `0x2E7BEB`. Select `slice_type` under `slice_header`. Five bits in the byte `9E` read `00111`, which decodes to 6, a B slice. |
| [What did it sound like?](landing/media/analyzer/en/audio.webp) | From #453, press **5**. Audio record #452 covers that instant. Drag on the waveform, then press Space to hear the selected interval. |
| [How do I share a reproducible clip?](landing/media/analyzer/en/export.webp) | In Timing, open Export and set the inclusive range to #428–570. The default start moves back to keyframe #310. Keep both tracks and export a short MP4 without re-encoding. |

The film shows [v0.1.0-alpha.2](https://github.com/Leonezz/media-server/releases/tag/v0.1.0-alpha.2) on macOS. That prerelease offers notarized DMGs for Apple Silicon and Intel Macs, and a Debian package for x86-64 Linux with X11. Choose the archive that matches your platform and check its SHA-256 against the same release’s `SHA256SUMS`.

The sample is a 12.012-second H.264/AAC excerpt with field sound, adapted from [Benoît Prieur’s train footage](https://commons.wikimedia.org/wiki/File:Passage_d%27un_train_%C3%A0_Saint-Maurice-de-Beynost.webm) under [CC0 1.0](https://creativecommons.org/publicdomain/zero/1.0/). It contains 360 video samples, 565 audio samples and two configuration records.

### Repeat a check in a script

[Download yams-probe](https://yams.zhuwenq.cc/en/#download-probe) and run these commands beside the clip, using a fresh output path.

```sh
./yams-probe doctor train-passage.mp4 --format json
./yams-probe inspect train-passage.mp4 --frame 453
./yams-probe extract train-passage.mp4 --start 428 --end 570 --output train-clip.mp4
```

The sample has six keyframes and produces zero errors and warnings. To see how the report handles a timestamp regression, run `./yams-probe doctor --demo --format json`. That separate test deliberately rolls the video DTS back from 99 to 90 ms.

Analyzer accepts local MP4, fragmented MP4, FLV, elementary streams, captures and local HLS/DASH recordings. It can also inspect live RTMP, RTSP, HTTP-FLV, HTTP-fMP4, HLS, DASH and MoQ streams. The desktop app can decode H.264, HEVC, VP8, VP9 and AV1 pictures, plus AAC-LC and mono or stereo Opus audio. Picture previews and block-level detail depend on the codec and profile. See the [architecture](analyzer/ARCHITECTURE.md) and [input limits](docs/reference.md#analyzer).

## Test and distribute a live stream

Run [Client](https://yams.zhuwenq.cc/en/#download-client) without a camera or server. The command generates audio and video and stops after 60 frames. Check `frames_forwarded` in the JSON output.

```sh
./yam_client --format json pipe -i synthetic -o stats --max-frames 60
```

To publish locally, extract the [server package](https://yams.zhuwenq.cc/en/#start) and start it in its own directory.

```sh
./yam_server -c config/config.example.ini
```

Open [Studio](https://yams.zhuwenq.cc/studio/) on the same computer and connect to `http://127.0.0.1:8000`. Allow local network access if the browser asks. Publish the test source over WHIP, then play the same stream over WHEP. Press Ctrl+C in the terminal to stop the server.

## Build from source

Use the repository’s [Rust nightly toolchain](rust-toolchain.toml). From the repository root, build the CLI tools, then choose the desktop command for your platform.

```sh
cargo build --release -p yams -p analyzer-cli --bin yam_client --bin yams-probe --bin yam_server
# macOS with Xcode Command Line Tools
cargo run --release -p analyzer-gpui --bin yams-analyzer
# Linux with X11 and the desktop development libraries
cargo run --release -p analyzer-gpui --bin yams-analyzer --features linux-desktop
```

See the [platform dependencies](.github/workflows/yams-packages.yml), [protocol matrix](README.md#协议支持矩阵) and [technical reference in Chinese](docs/reference.md). The [workspace manifest](Cargo.toml#L60) declares MIT. Run `yams-analyzer --decoder-notices` for the bundled decoder notices.
