#!/usr/bin/env python3
import hashlib
import io
import json
import os
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "package_release.py"


def fake_binary(path: Path, payload_footer: bool = False) -> None:
    path.write_bytes(
        b"#!/bin/sh\n"
        b"if [ \"$1\" = \"--version\" ]; then echo 'ferrite 9.9.9'; exit 0; fi\n"
        b"if [ \"$1\" = \"create\" ]; then /bin/mkdir -p \"$2/dist\"; echo app > \"$2/dist/index.html\"; exit 0; fi\n"
        b"if [ \"$1\" = \"build\" ] && [ -f dist/index.html ]; then exit 0; fi\n"
        b"exit 64\n"
    )
    if payload_footer:
        path.write_bytes(path.read_bytes() + (b"\0" * 16) + b"FERRITE_PAYLOAD1")
    path.chmod(path.stat().st_mode | stat.S_IXUSR)


def run_package(binary: Path, target: str, output: Path, *extra: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        [
            sys.executable,
            str(SCRIPT),
            "--binary",
            str(binary),
            "--target",
            target,
            "--output",
            str(output),
            *extra,
        ],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )


class PackageReleaseTests(unittest.TestCase):
    def test_linux_tar_is_deterministic_executable_and_checksummed(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary = root / "ferrite"
            fake_binary(binary)
            first = root / "first"
            second = root / "second"
            result = run_package(binary, "x86_64-unknown-linux-gnu", first, "--deep-smoke")
            self.assertEqual(result.returncode, 0, result.stderr)
            result = run_package(binary, "x86_64-unknown-linux-gnu", second)
            self.assertEqual(result.returncode, 0, result.stderr)
            name = "ferrite-9.9.9-x86_64-unknown-linux-gnu.tar.gz"
            one = (first / name).read_bytes()
            two = (second / name).read_bytes()
            self.assertEqual(one, two)
            checksum = (first / "ferrite-9.9.9-x86_64-unknown-linux-gnu.SHA256SUMS").read_text()
            self.assertEqual(checksum, f"{hashlib.sha256(one).hexdigest()}  {name}\n")
            with tarfile.open(first / name) as archive:
                members = archive.getmembers()
                self.assertEqual([member.name for member in members], ["ferrite"])
                self.assertTrue(members[0].mode & stat.S_IXUSR)
                self.assertEqual(members[0].mtime, 0)
            metadata = json.loads((first / "ferrite-9.9.9-x86_64-unknown-linux-gnu.metadata.json").read_text())
            self.assertEqual(metadata["version"], "9.9.9")
            self.assertEqual(metadata["features"], "rquickjs")

    def test_windows_target_uses_zip_and_exe_member(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary = root / "ferrite.exe"
            fake_binary(binary)
            output = root / "out"
            result = run_package(binary, "x86_64-pc-windows-msvc", output)
            self.assertEqual(result.returncode, 0, result.stderr)
            name = "ferrite-9.9.9-x86_64-pc-windows-msvc.zip"
            with zipfile.ZipFile(output / name) as archive:
                self.assertEqual(archive.namelist(), ["ferrite.exe"])
                self.assertEqual(archive.getinfo("ferrite.exe").date_time, (1980, 1, 1, 0, 0, 0))

    def test_existing_output_is_not_replaced_without_force(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary = root / "ferrite"
            fake_binary(binary)
            output = root / "out"
            self.assertEqual(run_package(binary, "linux-test", output).returncode, 0)
            artifact = output / "ferrite-9.9.9-linux-test.tar.gz"
            original_artifact = artifact.read_bytes()
            artifact.unlink()
            result = run_package(binary, "linux-test", output)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("already exists", result.stderr)
            self.assertFalse(artifact.exists(), "failed preflight must not publish a partial artifact")
            result = run_package(binary, "linux-test", output, "--force")
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(artifact.read_bytes(), original_artifact)

    def test_embedded_application_binary_is_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            binary = root / "ferrite"
            fake_binary(binary, payload_footer=True)
            result = run_package(binary, "linux-test", root / "out")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("embedded application payload", result.stderr)


if __name__ == "__main__":
    unittest.main()
