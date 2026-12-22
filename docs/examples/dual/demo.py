"""Run the native TCP and UDP demo with the matching rfrpc and rfrps binaries from a release archive or source build."""
import argparse
from contextlib import ExitStack, contextmanager
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import shutil
import socket
import socketserver
import subprocess
import tempfile
import threading
import time

HERE = Path(__file__).resolve().parent
HOST = "127.0.0.1"


class Web(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(self.server.message)

    def log_request(self, code="-", size="-"):
        print(f"Backend: HTTP {code}", flush=True)


class Echo(socketserver.BaseRequestHandler):
    def handle(self):
        data, sock = self.request
        sock.sendto(data, self.client_address)


@contextmanager
def backend(server):
    with server:
        worker = threading.Thread(target=server.serve_forever, args=(0.1,))
        worker.start()
        try:
            yield
        finally:
            server.shutdown()
            worker.join()


@contextmanager
def running(args, folder):
    process = subprocess.Popen(args, cwd=folder, stdin=subprocess.DEVNULL)
    try:
        yield process
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=8)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


def check_http(port, expected):
    connection = HTTPConnection(HOST, port, timeout=5)
    try:
        connection.request("GET", "/")
        response = connection.getresponse()
        if response.status != 200 or response.read() != expected:
            raise RuntimeError(f"Unexpected HTTP response on port {port}")
    finally:
        connection.close()


def demo(folder, binaries):
    def binary(name):
        path = binaries / (name + ".exe" if os.name == "nt" else name)
        if not path.is_file():
            raise SystemExit(f"Missing {path}. Point --bin-dir at the directory containing both rfrpc and rfrps.")
        return path

    gateway, client = binary("rfrps"), binary("rfrpc")
    # Print the selected executables' actual versions before starting either service.
    for program in (gateway, client):
        subprocess.run([program, "--version"], cwd=folder, check=True, timeout=10)
    # A private management endpoint keeps the demo separate from existing gateways.
    endpoint = (r"\\.\pipe\rfrp-demo-" + secrets.token_hex(8) if os.name == "nt"
                else str(folder / "admin.sock"))
    ipc = ["--admin-socket", endpoint]
    for name in ("gateway.toml", "client.toml"):
        shutil.copyfile(HERE / name, folder / name)
    key = folder / "office.key"
    with key.open("x", encoding="ascii") as out:
        key.chmod(0o600)
        out.write(secrets.token_urlsafe(32))

    def run(*args):
        return subprocess.run(args, cwd=folder, check=True, timeout=10)

    def wait_for_mapping_state(expected, *processes):
        deadline = time.monotonic() + 15
        while True:
            if any(p.poll() is not None for p in processes):
                raise RuntimeError("An endpoint stopped. Check the log above.")
            status = subprocess.run([gateway, "proxy", "-u", "office", "-j", *ipc],
                                    cwd=folder, capture_output=True, timeout=5)
            if status.returncode == 0:
                rows = json.loads(status.stdout)["data"]["items"]
                if {(row["type"], row["port"]) for row in rows} == expected:
                    return
            if time.monotonic() >= deadline:
                detail = status.stderr.decode(errors="replace").strip()
                raise RuntimeError(detail or f"Timed out waiting for mappings {sorted(expected)}")
            time.sleep(0.1)

    run(gateway, "verify", "-c", "gateway.toml")
    run(client, "verify", "-c", "client.toml")
    with ExitStack() as stack:
        web = ThreadingHTTPServer((HOST, 8080), Web)
        web.message = secrets.token_hex(16).encode("ascii")
        stack.enter_context(backend(web))
        stack.enter_context(backend(socketserver.UDPServer((HOST, 8080), Echo)))
        server = stack.enter_context(running([gateway, "-c", "gateway.toml", *ipc], folder))
        wait_for_mapping_state(set(), server)
        agent = stack.enter_context(running([client, "-c", "client.toml"], folder))
        original = {("tcp", 6000), ("udp", 6000)}
        wait_for_mapping_state(original, server, agent)

        run(gateway, "ts", *ipc)
        run(client, "-c", "client.toml", "st", "-n", "web")
        check_http(6000, web.message)
        print("TCP 6000 -> 8080: HTTP response verified", flush=True)
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as udp:
            udp.settimeout(5)
            udp.connect((HOST, 6000))
            payload = secrets.token_bytes(97)
            udp.send(payload)
            if udp.recv(65535) != payload:
                raise RuntimeError("UDP payload mismatch")
        print("UDP 6000 -> 8080: datagram verified", flush=True)
        run(gateway, "udp", "6000", *ipc)

        # The Store starts empty. Each successful write advances its revision.
        run(client, "store", "add", "extra", "6001:8080", "--if-revision", "0", "-c", "client.toml")
        wait_for_mapping_state(original | {("tcp", 6001)}, server, agent)
        check_http(6001, web.message)
        run(client, "store", "rm", "extra", "--if-revision", "1", "-c", "client.toml")
        wait_for_mapping_state(original, server, agent)
        check_http(6000, web.message)
        print("Store: TCP 6001 added and removed, original mappings intact", flush=True)
        # All replies have arrived. UDP source associations do not need draining.
        run(client, "stop", "-c", "client.toml")
        if agent.wait(timeout=8) != 0:
            raise RuntimeError("Client shutdown failed")
        wait_for_mapping_state(set(), server)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, required=True,
                        help="Use . in the extracted release directory or target/release in a source checkout")
    args = parser.parse_args()
    try:
        with tempfile.TemporaryDirectory(prefix="rfrp-demo-") as tmp:
            demo(Path(tmp), args.bin_dir.resolve())
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        raise SystemExit(f"Demo failed: {error}. Check the binaries and local ports 7443, 6000, 6001 and 8080.") from error
    print("Demo complete. Temporary credentials and mappings removed.")
