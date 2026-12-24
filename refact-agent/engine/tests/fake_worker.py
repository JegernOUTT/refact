#!/usr/bin/env python3
import argparse
import hashlib
import json
import queue
import uuid
import os
import signal
import socketserver
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib import request


class WorkerHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/v1/event-bus":
            self.send_event_bus()
            return
        if self.path.startswith("/v1/echo"):
            self.send_echo(b"")
            return
        if self.path == "/v1/acp":
            self.send_json({"version": 1, "features": ["prompt_outcome"]})
            return
        if self.path == "/v1/sse":
            self.send_sse()
            return
        if self.path == "/v1/slow":
            time.sleep(2)
            self.send_json({"ok": True})
            return
        self.send_response(404)
        self.end_headers()

    def do_POST(self):
        if self.path == "/v1/event-bus/control":
            self.control_event_bus()
            return
        if self.path == "/v1/lost":
            self.rfile.read(int(self.headers.get("content-length", "0") or "0"))
            with open(os.environ["FAKE_WORKER_LOST_REQUESTS"], "a") as received:
                received.write(self.command + " " + self.path + "\n")
            self.close_connection = True
            return
        if self.path == "/v1/graceful-shutdown":
            graceful_delay = float(os.environ.get("FAKE_WORKER_GRACEFUL_DELAY", "0") or "0")
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"success":true}')

            def shutdown():
                if graceful_delay > 0:
                    time.sleep(graceful_delay)
                if self.server.lsp_server:
                    self.server.lsp_server.shutdown()
                self.server.shutdown()

            threading.Thread(target=shutdown, daemon=True).start()
            return
        if self.path.startswith("/v1/echo"):
            length = int(self.headers.get("content-length", "0") or "0")
            self.send_echo(self.rfile.read(length))
            return
        if self.path == "/v1/hooks/fire":
            length = int(self.headers.get("content-length", "0") or "0")
            self.send_echo(self.rfile.read(length))
            return
        if self.path.startswith("/v1/scheduler/cron"):
            length = int(self.headers.get("content-length", "0") or "0")
            self.send_echo(self.rfile.read(length))
            return
        if self.path == "/v1/chats":
            import uuid

            length = int(self.headers.get("content-length", "0") or "0")
            request = json.loads(self.rfile.read(length))
            self.send_json({
                "status": "created",
                "chat_id": str(uuid.uuid4()),
                "settings_revision": "00000000000000000000000000000001.0000000000000000",
                "client_request_id": request["client_request_id"],
            })
            return
        if self.path.startswith("/v1/chats/") and self.path.endswith("/commands"):
            self.handle_chat_command()
            return
        self.send_response(404)
        self.end_headers()

    def do_PATCH(self):
        if self.path.startswith("/v1/scheduler/cron"):
            length = int(self.headers.get("content-length", "0") or "0")
            self.send_echo(self.rfile.read(length))
            return
        self.send_response(404)
        self.end_headers()

    def do_DELETE(self):
        if self.path.startswith("/v1/scheduler/cron"):
            length = int(self.headers.get("content-length", "0") or "0")
            self.send_echo(self.rfile.read(length))
            return
        self.send_response(404)
        self.end_headers()

    def send_echo(self, body):
        headers = {key.lower(): value for key, value in self.headers.items()}
        payload = {
            "method": self.command,
            "path": self.path,
            "headers": headers,
            "body_len": len(body),
            "body_text": body.decode("utf-8", "replace") if len(body) <= 8192 else None,
        }
        self.send_json(payload)

    def send_sse(self):
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.end_headers()
        for chunk in [b"data: chunk-a\n\n", b"data: chunk-b\n\n", b"data: chunk-c\n\n"]:
            self.wfile.write(chunk)
            self.wfile.flush()
            time.sleep(0.5)

    def handle_chat_command(self):
        length = int(self.headers.get("content-length", "0") or "0")
        body = self.rfile.read(length)
        try:
            command = json.loads(body.decode("utf-8")) if body else {}
        except json.JSONDecodeError:
            self.send_response(400)
            self.end_headers()
            return
        with self.server.chat_cond:
            self.server.commands.append(command)
            self.server.chat_cond.notify_all()
        if command.get("type") == "open_chat":
            self.send_json({"status": "created", "client_request_id": command.get("client_request_id"), "settings_revision": "00000000000000000000000000000001:0", "incarnation": "00000000000000000000000000000001"})
        else:
            self.send_json({"status": "accepted"})

    def send_event_bus(self):
        if (expected := os.environ.get("REFACT_DAEMON_BROKER_SECRET")) and self.headers.get("authorization") != "Bearer " + expected:
            self.send_error(403)
            return
        time.sleep(max(0, self.server.ready_at - time.time()))
        connection_id = str(uuid.uuid4())
        out = queue.Queue(maxsize=256)
        with self.server.chat_cond:
            self.server.bus_connections[connection_id] = (out, 0, set())
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "private, no-store, no-transform")
        self.end_headers()
        try:
            self.send_bus_frame({"v": 1, "topic": "_bus", "type": "hello", "payload": {
                "connection_id": connection_id,
                "identity": {"kind": "worker", "instance_id": self.server.instance_id, "project_id": self.server.project_id},
                "heartbeat_interval_ms": 15000, "heartbeat_deadline_ms": 45000,
            }})
            while True:
                try:
                    value = out.get(timeout=15)
                except queue.Empty:
                    value = {"v": 1, "topic": "_bus", "type": "heartbeat", "payload": {}}
                self.send_bus_frame(value)
        except (BrokenPipeError, ConnectionResetError):
            pass
        finally:
            with self.server.chat_cond:
                self.server.bus_connections.pop(connection_id, None)

    def send_bus_frame(self, value):
        self.wfile.write(("data: " + json.dumps(value, separators=(",", ":")) + "\n\n").encode())
        self.wfile.flush()

    def control_event_bus(self):
        if (expected := os.environ.get("REFACT_DAEMON_BROKER_SECRET")) and self.headers.get("authorization") != "Bearer " + expected:
            self.send_error(403)
            return
        data = json.loads(self.rfile.read(int(self.headers.get("content-length", "0"))))
        connection_id = data["connection_id"]
        request_id = data["request_id"]
        with self.server.chat_cond:
            if connection_id not in self.server.bus_connections:
                self.send_error(404)
                return
            out, revision, prior = self.server.bus_connections[connection_id]
            revision += 1
            interests = data.get("replace", data.get("reset", []))
            keys = {(row["topic"], row["scope"].get("chat_id")) for row in interests}
            self.server.bus_connections[connection_id] = (out, revision, keys)
            ack = {"request_id": request_id, "subscription_revision": revision}
            out.put_nowait({"v": 1, "topic": "_bus", "type": "subscription_ack", "payload": ack})
        self.send_json(ack)
        for interest in interests:
            topic, scope = interest["topic"], interest["scope"]
            if topic == "chat.thread":
                chat_id = scope["chat_id"]
                with self.server.chat_cond:
                    rows = self.server.chat_events.get(chat_id)
                    if rows is None:
                        rows = []
                        self.server.chat_events[chat_id] = rows
                        threading.Thread(target=self.chat_fixture, args=(chat_id, scope), daemon=True).start()
                    else:
                        for row in rows:
                            out.put_nowait(dict(row, subscription_revision=revision))
            else:
                payload = {
                    "worker.health": {"state": "ready", "instance_id": self.server.instance_id},
                    "engine.identity": {"kind": "worker", "instance_id": self.server.instance_id, "project_id": self.server.project_id, "version": "fake-worker"},
                    "catalog.caps": {"schema_version": 1, "sections": {"caps": {"chat_models": {}}}},
                    "scheduler.cron": [{
                        "id": "job-1",
                        "enabled": True,
                        "human_schedule": "every minute",
                        "next_fire_at_ms": 0,
                        "description": "fake job",
                    }],
                    "chat.activity": {"chats": []},
                }.get(topic)
                if payload is not None:
                    out.put_nowait({"v": 1, "topic": topic, "scope": scope, "type": "snapshot", "payload": payload, "seq": "0", "epoch": self.server.instance_id, "subscription_revision": revision})

    def chat_fixture(self, chat_id, scope):
        def emit(seq, payload):
            event = {"chat_id": chat_id, "seq": str(seq), **payload}
            frame = {"v": 1, "topic": "chat.thread", "scope": scope, "type": "snapshot" if seq == 0 else "delta", "payload": event, "seq": str(seq), "epoch": self.server.instance_id}
            with self.server.chat_cond:
                self.server.chat_events[chat_id].append(frame)
                for out, revision, keys in self.server.bus_connections.values():
                    if ("chat.thread", chat_id) in keys:
                        out.put_nowait(dict(frame, subscription_revision=revision))

        emit(0, {
            "type": "snapshot",
            "thread": {"id": chat_id, "title": "New Chat", "model": "", "mode": "agent", "tool_use": "agent"},
            "runtime": {"state": "idle", "paused": False, "error": None, "queue_size": 0, "pause_reasons": [], "queued_items": []},
            "messages": [],
            "background_agents": [],
        })
        if not self.wait_for_command("user_message", 10):
            return
        script = os.environ.get("FAKE_WORKER_CHAT_SCRIPT", "ok")
        if script == "pause":
            emit(1, {"type": "pause_required", "reasons": [self.pause_reason()]})
            emit(2, {"type": "runtime_updated", "state": "paused", "error": None, "is_compressing": False})
            decision = self.wait_for_decision(10)
            if decision:
                accepted = all(d.get("accepted") for d in decision.get("decisions", []))
                if accepted:
                    emit(3, {"type": "pause_cleared"})
                    self.emit_chat_answer(emit, 4, "approved path")
                else:
                    emit(3, {"type": "pause_cleared"})
                    emit(4, {"type": "runtime_updated", "state": "idle", "error": None, "is_compressing": False})
            return
        if script == "stall":
            emit(1, {"type": "stream_started", "message_id": "assistant-1"})
            time.sleep(60)
            return
        self.emit_chat_answer(emit, 1, "hello world")

    def emit_chat_answer(self, emit, seq, text):
        emit(seq, {"type": "stream_started", "message_id": "assistant-1"})
        emit(seq + 1, {"type": "stream_delta", "message_id": "assistant-1", "ops": [
            {"op": "set_tool_calls", "tool_calls": [{"function": {"name": "fake_tool", "arguments": "{\"x\":1}"}}]},
            {"op": "append_content", "text": text[:5]},
        ]})
        emit(seq + 2, {"type": "stream_delta", "message_id": "assistant-1", "ops": [
            {"op": "append_content", "text": text[5:]},
            {"op": "set_usage", "usage": {"prompt_tokens": 1, "completion_tokens": 2}},
        ]})
        emit(seq + 3, {"type": "stream_finished", "message_id": "assistant-1", "finish_reason": None})
        emit(seq + 4, {"type": "runtime_updated", "state": "idle", "error": None, "is_compressing": False})

    def wait_for_command(self, command_type, timeout_secs):
        deadline = time.time() + timeout_secs
        with self.server.chat_cond:
            while time.time() < deadline:
                if any(command.get("type") == command_type for command in self.server.commands):
                    return True
                self.server.chat_cond.wait(0.1)
        return False

    def wait_for_decision(self, timeout_secs):
        deadline = time.time() + timeout_secs
        with self.server.chat_cond:
            while time.time() < deadline:
                for command in self.server.commands:
                    if command.get("type") == "tool_decisions":
                        return command
                self.server.chat_cond.wait(0.1)
        return None

    def pause_reason(self):
        return {
            "type": "confirmation",
            "tool_name": "fake_tool",
            "command": "fake_tool({\"x\":1})",
            "rule": "fake confirmation",
            "tool_call_id": "fake-call-1",
            "integr_config_path": None,
        }

    def send_json(self, payload):
        data = json.dumps(payload).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.send_header("x-hop-test", "visible")
        self.send_header("connection", "x-hidden")
        self.send_header("x-hidden", "hidden")
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, format, *args):
        return


