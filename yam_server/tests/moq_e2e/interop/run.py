"""Native QUIC loopback between imquic and YAMS through yam_server in both directions.

Requires Python 3.9+, a C compiler, make, pkg-config, GLib, Jansson and FFmpeg
5.1+ (development libraries, ffprobe, libx264 and libopus). The optional
source build also uses curl, tar, CMake, OpenSSL, autoconf, automake and libtool.
On Debian 12+ the relevant development packages include libglib2.0-dev,
libjansson-dev, libssl-dev, libavformat-dev, libavcodec-dev and libavutil-dev.
Homebrew provides glib, jansson, openssl@3, ffmpeg, pkgconf and the build tools.

From the workspace root, with a fresh build directory:
    testdir=yam_server/tests/moq_e2e/interop
    export IMQUIC_SOURCE="$(mktemp -d)/imquic"
    sh "$testdir/build-imquic.sh" "$IMQUIC_SOURCE"
    cargo build -p yams --bin yam_server --bin yam_client
    YAMS_BIN="$PWD/target/debug" python3 -B "$testdir/run.py"

Reuse an existing in-tree imquic 134ccba build by setting IMQUIC_SOURCE to
its root and skipping the source build. The temporary copy adds the missing
native AUTHORITY option and synchronizes clock startup and shutdown with
the subscriber. All clients connect to 127.0.0.1.
"""

import json
import os
import re
import shlex
import shutil
import signal
import subprocess as sp
import sys
import tempfile
import time
import urllib.error
import urllib.request
from bisect import bisect_left
from collections import Counter
from hashlib import sha256
from pathlib import Path

from verify import (
    PAYLOAD_LINE,
    complete_loc_samples,
    objects,
    source_packets,
    verify,
    verify_client,
    verify_discovery,
    verify_object_relay,
)

HERE = Path(__file__).resolve().parent
# Sources from meetecho/imquic@134ccba28182456d3a2ee999b3b73733da76f2cb.
MOQ_C_SHA256 = "3c80785df11c408424a436daa29a80db389f2414dce7335c63ff1a72b095b93a"
MOQ_PUB_SHA256 = "0cde1fbc0330262fc6cc0fd2d0f06a3d54cb25401a1116ca23c1ab21bc400439"


def compile_peers(tmp, source):
    # Only set the existing option in the raw client path. The numeric peer
    # address is the authority of the loopback URI (MOQT-23 §9.1.1).
    if sha256((source / "src/moq.c").read_bytes()).hexdigest() != MOQ_C_SHA256:
        raise ValueError("Expected unmodified imquic 134ccba src/moq.c")
    if sha256((source / "examples/moq-pub.c").read_bytes()).hexdigest() != MOQ_PUB_SHA256:
        raise ValueError("Expected unmodified imquic 134ccba examples/moq-pub.c")
    build = tmp / "imquic"
    shutil.copytree(source, build, symlinks=True, ignore=shutil.ignore_patterns(".git"))
    src = build / "src/moq.c"
    clock = build / "examples/moq-pub.c"
    for path in (src, clock):
        if path.resolve() != path or (path.parent / ".libs").is_symlink():
            raise ValueError("Expected an in-tree imquic build")
    marker = "parameters.path_set = TRUE;"
    code = src.read_text()
    assert code.count(marker) == 1
    src.write_text(
        code.replace(
            marker,
            """parameters.authority_set = imquic_network_address_str(
                &moq->conn->socket->remote_address, parameters.authority, sizeof(parameters.authority), TRUE) != NULL;
            """
            + marker,
        )
    )
    # Start ticking on subscription. Otherwise a minute rollover before the
    # subscriber arrives consumes the first group without sending its prefix.
    code = clock.read_text()
    marker = "!g_atomic_int_get(&connected)"
    assert code.count(marker) == 1
    code = code.replace(marker, marker + " || !g_atomic_int_get(&send_objects)")
    # PUBLISH_DONE queues a write on the transport thread. Wait for the
    # receiver before withdrawing the namespace or shutting down QUIC.
    marker = '"Publisher left");'
    assert code.count(marker) == 1
    clock.write_text('#include <stdio.h>\n' + code.replace(marker, marker + '\n\t(void)getchar();'))
    for directory, target in (("src", "libimquic.la"), ("examples", "imquic-moq-pub")):
        result = sp.run(
            ["make", "-C", build / directory, "-j2", target], stdout=sp.PIPE, stderr=sp.STDOUT, text=True
        )
        if result.returncode:
            raise RuntimeError(result.stdout[-2000:])

    # Reuse the configured Jansson include path even for local static installs.
    cfg = (source / "src/Makefile").read_text()
    includes = shlex.split(re.search(r"^IMQUIC_CFLAGS = (.*)$", cfg, re.M)[1])
    flags = shlex.split(
        sp.check_output(
            "pkg-config --cflags --libs glib-2.0 libavformat libavcodec libavutil".split(), text=True
        )
    )
    imquic = [*includes, "-I", build / "src", "-L", build / "src/.libs", "-limquic"]
    for tool, deps in [("publish", imquic), ("remux", [])]:
        sp.run(["cc", "-std=c11", "-O2", HERE / (tool + ".c"), "-o", tmp / tool, *deps, *flags], check=True)
    # Non-default 120-sample Opus pre-skip exercises object-scoped Audio Config.
    fixture = (
        "ffmpeg -nostdin -v error -f lavfi -i testsrc2=size=160x96:rate=25 "
        "-f lavfi -i sine=frequency=440:sample_rate=48000 -t 6 -c:v libx264 -threads 1 "
        "-g 10 -bf 0 -sc_threshold 0 -preset veryfast -pix_fmt yuv420p "
        "-c:a libopus -application lowdelay -ac 2 -b:a 48k -frame_duration 20 "
        "-use_editlist 0 input.mp4"
    )
    sp.run(fixture.split(), cwd=tmp, check=True)
    return build


