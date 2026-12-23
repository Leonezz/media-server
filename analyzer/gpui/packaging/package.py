#!/usr/bin/env python3
"""Build an Analyzer installer and its matching ZIP for in-app updates."""

import argparse
import hashlib
import json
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


def valid_release_version(version):
    # Apple's 'a' development suffix is limited to builds 1 through 255.
    match = re.fullmatch(
        r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}(?:-alpha\.([1-9][0-9]{0,2}))?",
        version,
    )
    return match is not None and (match[1] is None or int(match[1]) <= 255)


def run(*args):
    subprocess.run(args, check=True)


def output(*args, cwd=None):
    return subprocess.check_output(args, cwd=cwd, text=True).strip()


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


def render_background(folder):
    # dmgbuild combines these into one multi-resolution Finder background.
    for suffix, width in (("", 640), ("@2x", 1280)):
        run("rsvg-convert", "-w", str(width), "-o", folder / f"installer{suffix}.png",
            HERE / "installer.svg")
    return folder / "installer.png"


def notarize(upload, target, credentials):
    result = json.loads(output("xcrun", "notarytool", "submit", upload, "--wait",
                               "--output-format", "json", *credentials))
    if result["status"] != "Accepted":
        raise ValueError(f"Apple notarization {result['id']}: {result['status']}")
    print(f"Apple accepted {target.name} ({result['id']})", flush=True)
    run("xcrun", "stapler", "staple", target)
    run("xcrun", "stapler", "validate", target)


def macos_app(stage, binary, version, identity, credentials, icons, machine):
    root = stage / f"{APP}.app"
    contents = root / "Contents"
    resources = contents / "Resources"
    resources.mkdir(parents=True)
    place_binary(binary, contents / "MacOS")
    # Xcode 16 treats every argument after -verify_arch as an architecture.
    run("lipo", binary, "-verify_arch", machine)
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
        "CFBundleShortVersionString": version.partition("-")[0],
        "CFBundleVersion": version.replace("-alpha.", "a"),
        "LSApplicationCategoryType": "public.app-category.developer-tools",
        "LSMinimumSystemVersion": "12.0",
        "NSHighResolutionCapable": True,
    }
    (contents / "Info.plist").write_bytes(plistlib.dumps(info))
    options = ["--timestamp", "--options", "runtime"] if identity != "-" else []
    run("codesign", "--force", "--sign", identity, *options, root)
    run("codesign", "--verify", "--strict", "-R=identifier " + f'"{APP_ID}"', root)
    if credentials:
        upload = stage / "notarize.zip"
        archive(root, upload)
        notarize(upload, root, credentials)
    return root


def macos_dmg(root, destination, background, identity, credentials):
    import dmgbuild

    # The Applications link and Finder metadata belong only to the disk image.
    dmgbuild.build_dmg(str(destination), APP, settings={
        "format": "UDZO",
        "files": [str(root)],
        "symlinks": {"Applications": "/Applications"},
        "icon": str(root / "Contents/Resources/Analyzer.icns"),
        "background": str(background),
        "window_rect": ((160, 120), (640, 360)),
        "icon_locations": {root.name: (156, 174), "Applications": (484, 174)},
        "icon_size": 112,
        "text_size": 14,
    })
    if identity != "-":
        run("codesign", "--sign", identity, "--timestamp", "--identifier", APP_ID + ".dmg", destination)
        run("codesign", "--verify", "--strict", destination)
    if credentials:
        notarize(destination, destination, credentials)
        run("spctl", "--assess", "--type", "open", "--context", "context:primary-signature", destination)
    run("hdiutil", "verify", "-quiet", destination)
    mount = root.parent / "mounted"
    mount.mkdir()
    run("hdiutil", "attach", "-quiet", "-readonly", "-nobrowse", "-noautoopen",
        "-mountpoint", mount, destination)
    try:
        app = mount / root.name
        if os.readlink(mount / "Applications") != "/Applications":
            raise ValueError("Incorrect Applications link")
        run("diff", "-qr", root, app)
        run("codesign", "--verify", "--strict", app)
        if credentials:
            run("xcrun", "stapler", "validate", app)
            run("spctl", "--assess", "--type", "execute", app)
    finally:
        run("hdiutil", "detach", "-quiet", mount)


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


