"""Exercise scheduling against two real YAMS nodes using local FFmpeg only."""

from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import ProxyHandler, Request, build_opener


BIN = (Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "debug").resolve()
HTTP = build_opener(ProxyHandler({}))
FFMPEG = ["ffmpeg", "-hide_banner", "-loglevel", "error"]
TERMINATE = signal.SIGTERM if os.name == "posix" else signal.SIGINT
ENV = {k: v for k, v in os.environ.items()
       if not k.startswith("YAM_") and k.lower() not in ("http_proxy", "ffreport")}
ENV.update(YAM_ACCESS_MODE="local-development", YAM_RTSP_ENABLE="false",
           YAM_RTMP_ADDRESS="127.0.0.1", YAM_HTTP_ADDRESS="127.0.0.1")


# Run in a detached helper so that Ctrl+C can never reach the test runner's
# console. Windows cannot target Ctrl+C by process group, and Ctrl+Break
# would not exercise the agent's and scheduler's graceful Ctrl+C handlers.
WINDOWS_INTERRUPT = """
import ctypes
from ctypes import wintypes
import os
import signal
import sys

pid = int(sys.argv[1])
api = ctypes.WinDLL("kernel32", use_last_error=True)
if not api.AttachConsole(pid) or not api.SetConsoleCtrlHandler(None, True):
    raise ctypes.WinError(ctypes.get_last_error())
members = (wintypes.DWORD * 2)()
if api.GetConsoleProcessList(members, len(members)) != len(members) or set(members) != {pid, os.getpid()}:
    raise RuntimeError("refusing to interrupt a shared console")
if not api.GenerateConsoleCtrlEvent(signal.CTRL_C_EVENT, 0):
    raise ctypes.WinError(ctypes.get_last_error())
"""


def stop(proc, sig=signal.SIGINT):
    if proc.poll() is not None:
        return
    try:
        if proc.stdin is not None:
            # FFmpeg can be a launcher with a second console process. Ask
            # the encoder to finish through its own command pipe instead.
            proc.communicate(input=b"q\n", timeout=8)
            return
        if os.name == "nt":
            result = subprocess.run(
                [sys.executable, "-I", "-B", "-c", WINDOWS_INTERRUPT, str(proc.pid)],
                creationflags=subprocess.DETACHED_PROCESS, stdin=subprocess.DEVNULL, timeout=5,
            )
            if proc.poll() is None:
                result.check_returncode()
        else:
            proc.send_signal(sig)
        proc.wait(timeout=8)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()