def wait_for(label, process, ready, timeout=12):
    deadline = time.monotonic() + timeout
    while not ready():
        if process.poll() is not None:
            # The final write can race the preceding read. Inspect the
            # completed output once, without restarting a failed peer.
            if ready():
                return
            raise RuntimeError(f"Missing {label}, process exit status {process.returncode}")
        if time.monotonic() >= deadline:
            raise RuntimeError(f"Timed out waiting for {label} after {timeout}s")
        time.sleep(0.02)


def stop(process):
    if process.poll() is not None:
        return "already-exited"
    process.send_signal(signal.SIGINT)
    try:
        process.wait(timeout=5)
        return "SIGINT"
    except sp.TimeoutExpired:
        process.kill()
        process.wait()
        return "SIGINT-timeout-kill"


def finish_subscriber(subscriber, tag, *, discovery=False):
    # A direct subscription exits on PUBLISH_DONE. Sending SIGINT during
    # teardown can increment the same stop counter and truncate the QLOG.
    if discovery:
        # Namespace subscriptions stay open for future announcements.
        action = stop(subscriber)
    else:
        try:
            subscriber.wait(timeout=12)
        except sp.TimeoutExpired as exc:
            raise RuntimeError(f"Timed out waiting for imquic {tag} subscriber exit") from exc
        action = "publish-done"
    assert subscriber.returncode == 0, (
        f"imquic {tag} subscriber stop={action} exit status {subscriber.returncode}"
    )
    return action


def fragmented_input(path):
    # Pause inside the first video GOP for discovery and FETCH. Index the
    # actual fragment boundaries so we can also pace the live suffix by
    # receiver progress, independent of how long the initial exchange took.
    # At 25 fps with 20 ms Opus frames, split just after 200 ms. In this
    # fixture the last audio frame in a GOP precedes the next IDR by 2.5 ms.
    # A shorter split can put that frame in the next GOP's fragment.
    data = sp.check_output(
        ["ffmpeg", "-nostdin", "-v", "error", "-i", path, "-c", "copy", "-movflags",
         "+empty_moov+default_base_moof+frag_keyframe", "-frag_duration", "210000", "-f", "mp4", "-"],
        timeout=30,
    )
    probe = sp.check_output(
        ["ffprobe", "-v", "error", "-show_entries", "packet=pos", "-of", "json", "-"],
        input=data, timeout=30,
    )
    positions = sorted(int(p["pos"]) for p in json.loads(probe)["packets"])
    # Small, explicitly sized top-level boxes in this generated fixture only.
    ends = []
    offset = 0
    while offset + 8 <= len(data):
        size = int.from_bytes(data[offset:offset + 4], "big")
        assert 8 <= size <= len(data) - offset
        end = offset + size
        if data[offset + 4:offset + 8] == b"mdat":
            ends.append(end)
        offset = end
    assert len(ends) >= 2 and offset == len(data)
    ends[-1] = len(data)  # Include the trailing index in the final write.
    return [(data[start:end], bisect_left(positions, end)) for start, end in zip([0] + ends, ends)]


