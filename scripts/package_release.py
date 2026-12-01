#!/usr/bin/env python3
"""Package one Ferrite release binary as a deterministic archive.

The release artifact intentionally contains only the executable. Checksums and
machine-readable provenance are written beside it so release automation can
publish exactly what was smoke-tested.
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import json
import os
import platform
import shutil
import socket
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import zipfile
from pathlib import Path

PAYLOAD_MAGIC = b"FERRITE_PAYLOAD1"
FOOTER_LEN = 32


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def executable_suffix(target: str) -> str:
    return ".exe" if "windows" in target or target.endswith("-pc-windows-msvc") else ""


def archive_format(target: str) -> str:
    return "zip" if "windows" in target else "tar.gz"


def run_binary(binary: Path, args: list[str], cwd: Path, env: dict[str, str], timeout: int = 20) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [str(binary), *args],
        cwd=cwd,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=timeout,
        check=False,
    )


def run_smoke(binary: Path, deep: bool = False, ssr: bool = False) -> str:
    env = os.environ.copy()
    env["PATH"] = ""
    with tempfile.TemporaryDirectory(prefix="ferrite-release-smoke-") as temp:
        temp_path = Path(temp)
        result = run_binary(binary, ["--version"], temp_path, env, timeout=10)
        if result.returncode != 0:
            raise RuntimeError(
                f"release smoke failed with exit {result.returncode}: {result.stderr.strip()}"
            )
        output = result.stdout.strip().splitlines()
        if not output or not output[0].startswith("ferrite "):
            raise RuntimeError(f"release smoke did not print a Ferrite version: {result.stdout!r}")
        version = output[0].removeprefix("ferrite ").strip()
        if deep:
            result = run_binary(
                binary,
                ["create", "app", "--language", "ts", "--no-install"],
                temp_path,
                env,
                timeout=60,
            )
            if result.returncode != 0:
                raise RuntimeError(
                    "release create smoke failed\n"
                    f"stdout: {result.stdout}\nstderr: {result.stderr}"
                )
            app = temp_path / "app"
            result = run_binary(binary, ["build"], app, env, timeout=60)
            if result.returncode != 0 or not (app / "dist" / "index.html").is_file():
                raise RuntimeError(f"release build smoke failed: {result.stderr.strip()}")
        if ssr:
            result = run_binary(
                binary,
                [
                    "create",
                    "ssr-app",
                    "--framework",
                    "react",
                    "--language",
                    "ts",
                    "--rendering",
                    "ssr",
                    "--no-install",
                ],
                temp_path,
                env,
                timeout=60,
            )
            if result.returncode != 0:
                raise RuntimeError(
                    "release SSR create smoke failed\n"
                    f"stdout: {result.stdout}\nstderr: {result.stderr}"
                )
            app = temp_path / "ssr-app"
            result = run_binary(binary, ["install"], app, env, timeout=120)
            if result.returncode != 0:
                raise RuntimeError(f"release SSR install smoke failed: {result.stderr.strip()}")
            result = run_binary(binary, ["build", "--standalone"], app, env, timeout=120)
            if result.returncode != 0:
                raise RuntimeError(f"release SSR standalone build failed: {result.stderr.strip()}")
            smoke_standalone_ssr(app, env)
        return version


def unused_tcp_port() -> int:
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def smoke_standalone_ssr(app: Path, env: dict[str, str]) -> None:
    name = "ferrite-app.exe" if os.name == "nt" else "ferrite-app"
    binary = app / "dist-standalone" / name
    if not binary.is_file():
        raise RuntimeError(f"SSR standalone binary is missing: {binary}")
    port = unused_tcp_port()
    server_env = env.copy()
    server_env["PORT"] = str(port)
    process = subprocess.Popen(
        [str(binary)],
        cwd=app,
        env=server_env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    response = b""
    try:
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline and not response:
            if process.poll() is not None:
                stdout, stderr = process.communicate()
                raise RuntimeError(
                    "SSR standalone exited before serving\n"
                    f"stdout: {stdout}\nstderr: {stderr}"
                )
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.5) as connection:
                    connection.sendall(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
                    connection.settimeout(0.5)
                    chunks = []
                    while True:
                        try:
                            chunk = connection.recv(65536)
                        except socket.timeout:
                            break
                        if not chunk:
                            break
                        chunks.append(chunk)
                    response = b"".join(chunks)
            except OSError:
                time.sleep(0.1)
        if not response:
            raise RuntimeError("SSR standalone did not answer an HTTP request")
        status_line = response.splitlines()[0].decode("iso-8859-1", errors="replace") if response.splitlines() else ""
        if " 200" not in status_line or b"<h1" not in response:
            raise RuntimeError(f"SSR standalone returned unexpected response: {response[:300]!r}")
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.communicate()


def reject_appended_payload(binary: Path) -> None:
    if binary.stat().st_size < FOOTER_LEN:
        return
    with binary.open("rb") as handle:
        handle.seek(-FOOTER_LEN, os.SEEK_END)
        footer = handle.read(FOOTER_LEN)
    if footer[16:] == PAYLOAD_MAGIC:
        raise RuntimeError(
            f"{binary} already carries an embedded application payload; package the Ferrite CLI instead"
        )


def strip_copy(binary: Path) -> bool:
    tool = shutil.which("strip")
    if tool is None:
        return False
    result = subprocess.run(
        [tool, str(binary)], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
    )
    if result.returncode != 0:
        raise RuntimeError(f"strip failed for {binary}: {result.stderr.strip()}")
    return True


def write_tar(archive: Path, member_name: str, binary: Path) -> None:
    with archive.open("wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w") as tar:
                info = tarfile.TarInfo(member_name)
                data = binary.read_bytes()
                info.size = len(data)
                info.mtime = 0
                info.uid = info.gid = 0
                info.uname = info.gname = ""
                info.mode = 0o755
                tar.addfile(info, fileobj=__import__("io").BytesIO(data))


def write_zip(archive: Path, member_name: str, binary: Path) -> None:
    info = zipfile.ZipInfo(member_name, date_time=(1980, 1, 1, 0, 0, 0))
    info.compress_type = zipfile.ZIP_DEFLATED
    info.external_attr = (stat.S_IFREG | 0o755) << 16
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr(info, binary.read_bytes())


def package(args: argparse.Namespace) -> dict:
    source = args.binary.resolve()
    if not source.is_file():
        raise RuntimeError(f"binary does not exist: {source}")
    suffix = executable_suffix(args.target)
    if suffix and not source.name.endswith(suffix):
        raise RuntimeError(f"Windows binary must end in {suffix}: {source}")
    reject_appended_payload(source)

    out_dir = args.output.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    version = args.version or run_smoke(source)
    member_name = f"ferrite{suffix}"
    base = f"ferrite-{version}-{args.target}"
    artifact_name = f"{base}.{archive_format(args.target)}"

    with tempfile.TemporaryDirectory(prefix="ferrite-release-", dir=out_dir) as temp:
        staged = Path(temp) / member_name
        shutil.copyfile(source, staged)
        staged.chmod(staged.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        stripped = strip_copy(staged) if args.strip else False
        smoke_version = run_smoke(staged, deep=args.deep_smoke, ssr=args.ssr_smoke)
        if smoke_version != version:
            raise RuntimeError(
                f"binary version mismatch: expected {version}, smoke reported {smoke_version}"
            )
        artifact = Path(temp) / artifact_name
        if archive_format(args.target) == "zip":
            write_zip(artifact, member_name, staged)
        else:
            write_tar(artifact, member_name, staged)

        binary_sha = sha256(staged)
        artifact_sha = sha256(artifact)
        metadata = {
            "name": "ferrite",
            "version": version,
            "target": args.target,
            "artifact": artifact_name,
            "artifact_sha256": artifact_sha,
            "binary": member_name,
            "binary_sha256": binary_sha,
            "binary_bytes": staged.stat().st_size,
            "source_revision": args.source_revision,
            "features": args.features,
            "stripped": stripped,
            "host": {
                "system": platform.system(),
                "machine": platform.machine(),
                "python": platform.python_version(),
            },
        }
        metadata_path = Path(temp) / f"{base}.metadata.json"
        metadata_path.write_text(json.dumps(metadata, indent=2, sort_keys=True) + "\n")
        checksum_path = Path(temp) / f"{base}.SHA256SUMS"
        with checksum_path.open("w", encoding="utf-8", newline="\n") as checksum_file:
            checksum_file.write(f"{artifact_sha}  {artifact_name}\n")

        publication = [
            (path, out_dir / path.name) for path in (artifact, checksum_path, metadata_path)
        ]
        existing = [destination for _, destination in publication if destination.exists()]
        if existing and not args.force:
            raise RuntimeError(f"release output already exists: {existing[0]}")
        published = []
        for path, destination in publication:
            if destination.exists():
                destination.unlink()
            shutil.move(str(path), destination)
            published.append(destination)
    metadata["published"] = [str(path) for path in published]
    return metadata


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True, help="built Ferrite executable")
    parser.add_argument("--target", required=True, help="Rust target triple or platform label")
    parser.add_argument("--version", help="release version; defaults to `binary --version` smoke output")
    parser.add_argument("--source-revision", default=None, help="source commit SHA")
    parser.add_argument("--features", default="rquickjs", help="comma-separated feature metadata")
    parser.add_argument("--output", type=Path, required=True, help="release output directory")
    parser.add_argument("--strip", action="store_true", help="strip the copied executable when a strip tool exists")
    parser.add_argument("--deep-smoke", action="store_true", help="also create and build a vanilla app with the staged binary")
    parser.add_argument("--ssr-smoke", action="store_true", help="also install, build, package, and serve a React SSR standalone app")
    parser.add_argument("--force", action="store_true", help="replace same-named outputs")
    args = parser.parse_args(argv)
    try:
        metadata = package(args)
    except Exception as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    print(json.dumps(metadata, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