class WorkerServer(ThreadingHTTPServer):
    allow_reuse_address = True

    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]

    def __init__(self, server_address, handler, ping_message, project_id):
        super().__init__(server_address, handler)
        self.project_id = project_id or "local"
        self.instance_id = hashlib.sha256(ping_message.encode()).hexdigest()
        self.bus_connections = {}
        self.chat_events = {}
        self.ready_at = time.time() + float(os.environ.get("FAKE_WORKER_DELAY_READY", "0") or "0")
        self.commands = []
        self.chat_cond = threading.Condition()
        self.lsp_server = None


class LspHandler(socketserver.BaseRequestHandler):
    def handle(self):
        return


class LspServer(socketserver.ThreadingTCPServer):
    allow_reuse_address = True


def worker_status_payload(project_id, instance_token):
    return {
        "project_id": project_id,
        "pid": os.getpid(),
        "instance_token": instance_token,
        "lsp_clients": 0,
        "busy_chats": 0,
        "exec_running": 0,
        "last_activity_ts": int(time.time() * 1000),
    }


def announce_worker_ready(args, server):
    endpoint = (args.daemon_endpoint or "").rstrip("/")
    if not endpoint or not args.project_id or (args.lsp_port and server.lsp_server is None):
        return

    def run():
        time.sleep(max(0, server.ready_at - time.time()))
        headers = {"content-type": "application/json"}
        if token := os.environ.get("REFACT_DAEMON_TOKEN"):
            headers["Authorization"] = "Bearer " + token
        body = json.dumps(worker_status_payload(args.project_id, args.ping_message)).encode()
        url = endpoint + "/daemon/v1/internal/worker-ready"
        request.urlopen(request.Request(url, data=body, headers=headers, method="POST"), timeout=2).read()
        if os.environ.get("FAKE_WORKER_PUSH_STATUS") == "1":
            status = endpoint + "/daemon/v1/worker-status"
            request.urlopen(request.Request(status, data=body, headers=headers, method="POST"), timeout=2).read()

    threading.Thread(target=run, daemon=True).start()