def exercise(tmp, source, server_bin):
    build = compile_peers(tmp, source)
    packets = source_packets(tmp / "input.mp4")
    processes = []
    clock_peers = {}
    clock_stops = {}
    (tmp / "server.ini").write_text("""[access]
mode = local-development
[http_server]
enable = true
address = 127.0.0.1
port = 0
[rtmp_server]
enable = false
[rtsp_server]
enable = false
[webrtc_server]
enable = false
[moq_server]
enable = true
address = 127.0.0.1
port = 0
object_relay_port = 0
webtransport_path = /moq
[observability]
otlp_enable = false
""")

    def start(tag, args, linked=None, interactive=False):
        env = {k: v for k, v in os.environ.items() if not k.startswith("YAM_")}
        if linked:
            # The libtool wrappers embed the absolute path to the original library.
            key = "DYLD_LIBRARY_PATH" if sys.platform == "darwin" else "LD_LIBRARY_PATH"
            env[key] = os.pathsep.join(filter(None, [str(linked / "src/.libs"), env.get(key)]))
        with (tmp / (tag + ".log")).open("wb") as output:
            proc = sp.Popen(
                args,
                cwd=tmp,
                env=env,
                stdout=output,
                stderr=sp.STDOUT,
                stdin=sp.PIPE if interactive else sp.DEVNULL,
            )
        processes.append(proc)
        return proc

    def log(tag):
        return (tmp / (tag + ".log")).read_text(errors="replace")

    def demo(tag, linked, kind, options, stream="stream", *, relay_port=None):
        qlog = tmp / tag
        qlog.mkdir()
        exe = linked / "examples/.libs" / ("imquic-moq-" + kind)
        namespace = f"-n telemetry -n {stream}" if relay_port else f"-n yams -n live -n {stream}"
        args = (
            f"-M 23 -q -b 127.0.0.1 -d 5 -r 127.0.0.1 -R {relay_port or port} -S localhost -H /moq "
            f"{namespace} -l moq -J {options}"
        )
        clock_publisher = relay_port is not None and kind == "pub"
        return start(tag, [exe, *args.split(), "-Q", qlog], linked, interactive=clock_publisher)

    def peer_trace(tag, authority):
        # The demo's debug logger labels stream type 0x05 as REQUEST_ERROR
        # before classifying FETCH_HEADER. Inspect the parsed QLOG events.
        path = next((tmp / tag).glob("*.sqlog"), None)
        assert path, f"{tag} emitted no QLOG"
        trace = path.read_text().split("\x1e")
        events = [json.loads(e) for e in trace if e.strip()]
        sent = [e["data"]["message"] for e in events if e.get("name") == "moqt:control_message_created"]
        assert sent[0]["type"] == "setup" and "ALPN=moqt-23" in log(tag)
        setup = {o["name"]: o["value"] for o in sent[0]["setup_options"]}
        assert setup.get("path") == "/moq" and setup.get("authority") == authority
        # The unmodified peer may send optimistic requests before the close
        # arrives. Only the absence of successful replies matters on rejection.
        requests = sent[1:] if authority else []
        received = [e["data"]["message"] for e in events if e.get("name") == "moqt:control_message_parsed"]
        return requests, received, events

    def controls(tag, authority, role=None):
        # This revision logs the end location in place of the start location.
        # Check the filter types here and the returned object IDs in verify.py.
        requests, received, _ = peer_trace(tag, authority)
        counts = Counter(m["type"] for m in received)
        if role == "discovery":
            verify_discovery(requests, received)
            return counts
        expected = {"sub": ["subscribe"] * 3, "fetch": ["fetch"]}.get(role, [])
        assert [m["type"] for m in requests] == expected
        for request in requests:
            params = {p["name"]: p["value"] for p in request["parameters"]}
            if role == "sub":
                fill = {p["name"]: p["value"] for p in params["fill_parameters"]}
                assert params["location_filter"]["type"] == 5  # Next Object
                assert fill["location_filter"]["type"] == 1  # Relative Start
            else:
                assert params["location_filter"]["type"] == 4  # Absolute Range
        return counts

    def exercise_object_relay():
        with urllib.request.urlopen(f"{http}/rest/v1/server-info", timeout=3) as response:
            relay_port = json.load(response)["moq"]["object_relay_port"]
        assert relay_port > 0 and relay_port != port
        relay = f"127.0.0.1:{relay_port}"
        # Use the clock track outside the media namespace. Capture raw QLOG
        # payloads only for this fixture.
        pairs = {}
        for mode in ("subgroup", "datagram"):
            options = f"-N clock -D {mode} -f 7 -i 37 -x -Y"
            pub = demo(mode + "-pub", build, "pub", options, mode, relay_port=relay_port)
            clock_peers[pub] = (mode, "pub")
            wait_for(
                f"{mode} PUBLISH_NAMESPACE", pub,
                lambda: re.search(r"Publish Namespace '\d+' accepted", log(mode + "-pub")),
            )
            sub = demo(mode + "-sub", build, "sub", "-N clock -t hex", mode, relay_port=relay_port)
            clock_peers[sub] = (mode, "sub")
            pairs[mode] = pub, sub
        for mode, (pub, sub) in pairs.items():
            tag = mode + "-sub"
            wait_for(f"{mode} clock objects", sub, lambda: len(PAYLOAD_LINE.findall(log(tag))) >= 2)
            # The fixture waits on stdin after queuing PUBLISH_DONE. Keep
            # the connection alive until the subscriber has actually exited.
            assert pub.poll() is None, f"{mode}-pub exited early with {pub.returncode}"
            pub.send_signal(signal.SIGINT)
            clock_stops[pub] = "SIGINT"
            try:
                clock_stops[sub] = finish_subscriber(sub, tag)
                assert ">> PUBLISH_DONE" in log(tag), f"Missing {mode} PUBLISH_DONE"
            finally:
                pub.stdin.close()
            rc = pub.wait(timeout=5)
            assert rc == 0, f"{mode}-pub exited with {rc}"
            verify_object_relay(mode, peer_trace(mode + "-pub", relay), peer_trace(tag, relay), log(tag))
            print(f"imquic {mode} clock payloads, locations and properties verified", flush=True)

    def snapshot(stream):
        try:
            with urllib.request.urlopen(f"{http}/rest/v1/streams/live/{stream}", timeout=3) as response:
                return json.load(response)["snapshot"]
        except urllib.error.HTTPError as error:
            if error.code != 404:
                raise
            return {}

    def fetch_prefix(tag, stream, group):
        # The demo adds one to -O. The wire range has inclusive IDs 0..2.
        options = f"-N video -t hex -f ascending -g {group} -o 0 -G {group} -O 1"
        fetch = demo(tag, build, "sub", options, stream)
        rc = fetch.wait(timeout=15)
        assert rc == 0, f"imquic FETCH demo exited with {rc}"
        assert controls(tag, authority, "fetch") == {"setup": 1, "request_ok": 1}
        fetched = objects(log(tag))
        assert len(fetched) == 3 and all(o.delivery == "FETCH_HEADER" for o in fetched)
        return fetched

    def finish_subscription(subscriber, tag, role):
        if role == "discovery":
            # PUBLISH_DONE can precede the last media callback. SIGINT also
            # prints to stdout, so wait for the final payload newline first.
            wait_for("all LOC payloads", subscriber, lambda: complete_loc_samples(log(tag)) >= len(packets))
            wait_for("three PUBLISH_DONE messages", subscriber, lambda: log(tag).count(">> PUBLISH_DONE") >= 3)
            wait_for("NAMESPACE_DONE", subscriber, lambda: ">> NAMESPACE_DONE" in log(tag))
            expected = {
                "setup": 1, "request_ok": 2, "namespace": 1, "publish": 3,
                "namespace_done": 1, "publish_done": 3,
            }
        else:
            expected = {"setup": 1, "subscribe_ok": 3, "publish_done": 3}
        action = finish_subscriber(subscriber, tag, discovery=role == "discovery")
        print(f"imquic media role={role} stop={action} returncode={subscriber.returncode}", flush=True)
        output = log(tag)
        assert complete_loc_samples(output) >= len(packets), f"{tag} ended without all LOC payloads"
        assert output.count(">> PUBLISH_DONE") >= 3, f"{tag} ended without three PUBLISH_DONE messages"
        actual = controls(tag, authority, role)
        assert actual == expected, actual
        return objects(output)

    def publish_from_rust():
        tag = "rust-discovery"
        stream = "from-rust"
        (head, _), *tail = fragmented_input(tmp / "input.mp4")
        assert tail[-1][1] == len(packets)
        tx = start(
            "rust-sender",
            [*cli, "push", f"moqt://{authority}/moq/live/{stream}",
             "--source", "mp4", "--input", "-", "--tap-out", "sender.jsonl"],
            interactive=True,
        )
        tx.stdin.write(head)
        tx.stdin.flush()
        wait_for(
            "first Rust GOP",
            tx,
            lambda: snapshot(stream).get("gop_and_sync", {}).get("buffered_video_frames", 0) >= 3,
        )
        subscriber = demo(tag, build, "sub", "-B -t hex -f ascending -j 0", stream)

        def initial_fill_group():
            # An in-progress log can end partway through a hex payload.
            # Use complete headers for synchronization, parse bytes after FIN.
            text = log(tag)
            requests = dict(re.findall(
                r"Incoming publish for '[^']*--(catalog|video|audio)' \(ID (\d+)/", text
            ))
            for name, index in (("catalog", 0), ("audio", 0), ("video", 2)):
                if name not in requests:
                    return None
                match = re.search(
                    rf"Incoming object: reqid={requests[name]}, alias=\d+, group=(\d+), .*?, id={index},", text
                )
                if not match:
                    return None
                if name == "video":
                    return int(match[1])

        wait_for("all three Fills", subscriber, lambda: initial_fill_group() is not None)
        fetched = fetch_prefix("rust-fetch", stream, initial_fill_group())
        # The real-time pacer catches up after blocked stdin. Wait for each
        # fragment, including the mixer's trailing samples, before letting
        # another group compete for the bounded live queue.
        for fragment, total in tail[:-1]:
            tx.stdin.write(fragment)
            tx.stdin.flush()
            wait_for(f"{total} Rust LOC payloads", subscriber, lambda: complete_loc_samples(log(tag)) >= total)
        tx.communicate(input=tail[-1][0], timeout=45)
        assert tx.returncode == 0, log("rust-sender")[-500:]
        received = finish_subscription(subscriber, tag, "discovery")
        print("YAMS CLI publisher to imquic namespace and track discovery subscriber", flush=True)
        verify(tmp, received, fetched, packets)
        verify_client(tmp, "sender", received)
        wait_for("Rust publication release", server, lambda: not snapshot(stream))

    offset = 0
    progress = re.compile(r"^(\w+)_SENT video=(\d+) audio=(\d+)\n", re.M)

    def barrier():
        nonlocal offset
        wait_for("publisher progress", publisher, lambda: progress.search(log("sender"), offset))
        match = progress.search(log("sender"), offset)
        offset = match.end()
        return match[1], int(match[2]) + int(match[3])

    def resume():
        publisher.stdin.write(b"\n")
        publisher.stdin.flush()

    try:
        server = start("server", [server_bin, "--config", "server.ini"])
        wait_for("server readiness", server, lambda: "YAMS ready" in log("server"))
        port = int(re.search(r"MoQ UDP (\d+)", log("server"))[1])
        authority = f"127.0.0.1:{port}"
        http = "http://127.0.0.1:" + re.search(r"HTTP (\d+)", log("server"))[1]
        cli = [server_bin.parent / "yam_client", "--format", "json", "--moq-server-info", http]
        for kind in ["pub", "sub"]:
            tag = "original-" + kind
            rc = demo(tag, source, kind, "-N catalog").wait(timeout=15)
            assert rc == 0, f"{tag} exited with {rc}"
            assert "Connection closed by peer: 25 " in log(tag), "expected INVALID_AUTHORITY"
            assert not (controls(tag, None).keys() - {"setup"})
            print(f"{tag} negotiated moqt-23 and was rejected for missing AUTHORITY (0x19)")

        publisher = start("sender", [tmp / "publish", str(port), "input.mp4"], build, interactive=True)
        stage, history = barrier()
        assert stage == "HISTORY"
        assert "SETUP ALPN=moqt-23" in log("sender")
        assert log("sender").count("REQUEST_OK for PUBLISH request=") == 3
        pull = [*cli, "pull", f"moqt://{authority}/moq/live/stream"]
        reader = start(
            "reader",
            [*pull, "--tap-out", "reader.jsonl", "--output", "reader.mp4", "--moq-fill", "relative:1",
             "--min-video-frames", "1", "--min-audio-frames", "1", "--timeout", "90s"],
        )
        wait_for(
            "Rust reader on the source",
            reader,
            lambda: snapshot("stream").get("topology", {}).get("subscribers"),
        )
        subscriber = demo("sub", build, "sub", "-N catalog -N video -N audio -t hex -f ascending -j 0")
        wait_for(
            "initial catalog and history",
            subscriber,
            lambda: len(PAYLOAD_LINE.findall(log("sub"))) >= history + 1,
        )
        received = objects(log("sub"))
        group = min(o.group for o in received if o.track == "video")
        fetched = fetch_prefix("fetch", "stream", group)
        lookup = start(
            "lookup",
            [*pull, "--tap-out", "lookup.jsonl", "--moq-fetch", "standalone",
             "--moq-start", f"{group}:0", "--moq-end", f"{group}:2", "--min-video-frames", "3"],
        )
        assert lookup.wait(timeout=15) == 0, log("lookup")[-500:]
        verify_client(tmp, "lookup", fetched)
        print("Three publications accepted, initial fill and standalone FETCH received", flush=True)
        while True:
            resume()
            stage, total = barrier()
            assert stage in ("LIVE", "MEDIA")
            wait_for(f"{total} LOC payloads", subscriber, lambda: complete_loc_samples(log("sub")) >= total)
            if stage == "MEDIA":
                break
        resume()
        assert barrier() == ("DONE", total)
        received = finish_subscription(subscriber, "sub", "sub")
        resume()
        assert publisher.wait(timeout=8) == 0
        assert reader.wait(timeout=15) == 0, log("reader")[-500:]
        print("imquic publisher to imquic and YAMS CLI subscribers", flush=True)
        verify(tmp, received, fetched, packets)
        verify_client(tmp, "reader", received)
        wait_for("imquic publication release", server, lambda: not snapshot("stream"))
        publish_from_rust()
        exercise_object_relay()
        stop(server)
        assert server.returncode == 0
    finally:
        for process in reversed(processes):
            # If another peer failed before the clock barrier, do not leave
            # the publisher blocked on the fixture's receiver acknowledgement.
            if process in clock_peers and process.stdin and not process.stdin.closed:
                process.stdin.close()
            action = stop(process)
            if process in clock_peers:
                clock_stops.setdefault(process, f"cleanup:{action}")
        # Report the first stop action only, after all timing-sensitive waits and cleanup.
        for peer, (mode, role) in clock_peers.items():
            print(
                f"imquic clock mode={mode} role={role} stop={clock_stops[peer]} returncode={peer.returncode}",
                file=sys.stderr, flush=True,
            )


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without Python optimization so all assertions are enabled")
    with tempfile.TemporaryDirectory(prefix="yams-imquic-") as tmp:
        exercise(
            Path(tmp).resolve(),
            Path(os.environ["IMQUIC_SOURCE"]).resolve(),
            Path(os.environ.get("YAMS_BIN", "target/debug")).resolve() / "yam_server",
        )
