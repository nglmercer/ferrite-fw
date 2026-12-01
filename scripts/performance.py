#!/usr/bin/env python3
"""Measure Ferrite performance smoke metrics against explicit budgets.

The fixture is generated deterministically and no packages or browsers are
installed. RSS is the observed peak of the CLI server process on Linux; short-lived
commands use GNU time where available and child-process accounting is reported
as unavailable rather than fabricated.
"""
import argparse
import base64
import concurrent.futures
import functools
import http.client
import json
import math
import os
from pathlib import Path
import secrets
import platform
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

ROOT = Path(__file__).resolve().parents[1]


def monotonic_ms():
    return time.monotonic() * 1000.0


def round_ms(value):
    return round(value, 3)


def read_rss_kib(pid):
    try:
        with open(f"/proc/{pid}/status", encoding="utf-8") as stream:
            for line in stream:
                if line.startswith("VmRSS:"):
                    return int(line.split()[1])
    except (FileNotFoundError, ProcessLookupError, PermissionError, ValueError):
        pass
    return None


class RssMonitor:
    def __init__(self, pid):
        self.pid = pid
        self.peak_kib = read_rss_kib(pid) or 0
        self.samples = 0
        self.available = self.peak_kib != 0
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def _run(self):
        while not self._stop.is_set():
            value = read_rss_kib(self.pid)
            if value is None:
                if self.samples == 0:
                    self.available = False
                return
            self.samples += 1
            self.available = True
            self.peak_kib = max(self.peak_kib, value)
            self._stop.wait(0.02)

    def close(self):
        self._stop.set()
        self._thread.join(timeout=1)

    def mib(self):
        self.close()
        if not self.available:
            return None
        return round(self.peak_kib / 1024.0, 3)