def start_lsp_server(port):
    if not port or os.environ.get("FAKE_WORKER_SKIP_LSP") == "1":
        return None
    server = LspServer(("127.0.0.1", int(port)), LspHandler)

    def run():
        server.serve_forever()
        server.server_close()

    threading.Thread(target=run, daemon=True).start()
    return server


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--http-port", type=int, required=True)
    parser.add_argument("--ping-message", required=True)
    parser.add_argument("--workspace-folder")
    parser.add_argument("--http-host")
    parser.add_argument("--lsp-port")
    parser.add_argument("--project-id")
    parser.add_argument("--daemon-endpoint")
    parser.add_argument("--logs-to-file")
    parser.add_argument("--ast", action="store_true")
    parser.add_argument("--ast-max-files")
    args, _ = parser.parse_known_args()

    port_busy_exit = os.environ.get("FAKE_WORKER_PORT_BUSY_EXIT")
    if port_busy_exit:
        print("PORT_BUSY", file=sys.stderr)
        sys.exit(int(port_busy_exit))

    if os.environ.get("FAKE_WORKER_CRASH") == "1":
        sys.exit(1)

    lsp_server = start_lsp_server(args.lsp_port)
    server = WorkerServer(("127.0.0.1", args.http_port), WorkerHandler, args.ping_message, args.project_id)
    server.lsp_server = lsp_server
    announce_worker_ready(args, server)

    def stop(_signum, _frame):
        if server.lsp_server:
            server.lsp_server.shutdown()
        server.shutdown()

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    server.serve_forever()
    server.server_close()


if __name__ == "__main__":
    main()
