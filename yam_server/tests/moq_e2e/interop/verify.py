"""Cross-check the independent receiver and YAMS recordings against the source."""

import hashlib
import json
import re
import struct
import subprocess as sp
from collections import Counter
from typing import NamedTuple


# imquic prints a hex payload one byte at a time. An EOF match can be
# halfway through an object while the subscriber is still running.
PAYLOAD_LINE = re.compile(r"^  -- ([a-f0-9]+)\n", re.M)


def complete_loc_samples(log):
    # Count the timestamp and the completed hex line in the same callback.
    # A catalog payload or a stream FIN must not stand in for a LOC sample.
    return sum(
        PAYLOAD_LINE.search(block) is not None
        for block in log.split("Incoming object: ")[1:]
        if "Property '16'" in block
    )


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
    # In discovery mode YAMS initiates PUBLISH. Its ID also labels Fill.
    for name, request, alias in re.findall(
        r"Incoming publish for '[^']*--(catalog|video|audio)' \(ID (\d+)/(\d+);", log
    ):
        requests[int(request)] = name
        aliases[int(alias)] = name
    entries = []
    for fields, props, payload in payloads(log):
        if fields["delivery"] == "FETCH_HEADER":
            track = requests[int(fields["reqid"])]
        else:
            assert fields["delivery"] == "STREAM_HEADER_SUBGROUP"
            track = aliases[int(fields["alias"])]
        entries.append(
            Object(track, int(fields["group"]), int(fields["id"]), props, payload, fields["delivery"])
        )
    return entries


def payloads(log):
    for block in log.split("Incoming object: ")[1:]:
        header = block.splitlines()[0]
        fields = dict(re.findall(r"(?:^|, )(\w+)=([^, ]+)", header))
        size = int(fields["payload"])
        if not size:  # Stream FIN and status callbacks do not carry samples.
            continue
        assert fields["status"] == "NORMAL_OBJECT", header
        match = PAYLOAD_LINE.search(block)
        assert match, f"Missing complete hex payload for {header}"
        payload = bytes.fromhex(match[1])
        props = {
            int(k): int(v) if int(k) % 2 == 0 else bytes.fromhex(v)
            for k, v in re.findall(
                r"^  >> Property '(\d+)' [^\n]*? = ([a-f0-9]+)$", block[: match.start()], re.M
            )
        }
        assert len(payload) == size and len(props) == int(fields["properties"]), header
        yield fields, props, payload


def verify_object_relay(mode, publisher, subscriber, log):
    announced, upstream, events = publisher
    requested, downstream, received_events = subscriber
    assert [m["type"] for m in announced] == ["publish_namespace", "subscribe_ok", "publish_done"]
    assert [m["type"] for m in upstream] == ["setup", "request_ok", "subscribe"]
    assert [m["type"] for m in requested] == ["subscribe"]
    assert [m["type"] for m in downstream] == ["setup", "subscribe_ok", "publish_done"]
    namespace = announced[0]["track_namespace"]
    assert namespace == [{"value": "telemetry"}, {"value": mode}]
    for request in (upstream[2], requested[0]):
        assert request["track_namespace"] == namespace and request["track_name"]["value"] == "clock"
    dynamic_groups = [{"type": 0x30, "value": 1}]
    assert downstream[1]["track_properties"] == announced[1]["track_properties"] == dynamic_groups
    # imquic 134ccba examples/moq-pub.c sends SUBSCRIPTION_ENDED (3)
    # on SIGINT. This code was removed before draft 23. Section 13
    # maps unknown codes to INTERNAL_ERROR, and a lost publisher is
    # not a GOAWAY. A created message alone is not a delivery receipt.
    upstream_done, received_done = announced[2], downstream[2]
    statuses = upstream_done["status_code"], received_done["status_code"]
    streams = upstream_done["streams_count"], received_done["streams_count"]
    print(f"imquic {mode} clock PUBLISH_DONE statuses={statuses} streams={streams}", flush=True)
    assert statuses == (3, 0), (mode, statuses)
    # Section 9.9 counts streams per subscription, not end to end. This
    # fixture has one track per peer and no Fill. Require full trace
    # coverage on each hop, even if the clock rolled into another group
    # just before the sender exited and only the first hop saw that group.
    for hop, trace, count in zip(("created", "parsed"), (events, received_events), streams):
        event_name = f"moqt:subgroup_header_{hop}"
        ids = {e["data"]["stream_id"] for e in trace if e.get("name") == event_name}
        assert len(ids) == count, (mode, hop, "stream count vs traced headers", count, len(ids))
        assert bool(ids) == (mode == "subgroup"), (mode, hop, count)

    # The clock sends the date through the minute, then the seconds. Match
    # by location because datagrams can arrive in either order.
    event, delivery = {
        "subgroup": ("moqt:subgroup_object_created", "STREAM_HEADER_SUBGROUP"),
        "datagram": ("moqt:object_datagram_created", "OBJECT_DATAGRAM"),
    }[mode]
    sent = [e["data"] for e in events if e.get("name") == event][:2]
    expected = {(o["group_id"], o["object_id"]): bytes.fromhex(o["object_payload"]["data"]) for o in sent}
    assert {key: len(value) for key, value in expected.items()} == {(7, 0): 17, (7, 1): 2}
    received = {}
    for fields, props, payload in payloads(log):
        key = int(fields["group"]), int(fields["id"])
        if key in expected:
            assert key not in received
            assert fields["delivery"] == delivery and int(fields["priority"]) == 37
            assert int(fields["alias"]) == downstream[1]["track_alias"]
            # imquic -x adds a length and an opaque string, -f adds Prior Group ID Gap.
            assert props == {0x38: len(payload), 0x39: b"lminiero", 0x3C: 7}
            received[key] = payload
    assert received == expected, received


