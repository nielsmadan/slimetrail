#!/usr/bin/env python3
import argparse
import contextlib
import datetime
import hashlib
import json
import os
import platform
import random
import shutil
import signal
import sqlite3
import statistics
import subprocess
import tempfile
import time
from collections import Counter
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
AGENTS = (
    "antigravity",
    "claude",
    "codex",
    "cursor",
    "devin",
    "droid",
    "opencode",
    "pi",
)
RESERVE = 2 * 1024**3
DIAGNOSTICS = {
    "source_unavailable",
    "unsupported_legacy_store",
    "migration_pending",
    "unsupported_transcript",
    "metadata_unavailable",
    "malformed_metadata",
    "malformed_records",
    "source_changed",
    "partial_source",
    "incomplete_inventory",
    "duplicate_identity",
    "timeline_missing_timestamps",
    "search_coverage",
    "coverage_excluded",
    "coverage_mismatch",
    "index_required",
    "refresh_in_progress",
    "coverage_rebuild_pending",
    "fatal",
}


def emit(value):
    print(json.dumps(value, sort_keys=True), flush=True)


def roots(env):
    home = Path(env["HOME"])

    def value(key, default):
        return Path(env.get(key) or default)

    def cursor(key, default):
        return Path(env.get(key, "").strip() or default)

    codex = value("CODEX_HOME", home / ".codex")
    data = value("XDG_DATA_HOME", home / ".local/share")
    sessions = value("CODEX_SESSIONS_DIR", codex / "sessions")
    antigravity = value("ANTIGRAVITY_DATA_DIR", home / ".gemini/antigravity-cli")
    return {
        "antigravity": [
            antigravity / name
            for name in (
                "conversations",
                "brain",
                "conversation_summaries.db",
                "annotations",
                "history.jsonl",
                "cache/last_conversations.json",
            )
        ],
        "claude": [
            value(
                "SESSION_TRACKER_PROJECTS_DIR",
                value("CLAUDE_CONFIG_DIR", home / ".claude") / "projects",
            ),
            data / "ringleader/archive",
        ],
        "codex": [
            sessions,
            codex / "archived_sessions",
            sessions.parent / "session_index.jsonl"
            if env.get("CODEX_SESSIONS_DIR")
            else codex / "session_index.jsonl",
        ],
        "cursor": [
            cursor("CURSOR_DATA_DIR", home / ".cursor") / "projects",
            cursor(
                "CURSOR_CONFIG_DIR",
                cursor("XDG_CONFIG_HOME", home / ".config") / "cursor"
                if env.get("XDG_CONFIG_HOME", "").strip()
                else home / ".cursor",
            )
            / "chats",
        ],
        "devin": [value("DEVIN_SESSIONS_DIR", data / "devin") / "cli/sessions.db"],
        "droid": [value("FACTORY_HOME_OVERRIDE", home) / ".factory/sessions"],
        "opencode": [
            data / "opencode" / (env.get("OPENCODE_DB") or "opencode.db"),
            data / "opencode/storage",
        ],
        "pi": [
            value(
                "PI_SESSIONS_DIR",
                value(
                    "PI_CODING_AGENT_SESSION_DIR",
                    value("PI_CODING_AGENT_DIR", home / ".pi/agent") / "sessions",
                ),
            )
        ],
    }


def dimensions(paths):
    counts = Counter(files=0, bytes=0, unreadable=0, missing=0)
    seen = set()

    def count(path):
        try:
            if path.is_symlink() or path in seen:
                return
            seen.add(path)
            stat = path.stat()
            if path.is_file():
                counts.update(files=1, bytes=stat.st_size)
        except FileNotFoundError:
            counts.update(missing=1)
        except OSError:
            counts.update(unreadable=1)

    for path in paths:
        if path.is_dir() and not path.is_symlink():
            for directory, _, files in os.walk(
                path, followlinks=False, onerror=lambda _: counts.update(unreadable=1)
            ):
                for name in files:
                    count(Path(directory) / name)
        else:
            count(path)
            if path.suffix == ".db":
                for suffix in ("-wal", "-shm", "-journal"):
                    count(Path(str(path) + suffix))
    return dict(counts)