def exercise(root, stack):
    logs = {}

    def launch(name, command, *, publisher=False):
        directory = root / name
        directory.mkdir()
        log = directory / "output.log"
        options = {"stdin": subprocess.DEVNULL}
        if publisher:
            options["stdin"] = subprocess.PIPE
        elif os.name == "nt":
            startup = subprocess.STARTUPINFO()
            startup.dwFlags |= subprocess.STARTF_USESHOWWINDOW
            startup.wShowWindow = subprocess.SW_HIDE
            options.update(creationflags=subprocess.CREATE_NEW_CONSOLE, startupinfo=startup)
        with log.open("wb") as output:
            proc = subprocess.Popen(command, cwd=directory, env=ENV, stdout=output,
                                    stderr=subprocess.STDOUT, **options)

        def cleanup(_kind, failure, _traceback):
            try:
                stop(proc)
            except Exception as error:
                if failure is None:
                    raise
                print(f"{name} cleanup failed: {error}", file=sys.stderr)

        stack.push(cleanup)
        logs[proc] = log
        return proc

    def wait_for(label, check, timeout=12):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            for proc, log in logs.items():
                if proc.poll() is not None:
                    raise RuntimeError(f"{log.parent.name} exited with {proc.returncode}")
            value = check()
            if value:
                return value
            time.sleep(0.1)
        raise TimeoutError(label)

    def ready(proc, pattern):
        return wait_for(pattern, lambda: re.search(pattern, logs[proc].read_text(errors="replace")))

    def shutdown(proc, sig):
        name = logs.pop(proc).parent.name
        assert proc.poll() is None, f"{name} exited before {sig.name}"
        stop(proc, sig)
        assert proc.returncode == 0, f"{name} exited with {proc.returncode} after {sig.name}"

    scheduler = launch("scheduler", [BIN / "yam_scheduler", "--listen", "127.0.0.1:0"])
    address = ready(scheduler, r"YAMS scheduler ready \((127\.0\.0\.1:\d+)\)").group(1)
    origin = "http://" + address

    def request(path, data=None, expected=200):
        req = Request(origin + "/v1/" + path)
        if data is not None:
            req.add_header("Content-Type", "application/json")
            req.data = json.dumps(data).encode()
        try:
            response = HTTP.open(req, timeout=4)
        except HTTPError as error:
            response = error
        with response:
            body = json.load(response)
            if response.status != expected:
                raise AssertionError(f"{path} returned {response.status}: {body}")
            return body

    def agent(name, port):
        return launch(name, [BIN / "yam_agent", "--server", f"http://127.0.0.1:{port}",
                             "--scheduler", origin])

    def start_server(name, http_port=0):
        server = launch(name, [BIN / "yam_server", "--http-port", str(http_port),
                               "--rtmp-port", "0"])
        endpoints = ready(server, r"YAMS ready \(([^)]+)\)").group(1)
        ports = dict(re.findall(r"(RTMP|HTTP) (\d+)", endpoints))
        return int(ports["RTMP"]), int(ports["HTTP"]), server

    nodes = {}
    for index in range(2):
        rtmp, port, server = start_server(f"server-{index}")
        nodes[rtmp] = (port, server, agent(f"agent-{index}", port))

    def registered():
        return request("nodes")["nodes"]

    def streams():
        return request("streams")["streams"]

    def push(name, destination):
        return launch(name, FFMPEG + [
            "-stdin", "-re", "-f", "lavfi", "-i", "testsrc2=size=160x96:rate=12",
            "-f", "lavfi", "-i", "anullsrc=r=44100:cl=stereo",
            "-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-g", "12",
            "-c:a", "aac", "-f", "flv", destination,
        ], publisher=True)

    wait_for("both agents registered", lambda: len(registered()) == 2)
    assert {n["protocols"]["rtmp"]["port"]: n["protocols"]["http"]["port"]
            for n in registered()} == {port: node[0] for port, node in nodes.items()}
    # A literal percent escape, UTF-8 and an apparent file extension must
    # survive FFmpeg and both protocols as the exact same logical name.
    publish = {"app": "东 区", "stream": "北门 +%2Fa.flv", "protocol": "rtmp"}
    playback = dict(publish, protocol="httpflv")
    assert request("playback/resolve", playback, 404)["code"] == "stream_not_found"
    target = request("publish/resolve", publish)["url"]
    rtmp = urlsplit(target).port
    http, server, reporter = nodes[rtmp]
    publisher = push("publisher", target)
    wait_for("publication ready", lambda: any(s["ready"] for s in streams()))
    row, = streams()
    assert (row["app"], row["stream"]) == (publish["app"], publish["stream"])
    assert request("publish/resolve", publish, 409)["code"] == "publication_conflict"
    other = request("publish/resolve", dict(publish, stream="other"))["url"]
    assert urlsplit(other).port in nodes.keys() - {rtmp}
    url = request("playback/resolve", playback)["url"]
    assert urlsplit(url).port == http

    # Seed an existing replica directly. Resolution never creates a relay.
    replica_url = urlsplit(target)._replace(netloc=urlsplit(other).netloc).geturl()
    replica = push("replica", replica_url)
    wait_for("two ready sources", lambda: sum(s["ready"] for s in streams()) == 2)
    ports = {urlsplit(request("playback/resolve", playback)["url"]).port for _ in range(2)}
    assert ports == {node[0] for node in nodes.values()}
    logs.pop(replica)
    stop(replica)
    wait_for("replica removed", lambda: streams() == [row])

    # Losing the agent must withdraw the node without stopping its media.
    shutdown(reporter, TERMINATE)
    # The unavailable report must commit before graceful agent exit.
    # Waiting for expiry here would also accept a lost final report.
    remaining, = registered()
    assert remaining["instance_id"] != row["instance_id"] and not streams()
    assert urlsplit(request("publish/resolve", publish)["url"]).port == urlsplit(other).port
    assert request("playback/resolve", playback, 404)["code"] == "stream_not_found"
    decoded = subprocess.run(FFMPEG + [
        "-nostdin", "-i", url, "-map", "0:v:0", "-map", "0:a:0", "-t", "1", "-threads", "1",
        "-f", "framemd5", "-",
    ], env=ENV, cwd=root, stdout=subprocess.PIPE, text=True, timeout=20, check=True)
    frames = re.findall(r"^([01]),", decoded.stdout, re.MULTILINE)
    assert set(frames) == {"0", "1"}, "missing decoded video or audio"
    print(f"{target} -> {url}, decoded {frames.count('0')} video and {frames.count('1')} audio frames")

    restarted_agent = agent("restarted-agent", http)
    wait_for("same live publication after agent restart", lambda: streams() == [row])

    # A fresh scheduler starts empty. The agents must repopulate it without
    # waiting for another publication or a new local watch.
    shutdown(scheduler, TERMINATE)
    fresh = launch("fresh-scheduler", [BIN / "yam_scheduler", "--listen", address])
    ready(fresh, r"YAMS scheduler ready")
    wait_for("heartbeat recovery", lambda: len(registered()) == 2 and streams() == [row])
    assert request("playback/resolve", playback)["url"] == url
    logs.pop(publisher)
    stop(publisher)
    wait_for("unpublish", lambda: not streams())
    assert request("playback/resolve", playback, 404)["code"] == "stream_not_found"
    replacement = push("replacement", target)
    wait_for("republish", lambda: any(s["ready"] for s in streams()))
    second, = streams()
    assert second["instance_id"] == row["instance_id"]
    assert second["publication_id"] != row["publication_id"]
    logs.pop(server)
    logs.pop(replacement)
    server.kill()
    server.wait(timeout=5)
    wait_for("crashed server withdrawn before TTL",
             lambda: len(registered()) == 1 and not streams(), timeout=8)
    stop(replacement)

    # An agent killed without a final PUT relies on the scheduler's lease.
    _, surviving_server, last_agent = nodes[urlsplit(other).port]
    logs.pop(last_agent)
    last_agent.kill()
    last_agent.wait(timeout=5)
    wait_for("crashed agent expired", lambda: not registered(), timeout=20)
    assert surviving_server.poll() is None
    assert request("publish/resolve", publish, 503)["code"] == "no_eligible_node"

    # The first agent is still running. Reuse only its management address.
    new_rtmp, _, new_server = start_server("restarted-server", http)
    wait_for("rediscovery after server restart", registered)
    new_node, = registered()
    assert new_node["instance_id"] != row["instance_id"]
    assert urlsplit(request("publish/resolve", publish)["url"]).port == new_rtmp
    assert not streams()
    shutdown(restarted_agent, signal.SIGINT)
    assert not registered()
    shutdown(new_server, TERMINATE)
    shutdown(fresh, signal.SIGINT)
    print("Placement, rotation, graceful shutdown, recovery, republish and expiry passed")


if __name__ == "__main__":
    with TemporaryDirectory(prefix="yams-cluster-") as temp, ExitStack() as stack:
        root = Path(temp)
        try:
            exercise(root, stack)
        except Exception:
            for log in sorted(root.glob("*/output.log")):
                print(log.parent.name, log.read_text(errors="replace")[-2000:], file=sys.stderr)
            raise
