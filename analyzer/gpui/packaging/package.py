#!/usr/bin/env python3
"""Build a native Analyzer ZIP. Supply an iconset or install rsvg-convert."""

import argparse
import os
import platform
import plistlib
import re
import shutil
import subprocess
import tempfile
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ICON = HERE.parent / "assets/analyzer.svg"
APP_ID = "cc.zhuwenq.yams-analyzer"
APP = "YAMS Analyzer"
EXE = "yams-analyzer"


def run(*args):
    subprocess.run(args, check=True)


def output(*args):
    return subprocess.check_output(args, text=True).strip()


def archive(root, destination):
    # No symlinks, Finder metadata or absolute paths. Both macOS Archive
    # Utility and the in-app updater consume this exact archive.
    with zipfile.ZipFile(destination, "w", zipfile.ZIP_DEFLATED) as z:
        for path in sorted(root.rglob("*")):
            if path.is_symlink():
                raise ValueError(f"Unexpected symbolic link in the app: {path}")
            if path.is_file():
                z.write(path, path.relative_to(root.parent))
    with zipfile.ZipFile(destination) as z:
        if z.testzip() is not None:
            raise ValueError("Damaged release archive")


def place_binary(binary, folder):
    folder.mkdir(parents=True, exist_ok=True)
    executable = folder / EXE
    shutil.copyfile(binary, executable)
    executable.chmod(0o755)


def render_iconset(icons):
    icons.mkdir()
    for size in (16, 32, 128, 256, 512):
        for factor, suffix in ((1, ""), (2, "@2x")):
            file = icons / f"icon_{size}x{size}{suffix}.png"
            run("rsvg-convert", "-w", str(size * factor), "-o", file, ICON)


def macos_app(stage, binary, version, identity, notarize, icons):
    root = stage / f"{APP}.app"
    contents = root / "Contents"
    resources = contents / "Resources"
    resources.mkdir(parents=True)
    place_binary(binary, contents / "MacOS")
    # Xcode 16 treats every argument after -verify_arch as an architecture.
    run("lipo", binary, "-verify_arch", platform.machine())
    for line in output("otool", "-L", binary).splitlines()[1:]:
        if not line.strip().startswith(("/System/Library/", "/usr/lib/")):
            raise ValueError(f"Non-system dynamic library: {line}")

    run("iconutil", "-c", "icns", icons, "-o", resources / "Analyzer.icns")
    info = {
        "CFBundleExecutable": EXE,
        "CFBundleIdentifier": APP_ID,
        "CFBundleDevelopmentRegion": "en",
        "CFBundleLocalizations": ["en", "zh-Hans"],
        "CFBundleName": APP,
        "CFBundleDisplayName": APP,
        "CFBundlePackageType": "APPL",
        "CFBundleIconFile": "Analyzer.icns",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": version,
        "LSApplicationCategoryType": "public.app-category.developer-tools",
        "LSMinimumSystemVersion": "12.0",
        "NSHighResolutionCapable": True,
    }
    (contents / "Info.plist").write_bytes(plistlib.dumps(info))
    options = ["--timestamp", "--options", "runtime"] if identity != "-" else []
    run("codesign", "--force", "--sign", identity, *options, root)
    run("codesign", "--verify", "--strict", "-R=identifier " + f'"{APP_ID}"', root)
    if notarize:
        if identity == "-":
            raise ValueError("Notarization requires Developer ID signing")
        upload = stage / "notarize.zip"
        archive(root, upload)
        run("xcrun", "notarytool", "submit", upload, "--wait", "--key",
            os.environ["NOTARY_KEY"], "--key-id", os.environ["NOTARY_KEY_ID"],
            "--issuer", os.environ["NOTARY_ISSUER"])
        run("xcrun", "stapler", "staple", root)
        run("xcrun", "stapler", "validate", root)
    return root


def linux_app(stage, binary, icons):
    root = stage / EXE
    deps = output("ldd", binary)
    if "not found" in deps or "libopus.so" in deps:
        raise ValueError(f"Missing libraries or dynamically linked Opus:\n{deps}")
    place_binary(binary, root)
    shutil.copyfile(icons / "icon_256x256.png", root / "Analyzer.png")
    shutil.copyfile(HERE / "install-linux.sh", root / "install.sh")
    (root / "install.sh").chmod(0o755)
    return root


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="Stable version compiled into the binary")
    parser.add_argument("--binary", type=Path, default=Path("target/release") / EXE)
    parser.add_argument("--out", type=Path, default=Path("target/analyzer-dist"))
    parser.add_argument("--iconset", type=Path, help="Pre-rendered Analyzer.iconset directory")
    parser.add_argument("--identity", default="-", help="macOS Developer ID or '-' for ad hoc")
    parser.add_argument("--notarize", action="store_true")
    args = parser.parse_args()
    if not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", args.version):
        parser.error("Expected a stable major.minor.patch version")
    binary = args.binary.resolve(strict=True)
    if output(binary, "--version") != f"{APP} {args.version}":
        parser.error("Rebuild with YAMS_ANALYZER_VERSION matching --version")
    system = {"Darwin": "macos", "Linux": "linux"}[platform.system()]
    arch = {"arm64": "aarch64", "x86_64": "x86_64", "aarch64": "aarch64"}[platform.machine()]
    args.out.mkdir(parents=True, exist_ok=True)
    path = args.out / f"{EXE}-v{args.version}-{system}-{arch}.zip"
    with tempfile.TemporaryDirectory(dir=args.out) as scratch:
        stage = Path(scratch)
        icons = args.iconset
        if icons is None:
            icons = stage / "Analyzer.iconset"
            render_iconset(icons)
        if system == "macos":
            root = macos_app(stage, binary, args.version, args.identity, args.notarize, icons)
        else:
            root = linux_app(stage, binary, icons)
        archive(root, stage / path.name)
        (stage / path.name).replace(path)
    print(path)


if __name__ == "__main__":
    main()