@functools.lru_cache(maxsize=1)
def gnu_time_binary():
    if os.name == "nt":
        return None
    binary = shutil.which("time")
    if not binary:
        return None
    try:
        probe = subprocess.run(
            [binary, "-f", "%M", "true"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=2,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    return binary if probe.returncode == 0 else None


def run_timed(command, timeout, cwd=None, measure_rss=True):
    time_binary = gnu_time_binary() if measure_rss else None
    observed_command = command
    if time_binary:
        observed_command = [
            time_binary,
            "-f",
            "__FERRITE_MAXRSS_KB__=%M",
            *command,
        ]
    started = monotonic_ms()
    process = subprocess.Popen(
        observed_command,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    monitor = RssMonitor(process.pid)
    try:
        output, _ = process.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        process.kill()
        output, _ = process.communicate()
        monitor.close()
        raise RuntimeError(f"timed out after {timeout}s: {' '.join(command)}\n{output[-2000:]}")
    elapsed = monotonic_ms() - started
    rss = None
    matched = re.search(r"^__FERRITE_MAXRSS_KB__=(\d+)$", output, re.MULTILINE)
    if matched:
        rss = round(int(matched.group(1)) / 1024.0, 3)
        output = re.sub(
            r"^__FERRITE_MAXRSS_KB__=\d+\n?", "", output, flags=re.MULTILINE
        )
    else:
        rss = monitor.mib()
    monitor.close()
    if process.returncode != 0:
        raise RuntimeError(
            f"command failed ({process.returncode}): {' '.join(command)}\n{output[-4000:]}"
        )
    return round_ms(elapsed), rss, output


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def fetch_text(port, path, timeout=0.5):
    with urllib.request.urlopen(
        f"http://127.0.0.1:{port}{path}", timeout=timeout
    ) as response:
        return response.status, response.read().decode("utf-8", errors="replace")


def wait_for_http(process, port, path, expected, timeout_ms, log_path, started=None):
    started = started if started is not None else monotonic_ms()
    deadline = started + timeout_ms
    last_error = "not attempted"
    while monotonic_ms() < deadline:
        if process.poll() is not None:
            log = log_path.read_text(errors="replace") if log_path.exists() else ""
            raise RuntimeError(f"server exited before readiness:\n{log[-4000:]}")
        try:
            status, body = fetch_text(port, path, timeout=0.4)
            if status == 200 and expected in body:
                return round_ms(monotonic_ms() - started), body
            last_error = f"status {status}, expected marker missing"
        except (OSError, urllib.error.URLError, http.client.HTTPException) as error:
            last_error = str(error)
        time.sleep(0.025)
    log = log_path.read_text(errors="replace") if log_path.exists() else ""
    raise RuntimeError(f"server readiness timed out: {last_error}\n{log[-2000:]}")


class ServerProcess:
    def __init__(self, command, cwd, log_path):
        self.log_path = log_path
        self._stream = log_path.open("w")
        self.started_ms = monotonic_ms()
        self.process = subprocess.Popen(
            command,
            cwd=cwd,
            stdout=self._stream,
            stderr=subprocess.STDOUT,
        )
        self.monitor = RssMonitor(self.process.pid)

    def stop(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=5)
        rss = self.monitor.mib()
        self._stream.close()
        return rss


class HmrWebSocket:
    def __init__(self, port=None, url=None):
        if url:
            parsed = urllib.parse.urlsplit(url)
            host = parsed.hostname or "127.0.0.1"
            port = parsed.port or 80
            path = parsed.path or "/"
            if parsed.query:
                path += "?" + parsed.query
        else:
            host = "127.0.0.1"
            path = "/@ferrite/hmr"
        self.socket = socket.create_connection((host, port), timeout=5)
        key = base64.b64encode(secrets.token_bytes(16)).decode("ascii")
        request = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self.socket.sendall(request.encode("ascii"))
        response = b""
        while b"\r\n\r\n" not in response:
            chunk = self.socket.recv(4096)
            if not chunk:
                raise RuntimeError("HMR WebSocket closed during handshake")
            response += chunk
            if len(response) > 16384:
                raise RuntimeError("HMR WebSocket handshake exceeded 16 KiB")
        status = response.split(b"\r\n", 1)[0]
        if b" 101" not in status:
            raise RuntimeError(f"HMR WebSocket handshake failed: {status.decode(errors='replace')}")
        self.buffer = response.split(b"\r\n\r\n", 1)[1]

    def read_exact(self, count):
        data = self.buffer[:count]
        self.buffer = self.buffer[len(data):]
        while len(data) < count:
            chunk = self.socket.recv(count - len(data))
            if not chunk:
                raise RuntimeError("HMR WebSocket closed")
            data += chunk
        return data

    def send_text(self, payload):
        data = payload.encode("utf-8")
        mask = secrets.token_bytes(4)
        length = len(data)
        if length < 126:
            header = bytes((0x81, 0x80 | length))
        elif length < 65536:
            header = bytes((0x81, 0x80 | 126)) + length.to_bytes(2, "big")
        else:
            header = bytes((0x81, 0x80 | 127)) + length.to_bytes(8, "big")
        masked = bytes(byte ^ mask[index % 4] for index, byte in enumerate(data))
        self.socket.sendall(header + mask + masked)

    def send_pong(self, payload):
        if len(payload) > 125:
            payload = payload[:125]
        mask = secrets.token_bytes(4)
        header = bytes((0x8A, 0x80 | len(payload)))
        masked = bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload))
        self.socket.sendall(header + mask + masked)

    def read_message(self, timeout=10):
        self.socket.settimeout(timeout)
        fragments = []
        while True:
            header = self.read_exact(2)
            final = bool(header[0] & 0x80)
            opcode = header[0] & 0x0F
            masked = bool(header[1] & 0x80)
            length = header[1] & 0x7F
            if length == 126:
                length = int.from_bytes(self.read_exact(2), "big")
            elif length == 127:
                length = int.from_bytes(self.read_exact(8), "big")
            if length > 2 * 1024 * 1024:
                raise RuntimeError("HMR WebSocket message exceeded 2 MiB")
            mask = self.read_exact(4) if masked else None
            payload = bytearray(self.read_exact(length))
            if mask:
                for index in range(length):
                    payload[index] ^= mask[index % 4]
            if opcode in (0x0, 0x1):
                fragments.append(bytes(payload))
                if final:
                    return b"".join(fragments).decode("utf-8", errors="replace")
            elif opcode == 0x8:
                raise RuntimeError("HMR WebSocket sent a close frame")
            elif opcode == 0x9:
                self.send_pong(bytes(payload))

    def close(self):
        try:
            self.socket.close()
        except OSError:
            pass


def chromium_binary():
    configured = os.environ.get("FERRITE_PERF_BROWSER") or os.environ.get("FERRITE_CHROMIUM_PATH") or os.environ.get("CHROME_PATH")
    if configured and Path(configured).is_file():
        return configured
    for name in ("google-chrome", "chromium", "chromium-browser", "chrome"):
        binary = shutil.which(name)
        if binary:
            return binary
    candidates = [
        Path.home() / ".local/bin/google-chrome",
        Path("/usr/bin/google-chrome"),
        Path("/usr/bin/chromium"),
        Path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
    ]
    for candidate in candidates:
        if candidate.is_file():
            return str(candidate)
    return None


class CdpConnection:
    def __init__(self, websocket_url):
        self.websocket = HmrWebSocket(url=websocket_url)
        self.next_id = 0

    def call(self, method, params=None, timeout=5):
        self.next_id += 1
        command_id = self.next_id
        self.websocket.send_text(json.dumps({"id": command_id, "method": method, "params": params or {}}))
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            message = json.loads(self.websocket.read_message(timeout=max(deadline - time.monotonic(), 0.1)))
            if message.get("id") != command_id:
                continue
            if "error" in message:
                raise RuntimeError(f"CDP {method} failed: {message['error']}")
            return message.get("result", {})
        raise RuntimeError(f"CDP {method} timed out")

    def evaluate(self, expression):
        result = self.call(
            "Runtime.evaluate",
            {"expression": expression, "returnByValue": True, "awaitPromise": True},
        )
        if "exceptionDetails" in result:
            raise RuntimeError(f"CDP evaluation failed: {result['exceptionDetails']}")
        return result.get("result", {}).get("value")

    def close(self):
        self.websocket.close()


def start_chromium_cdp(url, temporary):
    binary = chromium_binary()
    if not binary:
        raise RuntimeError("Chromium/Chrome is required for browser HMR latency measurement")
    port = free_port()
    profile = temporary / "chrome-profile"
    command = [
        binary,
        "--headless=new",
        "--no-sandbox",
        "--disable-gpu",
        "--disable-dev-shm-usage",
        "--no-first-run",
        "--no-default-browser-check",
        f"--remote-debugging-port={port}",
        f"--user-data-dir={profile}",
        url,
    ]
    process = subprocess.Popen(command, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    deadline = time.monotonic() + 10
    target = None
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError("Chromium exited before exposing CDP")
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/json/list", timeout=0.3) as response:
                targets = json.loads(response.read().decode("utf-8"))
            target = next((item for item in targets if item.get("type") == "page"), None)
            if target and target.get("webSocketDebuggerUrl"):
                break
        except (OSError, urllib.error.URLError, json.JSONDecodeError):
            pass
        time.sleep(0.05)
    if not target:
        process.kill()
        process.wait(timeout=5)
        raise RuntimeError("Chromium did not expose a page CDP target")
    return process, CdpConnection(target["webSocketDebuggerUrl"])


def wait_for_cdp_text(cdp, expected, timeout_ms):
    deadline = monotonic_ms() + timeout_ms
    expression = "document.getElementById('perf-root') && document.getElementById('perf-root').textContent"
    while monotonic_ms() < deadline:
        try:
            value = cdp.evaluate(expression)
        except RuntimeError:
            value = None
        if value == expected:
            return round_ms(monotonic_ms() - (deadline - timeout_ms))
        time.sleep(0.02)
    raise RuntimeError(f"browser did not apply marker {expected}")


def write_fixture(root, modules):
    src = root / "src"
    src.mkdir(parents=True)
    (root / "index.html").write_text(
        "<html><body><!--ssr-outlet--><div id=\"perf-root\">loading</div><script type=\"module\" src=\"/src/main.ts\"></script></body></html>\n"
    )
    (root / "ferrite.toml").write_text(
        '[ssr]\nentry="src/entry-server.ts"\nstreaming=true\n[runtime]\nbackend="rquickjs"\n'
    )
    (src / "style.css").write_text("body { color: rgb(20, 20, 20); }\n")
    for index in range(modules):
        if index + 1 < modules:
            content = (
                f"import {{ value{index + 1} }} from './mod{index + 1:02}.ts';\n"
                f"export const value{index}: string = `m{index}-${{value{index + 1}}}`;\n"
            )
        else:
            content = f"export const value{index}: string = 'end';\n"
        (src / f"mod{index:02}.ts").write_text(content)
    (src / "main.ts").write_text(
        "import './style.css';\n"
        "import { value0 } from './mod00.ts';\n"
        "export const marker: string = 'PERF_MARKER_INITIAL';\n"
        "const root = document.getElementById('perf-root');\n"
        "if (root) root.textContent = marker;\n"
        "console.log(marker, value0);\n"
    )
    (src / "entry-server.ts").write_text(
        "export function render(url: string, request: any) {\n"
        "  const padding = 'x'.repeat(16384);\n"
        "  return { body: new ReadableStream({ start(controller) {\n"
        "    controller.enqueue(`<h1>perf ${request.method} ${url}</h1>`);\n"
        "    for (let index = 0; index < 8; index++) controller.enqueue(`<span>${index}${padding}</span>`);\n"
        "    controller.close();\n"
        "  } }), status: 200, headers: [['x-perf-ssr','yes']] };\n"
        "}\n"
    )


def percentile(values, fraction):
    if not values:
        return None
    ordered = sorted(values)
    index = min(len(ordered) - 1, math.ceil(len(ordered) * fraction) - 1)
    return ordered[index]


def measure_ssr_concurrency(port, total, workers):
    per_worker = total // workers
    remainder = total % workers
    started = monotonic_ms()

    def worker(index):
        count = per_worker + (1 if index < remainder else 0)
        connection = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        latencies = []
        errors = []
        try:
            for _ in range(count):
                request_started = monotonic_ms()
                try:
                    connection.request("GET", "/")
                    response = connection.getresponse()
                    body = response.read().decode("utf-8", errors="replace")
                    if response.status != 200 or "perf GET /" not in body:
                        errors.append(f"status {response.status}")
                    latencies.append(monotonic_ms() - request_started)
                except (OSError, http.client.HTTPException) as error:
                    errors.append(str(error))
        finally:
            connection.close()
        return latencies, errors

    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        results = list(pool.map(worker, range(workers)))
    wall_ms = monotonic_ms() - started
    latencies = [value for latencies, _ in results for value in latencies]
    errors = [error for _, errors in results for error in errors]
    successful = total - len(errors)
    return {
        "requests": total,
        "workers": workers,
        "successful": successful,
        "errors": len(errors),
        "wall_ms": round_ms(wall_ms),
        "throughput_rps": round(successful / max(wall_ms / 1000.0, 0.000001), 3),
        "mean_ms": round_ms(statistics.fmean(latencies)) if latencies else None,
        "p95_ms": round_ms(percentile(latencies, 0.95)) if latencies else None,
        "max_ms": round_ms(max(latencies)) if latencies else None,
        "error_sample": errors[:3],
    }


def metric(metrics, path, value):
    target = metrics
    parts = path.split(".")
    for part in parts[:-1]:
        target = target.setdefault(part, {})
    target[parts[-1]] = value


def lookup(metrics, path):
    target = metrics
    for part in path.split("."):
        if not isinstance(target, dict) or part not in target:
            return None
        target = target[part]
    return target


def evaluate_budgets(metrics, budgets):
    results = {}
    failed = []
    for path, rule in budgets.get("metrics", {}).items():
        value = lookup(metrics, path)
        result = {"value": value}
        if value is None:
            result["status"] = "failed"
            result["reason"] = "metric unavailable"
        elif "maximum" in rule and value > rule["maximum"]:
            result["status"] = "failed"
            result["reason"] = f"above maximum {rule['maximum']}"
        elif "minimum" in rule and value < rule["minimum"]:
            result["status"] = "failed"
            result["reason"] = f"below minimum {rule['minimum']}"
        else:
            result["status"] = "passed"
        result.update({key: rule[key] for key in ("maximum", "minimum") if key in rule})
        results[path] = result
        if result["status"] != "passed":
            failed.append(path)
    return {"status": "failed" if failed else "passed", "failed": failed, "results": results}


def measure(args):
    cli = Path(args.cli).resolve()
    if not cli.is_file():
        raise RuntimeError(f"Ferrite CLI missing: {cli}")
    metrics = {}
    with tempfile.TemporaryDirectory(prefix="ferrite-performance-") as temporary:
        temporary = Path(temporary)
        project = temporary / "fixture"
        project.mkdir()
        write_fixture(project, args.modules)

        first, _, version_output = run_timed([str(cli), "--version"], timeout=10, measure_rss=False)
        metric(metrics, "cli.startup_first_ms", first)
        warm = []
        for _ in range(args.iterations):
            elapsed, _, _ = run_timed([str(cli), "--version"], timeout=10, measure_rss=False)
            warm.append(elapsed)
        metric(metrics, "cli.startup_warm_median_ms", round_ms(statistics.median(warm)))

        transform_out = temporary / "transform.js"
        transform_command = [
            str(cli),
            "transform",
            str(project / "src/main.ts"),
            "--root",
            str(project),
            "--out",
            str(transform_out),
            "--log-level",
            "error",
        ]
        cold, cold_rss, _ = run_timed(transform_command, timeout=30)
        metric(metrics, "transform.cold_ms", cold)
        metric(metrics, "transform.cold_max_rss_mib", cold_rss)
        warm = []
        warm_rss = []
        for _ in range(args.iterations):
            elapsed, rss, _ = run_timed(transform_command, timeout=30)
            warm.append(elapsed)
            if rss is not None:
                warm_rss.append(rss)
        metric(metrics, "transform.warm_median_ms", round_ms(statistics.median(warm)))
        metric(metrics, "transform.warm_max_rss_mib", max(warm_rss) if warm_rss else None)

        dev_port = free_port()
        dev_log = temporary / "dev.log"
        dev = ServerProcess(
            [
                str(cli),
                "dev",
                str(project),
                "--host",
                "127.0.0.1",
                "--port",
                str(dev_port),
                "--log-level",
                "error",
            ],
            cwd=project,
            log_path=dev_log,
        )
        try:
            startup, _ = wait_for_http(
                dev.process, dev_port, "/", "/src/main.ts", args.timeout * 1000, dev_log, dev.started_ms
            )
            metric(metrics, "dev.startup_ms", startup)
            metric(metrics, "dev.startup_cold_ms", startup)
            fetch_text(dev_port, "/src/main.ts")
            browser_process = None
            cdp = None
            websocket = HmrWebSocket(dev_port)
            try:
                browser_process, cdp = start_chromium_cdp(
                    f"http://127.0.0.1:{dev_port}/", temporary
                )
                wait_for_cdp_text(cdp, "PERF_MARKER_INITIAL", 10000)
                hello = websocket.read_message(timeout=5)
                if "connected" not in hello:
                    raise RuntimeError(f"unexpected HMR handshake message: {hello}")
                marker = f"PERF_MARKER_{int(time.time() * 1000)}"
                main = project / "src/main.ts"
                def invalidation_probe():
                    deadline = hmr_started + min(args.timeout * 1000, 10000)
                    while monotonic_ms() < deadline:
                        try:
                            _, body = fetch_text(dev_port, "/src/main.ts", timeout=0.5)
                            if marker in body:
                                return round_ms(monotonic_ms() - hmr_started)
                        except (OSError, urllib.error.URLError, http.client.HTTPException):
                            pass
                        time.sleep(0.02)
                    raise RuntimeError("dev server did not invalidate the edited module")

                def browser_probe():
                    deadline = hmr_started + min(args.timeout * 1000, 10000)
                    while monotonic_ms() < deadline:
                        try:
                            value = cdp.evaluate(
                                "document.getElementById('perf-root') && document.getElementById('perf-root').textContent"
                            )
                        except RuntimeError:
                            value = None
                        if value == marker:
                            return round_ms(monotonic_ms() - hmr_started)
                        time.sleep(0.02)
                    raise RuntimeError("browser did not apply the HMR update")

                hmr_started = monotonic_ms()
                main.write_text(main.read_text().replace("PERF_MARKER_INITIAL", marker))
                with concurrent.futures.ThreadPoolExecutor(max_workers=2) as probes:
                    browser_future = probes.submit(browser_probe)
                    message = websocket.read_message(timeout=min(args.timeout, 10))
                    if "update" not in message and "full-reload" not in message:
                        raise RuntimeError(f"unexpected HMR change message: {message}")
                    metric(metrics, "dev.hmr_update_ms", round_ms(monotonic_ms() - hmr_started))
                    # Probe post-notification availability only. Fetching before the
                    # watcher notification would compile the edit artificially and
                    # hide the real notification/browser latency.
                    invalidation_future = probes.submit(invalidation_probe)
                    metric(metrics, "dev.hmr_invalidation_ms", invalidation_future.result())
                    metric(metrics, "dev.hmr_browser_update_ms", browser_future.result())
            finally:
                websocket.close()
                if cdp:
                    cdp.close()
                if browser_process:
                    browser_process.terminate()
                    try:
                        browser_process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        browser_process.kill()
                        browser_process.wait(timeout=5)
        finally:
            dev_rss = dev.stop()
        metric(metrics, "dev.max_rss_mib", dev_rss)

        build_command = [str(cli), "build", str(project), "--log-level", "error"]
        cold, cold_rss, _ = run_timed(build_command, timeout=args.timeout)
        metric(metrics, "build.cold_ms", cold)
        metric(metrics, "build.cold_max_rss_mib", cold_rss)
        warm, warm_rss, _ = run_timed(build_command, timeout=args.timeout)
        metric(metrics, "build.warm_ms", warm)
        metric(metrics, "build.warm_max_rss_mib", warm_rss)

        preview_port = free_port()
        preview_log = temporary / "preview.log"
        preview = ServerProcess(
            [
                str(cli),
                "preview",
                str(project),
                "--port",
                str(preview_port),
                "--log-level",
                "error",
            ],
            cwd=project,
            log_path=preview_log,
        )
        try:
            startup, _ = wait_for_http(
                preview.process,
                preview_port,
                "/",
                "perf GET /",
                args.timeout * 1000,
                preview_log,
            )
            metric(metrics, "preview.startup_ms", startup)
            concurrency = measure_ssr_concurrency(preview_port, args.requests, args.concurrency)
            metrics["ssr"] = concurrency
        finally:
            preview_rss = preview.stop()
        metric(metrics, "preview.max_rss_mib", preview_rss)
        metric(metrics, "ssr.streaming_max_rss_mib", preview_rss)

    return metrics, version_output.strip()


def hardware_metadata(cli, version):
    return {
        "os": platform.platform(),
        "machine": platform.machine(),
        "processor": platform.processor(),
        "cpu_count": os.cpu_count(),
        "python": platform.python_version(),
        "cli_path": str(cli),
        "cli_bytes": cli.stat().st_size,
        "cli_version": version,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cli", default=os.environ.get("FERRITE_RELEASE_CLI_PATH") or os.environ.get("FERRITE_CLI_PATH", str(ROOT / "target/debug/ferrite")))
    parser.add_argument("--report", type=Path, default=ROOT / ".ferrite/performance/report.json")
    parser.add_argument("--budgets", type=Path, default=ROOT / "scripts/performance-budgets.json")
    parser.add_argument("--no-enforce", action="store_true")
    parser.add_argument("--iterations", type=int, default=5)
    parser.add_argument("--modules", type=int, default=24)
    parser.add_argument("--requests", type=int, default=64)
    parser.add_argument("--concurrency", type=int, default=8)
    parser.add_argument("--timeout", type=int, default=60)
    args = parser.parse_args()
    if args.iterations <= 0 or args.modules <= 1 or args.requests <= 0 or args.concurrency <= 0:
        parser.error("iterations/modules/requests/concurrency must be positive; modules must exceed one")
    if args.concurrency > args.requests:
        parser.error("concurrency must not exceed requests")
    started_at = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    try:
        metrics, version = measure(args)
        report = {
            "schema": 1,
            "status": "measured",
            "started_at": started_at,
            "fixture": {
                "modules": args.modules,
                "requests": args.requests,
                "concurrency": args.concurrency,
                "iterations": args.iterations,
            },
            "environment": hardware_metadata(Path(args.cli).resolve(), version),
            "metrics": metrics,
        }
        failed = False
        if not args.no_enforce:
            if not args.budgets.is_file():
                raise RuntimeError(f"performance budgets missing: {args.budgets}")
            budgets = json.loads(args.budgets.read_text())
            evaluation = evaluate_budgets(metrics, budgets)
            report["budgets"] = evaluation
            failed = evaluation["status"] != "passed"
            report["status"] = evaluation["status"]
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(report, indent=2) + "\n")
        print(json.dumps({"status": report["status"], "report": str(args.report)}, indent=2))
        return 1 if failed else 0
    except (RuntimeError, subprocess.SubprocessError, OSError, json.JSONDecodeError) as error:
        print(f"performance: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
