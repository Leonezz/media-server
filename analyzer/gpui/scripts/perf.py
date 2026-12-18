#!/usr/bin/env python3
"""Run or profile YAMS Analyzer locally. No Python packages are required.

    python3 analyzer/gpui/scripts/perf.py run [movie.flv]
    python3 analyzer/gpui/scripts/perf.py cpu [--pid PID] [--seconds 5]
    python3 analyzer/gpui/scripts/perf.py profile [--seconds 15] [movie.flv]

Run the second command in another terminal with the desired view already open.
Repeat the interaction while the recorder is active. An idle window draws on
demand, so idle frame intervals do not measure scrolling performance.

macOS needs Xcode. Use time if CPU Profiler is unavailable. Allocations may
require a development-signed, debuggable build (run --binary PATH).
Linux needs perf with permission to sample your process.

Keep captures local. Instruments may include system activity and perf DWARF
samples include user stack bytes. Preserve the matching binary for symbols.
"""

import argparse
import os
import platform
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
EXE = "yams-analyzer"
TEMPLATES = {
    "cpu": "CPU Profiler",
    "time": "Time Profiler",
    "frames": "Game Performance",
    "alloc": "Allocations",
    "system": "System Trace",
}


def analyzer_pid(requested):
    # A developer may have several worktrees or a packaged version open.
    rows = subprocess.check_output(
        ["ps", "-ww", "-U", str(os.getuid()), "-o", "pid=,comm="],
        text=True,
        errors="replace",
    )
    pids = []
    for row in rows.splitlines():
        fields = row.split(maxsplit=1)
        if len(fields) == 2 and Path(fields[1]).name == EXE:
            pids.append(int(fields[0]))
    if requested is not None:
        if requested not in pids:
            raise ValueError(
                f"PID {requested} is not a running {EXE} owned by this user"
            )
        return requested
    if not pids:
        raise ValueError(f"Start {EXE} first with the run command")
    if len(pids) != 1:
        raise ValueError(f"Multiple Analyzer instances. Specify --pid from {pids}")
    return pids[0]


def launch(args, system):
    env = os.environ.copy()
    if args.mode == "profile":
        env["YAMS_ANALYZER_PROFILE_DIR"] = str(args.out.resolve())
        if args.seconds is not None:
            env["YAMS_ANALYZER_PROFILE_SECONDS"] = str(args.seconds)
        else:
            env.pop("YAMS_ANALYZER_PROFILE_SECONDS", None)
            modifier = "Cmd" if system == "Darwin" else "Ctrl"
            print(
                f"Start a recording from the resource panel or press {modifier}+Shift+P.",
                flush=True,
            )
    if args.hud:
        env.update(MTL_HUD_ENABLED="1", MTL_HUD_LOG_ENABLED="1")
    if args.binary:
        binary = str(args.binary.resolve())
        os.execve(binary, [binary, *args.files], env)
        return

    # rustup selects rust-toolchain.toml from the working directory, even
    # when Cargo has an explicit manifest. Preserve caller-relative inputs.
    files = args.files
    if files[:1] != ["--version"]:
        files = [str(Path(f).absolute()) for f in files]
    os.chdir(ROOT)
    command = [
        "cargo",
        "run",
        "--profile",
        "profiling",
        "-p",
        "analyzer-gpui",
        "--bin",
        EXE,
    ]
    if system == "Linux":
        command += ["--features", "linux-desktop"]
    if args.mode == "profile":
        command += ["--features", "diagnostics"]
    os.execvpe("cargo", [*command, "--", *files], env)


