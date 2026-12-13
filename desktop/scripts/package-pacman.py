#!/usr/bin/env python3
# Builds the Arch pacman package (.pkg.tar.zst) straight from the built app.
# Tauri's own "pacman" bundler only emits a PKGBUILD for makepkg/AUR; this
# produces the compiled package itself, so `pacman -U <file>` installs it
# with no packaging tooling on the receiving machine. Everything is stdlib
# except zstd, which is needed on the runner (apt: zstd) or as the
# `zstandard` Python module.
#
# Usage:
#   python3 package-pacman.py --version 1.4.0 \
#     --binary <release dir or executable> --icons <icons dir> \
#     --license <LICENSE> --out <file>.pkg.tar.zst

import argparse
import gzip
import hashlib
import io
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path

APP_ID = "io.github.mhamaddawudi.freeport"
PKGNAME = "freeport"
PKGDESC = "Freeport: WARP over MASQUE and WireGuard, with region unlock through Psiphon."
URL = "https://github.com/kiantaei/freeport-linux"
LICENSE_ID = "AGPL-3.0"
# The Arch names of the shared libraries the Tauri window links against.
DEPENDS = ["webkit2gtk-4.1", "gtk3", "libayatana-appindicator", "librsvg"]
DESKTOP_ENTRY = """[Desktop Entry]
Type=Application
Name=Freeport
Comment=WARP over MASQUE and WireGuard, with region unlock through Psiphon
Exec=freeport
Icon=freeport
Categories=Network;Utility;
StartupWMClass={app_id}
Terminal=false
""".format(app_id=APP_ID)

# The icon file in the source tree, and the hicolor size it is published under.
ICONS = [("32x32.png", "32x32"), ("128x128.png", "128x128"),
         ("128x128@2x.png", "256x256"), ("icon.png", "512x512")]


def find_binary(path: Path) -> Path:
    """Accepts the release directory (Tauri renames the binary to the product
    name there, cargo still calls it freeport-desktop) or the file itself."""
    if path.is_file():
        return path
    for name in ("Freeport", "freeport", "freeport-desktop"):
        candidate = path / name
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    sys.exit(f"package-pacman: no executable found in {path}")


def compress_zstd(source: Path, out: Path) -> None:
    try:
        import zstandard  # noqa: F401
        with open(source, "rb") as reading, open(out, "wb") as writing:
            zstandard.ZstdCompressor(level=3).copy_stream(reading, writing)
    except ImportError:
        subprocess.run(["zstd", "-q", "-3", "-f", "-o", str(out), str(source)], check=True)


def build_tree(stage: Path, binary: Path, icons: Path, license_file: Path) -> None:
    (stage / "usr" / "bin").mkdir(parents=True)
    shutil.copy2(binary, stage / "usr" / "bin" / PKGNAME)
    os.chmod(stage / "usr" / "bin" / PKGNAME, 0o755)

    applications = stage / "usr" / "share" / "applications"
    applications.mkdir(parents=True)
    (applications / f"{PKGNAME}.desktop").write_text(DESKTOP_ENTRY)

    for source_name, size in ICONS:
        directory = stage / "usr" / "share" / "icons" / "hicolor" / size / "apps"
        directory.mkdir(parents=True)
        icon = directory / f"{PKGNAME}.png"
        shutil.copy2(icons / source_name, icon)
        os.chmod(icon, 0o644)

    licenses = stage / "usr" / "share" / "licenses" / PKGNAME
    licenses.mkdir(parents=True)
    shutil.copy2(license_file, licenses / "LICENSE")
    os.chmod(licenses / "LICENSE", 0o644)
    os.chmod(stage / "usr" / "share" / "applications" / f"{PKGNAME}.desktop", 0o644)


