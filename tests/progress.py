#!/usr/bin/env python3
"""Real HTTP crawler expiry/recovery; local public fixtures and wall-clock time."""
import argparse
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def free_port(udp=False):
    while True:
        with socket.socket() as tcp:
            tcp.bind(("127.0.0.1", 0))
            port = tcp.getsockname()[1]
            if udp:
                with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
                    try:
                        probe.bind(("127.0.0.1", port))
                    except OSError:
                        continue
            return port


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    manifest = dict(chain="testnet", protocol="tondi-native", genesis="11" * 32,
                    network="22" * 32, addressPrefix="tonditest")
    progress = [1]

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            assert self.path == "/v1/status"
            data = json.dumps(dict(manifest, chainTrusted=True,
                                   certifiedThrough=str(progress[0]), head="33" * 32,
                                   committee=dict(members=[]))).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def log_message(self, *_):
            pass

    node = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=node.serve_forever, daemon=True)
    thread.start()
    manifest["rpcUrl"] = f"http://127.0.0.1:{node.server_port}"
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    process = None
    try:
        with tempfile.TemporaryDirectory(prefix="tondi-discovery-") as temporary:
            directory = Path(temporary)
            path = directory / "bootstrap.json"
            path.write_text(json.dumps(manifest))
            http_port, dns_port = free_port(), free_port(udp=True)
            while dns_port == http_port:
                dns_port = free_port(udp=True)
            with (directory / "seeder.log").open("w") as log:
                process = subprocess.Popen([
                    str(args.binary.resolve()), "--manifest", str(path),
                    "--http-listen", f"127.0.0.1:{http_port}",
                    "--dns-listen", f"127.0.0.1:{dns_port}", "--allow-private",
                ], stdout=log, stderr=subprocess.STDOUT,
                    env=os.environ | {"NO_PROXY": "127.0.0.1,localhost",
                                      "no_proxy": "127.0.0.1,localhost"})

                def peers():
                    if process.poll() is not None:
                        raise AssertionError((directory / "seeder.log").read_text())
                    with opener.open(f"http://127.0.0.1:{http_port}/v1/peers", timeout=4) as response:
                        result = json.load(response)
                    assert result["genesis"] == manifest["genesis"]
                    assert result["network"] == manifest["network"]
                    return result["peers"]

                def wait_for(predicate, seconds=30):
                    deadline = time.monotonic() + seconds
                    while time.monotonic() < deadline:
                        try:
                            if predicate(peers()):
                                return
                        except (ConnectionError, urllib.error.URLError):
                            pass
                        time.sleep(.25)
                    raise AssertionError("Discovery did not reach the expected state")

                wait_for(lambda rows: len(rows) == 1 and rows[0]["certifiedThrough"] == "1")
                print("PASS initial pinned, trusted certified prefix", flush=True)
                # Keep the endpoint responsive while its consensus prefix stops.
                # A real clock is essential: re-advertising was caused by poll state loss.
                until = time.monotonic() + 70
                while time.monotonic() < until:
                    time.sleep(1)
                wait_for(lambda rows: not rows)
                for _ in range(12):
                    assert not peers(), "A stopped prefix was falsely advertised as fresh again"
                    time.sleep(1)
                print("PASS stopped prefix remains unpublished across later polls", flush=True)
                progress[0] = 2
                wait_for(lambda rows: len(rows) == 1 and rows[0]["certifiedThrough"] == "2")
                print("PASS real certified advancement restores discovery", flush=True)
    finally:
        if process is not None and process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        node.shutdown()
        node.server_close()


if __name__ == "__main__":
    main()
