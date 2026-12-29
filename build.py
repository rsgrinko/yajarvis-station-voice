"""Build and package both YaJarvis targets. Requires cargo-zigbuild, Zig and UPX."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

ROOT = Path(__file__).resolve().parent
TARGETS = {"arm64": "aarch64-unknown-linux-musl", "armv7": "armv7-unknown-linux-musleabihf"}


def checked_manifest(tag=None):
    manifest = json.loads(Path("plugin.json").read_text(encoding="utf-8"))
    metadata = subprocess.check_output([
        "cargo", "metadata", "--locked", "--no-deps", "--format-version", "1",
    ])
    package, = json.loads(metadata)["packages"]
    version = package["version"]
    if manifest["version"] != version:
        raise SystemExit(f"plugin.json version {manifest['version']} differs from Cargo.toml {version}")
    if tag is not None and tag != f"v{version}":
        raise SystemExit(f"Expected tag v{version}, got {tag!r}")
    return manifest


def verify_archive(archive, manifest, packed):
    with ZipFile(archive) as z:
        binary = z.read("station-voice")
        machine = {"arm64": 183, "armv7": 40}[manifest["arch"]]
        if (sorted(z.namelist()) != ["plugin.json", "station-voice"]
                or json.loads(z.read("plugin.json")) != manifest
                or z.getinfo("station-voice").external_attr >> 16 != 0o100755
                or not binary.startswith(b"\x7fELF")
                or int.from_bytes(binary[18:20], "little") != machine
                or binary != packed.read_bytes()):
            raise SystemExit(f"Invalid plugin archive: {archive}")


def package(arch, target, manifest):
    env = os.environ.copy()
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join([
        "-C", "target-feature=+crt-static",
        f"--remap-path-prefix={ROOT}=/src",
        f"--remap-path-prefix={Path.home() / '.cargo'}=/cargo",
    ])
    env["CFLAGS_" + target.replace("-", "_")] = "-Oz -fno-asynchronous-unwind-tables -fno-unwind-tables"
    subprocess.run(["cargo", "zigbuild", "--locked", "--release", "--target", target,
                    "--target-dir", "target"], env=env, check=True)
    binary = Path("target") / target / "release" / "station-voice"
    output = Path("dist") / arch
    output.mkdir(parents=True, exist_ok=True)
    packed = output / "station-voice"
    shutil.copyfile(binary, packed)
    packed.chmod(0o755)
    subprocess.run(["upx", "--best", "--lzma", packed], check=True)
    subprocess.run(["upx", "-t", packed], check=True)
    manifest = {**manifest, "arch": arch}
    metadata = output / "plugin.json"
    metadata.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n",
                        encoding="utf-8", newline="\n")
    archive = output.parent / f"jarvis-plugin-{arch}.zip"
    with ZipFile(archive, "w") as z:
        for file, mode in [(metadata, 0o644), (packed, 0o755)]:
            item = ZipInfo(file.name)
            item.create_system = 3
            item.external_attr = (0o100000 | mode) << 16
            z.writestr(item, file.read_bytes(), compress_type=ZIP_DEFLATED, compresslevel=9)
    verify_archive(archive, manifest, packed)
    print(f"{arch}: {binary.stat().st_size} -> {packed.stat().st_size} bytes, ZIP {archive.stat().st_size}")


if __name__ == "__main__":
    os.chdir(ROOT)
    if sys.argv[1:2] == ["--check-version"]:
        if len(sys.argv) != 3:
            raise SystemExit("Usage: python build.py --check-version vX.Y.Z")
        checked_manifest(sys.argv[2])
        print(f"Version matches {sys.argv[2]}")
        sys.exit(0)
    manifest = checked_manifest()
    if not shutil.which("zig"):
        import ziglang
        os.environ["PATH"] = str(Path(ziglang.__file__).parent) + os.pathsep + os.environ["PATH"]
    for name in sys.argv[1:] or TARGETS:
        package(name, TARGETS[name], manifest)
