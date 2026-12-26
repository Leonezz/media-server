"""Native QUIC loopback test using two independent imquic endpoints and yam_server.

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
    cargo build --bin yam_server
    YAMS_BIN="$PWD/target/debug" python3 -B "$testdir/run.py"

Reuse an existing in-tree imquic 134ccba build by setting IMQUIC_SOURCE to
its root and skipping the source build. Only the temporary copy adds the
missing native AUTHORITY option. All clients connect to 127.0.0.1.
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
from collections import Counter
from hashlib import sha256
from pathlib import Path

from verify import objects, verify

HERE = Path(__file__).resolve().parent
# src/moq.c from meetecho/imquic@134ccba28182456d3a2ee999b3b73733da76f2cb.
MOQ_C_SHA256 = "3c80785df11c408424a436daa29a80db389f2414dce7335c63ff1a72b095b93a"


def compile_peers(tmp, source):
    # Only set the existing option in the raw client path. The numeric peer
    # address is the authority of the loopback URI (MOQT-23 §9.1.1).
    if sha256((source / "src/moq.c").read_bytes()).hexdigest() != MOQ_C_SHA256:
        raise ValueError("Expected unmodified imquic 134ccba src/moq.c")
    build = tmp / "imquic"
    shutil.copytree(source, build, symlinks=True, ignore=shutil.ignore_patterns(".git"))
    src = build / "src/moq.c"
    if src.resolve() != src or (build / "src/.libs").is_symlink():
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
    build_lib = sp.run(
        ["make", "-C", build / "src", "-j2", "libimquic.la"], stdout=sp.PIPE, stderr=sp.STDOUT, text=True
    )
    if build_lib.returncode:
        raise RuntimeError(build_lib.stdout[-2000:])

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
        if process.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError(f"Missing {label}, process exit status {process.returncode}")
        time.sleep(0.02)


def stop(process):
    if process.poll() is None:
        process.send_signal(signal.SIGINT)
        try:
            process.wait(timeout=5)
        except sp.TimeoutExpired:
            process.kill()
            process.wait()


def exercise(tmp, source, server_bin):
    build = compile_peers(tmp, source)
    processes = []
    (tmp / "server.ini").write_text("""[access]
mode = local-development
[http_server]
enable = false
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

    def demo(tag, linked, kind, options):
        qlog = tmp / tag
        qlog.mkdir()
        exe = linked / "examples/.libs" / ("imquic-moq-" + kind)
        args = (
            f"-M 23 -q -b 127.0.0.1 -d 5 -r 127.0.0.1 -R {port} -S localhost -H /moq "
            f"-n yams -n live -n stream -l moq -J {options}"
        )
        return start(tag, [exe, *args.split(), "-Q", qlog], linked)

    def controls(tag, authority):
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
        # This revision logs the end location in place of the start location.
        # Check the filter types here and the returned object IDs in verify.py.
        # The unmodified peer may send optimistic requests before the close
        # arrives. Only the absence of successful replies matters on rejection.
        requests = sent[1:] if authority else []
        expected = {"sub": ["subscribe"] * 3, "fetch": ["fetch"]}.get(tag, [])
        assert [m["type"] for m in requests] == expected
        for request in requests:
            params = {p["name"]: p["value"] for p in request["parameters"]}
            if tag == "sub":
                fill = {p["name"]: p["value"] for p in params["fill_parameters"]}
                assert params["location_filter"]["type"] == 5  # Next Object
                assert fill["location_filter"]["type"] == 1  # Relative Start
            else:
                assert params["location_filter"]["type"] == 4  # Absolute Range
        return Counter(
            e["data"]["message"]["type"] for e in events if e.get("name") == "moqt:control_message_parsed"
        )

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
        subscriber = demo("sub", build, "sub", "-N catalog -N video -N audio -t hex -f ascending -j 0")
        wait_for(
            "initial catalog and history",
            subscriber,
            lambda: len(re.findall(r"^  -- [0-9a-f]+\n", log("sub"), re.M)) >= history + 1,
        )
        received = objects(log("sub"))
        group = min(o.group for o in received if o.track == "video")
        # This CLI adds one to -O. The actual wire range has inclusive IDs 0..2.
        fetch = demo("fetch", build, "sub", f"-N video -t hex -f ascending -g {group} -o 0 -G {group} -O 1")
        rc = fetch.wait(timeout=15)
        assert rc == 0, f"imquic FETCH demo exited with {rc}"
        assert controls("fetch", authority) == {"setup": 1, "request_ok": 1}
        fetched = objects(log("fetch"))
        assert len(fetched) == 3 and all(o.delivery == "FETCH_HEADER" for o in fetched)
        print("Three publications accepted, initial fill and standalone FETCH received", flush=True)
        while True:
            resume()
            stage, total = barrier()
            assert stage in ("LIVE", "MEDIA")
            wait_for(f"{total} LOC objects", subscriber, lambda: log("sub").count("Property '16'") >= total)
            if stage == "MEDIA":
                break
        resume()
        assert barrier() == ("DONE", total)
        wait_for("three PUBLISH_DONE messages", subscriber, lambda: log("sub").count(">> PUBLISH_DONE") >= 3)
        resume()
        assert publisher.wait(timeout=8) == 0
        stop(subscriber)
        assert controls("sub", authority) == {"setup": 1, "subscribe_ok": 3, "publish_done": 3}
        stop(server)
        assert server.returncode == 0
        verify(tmp, objects(log("sub")), fetched)
    finally:
        for process in reversed(processes):
            stop(process)


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without Python optimization so all assertions are enabled")
    with tempfile.TemporaryDirectory(prefix="yams-imquic-") as tmp:
        exercise(
            Path(tmp).resolve(),
            Path(os.environ["IMQUIC_SOURCE"]).resolve(),
            Path(os.environ.get("YAMS_BIN", "target/debug")).resolve() / "yam_server",
        )