TIMESTAMP = "2026-11-16T00:00:00Z"


def tool_output(rng):
    """Seeded mix: 60% under 1 KB, 30% 1-16 KB, 10% 16-256 KB."""
    roll = rng.random()
    if roll < 0.6:
        size = rng.randint(64, 1023)
    elif roll < 0.9:
        size = rng.randint(1024, 16 * 1024)
    else:
        size = rng.randint(16 * 1024, 256 * 1024)
    line = "tool output line with ordinary log content\n"
    return (line * (size // len(line) + 1))[:size]


def events(agent, number, entries):
    """Deterministic per-session event stream shared by every agent's writer."""
    rng = random.Random(f"{agent}:{number}")
    for entry in range(entries):
        yield {"kind": "user", "text": payload(entry)}
        phase = entry % 10
        if phase == 2:
            yield {
                "kind": "reasoning",
                "text": f"Considering ordinary approach {entry}",
            }
        elif phase == 3:
            yield {
                "kind": "call",
                "id": f"call-{entry}",
                "name": "Shell",
                "input": {"command": f"ls -la entry-{entry}"},
            }
        elif phase == 4:
            yield {
                "kind": "result",
                "id": f"call-{entry - 1}",
                "text": tool_output(rng),
            }


def blocks(event):
    kind = event["kind"]
    if kind == "user":
        return "user", [{"type": "text", "text": event["text"]}]
    if kind == "reasoning":
        return "assistant", [{"type": "thinking", "thinking": event["text"]}]
    if kind == "call":
        return "assistant", [
            {
                "type": "tool_use",
                "id": event["id"],
                "name": event["name"],
                "input": event["input"],
            }
        ]
    return "user", [
        {"type": "tool_result", "tool_use_id": event["id"], "content": event["text"]}
    ]


def jsonl_record(agent, event):
    kind = event["kind"]
    if agent == "codex":
        if kind == "user":
            payload_ = {"type": "message", "role": "user", "content": event["text"]}
        elif kind == "reasoning":
            payload_ = {
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": event["text"]}],
            }
        elif kind == "call":
            payload_ = {
                "type": "function_call",
                "name": "exec",
                "call_id": event["id"],
                "arguments": json.dumps({"cmd": event["input"]["command"]}),
            }
        else:
            payload_ = {
                "type": "function_call_output",
                "call_id": event["id"],
                "output": event["text"],
            }
        return {"type": "response_item", "timestamp": TIMESTAMP, "payload": payload_}
    role, content = blocks(event)
    if agent == "claude":
        if kind == "user":
            message = {"role": "user", "content": event["text"]}
        else:
            message = {"role": role, "content": content}
        return {"type": role, "timestamp": TIMESTAMP, "message": message}
    if agent == "cursor":
        return {
            "role": role,
            "timestamp": TIMESTAMP,
            "message": {"content": content},
        }
    if agent == "pi" and kind == "result":
        message = {
            "role": "toolResult",
            "toolCallId": event["id"],
            "toolName": "read",
            "content": [{"type": "text", "text": event["text"]}],
        }
    elif agent == "pi" and kind == "call":
        message = {
            "role": "assistant",
            "content": [
                {
                    "type": "toolCall",
                    "id": event["id"],
                    "name": "read",
                    "arguments": event["input"],
                }
            ],
        }
    elif kind == "user":
        message = {"role": "user", "content": event["text"]}
    else:
        message = {"role": role, "content": content}
    return {"type": "message", "timestamp": TIMESTAMP, "message": message}


def devin_message(role, source, content):
    return {
        "role": role,
        "content": content,
        "metadata": {
            "created_at": "2026-08-10T10:00:00Z",
            "is_user_input": True if source == "user" else None,
            "telemetry": {"source": source},
        },
    }


def write_devin(database, sessions, entries):
    database.parent.mkdir(parents=True, exist_ok=True)
    with contextlib.closing(sqlite3.connect(database)) as connection:
        connection.executescript(
            "PRAGMA journal_mode=WAL;"
            "CREATE TABLE sessions(id TEXT PRIMARY KEY, working_directory TEXT, title TEXT, created_at INTEGER, last_activity_at INTEGER, main_chain_id INTEGER, hidden INTEGER);"
            "CREATE TABLE message_nodes(row_id INTEGER PRIMARY KEY, session_id TEXT, node_id INTEGER, parent_node_id INTEGER, chat_message TEXT, created_at INTEGER, metadata TEXT);"
            "CREATE TABLE subagent_heads(session_id TEXT, agent_id TEXT, chain_node_id INTEGER, updated_at INTEGER, PRIMARY KEY(session_id, agent_id)) WITHOUT ROWID;"
        )
        for number in range(sessions):
            identity = f"bench-{number:05}"
            chain = [
                (
                    devin_message("system", "sysprompt", "System prompt"),
                    {"is_system_prefix": True},
                )
            ]
            for event in events("devin", number, entries):
                kind = event["kind"]
                if kind == "user":
                    chat = devin_message("user", "user", event["text"])
                elif kind == "reasoning":
                    chat = devin_message("assistant", "assistant", "")
                    chat["thinking"] = {"thinking": event["text"], "signature": "sig"}
                elif kind == "call":
                    chat = devin_message("assistant", "assistant", "")
                    chat["tool_calls"] = [
                        {
                            "id": event["id"],
                            "name": "exec",
                            "arguments": event["input"],
                        }
                    ]
                else:
                    chat = devin_message("tool", "tool_result", event["text"])
                    chat["tool_call_id"] = event["id"]
                chain.append((chat, {}))
            connection.execute(
                "INSERT INTO sessions VALUES(?,?,?,?,?,?,0)",
                (
                    identity,
                    "/fixture/project",
                    "Benchmark",
                    1786356000,
                    1786356300,
                    len(chain) - 1,
                ),
            )
            connection.executemany(
                "INSERT INTO message_nodes(session_id, node_id, parent_node_id, chat_message, created_at, metadata) VALUES(?,?,?,?,?,?)",
                [
                    (
                        identity,
                        node,
                        node - 1 if node else None,
                        json.dumps(chat),
                        1786356000 + node,
                        json.dumps(metadata),
                    )
                    for node, (chat, metadata) in enumerate(chain)
                ],
            )
        connection.commit()


def opencode_message(event, call_inputs):
    kind = event["kind"]
    if kind == "user":
        return "user", {"text": event["text"]}, [], None
    if kind == "reasoning":
        return (
            "assistant",
            {},
            [{"type": "reasoning", "text": event["text"]}],
            None,
        )
    if kind == "call":
        call_inputs[event["id"]] = event["input"]
        return None
    return (
        "assistant",
        {},
        [
            {
                "type": "tool",
                "name": "exec",
                "state": {
                    "status": "completed",
                    "input": call_inputs.pop(event["id"], {}),
                    "content": [{"type": "text", "text": event["text"]}],
                },
            }
        ],
        event["id"],
    )


def write_opencode(database, sessions, entries):
    database.parent.mkdir(parents=True, exist_ok=True)
    schema = (ROOT / "tests/fixtures/opencode-schema.sql").read_text()
    with contextlib.closing(sqlite3.connect(database)) as connection:
        connection.executescript(schema)
        connection.execute(
            "INSERT INTO kv VALUES('migration.v1-v2','{\"phase\":\"completed\"}',1,1)"
        )
        for number in range(sessions):
            identity = f"bench-{number:05}"
            connection.execute(
                "INSERT INTO session_v2(id,directory,path,title,time_created,time_updated) VALUES(?,?,?,?,?,?)",
                (
                    identity,
                    "/fixture/project",
                    "",
                    "Benchmark",
                    1786356000000,
                    1786356300000,
                ),
            )
            call_inputs = {}
            rows = []
            for event in events("opencode", number, entries):
                row = opencode_message(event, call_inputs)
                if row is not None:
                    rows.append(row)
            for call_id, input_ in call_inputs.items():
                rows.append(
                    (
                        "assistant",
                        {},
                        [
                            {
                                "type": "tool",
                                "name": "exec",
                                "state": {"status": "running", "input": input_},
                            }
                        ],
                        call_id,
                    )
                )
            for seq, (message_type, data, parts, call_id) in enumerate(rows, start=1):
                message_id = f"{identity}-m{seq}"
                created = 1786356000000 + seq
                data["time"] = {"created": created}
                connection.execute(
                    "INSERT INTO session_message(id,session_id,type,seq,time_created,time_updated,data) VALUES(?,?,?,?,?,?,?)",
                    (
                        message_id,
                        identity,
                        message_type,
                        seq,
                        created,
                        created,
                        json.dumps(data),
                    ),
                )
                connection.executemany(
                    "INSERT INTO session_part(message_id,session_id,ordinal,type,call_id,time_created,time_updated,data) VALUES(?,?,?,?,?,?,?,?)",
                    [
                        (
                            message_id,
                            identity,
                            ordinal,
                            part["type"],
                            call_id if part["type"] == "tool" else None,
                            created,
                            created,
                            json.dumps(part),
                        )
                        for ordinal, part in enumerate(parts)
                    ],
                )
        connection.commit()


def proto_varint(value):
    result = bytearray()
    while value >= 128:
        result.append((value & 127) | 128)
        value >>= 7
    result.append(value)
    return bytes(result)


def proto_number(field, value):
    return proto_varint(field << 3) + proto_varint(value)


def proto_bytes(field, value):
    if isinstance(value, str):
        value = value.encode()
    return proto_varint(field << 3 | 2) + proto_varint(len(value)) + value


def antigravity_record(event, index):
    record = {"step_index": index, "status": "DONE", "created_at": TIMESTAMP}
    kind = event["kind"]
    metadata = proto_bytes(
        1, proto_number(1, int(datetime.datetime.fromisoformat(TIMESTAMP).timestamp()))
    )
    if kind == "user":
        code = 14
        record.update(
            type="USER_INPUT",
            source="USER_EXPLICIT",
            content=f"<USER_REQUEST>{event['text']}</USER_REQUEST>",
        )
        body = proto_bytes(19, proto_bytes(2, event["text"]))
    elif kind == "reasoning":
        code = 15
        record.update(type="PLANNER_RESPONSE", source="MODEL", thinking=event["text"])
        body = proto_bytes(20, proto_bytes(3, event["text"]))
    elif kind == "call":
        code = 15
        record.update(
            type="PLANNER_RESPONSE",
            source="MODEL",
            tool_calls=[{"name": "run_command", "args": event["input"]}],
        )
        call = proto_bytes(2, "run_command") + proto_bytes(
            3, json.dumps(event["input"])
        )
        body = proto_bytes(20, proto_bytes(7, call))
    else:
        code = 132
        record.update(type="GENERIC", source="MODEL", content=event["text"])
        metadata += proto_bytes(4, proto_bytes(2, "run_command"))
        body = proto_bytes(140, proto_bytes(2, proto_bytes(1, event["text"])))
    payload_ = (
        proto_number(1, code) + proto_number(4, 3) + proto_bytes(5, metadata) + body
    )
    return record, (index, code, 3, metadata, payload_)


def write_antigravity(root, sessions, entries):
    conversations = root / "conversations"
    conversations.mkdir(parents=True, exist_ok=True)
    summary_schema = (
        ROOT / "tests/fixtures/antigravity-summary-schema.sql"
    ).read_text()
    step_schema = (ROOT / "tests/fixtures/antigravity-steps-schema.sql").read_text()
    with contextlib.closing(
        sqlite3.connect(root / "conversation_summaries.db")
    ) as summaries:
        summaries.executescript(summary_schema)
        for number in range(sessions):
            identity = f"bench-{number:05}"
            logs = root / "brain" / identity / ".system_generated/logs"
            logs.mkdir(parents=True, exist_ok=True)
            with (
                contextlib.closing(
                    sqlite3.connect(conversations / f"{identity}.db")
                ) as database,
                (logs / "transcript_full.jsonl").open("w") as full,
                (logs / "transcript.jsonl").open("w") as compact,
            ):
                database.executescript(step_schema)
                count = 0
                for index, event in enumerate(events("antigravity", number, entries)):
                    record, row = antigravity_record(event, index)
                    database.execute(
                        "INSERT INTO steps(idx,step_type,status,metadata,step_payload,step_format) VALUES(?,?,?,?,?,0)",
                        row,
                    )
                    full.write(json.dumps(record) + "\n")
                    if len(record.get("content", "")) > 4096:
                        content = record["content"]
                        omitted = len(content[2048:-2048].encode())
                        record = dict(
                            record,
                            content=f"{content[:2048]}\n<truncated {omitted} bytes>\n{content[-2048:]}",
                            truncated_fields=["content"],
                        )
                    compact.write(json.dumps(record) + "\n")
                    count += 1
                database.commit()
            summaries.execute(
                "INSERT INTO conversation_summaries(conversation_id,title,step_count,last_modified_time,workspace_uris) VALUES(?,?,?,?,?)",
                (
                    identity,
                    "Benchmark",
                    count,
                    TIMESTAMP,
                    json.dumps(["file:///fixture/project"]),
                ),
            )
        summaries.commit()


def synthetic(base, sessions, entries):
    home = base / "home"
    env = {"PATH": os.environ.get("PATH", ""), "HOME": str(home), "TZ": "UTC"}
    stores = roots(env)
    changed = None
    for agent in AGENTS:
        if agent in ("antigravity", "devin", "opencode"):
            continue
        for number in range(sessions):
            identity = f"bench-{number:05}"
            path = stores[agent][0] / f"project/{identity}.jsonl"
            if agent == "cursor":
                path = (
                    stores[agent][0]
                    / f"project/agent-transcripts/{identity}/{identity}.jsonl"
                )
                meta = stores[agent][1] / f"project/{identity}/meta.json"
                meta.parent.mkdir(parents=True, exist_ok=True)
                meta.write_text(
                    json.dumps(
                        {
                            "cwd": "/fixture/project",
                            "title": "Benchmark",
                            "createdAtMs": 1794787200000,
                            "updatedAtMs": 1794787200000,
                        }
                    )
                )
            path.parent.mkdir(parents=True, exist_ok=True)
            headers = {
                "claude": {
                    "type": "system",
                    "sessionId": identity,
                    "cwd": "/fixture/project",
                },
                "codex": {
                    "type": "session_meta",
                    "payload": {"id": identity, "cwd": "/fixture/project"},
                },
                "droid": {
                    "type": "session_start",
                    "id": identity,
                    "cwd": "/fixture/project",
                    "title": "Benchmark",
                },
                "pi": {
                    "type": "session",
                    "id": identity,
                    "cwd": "/fixture/project",
                    "name": "Benchmark",
                },
            }
            with path.open("w") as stream:
                if agent in headers:
                    stream.write(json.dumps(headers[agent]) + "\n")
                for event in events(agent, number, entries):
                    stream.write(json.dumps(jsonl_record(agent, event)) + "\n")
            if agent == "claude" and number == 0:
                changed = path
    write_antigravity(stores["antigravity"][0].parent, sessions, entries)
    write_devin(stores["devin"][0], sessions, entries)
    write_opencode(stores["opencode"][0], sessions, entries)
    return env, changed


def payload(entry):
    marker = "needle" if entry % 10 == 0 else "café" if entry % 10 == 1 else "ordinary"
    return f"{marker} record {entry} " + "synthetic benchmark content " * 8


def index_database(index):
    databases = [
        path
        for path in index.glob("index-v*.sqlite3")
        if path.name.removeprefix("index-v").removesuffix(".sqlite3").isdigit()
    ]
    return max(
        databases,
        key=lambda path: int(
            path.name.removeprefix("index-v").removesuffix(".sqlite3")
        ),
        default=None,
    )


def checkpointed_bytes(connection, path):
    """DB+WAL bytes after a TRUNCATE checkpoint (owned index only)."""
    busy = connection.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0]
    if busy:
        raise RuntimeError("checkpoint_busy")
    wal = Path(str(path) + "-wal")
    return path.stat().st_size + (wal.stat().st_size if wal.exists() else 0)


def aggregate_index(index):
    path = index_database(index)
    if path is None:
        return {}
    with contextlib.closing(sqlite3.connect(path)) as connection:

        def scalar(sql):
            return connection.execute(sql).fetchone()[0]

        return {
            "sessions": scalar("SELECT count(*) FROM sessions"),
            "entries": scalar("SELECT count(*) FROM entries"),
            "entry_bytes": scalar(
                "SELECT coalesce(sum(length(cast(text AS BLOB))"
                "+length(cast(text_tail AS BLOB))),0) FROM entries"
            ),
            "documents": scalar("SELECT count(*) FROM search_documents"),
            "nul_documents": scalar(
                "SELECT count(*) FROM search_documents WHERE has_nul=1"
            ),
            "index_bytes": checkpointed_bytes(connection, path),
        }


def agent_dimensions(index, agent):
    path = index_database(index)
    if path is None:
        return {}
    with contextlib.closing(sqlite3.connect(path)) as connection:
        return {
            "sessions": connection.execute(
                "SELECT count(*) FROM sessions WHERE agent=?", (agent,)
            ).fetchone()[0],
            "entries": connection.execute(
                "SELECT count(*) FROM entries WHERE agent=?", (agent,)
            ).fetchone()[0],
            "index_bytes": checkpointed_bytes(connection, path),
        }


def attempt(identity, action):
    started = time.monotonic()
    try:
        return action()
    except (Exception, KeyboardInterrupt) as error:
        emit(
            {
                **identity,
                "failure": type(error).__name__,
                "elapsed_seconds": round(time.monotonic() - started, 6),
            }
        )
        raise


def require_success(runs):
    if any(run["exit"] not in (0, 1) for run in runs):
        raise RuntimeError("cli_fatal")


def agent_arg(*agents):
    return "--agent=" + ",".join(agents)


def with_agents(command, agents):
    end = command.index("--") if "--" in command else len(command)
    options = command[:end]
    if any(arg == "--agent" or arg.startswith("--agent=") for arg in options):
        return command
    return [*options, agent_arg(*agents), *command[end:]]


def measure_agent(binary, fresh, env, agent, source, coverage, timeout, deadline):
    def run():
        try:
            result = invoke(
                binary, fresh, env, ["index", agent_arg(agent)], timeout, deadline
            )
            return {
                "per_agent": agent,
                "coverage": coverage,
                "source_files": source["files"],
                "source_bytes": source["bytes"],
                "cold_ms": round(result["seconds"] * 1000),
                "exit": result["exit"],
                "incomplete": result.get("incomplete"),
                "diagnostic_counts": result["diagnostic_counts"],
                "counters": result.get("counters", {}),
                **agent_dimensions(fresh, agent),
                **(
                    {"invalid_envelope": True} if result.get("invalid_envelope") else {}
                ),
            }
        finally:
            shutil.rmtree(fresh, ignore_errors=True)

    record = attempt({"per_agent": agent}, run)
    emit(record)
    require_success([record])


def invoke(binary, index, env, args, timeout, deadline):
    started = time.monotonic()
    command = [
        str(binary),
        "--index-dir",
        str(index),
        "--format",
        "json",
        "--time-zone",
        "UTC",
        "--scope",
        "all",
        *args,
    ]
    capture = args[0] == "index"
    process = subprocess.Popen(
        command,
        env=env,
        stdout=subprocess.PIPE if capture else subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    try:
        while True:
            remaining = min(
                timeout - (time.monotonic() - started), deadline - time.monotonic()
            )
            if remaining <= 0:
                raise TimeoutError
            if shutil.disk_usage(index.parent).free < RESERVE:
                raise RuntimeError("disk_reserve")
            try:
                stdout, stderr = process.communicate(timeout=min(0.5, remaining))
                break
            except subprocess.TimeoutExpired:
                continue
    finally:
        if process.poll() is None:
            process.kill()
            process.communicate()
    codes = Counter()
    for line in stderr.decode("utf-8", errors="replace").splitlines():
        code = line.split(":", 1)[0]
        codes[code if code in DIAGNOSTICS else "other"] += 1
    result = {
        "seconds": round(time.monotonic() - started, 6),
        "exit": process.returncode,
        "diagnostic_counts": dict(codes),
    }
    if capture:
        try:
            envelope = json.loads(stdout)
            result["incomplete"] = bool(envelope["incomplete"])
            result["counters"] = (
                {
                    key: envelope["data"][key]
                    for key in (
                        "discovered",
                        "reused",
                        "reparsed",
                        "removed",
                        "failed",
                        "elapsed_ms",
                    )
                    if isinstance(envelope.get("data", {}).get(key), int)
                }
                if envelope.get("data")
                else {}
            )
        except (ValueError, KeyError, TypeError):
            result["invalid_envelope"] = True
    return result


def inventory_measurements(agents):
    return [
        (label, [agent_arg(agent)])
        for label, agent in (
            ("warm_opencode_inventory", "opencode"),
            ("warm_claude_inventory", "claude"),
        )
        if agent in agents
    ]


def main():
    parser = argparse.ArgumentParser(
        description="Aggregate CLI benchmark; synthetic by default; real stores require --real."
    )
    parser.add_argument("--real", action="store_true")
    parser.add_argument("--agents", nargs="+", choices=AGENTS, default=list(AGENTS))
    parser.add_argument(
        "--sessions", type=int, default=50, help="Synthetic sessions per agent"
    )
    parser.add_argument(
        "--entries", type=int, default=200, help="Synthetic entries per session"
    )
    parser.add_argument("--repeat", type=int, default=5)
    parser.add_argument(
        "--coverage",
        choices=("compact", "full"),
        default="compact",
        help="Index coverage, written to a workspace-local config",
    )
    parser.add_argument(
        "--per-agent",
        action="store_true",
        help="Also run one cold index per agent into a fresh index",
    )
    parser.add_argument(
        "--timeout", type=int, default=180, help="Per subprocess deadline in seconds"
    )
    parser.add_argument("--total-timeout", type=int, default=840)
    parser.add_argument(
        "--capacity-factor",
        type=int,
        default=12,
        help="Required free space as a multiple of source bytes",
    )
    args = parser.parse_args()
    if (
        min(
            args.sessions,
            args.entries,
            args.repeat,
            args.timeout,
            args.total_timeout,
            args.capacity_factor,
        )
        <= 0
    ):
        parser.error("numeric options must be positive")
    binary = ROOT / "target/release/slimetrail"
    private = ROOT / ".local"
    private.mkdir(mode=0o700, exist_ok=True)
    if private.is_symlink() or private.stat().st_mode & 0o777 != 0o700:
        raise RuntimeError("private_directory_mode")
    deadline = time.monotonic() + args.total_timeout
    workspace = Path(tempfile.mkdtemp(prefix="benchmark-", dir=private))
    index = workspace / "index"
    try:
        env, changed = (
            (dict(os.environ), None)
            if args.real
            else synthetic(workspace, args.sessions, args.entries)
        )
        config = workspace / "config.toml"
        config.write_text(f'coverage = "{args.coverage}"\n')
        env["SLIMETRAIL_CONFIG"] = str(config)
        corpus = {
            agent: dimensions(paths)
            for agent, paths in roots(env).items()
            if agent in args.agents
        }
        size = sum(item["bytes"] for item in corpus.values())
        free = shutil.disk_usage(workspace).free
        emit(
            {
                "mode": "real" if args.real else "synthetic",
                "agents": args.agents,
                "platform": platform.system(),
                "machine": platform.machine(),
                "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                "repetitions": args.repeat,
                "coverage": args.coverage,
                "per_agent": args.per_agent,
                "corpus": corpus,
                "free_bytes_before": free,
                "required_free_bytes": RESERVE + size * args.capacity_factor,
            }
        )
        if free < RESERVE + size * args.capacity_factor:
            raise RuntimeError("insufficient_disk_capacity")

        def measure(label, command, repetitions=1):
            runs = attempt(
                {"measurement": label},
                lambda: [
                    invoke(
                        binary,
                        index,
                        env,
                        with_agents(command, args.agents),
                        args.timeout,
                        deadline,
                    )
                    for _ in range(repetitions)
                ],
            )
            emit(
                {
                    "measurement": label,
                    "runs": runs,
                    "median_seconds": round(
                        statistics.median(run["seconds"] for run in runs), 6
                    ),
                }
            )
            require_success(runs)

        measure("cold_index", ["index"])
        emit({"indexed_dimensions": aggregate_index(index)})
        measure("warmup_index", ["index"])
        measure("warm_index", ["index"], args.repeat)
        for label, command in inventory_measurements(args.agents):
            measure(label, ["index", *command], args.repeat)
        for label, query in (
            ("ascii_literal", ["needle"]),
            ("short_literal", ["ed"]),
            ("non_ascii_literal", ["café"]),
            ("regex", ["needle|café", "--regex"]),
        ):
            command = ["search", *query, "--max-snippets", "0"]
            measure(label + "_warmup", command)
            measure(label, command, args.repeat)
        if changed and "claude" in args.agents:
            with changed.open("a") as stream:
                stream.write(
                    json.dumps(
                        {
                            "type": "user",
                            "timestamp": "2026-11-16T00:01:00Z",
                            "message": {"content": "needle changed synthetic source"},
                        }
                    )
                    + "\n"
                )
            measure("one_changed_source", ["index"])
        else:
            emit({"one_changed_source": "synthetic_only"})
        if args.per_agent:
            for agent in args.agents:
                measure_agent(
                    binary,
                    workspace / f"index-{agent}",
                    env,
                    agent,
                    corpus[agent],
                    args.coverage,
                    args.timeout,
                    deadline,
                )
    finally:
        shutil.rmtree(workspace)
        emit(
            {
                "cleanup": "removed_owned_workspace",
                "index_exists": index.exists(),
                "workspace_exists": workspace.exists(),
            }
        )


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, lambda *_: (_ for _ in ()).throw(KeyboardInterrupt()))
    try:
        main()
    except (Exception, KeyboardInterrupt) as error:
        emit(
            {
                "benchmark_error": type(error).__name__,
                "reason": str(error)
                if isinstance(error, RuntimeError)
                and str(error)
                in {
                    "disk_reserve",
                    "private_directory_mode",
                    "insufficient_disk_capacity",
                    "cli_fatal",
                }
                else "details_suppressed",
            }
        )
        raise SystemExit(2)