def capture(system, mode, pid, seconds, folder):
    if system == "Darwin":
        trace = folder / "analyzer.trace"
        record = ["xcrun", "xctrace", "record", "--template", TEMPLATES[mode]]
        record += [
            "--attach",
            str(pid),
            "--time-limit",
            f"{seconds}s",
            "--output",
            trace,
        ]
        print(
            "Start the interaction when xctrace reports that recording has started.",
            flush=True,
        )
        try:
            subprocess.run(record, check=True)
        except subprocess.CalledProcessError:
            if mode == "alloc":
                print(
                    "If attach failed, check Instruments permissions and use a debuggable "
                    "development build with run --binary PATH.",
                    file=sys.stderr,
                )
            raise
        print(f"Open in Instruments with {shlex.join(['open', str(trace)])}")
        return

    if mode == "stat":
        stat = ["perf", "stat", "--pid", str(pid), "--timeout", str(seconds * 1000)]
        subprocess.run([*stat, "--output", folder / "stat.txt"], check=True)
        return

    data = folder / "perf.data"
    # DWARF unwinding works with the existing profiling build even when
    # dependencies omit frame pointers. sleep limits the attach, not the app.
    record = ["perf", "record", "--pid", str(pid), "--event", "cpu-clock:u"]
    record += ["--freq", "99", "--call-graph", "dwarf", "--output", data]
    subprocess.run([*record, "--", "sleep", str(seconds)], check=True)
    with (folder / "report.txt").open("x") as report:
        subprocess.run(
            ["perf", "report", "--stdio", "--input", data], stdout=report, check=True
        )


def main():
    system = platform.system()
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    if system not in ("Darwin", "Linux"):
        parser.error("Supported hosts are macOS and Linux")
    commands = parser.add_subparsers(dest="mode", required=True)
    run = commands.add_parser(
        "run", help="start an optimized build with debug information"
    )
    run.add_argument(
        "--binary", type=Path, help="run an existing executable instead of Cargo"
    )
    if system == "Darwin":
        run.add_argument(
            "--hud", action="store_true", help="show Metal HUD and log frame timings"
        )
    else:
        run.set_defaults(hud=False)
    run.add_argument("files", nargs="*", help="local media files")
    profile = commands.add_parser(
        "profile",
        help="open an instrumented build with GPUI and tracing markers",
        description="Use the resource panel to record on demand. Add --seconds to "
        "record from startup. Open the saved JSON in Firefox Profiler.",
    )
    profile.set_defaults(binary=None, hud=False)
    profile.add_argument(
        "--seconds", type=int, help="record at launch for 1–120 seconds"
    )
    profile.add_argument(
        "--out",
        type=Path,
        default=ROOT / "target/analyzer-profiles",
        help="directory for private Firefox profiles",
    )
    profile.add_argument("files", nargs="*", help="local media files")
    modes = (
        TEMPLATES
        if system == "Darwin"
        else {
            "cpu": "perf record with user stacks and a text report",
            "stat": "perf stat counters available on this host",
        }
    )
    for mode, description in modes.items():
        cmd = commands.add_parser(mode, help=description, description=description)
        cmd.add_argument(
            "--pid", type=int, help="required when several Analyzers are running"
        )
        cmd.add_argument(
            "--seconds",
            type=int,
            default=3 if mode in ("frames", "system") else 5,
            help="recording duration in seconds (default %(default)s)",
        )
        cmd.add_argument(
            "--out",
            type=Path,
            default=ROOT / "target/analyzer-profiles",
            help="parent of a new private directory per capture",
        )
    args = parser.parse_args()
    if (
        args.mode == "profile"
        and args.seconds is not None
        and not 1 <= args.seconds <= 120
    ):
        parser.error("--seconds must be between 1 and 120")
    if args.mode in ("run", "profile"):
        launch(args, system)
        return
    if args.seconds <= 0:
        parser.error("--seconds must be positive")
    tool = "xcrun" if system == "Darwin" else "perf"
    if not shutil.which(tool):
        requirement = "Xcode" if system == "Darwin" else "Linux perf for your kernel"
        parser.error(f"{tool} is missing. Install {requirement}")
    pid = analyzer_pid(args.pid)
    args.out.mkdir(parents=True, exist_ok=True)
    folder = Path(
        tempfile.mkdtemp(prefix=f"{args.mode}-{pid}-", dir=args.out.resolve())
    )
    print(f"{EXE} PID {pid}, {args.seconds}s capture in {folder}", flush=True)
    capture(system, args.mode, pid, args.seconds, folder)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
    except KeyboardInterrupt:
        sys.exit(130)
