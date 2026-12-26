"""Validate only bytes observed by imquic. Compare with the source after remuxing."""

import hashlib
import json
import re
import struct
import subprocess as sp
from typing import NamedTuple


class Object(NamedTuple):
    track: str
    group: int
    index: int
    properties: dict
    payload: bytes
    delivery: str


def objects(log):
    # Subgroups carry an alias chosen by YAMS. Fill and standalone FETCH
    # streams carry the request ID. Arrival order can differ on every run.
    requests = {
        int(k): v
        for v, k in re.findall(
            r"(?:Subscribing|Fetching) to '[^']*--(catalog|video|audio)' .*using ID (\d+)", log
        )
    }
    aliases = {
        int(v): requests[int(k)]
        for k, v in re.findall(r"Subscription (\d+) accepted [^\n]*\n[^\n]*Track Alias: (\d+)", log)
    }
    entries = []
    for block in log.split("Incoming object: ")[1:]:
        header = block.splitlines()[0]
        fields = dict(re.findall(r"(?:^|, )(\w+)=([^, ]+)", header))
        size = int(fields["payload"])
        if not size:  # Stream FIN and status callbacks do not carry samples.
            continue
        if fields["delivery"] == "FETCH_HEADER":
            track = requests[int(fields["reqid"])]
        else:
            assert fields["delivery"] == "STREAM_HEADER_SUBGROUP"
            track = aliases[int(fields["alias"])]
        match = re.search(r"^  -- ([a-f0-9]+)$", block, re.M)
        assert match and fields["status"] == "NORMAL_OBJECT", header
        payload = bytes.fromhex(match[1])
        props = {
            int(k): int(v) if int(k) % 2 == 0 else bytes.fromhex(v)
            for k, v in re.findall(
                r"^  >> Property '(\d+)' [^\n]*? = ([a-f0-9]+)$", block[: match.start()], re.M
            )
        }
        assert len(payload) == size and len(props) == int(fields["properties"]), header
        entries.append(
            Object(track, int(fields["group"]), int(fields["id"]), props, payload, fields["delivery"])
        )
    return entries


def capture(args):
    return sp.check_output(args, timeout=30)


def decoded(path, video):
    output = (
        "-map 0:v:0 -threads 1 -fps_mode passthrough -pix_fmt yuv420p -f rawvideo"
        if video
        else "-map 0:a:0 -ar 48000 -ac 2 -f s16le"
    )
    return capture(
        ["ffmpeg", "-nostdin", "-v", "error", "-xerror", "-threads", "1", "-i", path, *output.split(), "-"]
    )


# LOC-05 §2.3. The fixture changes no configuration during its lifetime.
TIMESCALE, VIDEO_CONFIG, AUDIO_CONFIG, TIMESTAMP = 0x08, 0x0D, 0x0F, 0x10


def remux(tmp, tracks, init, entries):
    video, audio = tracks["video"], tracks["audio"]
    assert video["codec"].startswith("avc1.") and audio["codec"] == "opus"
    assert video["framerate"] == 25, video["framerate"]
    params = (video["width"], video["height"], audio["samplerate"], int(audio["channelConfig"]))
    assert params == (160, 96, 48000, 2)
    packets = []
    with (tmp / "samples.bin").open("wb") as f:
        f.write(struct.pack("<IIII", *params))
        for i, (name, config_id) in enumerate([("video", VIDEO_CONFIG), ("audio", AUDIO_CONFIG)]):
            track = tracks[name]
            metadata = init[track["initRef"]]
            assert track["isLive"] and track["packaging"] == "loc" and track["timescale"] == 1_000_000
            assert metadata["type"] == "object-property" and int(metadata["data"], 16) == config_id
            samples = entries[name]
            assert samples[0].index == 0
            config = samples[0].properties[config_id]
            assert config.startswith(b"OpusHead" if i else b"\x01")
            f.write(struct.pack("<I", len(config)) + config)
            for n, sample in enumerate(samples):
                props = sample.properties
                assert props[TIMESCALE] == track["timescale"]
                if sample.index == 0:
                    assert props[config_id] == config
                if n:
                    prev = samples[n - 1]
                    expected = [(prev.group, prev.index + 1), (prev.group + 1, 0)]
                    assert (sample.group, sample.index) in expected, f"gap or duplicate in {name}"
                    assert props[TIMESTAMP] > prev.properties[TIMESTAMP]
                pts = props[TIMESTAMP]
                duration = (
                    samples[n + 1].properties[TIMESTAMP] - pts
                    if n + 1 < len(samples)
                    else (20000 if i else 40000)
                )
                packets.append((pts, i, duration, int(i or sample.index == 0), sample.payload))
        for pts, i, duration, key, data in sorted(packets):
            f.write(struct.pack("<BqIII", i, pts, duration, key, len(data)) + data)
    path = tmp / "received.mp4"
    sp.run([tmp / "remux", tmp / "samples.bin", path], check=True, timeout=15)
    return path


def verify(tmp, received, fetched):
    entries = {
        name: sorted([o for o in received if o.track == name], key=lambda o: (o.group, o.index))
        for name in ("catalog", "video", "audio")
    }
    for name, samples in entries.items():
        fills = sum(s.delivery == "FETCH_HEADER" for s in samples)
        assert fills > 0 and (name == "catalog" or fills < len(samples))
        print(f"{name} received {fills} fill and {len(samples) - fills} live objects")
    # A separate FETCH must match the exact same retained locations, properties and payloads.
    assert [o.index for o in fetched] == [0, 1, 2]
    assert all(a[:-1] == b[:-1] for a, b in zip(entries["video"], fetched))
    catalog = json.loads(entries["catalog"][-1].payload)
    assert catalog["version"] == "draft-02" and "isComplete" not in catalog
    tracks = {track["name"]: track for track in catalog["tracks"]}
    assert set(tracks) == {"video", "audio"}
    init = {item["id"]: item for item in catalog["initDataList"]}
    path = remux(tmp, tracks, init, entries)
    probe = (
        "ffprobe -v error -select_streams v:0 -show_frames "
        "-show_entries frame=width,height,best_effort_timestamp_time -of json"
    )
    frames = json.loads(capture([*probe.split(), path]))["frames"]
    assert len(frames) == len(entries["video"])
    for frame, sample in zip(frames, entries["video"]):
        assert (frame["width"], frame["height"]) == (160, 96)
        assert abs(float(frame["best_effort_timestamp_time"]) * 1e6 - sample.properties[TIMESTAMP]) <= 1

    source = tmp / "input.mp4"
    hashes = (
        "ffprobe -v error -show_entries packet=stream_index,pts_time,data_hash "
        "-show_data_hash SHA256 -of json"
    )
    packets = json.loads(capture([*hashes.split(), source]))["packets"]
    for i, name in enumerate(("video", "audio")):
        expected = [p for p in packets if p["stream_index"] == i]
        samples = entries[name]
        assert len(expected) == len(samples)
        for sample, packet in zip(samples, expected):
            assert "SHA256:" + hashlib.sha256(sample.payload).hexdigest() == packet["data_hash"]
            assert abs(sample.properties[TIMESTAMP] - float(packet["pts_time"]) * 1e6) <= 1
        raw = decoded(path, i == 0)
        assert raw == decoded(source, i == 0) and any(raw), f"{name} decoded bytes mismatch"
        unit = "160x96 AVC frames" if not i else "48 kHz stereo PCM samples"
        n = len(raw) // (160 * 96 * 3 // 2 if not i else 4)
        print(f"{name} verified {len(samples)} packets and timestamps, {n} identical {unit}")