def linux_deb(root, destination, version, arch):
    stage = root.parent
    source = stage / "debian"
    package = source / EXE
    run(root / "install.sh", "--stage-deb", package)
    binary = package / "usr/bin" / EXE
    deb_arch = {"x86_64": "amd64", "aarch64": "arm64"}[arch]
    if output("dpkg", "--print-architecture") != deb_arch:
        raise ValueError("Build the Debian package on a matching native runner")
    # Let dpkg derive versioned dependencies from the actual ELF and host
    # packages, including distro-specific names such as libasound2t64.
    size = sum((p.stat().st_size + 1023) // 1024 if p.is_file() else 1
               for p in package.rglob("*"))
    control = package / "DEBIAN"
    control.mkdir()
    (source / "control").write_text(f"Source: {EXE}\n\nPackage: {EXE}\nArchitecture: any\n")
    deps = output("dpkg-shlibdeps", "-O", binary.relative_to(stage), cwd=stage)
    if not deps.startswith("shlibs:Depends="):
        raise ValueError("Could not determine Debian dependencies")
    # WGPU loads Vulkan or EGL at runtime, outside the ELF dependency table.
    # dpkg sorts '~' before the empty suffix, so stable upgrades an alpha.
    deb_version = version.replace("-alpha.", "~alpha.")
    (control / "control").write_text(
        f"Package: {EXE}\nVersion: {deb_version}\nArchitecture: {deb_arch}\n"
        "Section: video\nPriority: optional\n"
        "Maintainer: YAMS <zhuwenqa@outlook.com>\n"
        "Homepage: https://yams.zhuwenq.cc/\n"
        f"Installed-Size: {size}\nDepends: {deps.removeprefix('shlibs:Depends=')}, libvulkan1 | libegl1\n"
        "Description: YAMS Analyzer desktop media inspector\n"
        " Inspect media streams, packet syntax, video frames and audio on X11.\n"
    )
    run("dpkg-deb", "--root-owner-group", "--build", package, destination)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="Release version compiled into the binary")
    parser.add_argument("--binary", type=Path, default=Path("target/release") / EXE)
    parser.add_argument("--out", type=Path, default=Path("target/analyzer-dist"))
    parser.add_argument("--iconset", type=Path, help="Pre-rendered Analyzer.iconset directory")
    parser.add_argument("--background", type=Path, help="Pre-rendered installer.png with @2x sibling")
    parser.add_argument("--macos-native-check", help="Architecture, version and SHA-256 checked on the native Mac")
    parser.add_argument("--identity", default="-", help="macOS Developer ID or '-' for ad hoc")
    auth = parser.add_mutually_exclusive_group()
    auth.add_argument("--notarize", action="store_true", help="Use NOTARY_KEY, NOTARY_KEY_ID and NOTARY_ISSUER")
    auth.add_argument("--notary-profile", help="Notarize using saved notarytool Keychain credentials")
    args = parser.parse_args()
    if not valid_release_version(args.version):
        parser.error("Expected MAJOR.MINOR.PATCH with optional -alpha.N (1-255)")
    credentials = []
    if args.notarize or args.notary_profile:
        if platform.system() != "Darwin" or args.identity == "-":
            parser.error("Notarization requires Developer ID signing on macOS")
        if args.notary_profile:
            credentials = ["--keychain-profile", args.notary_profile]
            if os.environ.get("NOTARY_KEYCHAIN"):
                credentials.extend(["--keychain", os.environ["NOTARY_KEYCHAIN"]])
        else:
            credentials = ["--key", os.environ["NOTARY_KEY"], "--key-id",
                           os.environ["NOTARY_KEY_ID"], "--issuer", os.environ["NOTARY_ISSUER"]]
    binary = args.binary.resolve(strict=True)
    system = {"Darwin": "macos", "Linux": "linux"}[platform.system()]
    machine = platform.machine()
    if args.macos_native_check:
        # The signing host may not be able to run this Mach-O. Bind the native
        # version check to the exact file, then test the signed ZIP on that Mac.
        if system != "macos":
            parser.error("--macos-native-check requires macOS")
        machine = output("lipo", "-archs", binary)
        with binary.open("rb") as source:
            digest = hashlib.file_digest(source, "sha256").hexdigest()
        expected = f"{machine}:{args.version}:{digest}"
        if machine not in {"arm64", "x86_64"} or args.macos_native_check != expected:
            parser.error("Native check does not match the Mach-O architecture, version or digest")
    elif output(binary, "--version") != f"{APP} {args.version}":
        parser.error("Rebuild with YAMS_ANALYZER_VERSION matching --version")
    arch = {"arm64": "aarch64", "x86_64": "x86_64", "aarch64": "aarch64"}[machine]
    args.out.mkdir(parents=True, exist_ok=True)
    name = f"{EXE}-v{args.version}-{system}-{arch}"
    with tempfile.TemporaryDirectory(dir=args.out) as scratch:
        stage = Path(scratch).resolve()
        icons = args.iconset
        if icons is None:
            icons = stage / "Analyzer.iconset"
            render_iconset(icons)
        if system == "macos":
            root = macos_app(stage, binary, args.version, args.identity, credentials, icons, machine)
            installer = stage / f"{name}.dmg"
            background = args.background or render_background(stage)
            macos_dmg(root, installer, background, args.identity, credentials)
        else:
            root = linux_app(stage, binary, icons)
            installer = stage / f"{name}.deb"
            linux_deb(root, installer, args.version, arch)
        update = stage / f"{name}.zip"
        archive(root, update)
        for artifact in (installer, update):
            print(artifact.replace(args.out / artifact.name))


if __name__ == "__main__":
    main()
