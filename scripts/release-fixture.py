"""Local Lanori release/announcement HTTP fixture. Bind only to loopback."""
import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import runpy
import threading
import time


feed = runpy.run_path(str(Path(__file__).with_name("release-feed.py")))
MAX_CHUNK = 256 * 1024


def render(program, private, message, invalid=False):
    payload = json.dumps(message, ensure_ascii=False, separators=(",", ":")).encode()
    envelope = feed["sign"](program, private, payload)
    if invalid:
        signed = json.loads(envelope)
        signed["signature"] = "0" * 128
        return json.dumps(signed).encode()
    return envelope


def serve(root, openssl):
    key = root / "test-private.pem"
    if not key.exists():
        feed["openssl"](openssl, "genpkey", "-algorithm", "ED25519", "-out", key)
    event_lock = threading.Lock()

    def record(request, **details):
        with event_lock, (root / "http.jsonl").open("a", encoding="utf-8") as log:
            log.write(json.dumps({"at": time.time(), "request": request, **details}) + "\n")

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            try:
                scenario = json.loads((root / "case.json").read_text(encoding="utf-8-sig"))
                name = self.path
                record(name, scenario=scenario)
                if name in ("/update.json", "/announcements.json"):
                    raw = render_feed(name, scenario, self.server.server_port)
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self.wfile.write(raw)
                elif name == "/candidate.exe":
                    download(self, scenario)
                else:
                    self.send_error(404)
            except (BrokenPipeError, ConnectionResetError):
                record(self.path, state="client_closed")

        def log_message(self, *_args):
            pass

    def render_feed(name, scenario, port):
        now = int(time.time())
        if name == "/update.json":
            mode = scenario.get("update", "none")
            update = None
            if mode != "none":
                candidate = root / scenario.get("file", "new.exe")
                if candidate.parent != root:
                    raise ValueError("invalid fixture file")
                with candidate.open("rb") as binary:
                    digest = hashlib.file_digest(binary, "sha256").hexdigest()
                update = {
                    "version": "0.4.5" if mode == "downgrade" else scenario.get("version", "0.4.6-fix3"),
                    "level": scenario.get("level", "normal"),
                    "platform": "linux-x64" if mode == "platform" else "windows-x64",
                    "min_windows_build": 10240,
                    "notes": "独立环境签名更新验证\n测试通过前请勿复制此版本到正式目录",
                    "download": f"http://127.0.0.1:{port}/candidate.exe",
                    "size": candidate.stat().st_size + (1 if mode == "length" else 0),
                    "sha256": "0" * 64 if mode == "sha" else digest,
                    "published_at": now,
                }
            message = dict(kind="update", schema=1, update=update)
            if mode == "unsigned":
                return json.dumps(message).encode()
            return render(openssl, key, message, mode == "bad-signature")
        mode = scenario.get("notices", "none")
        notices = []
        if mode != "none":
            def notice(name, level, start=-120, end=3600, **extra):
                return dict(id=f"acceptance-{name}", title=f"{name}公告", level=level,
                            body="独立环境公告。请确认按钮锁定六秒。\n重启后检查已读状态。",
                            starts_at=now + start, expires_at=now + end, **extra)
            notices = [
                notice("普通", "normal"), notice("重要", "important"), notice("安全", "security"),
                notice("过期", "normal", end=-1),
                notice("未来版本", "normal", min_version="99.0.0"),
            ]
            for item, stable_id in zip(notices, ("normal", "important", "security", "expired", "future")):
                item["id"] = f"acceptance-{stable_id}"
            notices.append(notices[0])
        return render(openssl, key, dict(kind="announcements", schema=1, announcements=notices), mode == "bad-signature")

    def download(handler, scenario):
        mode = scenario.get("update", "none")
        candidate = root / scenario.get("file", "new.exe")
        if candidate.parent != root:
            raise ValueError("invalid fixture file")
        handler.send_response(200)
        handler.send_header("Content-Type", "application/octet-stream")
        handler.send_header("Content-Length", str(candidate.stat().st_size))
        handler.end_headers()
        with candidate.open("rb") as binary:
            if mode == "interrupted":
                handler.wfile.write(binary.read(MAX_CHUNK))
                record("/candidate.exe", state="interrupted")
                return
            while chunk := binary.read(MAX_CHUNK):
                handler.wfile.write(chunk)
                time.sleep(0.035)
        record("/candidate.exe", state="complete")

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        (root / "server.json").write_text(json.dumps(dict(
            origin=f"http://127.0.0.1:{server.server_port}/",
            public_key=feed["public_key"](openssl, key),
        )), encoding="utf-8")
        server.serve_forever()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--openssl", default="openssl")
    args = parser.parse_args()
    if json.loads((args.root / "owner.json").read_text(encoding="utf-8-sig")).get("purpose") != "release-ui-20261204":
        parser.error("use a marked Lanori test directory")
    serve(args.root, args.openssl)