def verify_discovery(requests, received):
    assert Counter(m["type"] for m in requests) == {
        "subscribe_namespace": 1, "subscribe_tracks": 1, "request_ok": 3,
    }
    namespace = next(m for m in requests if m["type"] == "subscribe_namespace")
    tracks = next(m for m in requests if m["type"] == "subscribe_tracks")
    prefix = namespace["track_namespace_prefix"]
    assert prefix and prefix == tracks["track_namespace_prefix"]
    params = {p["name"]: p["value"] for p in tracks["parameters"]}
    fill = {p["name"]: p["value"] for p in params["fill_parameters"]}
    assert fill["location_filter"]["type"] == 1  # Relative Start
    published = [m for m in received if m["type"] == "publish"]
    assert {m["track_name"]["value"] for m in published} == {"catalog", "video", "audio"}
    assert len({m["track_alias"] for m in published}) == 3
    for message in published:
        assert message["track_namespace"] == prefix
        params = {p["name"]: p["value"] for p in message["parameters"]}
        assert params["subscribe_tracks_id"] == tracks["request_id"]
    for message in received:
        if message["type"] in ("namespace", "namespace_done"):
            assert message["track_namespace_suffix"] == []
        elif message["type"] == "publish_done":
            assert message["status_code"] == 2 and message["streams_count"] > 0  # Track Ended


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


def verify_client(tmp, role, received):
    # Neither endpoint knows the other connection's request or alias space.
    # Objects delivered by one YAMS timeline do share group/object positions.
    events = [json.loads(line) for line in (tmp / f"{role}.jsonl").read_text().splitlines()]
    messages = [e["moq"] for e in events if e["event"] == "MoqtControl"]
    counts = Counter(m["message"] for m in messages)
    assert counts["SETUP"] == 2, counts
    observed = [e["moq"] for e in events if e["event"] == "MoqObject"]
    if role == "lookup":
        assert counts["FETCH"] == counts["REQUEST_OK"] == 1, counts
        request = next(m["request_id"] for m in messages if m["message"] == "FETCH")
        history = [o for o in observed if o["request_id"] == request]
        assert all(o["delivery"] == "fetch" and o["track_alias"] is None for o in history)
        assert [(o["group_id"], o["object_id"], o["payload_bytes"]) for o in history] == [
            (o.group, o.index, len(o.payload)) for o in received
        ]
        return
    assert counts["PUBLISH_DONE"] == 3, counts
    if role == "sender":
        assert counts["PUBLISH"] == counts["REQUEST_OK"] == 3, counts
        # Publication and server delivery use separate clocks.
        assert Counter(o["payload_bytes"] for o in observed if o["payload_bytes"]) == Counter(
            len(o.payload) for o in received if o.track != "catalog"
        )
        return

    assert counts["SUBSCRIBE"] == counts["SUBSCRIBE_OK"] == 3, counts
    subscriptions = {m["request_id"] for m in messages if m["message"] == "SUBSCRIBE" and m["fill"]}
    assert len(subscriptions) == 3
    assert {o["subscription_id"] for o in observed if o["delivery"] == "fill"} == subscriptions
    assert {o["delivery"] for o in observed} == {"fill", "subgroup"}
    assert Counter((o["group_id"], o["object_id"], o["payload_bytes"]) for o in observed) == Counter(
        (o.group, o.index, 0 if o.track == "catalog" else len(o.payload)) for o in received
    )
    for video in (True, False):
        raw = decoded(tmp / "reader.mp4", video)
        assert raw == decoded(tmp / "input.mp4", video) and any(raw), "CLI decoded bytes mismatch"
    print("YAMS CLI subscriber matched all received locations, decoded frames and PCM samples", flush=True)


def source_packets(source):
    hashes = (
        "ffprobe -v error -show_entries packet=stream_index,pts_time,data_hash "
        "-show_data_hash SHA256 -of json"
    )
    return json.loads(capture([*hashes.split(), source]))["packets"]


def verify(tmp, received, fetched, packets):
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