def pkginfo(stage: Path, version: str, pkgrel: str) -> bytes:
    size = sum(p.lstat().st_size for p in stage.rglob("*") if p.is_file())
    lines = [
        f"pkgname = {PKGNAME}",
        f"pkgbase = {PKGNAME}",
        f"pkgver = {version}-{pkgrel}",
        f"pkgdesc = {PKGDESC}",
        f"url = {URL}",
        f"builddate = {int(os.environ.get('SOURCE_DATE_EPOCH', time.time()))}",
        "packager = GitHub Actions <actions@github.com>",
        "arch = x86_64",
        f"size = {size}",
        f"license = {LICENSE_ID}",
    ] + [f"depends = {item}" for item in DEPENDS]
    return ("\n".join(lines) + "\n").encode()


def mtree(stage: Path) -> bytes:
    """The .MTREE manifest pacman checks the archive against: one gzipped
    line per entry, `./`-prefixed, sorted. Directories carry no size or
    digest."""
    def entry(path: Path, relative: str) -> str:
        stat = path.lstat()
        common = (f"time={int(stat.st_mtime)} mode={stat.st_mode & 0o777:o} "
                  f"gid=0 uid=0")
        if path.is_dir():
            return f"./{relative} {common} type=dir"
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        return f"./{relative} {common} size={stat.st_size} sha256digest={digest} type=file"

    entries = [entry(path, str(path.relative_to(stage))) for path in sorted(stage.rglob("*"))]
    entries.append(entry(stage / ".PKGINFO", ".PKGINFO"))
    text = "#mtree\n" + "\n".join(entries) + "\n"
    return gzip.compress(text.encode(), mtime=0)


def write_tar(stage: Path, out_tar: Path) -> None:
    def info_of(path: Path, arcname: str) -> tarfile.TarInfo:
        stat = path.lstat()
        info = tarfile.TarInfo(arcname)
        info.mtime = int(stat.st_mtime)
        info.mode = stat.st_mode & 0o777
        info.uid = info.gid = 0
        info.uname = info.gname = "root"
        if path.is_dir():
            info.type = tarfile.DIRTYPE
            info.size = 0
        else:
            info.size = stat.st_size
        return info

    # .PKGINFO and .MTREE are written explicitly above; keep them out of the walk.
    files = [p for p in sorted(stage.rglob("*"))
             if p.name not in (".PKGINFO", ".MTREE")]
    with tarfile.open(out_tar, "w", format=tarfile.GNU_FORMAT) as tar:
        for arcname, payload in ((".PKGINFO", (stage / ".PKGINFO").read_bytes()),
                                 (".MTREE", (stage / ".MTREE").read_bytes())):
            info = info_of(stage / ".PKGINFO", arcname)
            info.size = len(payload)
            tar.addfile(info, io.BytesIO(payload))
        for path in files:
            tar.addfile(info_of(path, str(path.relative_to(stage))),
                        None if path.is_dir() else open(path, "rb"))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True, help="version from tauri.conf.json")
    parser.add_argument("--pkgrel", default="1", help="package release number")
    parser.add_argument("--binary", required=True, help="release dir or executable")
    parser.add_argument("--icons", required=True, help="desktop/app/icons directory")
    parser.add_argument("--license", required=True, help="LICENSE file")
    parser.add_argument("--out", required=True, help="output .pkg.tar.zst path")
    args = parser.parse_args()

    binary = find_binary(Path(args.binary))
    with tempfile.TemporaryDirectory(prefix="freeport-pkg-") as scratch:
        stage = Path(scratch) / "data"
        stage.mkdir()
        build_tree(stage, binary, Path(args.icons), Path(args.license))
        (stage / ".PKGINFO").write_bytes(pkginfo(stage, args.version, args.pkgrel))
        (stage / ".MTREE").write_bytes(mtree(stage))

        out = Path(args.out)
        out.parent.mkdir(parents=True, exist_ok=True)
        plain = out.with_suffix(".pkg.tar.zst.tar")
        write_tar(stage, plain)
        compress_zstd(plain, out)
        plain.unlink()

    digest = hashlib.sha256(out.read_bytes()).hexdigest()
    print(f"package-pacman: {out} ({out.stat().st_size / 1_048_576:.1f} MiB, sha256 {digest})")


if __name__ == "__main__":
    main()
