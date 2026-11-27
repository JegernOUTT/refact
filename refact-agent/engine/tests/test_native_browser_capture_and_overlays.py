import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading
import urllib.parse

from test_native_browser_smoke import Smoke, check_completion, require


MARKER = "... (truncated)"


def utf16_len(text):
    return len(text.encode("utf-16-le")) // 2


OPEN_TAG = '<p id="capture">'
SMALL_PREFIX = OPEN_TAG + "雪" + "a" * (100 - len(OPEN_TAG) - 1)
PREFIX = SMALL_PREFIX + "🐸"
PREFIX += "b" * (499 - utf16_len(PREFIX[len(OPEN_TAG):])) + "🐸"
PREFIX += "c" * (4999 - utf16_len(PREFIX))
FULL_HTML = PREFIX + "🐸tail</p>"
EXACT_OPEN_TAG = '<p id="exact">'
EXACT_HTML = EXACT_OPEN_TAG + "a" * (5000 - utf16_len(EXACT_OPEN_TAG + "🐸</p>")) + "🐸</p>"

OVERLAY_HTML = """<!doctype html><meta charset="utf-8">
<style>
.large { width: 80vw; height: 60vh; z-index: 5000; }
.fixed { position: fixed; inset: 0 auto auto 0; }
#overridden { position: static !important; }
#lower-z { z-index: 1000; }
#narrow { width: 45vw; }
#short { height: 20vh; }
</style>
<div id="cover" class="large fixed"></div>
<div id="inline" class="large" style="position:fixed;left:0;top:0"></div>
<div id="static" class="large"></div>
<div id="overridden" class="large" style="position:fixed"></div>
<div id="lower-z" class="large fixed"></div>
<div id="narrow" class="large fixed"></div>
<div id="short" class="large fixed"></div>
<button id="onetrust-accept-btn-handler" onclick="document.body.dataset.accepted='yes';this.remove()">Accept</button>
<div id="filler"></div>
<div id="late" class="large fixed"></div>
<script>document.querySelector('#filler').innerHTML = '<span></span><!---->'.repeat(2100);</script>
"""


class Fixture(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path == "/capture":
            html = '<!doctype html><meta charset="utf-8">' + FULL_HTML + EXACT_HTML
        elif self.path == "/overlays":
            html = OVERLAY_HTML
        else:
            self.send_error(404)
            return
        body = html.encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def run_step(runner, action, **fields):
    report = runner.call([{"action": action, **fields}])
    if "full_report" in report:
        report = runner.retrieve(report["full_report"])
        check_completion(report, 1)
    return report["steps"][0]


def check_capture(runner):
    html = run_step(runner, "get_html", locator={"by": "id", "value": "capture"})["data"]
    require(html == {"html": PREFIX + MARKER, "truncated": True, "max_chars": 5000,
                     "total_chars": utf16_len(FULL_HTML)}, "get_html split the pair or misreported truncation")
    exact = run_step(runner, "get_html", locator={"by": "id", "value": "exact"})["data"]
    require(exact == {"html": EXACT_HTML, "truncated": False}, "exactly 5000 UTF-16 units must not truncate")
    for limit, expected_prefix in ((0, ""), (101, SMALL_PREFIX), (102, SMALL_PREFIX + "🐸")):
        snap = run_step(runner, "dom_snapshot", selector="#capture", max_chars=limit)["data"]
        require(snap == {"ok": True, "html": expected_prefix + MARKER, "length": utf16_len(FULL_HTML),
                         "truncated": True, "max_chars": limit}, f"dom_snapshot cut incorrectly at {limit}")


def check_overlays(runner):
    def ensure_dom(removed, retained):
        runner.call([runner.oracle(
            f"{json.dumps(removed)}.every(id => !document.getElementById(id)) && "
            f"{json.dumps(retained)}.every(id => document.getElementById(id)) && "
            "document.body.dataset.accepted === 'yes'"
        )])

    never_remove = ["static", "overridden", "lower-z", "narrow", "short"]
    removed = ["onetrust-accept-btn-handler"]
    run_step(runner, "dismiss_overlays")
    ensure_dom(removed, ["cover", "inline", "late", *never_remove])
    result = run_step(runner, "dismiss_overlays", aggressive=True)
    require(result["summary"] == "Dismissed 2 overlay(s)", "expected both stylesheet and inline overlays")
    ensure_dom([*removed, "cover", "inline"], ["late", *never_remove])


def main():
    parser = argparse.ArgumentParser(description="Capture and overlay regressions against an isolated native worker")
    parser.add_argument("--url", required=True)
    parser.add_argument("--model", default="")
    parser.add_argument("--output-dir")
    args = parser.parse_args()
    parsed = urllib.parse.urlsplit(args.url)
    require(parsed.scheme == "http" and parsed.hostname in ("127.0.0.1", "localhost", "::1")
            and parsed.port not in (None, 8001), "provide explicit isolated loopback worker URL (not :8001)")
    runner = Smoke(args)
    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        base = f"http://127.0.0.1:{server.server_port}"
        try:
            for path, check in (("/capture", check_capture), ("/overlays", check_overlays)):
                tab = runner.open_owned(base + path)
                try:
                    check(runner)
                finally:
                    runner.close_owned(tab)
                print(f"{path}: passed")
        finally:
            server.shutdown()
            thread.join(timeout=2)
    print(f"Receipts: {runner.out}")


if __name__ == "__main__":
    main()
