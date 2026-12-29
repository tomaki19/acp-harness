#!/usr/bin/env python3
"""Drive acp-harness over ACP stdio as a minimal client.

Exercises the round trip that matters: initialize, session/new, session/prompt,
streamed updates, a tool permission request answered mid-turn, and cancel.

Usage:
    scripts/acp_smoke.py [--prompt "..."] [--binary path] [--keep] [--cancel]

Exit status is 0 only if the turn reached a stop reason, which is what makes
this usable as a regression test for the permission deadlock: a blocking
handler stalls here instead of completing.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from collections import Counter

DEFAULT_BINARY = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
    "target",
    "debug",
    "acp-harness",
)

DEFAULT_PROMPT = (
    "Create a file named notes.txt in the workspace containing exactly the line "
    "'hello from the harness'. Then read it back and tell me its contents."
)


class Client:
    def __init__(self, binary, workspace, extra_env=None):
        env = {**os.environ, "HARNESS_LOG": "info"}
        if extra_env:
            env.update(extra_env)
        self.stderr_path = os.path.join(workspace, "agent-stderr.log")
        self._errfile = open(self.stderr_path, "wb")
        self.proc = subprocess.Popen(
            [binary],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self._errfile,
            cwd=workspace,
            env=env,
        )
        self.workspace = workspace
        self.session_id = None
        self.prompt_id = None
        self.updates = []
        self.text = []
        self.permissions = 0
        self.next_id = 10
        self.stop_reason = None
        self.error = None

    def send(self, message):
        self.proc.stdin.write((json.dumps(message) + "\n").encode())
        self.proc.stdin.flush()

    def request(self, method, params):
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params})
        return self.next_id

    def stderr(self):
        self._errfile.flush()
        try:
            with open(self.stderr_path, "rb") as handle:
                return handle.read().decode(errors="replace")
        except OSError:
            return ""

    def close(self):
        try:
            self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self._errfile.close()


def run_session(client, deadline, prompt, cancel):
    """Single read loop for the whole session.

    Messages are not consumed by nested helpers: one reader, one state machine.
    That is also what makes this a real deadlock test, since the client must be
    free to answer a permission request while the prompt is in flight.
    """
    state = {"session": None, "ended": False, "init_done": False}
    started = time.time()
    cancel_sent = False

    while time.time() < deadline and not state["ended"]:
        raw = client.proc.stdout.readline()
        if not raw:
            client.error = client.error or "agent closed stdout"
            return state
        try:
            message = json.loads(raw)
        except json.JSONDecodeError:
            print(f"!! non-JSON from agent: {raw[:200]!r}", file=sys.stderr)
            continue

        method = message.get("method")
        has_id = "id" in message

        # Request from the agent to the client.
        if method and has_id:
            if method == "session/request_permission":
                client.permissions += 1
                options = message["params"]["options"]
                chosen = next(
                    (o["optionId"] for o in options if o["kind"] == "allow_once"),
                    options[0]["optionId"],
                )
                call = message["params"].get("toolCall", {})
                print(f"   [permission] {call.get('title')} -> {chosen}")
                client.send({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "result": {"outcome": {"outcome": "selected", "optionId": chosen}},
                })
            else:
                client.send({
                    "jsonrpc": "2.0",
                    "id": message["id"],
                    "error": {"code": -32601, "message": f"unhandled {method}"},
                })
            continue

        # Notification.
        if method:
            if method == "session/update":
                update = message["params"]["update"]
                kind = update.get("sessionUpdate")
                client.updates.append(kind)
                if kind == "agent_message_chunk":
                    content = update.get("content", {})
                    if content.get("type") == "text":
                        client.text.append(content["text"])
                elif kind in ("tool_call", "tool_call_update"):
                    print(f"   [{kind}] {update.get('status', '')} {update.get('title', '')}")
                    for block in update.get("content") or []:
                        if block.get("type") == "content":
                            inner = block.get("content", {})
                            if inner.get("type") == "text":
                                print(f"      | {inner['text'].strip()[:300]}")
            continue

        # Response to one of our requests.
        if message.get("error"):
            client.error = json.dumps(message["error"])[:500]
            state["ended"] = True
            continue

        if not state["init_done"]:
            state["init_done"] = True
            result = message.get("result", {})
            print(f"initialize ok: protocol={result.get('protocolVersion')} "
                  f"agent={result.get('agentInfo', {}).get('name')}")
            state["new_id"] = client.request(
                "session/new", {"cwd": client.workspace, "mcpServers": []}
            )
        elif message.get("id") == state.get("new_id"):
            state["session"] = message["result"]["sessionId"]
            print(f"session/new ok: {state['session']}")
            client.prompt_id = client.request(
                "session/prompt",
                {
                    "sessionId": state["session"],
                    "prompt": [{"type": "text", "text": prompt}],
                },
            )
        elif state["session"] and message.get("id") == client.prompt_id:
            client.stop_reason = message["result"].get("stopReason")
            state["ended"] = True

        if cancel and not cancel_sent and time.time() - started > 3:
            cancel_sent = True
            print("   [cancel] sending session/cancel")
            client.send({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {"sessionId": state["session"]},
            })

    if not state["ended"]:
        client.error = client.error or "timed out waiting for the prompt to finish"
    client.session_id = state["session"]
    return state


def resume_check(binary, workspace, session_id):
    """Start a second harness process and load the finished session in it."""
    if not session_id:
        print("!! no session id to resume", file=sys.stderr)
        return False
    client = Client(binary, workspace)
    replayed = {"user": 0, "agent": 0, "thought": 0}
    loaded = False
    initialized = False
    try:
        client.send({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {"fs": {"readTextFile": True, "writeTextFile": True}},
                "clientInfo": {"name": "acp-smoke-resume", "version": "0.1.0"},
            },
        })
        deadline = time.time() + 60
        while time.time() < deadline and not loaded:
            raw = client.proc.stdout.readline()
            if not raw:
                break
            try:
                message = json.loads(raw)
            except json.JSONDecodeError:
                continue

            if message.get("method") == "session/update":
                kind = message["params"]["update"].get("sessionUpdate")
                if kind == "user_message_chunk":
                    replayed["user"] += 1
                elif kind == "agent_message_chunk":
                    replayed["agent"] += 1
                elif kind == "agent_thought_chunk":
                    replayed["thought"] += 1
                continue

            if message.get("id") == 1:
                if "error" in message:
                    print(f"!! initialize failed: {message['error']}", file=sys.stderr)
                    return False
                initialized = True
                # The SDK refuses session/load until initialization completes,
                # so the two cannot be pipelined.
                client.send({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session/load",
                    "params": {"sessionId": session_id, "cwd": workspace, "mcpServers": []},
                })
                continue

            if message.get("id") == 2:
                if "error" in message:
                    print(f"!! session/load failed: {message['error']}", file=sys.stderr)
                    return False
                loaded = True
    finally:
        stderr = client.stderr()
        client.close()

    print(f"initialized: {initialized}")
    print(f"session/load ok: {loaded}")
    print(f"replayed updates: {replayed}")
    if stderr.strip():
        interesting = [
            line for line in stderr.strip().splitlines()
            if "session loaded" in line or "load" in line.lower()
        ]
        if interesting:
            print(f"agent: {interesting[-1]}")
    return loaded and replayed["user"] > 0 and replayed["agent"] > 0


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", default=DEFAULT_BINARY)
    parser.add_argument("--prompt", default=DEFAULT_PROMPT)
    parser.add_argument("--keep", action="store_true", help="keep the temp workspace")
    parser.add_argument("--timeout", type=float, default=180.0)
    parser.add_argument(
        "--cancel",
        action="store_true",
        help="send session/cancel shortly after the prompt starts",
    )
    parser.add_argument(
        "--resume",
        action="store_true",
        help="after the turn, restart the process and session/load the session",
    )
    args = parser.parse_args()

    if not os.path.exists(args.binary):
        print(f"binary not found: {args.binary} (run cargo build first)", file=sys.stderr)
        return 1

    workspace = tempfile.mkdtemp(prefix="harness-smoke-")
    client = Client(args.binary, workspace)
    deadline = time.time() + args.timeout
    session_id = None

    def on_ready(message):
        nonlocal session_id
        if message.get("id") == 1:
            result = message.get("result", {})
            print(f"initialize ok: protocol={result.get('protocolVersion')} "
                  f"agent={result.get('agentInfo', {}).get('name')}")
            client.request("session/new", {"cwd": workspace, "mcpServers": []})
        elif message.get("id") == 2:
            if "error" in message:
                client.error = f"session/new failed: {message['error']}"
                return
            session_id = message["result"]["sessionId"]
            print(f"session/new ok: {session_id}")

    try:
        client.send({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {"readTextFile": True, "writeTextFile": True},
                    "terminal": True,
                },
                "clientInfo": {"name": "acp-smoke", "version": "0.1.0"},
            },
        })
        run_session(client, deadline, args.prompt, args.cancel)
        session_id = client.session_id
    finally:
        stderr = client.stderr()
        client.close()

    print()
    if client.error:
        print(f"!! {client.error}", file=sys.stderr)
    else:
        print(f"prompt finished: stopReason={client.stop_reason}")
    print(f"permission prompts: {client.permissions}")
    print(f"update kinds: {dict(Counter(client.updates))}")
    answer = "".join(client.text).strip()
    if answer:
        print(f"\nassistant text:\n{answer[:1500]}")

    notes = os.path.join(workspace, "notes.txt")
    if os.path.exists(notes):
        with open(notes) as handle:
            print(f"\nnotes.txt exists: {handle.read()!r}")
    else:
        print("\nnotes.txt was not created")

    if stderr.strip():
        print("\nagent stderr (tail):")
        print("\n".join(stderr.strip().splitlines()[-12:]))

    if args.resume:
        print("\n=== resume in a fresh process ===")
        resumed = resume_check(args.binary, workspace, session_id)
        if not resumed:
            return 1

    if args.keep:
        print(f"\nworkspace kept: {workspace}")
    else:
        shutil.rmtree(workspace, ignore_errors=True)

    return 0 if client.stop_reason and not client.error else 1


if __name__ == "__main__":
    sys.exit(main())
