import contextlib
import json
import random
import sqlite3
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import benchmark

FIXTURE_DATABASE = "index-v42.sqlite3"


class ToolOutputTests(unittest.TestCase):
    def test_seeded_mix_and_determinism(self):
        def sizes(seed):
            rng = random.Random(seed)
            return [len(benchmark.tool_output(rng)) for _ in range(1000)]

        first = sizes("mix")
        self.assertEqual(first, sizes("mix"))
        small = sum(1 for n in first if n < 1024)
        medium = sum(1 for n in first if 1024 <= n <= 16 * 1024)
        large = sum(1 for n in first if n > 16 * 1024)
        self.assertEqual(small + medium + large, 1000)
        self.assertTrue(520 <= small <= 680, small)
        self.assertTrue(250 <= medium <= 350, medium)
        self.assertTrue(60 <= large <= 140, large)
        self.assertLessEqual(max(first), 256 * 1024)


class EventTests(unittest.TestCase):
    def test_events_are_deterministic_and_have_every_kind(self):
        first = list(benchmark.events("claude", 0, 20))
        self.assertEqual(first, list(benchmark.events("claude", 0, 20)))
        self.assertEqual(
            {e["kind"] for e in first}, {"user", "reasoning", "call", "result"}
        )
        calls = {e["id"] for e in first if e["kind"] == "call"}
        self.assertTrue(all(e["id"] in calls for e in first if e["kind"] == "result"))

    def test_each_jsonl_writer_emits_reasoning_call_and_result(self):
        by_kind = {}
        for event in benchmark.events("x", 0, 10):
            by_kind.setdefault(event["kind"], event)
        for agent in ("claude", "codex", "cursor", "droid", "pi"):
            with self.subTest(agent=agent):
                shapes = {
                    kind: benchmark.jsonl_record(agent, event)
                    for kind, event in by_kind.items()
                }
                self.assertEqual(len({repr(s) for s in shapes.values()}), 4)
                text = repr(shapes)
                if agent == "codex":
                    for marker in (
                        "reasoning",
                        "function_call",
                        "function_call_output",
                    ):
                        self.assertIn(marker, text)
                elif agent == "pi":
                    for marker in ("thinking", "toolCall", "toolResult"):
                        self.assertIn(marker, text)
                else:
                    for marker in ("thinking", "tool_use", "tool_result"):
                        self.assertIn(marker, text)


class DevinStoreTests(unittest.TestCase):
    def test_schema_tables_and_blocks(self):
        with tempfile.TemporaryDirectory() as directory:
            database = Path(directory) / "cli" / "sessions.db"
            benchmark.write_devin(database, 2, 10)
            with contextlib.closing(sqlite3.connect(database)) as connection:
                tables = {
                    row[0]
                    for row in connection.execute(
                        "SELECT name FROM sqlite_master WHERE type='table'"
                    )
                }
                self.assertTrue(
                    {"sessions", "message_nodes", "subagent_heads"} <= tables
                )
                self.assertEqual(
                    connection.execute("SELECT count(*) FROM sessions").fetchone()[0], 2
                )
                text = " ".join(
                    row[0]
                    for row in connection.execute(
                        "SELECT chat_message FROM message_nodes"
                    )
                )
            for marker in ("thinking", "tool_calls", "tool_call_id"):
                self.assertIn(marker, text)


class AntigravityStoreTests(unittest.TestCase):
    def test_native_step_inventory_and_transcript_shapes_agree(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "agy"
            benchmark.write_antigravity(root, 2, 100)
            with contextlib.closing(
                sqlite3.connect(root / "conversation_summaries.db")
            ) as summaries:
                ids = summaries.execute(
                    "SELECT conversation_id,step_count FROM conversation_summaries ORDER BY conversation_id"
                ).fetchall()
            self.assertEqual(len(ids), 2)
            truncated = 0
            for identity, count in ids:
                path = (
                    root
                    / "brain"
                    / identity
                    / ".system_generated/logs/transcript_full.jsonl"
                )
                records = [json.loads(line) for line in path.read_text().splitlines()]
                with contextlib.closing(
                    sqlite3.connect(root / "conversations" / f"{identity}.db")
                ) as database:
                    rows = database.execute(
                        "SELECT idx,step_type,step_payload FROM steps ORDER BY idx"
                    ).fetchall()
                self.assertEqual(count, len(records))
                self.assertEqual(
                    [index for index, _, _ in rows],
                    [record["step_index"] for record in records],
                )
                self.assertEqual({kind for _, kind, _ in rows}, {14, 15, 132})
                self.assertTrue(any(record.get("thinking") for record in records))
                self.assertTrue(any(record.get("tool_calls") for record in records))
                compact = [
                    json.loads(line)
                    for line in path.with_name("transcript.jsonl")
                    .read_text()
                    .splitlines()
                ]
                for (_, kind, native), full_record, compact_record in zip(
                    rows, records, compact, strict=True
                ):
                    if kind == 14:
                        prompt = (
                            full_record["content"]
                            .removeprefix("<USER_REQUEST>")
                            .removesuffix("</USER_REQUEST>")
                        )
                        body = benchmark.proto_bytes(
                            19, benchmark.proto_bytes(2, prompt)
                        )
                    elif kind == 132:
                        body = benchmark.proto_bytes(
                            140,
                            benchmark.proto_bytes(
                                2, benchmark.proto_bytes(1, full_record["content"])
                            ),
                        )
                    elif "thinking" in full_record:
                        body = benchmark.proto_bytes(
                            20, benchmark.proto_bytes(3, full_record["thinking"])
                        )
                    else:
                        call = full_record["tool_calls"][0]
                        body = benchmark.proto_bytes(
                            20,
                            benchmark.proto_bytes(
                                7,
                                benchmark.proto_bytes(2, call["name"])
                                + benchmark.proto_bytes(3, json.dumps(call["args"])),
                            ),
                        )
                    self.assertIn(body, native)
                    if "truncated_fields" in compact_record:
                        truncated += 1
                        content = full_record["content"]
                        marker = (
                            f"\n<truncated {len(content[2048:-2048].encode())} bytes>\n"
                        )
                        self.assertEqual(
                            compact_record["content"],
                            content[:2048] + marker + content[-2048:],
                        )
                        self.assertEqual(
                            compact_record["truncated_fields"], ["content"]
                        )
            self.assertGreater(truncated, 0)

    def test_antigravity_root_override(self):
        self.assertEqual(
            benchmark.roots({"HOME": "/home/fixture"})["antigravity"][0],
            Path("/home/fixture/.gemini/antigravity-cli/conversations"),
        )
        self.assertEqual(
            benchmark.roots(
                {"HOME": "/home/fixture", "ANTIGRAVITY_DATA_DIR": "/data/agy"}
            )["antigravity"][0],
            Path("/data/agy/conversations"),
        )


class OpencodeStoreTests(unittest.TestCase):
    def test_schema_tables_and_content_parts(self):
        with tempfile.TemporaryDirectory() as directory:
            database = Path(directory) / "opencode.db"
            benchmark.write_opencode(database, 2, 10)
            with contextlib.closing(sqlite3.connect(database)) as connection:
                tables = {
                    row[0]
                    for row in connection.execute(
                        "SELECT name FROM sqlite_master WHERE type='table'"
                    )
                }
                self.assertTrue(
                    {"session_v2", "session_message", "session_part", "kv"} <= tables
                )
                self.assertEqual(
                    connection.execute("SELECT count(*) FROM session_v2").fetchone()[0],
                    2,
                )
                text = " ".join(
                    row[0]
                    for row in connection.execute("SELECT data FROM session_part")
                )
                self.assertEqual(
                    connection.execute(
                        "SELECT value FROM kv WHERE key='migration.v1-v2'"
                    ).fetchone()[0],
                    '{"phase":"completed"}',
                )
            for marker in ("reasoning", '"type": "tool"', '"type": "text"'):
                self.assertIn(marker, text)

    def test_roots_include_opencode_and_relative_override_uses_data_root(self):
        env = {"HOME": "/home/fixture"}
        roots = benchmark.roots(env)
        self.assertEqual(
            roots["opencode"][0],
            Path("/home/fixture/.local/share/opencode/opencode.db"),
        )
        env["XDG_DATA_HOME"] = "/data"
        env["OPENCODE_DB"] = "nested/custom.db"
        self.assertEqual(
            benchmark.roots(env)["opencode"][0],
            Path("/data/opencode/nested/custom.db"),
        )
        env["OPENCODE_DB"] = "/absolute/custom.db"
        self.assertEqual(
            benchmark.roots(env)["opencode"][0], Path("/absolute/custom.db")
        )

    def test_completed_tool_pairs_use_call_input_and_skip_running_rows(self):
        with tempfile.TemporaryDirectory() as directory:
            database = Path(directory) / "opencode.db"
            benchmark.write_opencode(database, 1, 10)
            with contextlib.closing(sqlite3.connect(database)) as connection:
                rows = connection.execute(
                    "SELECT data FROM session_part WHERE type='tool' ORDER BY rowid"
                ).fetchall()
                self.assertEqual(len(rows), 1)
                text = rows[0][0]
                self.assertIn('"status": "completed"', text)
                self.assertIn("ls -la entry-3", text)
                self.assertNotIn('"status": "running"', text)
                self.assertEqual(
                    connection.execute(
                        "SELECT call_id FROM session_part WHERE type='tool'"
                    ).fetchone()[0],
                    "call-3",
                )

    def test_trailing_call_is_written_as_a_running_tool_part(self):
        with tempfile.TemporaryDirectory() as directory:
            database = Path(directory) / "opencode.db"
            benchmark.write_opencode(database, 1, 4)
            with contextlib.closing(sqlite3.connect(database)) as connection:
                rows = connection.execute(
                    "SELECT data, call_id FROM session_part WHERE type='tool'"
                ).fetchall()
                self.assertEqual(len(rows), 1)
                self.assertIn('"status": "running"', rows[0][0])
                self.assertIn("ls -la entry-3", rows[0][0])
                self.assertEqual(rows[0][1], "call-3")

    def test_inventory_measurements_are_conditional_and_ordered(self):
        self.assertEqual(
            benchmark.inventory_measurements(["opencode", "claude"]),
            [
                ("warm_opencode_inventory", ["--agent=opencode"]),
                ("warm_claude_inventory", ["--agent=claude"]),
            ],
        )
        self.assertEqual(
            benchmark.inventory_measurements(["pi"]),
            [],
        )


class AggregateIndexTests(unittest.TestCase):
    def test_entry_bytes_count_split_tool_result_tails(self):
        with tempfile.TemporaryDirectory() as directory:
            index = Path(directory)
            with contextlib.closing(
                sqlite3.connect(index / FIXTURE_DATABASE)
            ) as connection:
                connection.executescript(
                    "CREATE TABLE sessions(id TEXT);"
                    "CREATE TABLE entries(text_tail TEXT, text TEXT);"
                    "CREATE TABLE search_documents(has_nul INTEGER);"
                    "INSERT INTO entries VALUES('tail', 'head'), ('', 'plain é');"
                )
            self.assertEqual(benchmark.aggregate_index(index)["entry_bytes"], 16)

    def test_index_bytes_include_pages_still_in_the_wal(self):
        with tempfile.TemporaryDirectory() as directory:
            index = Path(directory)
            path = index / FIXTURE_DATABASE
            with contextlib.closing(sqlite3.connect(path)) as writer:
                writer.executescript(
                    "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;"
                    "CREATE TABLE sessions(id TEXT);"
                    "CREATE TABLE entries(text_tail TEXT, text TEXT);"
                    "CREATE TABLE search_documents(has_nul INTEGER);"
                )
                writer.execute("INSERT INTO entries VALUES('', ?)", ("x" * 300_000,))
                writer.commit()
                dimensions = benchmark.aggregate_index(index)
            self.assertGreater(dimensions["index_bytes"], 300_000)
            self.assertEqual(dimensions["index_bytes"], path.stat().st_size)


class AgentSelectionTests(unittest.TestCase):
    def test_default_selection_names_the_chosen_agents(self):
        self.assertEqual(
            benchmark.with_agents(["index"], ["claude", "pi"]),
            ["index", "--agent=claude,pi"],
        )

    def test_command_with_its_own_agent_keeps_it(self):
        for command in (
            ["index", "--agent=codex"],
            ["index", "--agent", "codex"],
        ):
            self.assertEqual(benchmark.with_agents(command, ["claude", "pi"]), command)

    def test_selection_goes_before_a_literal_query(self):
        self.assertEqual(
            benchmark.with_agents(["search", "--", "--agent=pi"], ["claude"]),
            ["search", "--agent=claude", "--", "--agent=pi"],
        )


class PerAgentTests(unittest.TestCase):
    def run_agent(self, invoke):
        emitted = []
        with tempfile.TemporaryDirectory() as directory:
            fresh = Path(directory) / "index-pi"
            fresh.mkdir()
            with (
                mock.patch.object(benchmark, "invoke", invoke),
                mock.patch.object(benchmark, "emit", emitted.append),
                mock.patch.object(
                    benchmark, "agent_dimensions", return_value={"sessions": 2}
                ),
            ):
                try:
                    benchmark.measure_agent(
                        "slimetrail",
                        fresh,
                        {},
                        "pi",
                        {"files": 3, "bytes": 40},
                        "compact",
                        10,
                        0,
                    )
                finally:
                    removed = not fresh.exists()
        return emitted, removed

    def test_record_is_emitted_after_its_index_is_removed(self):
        result = {"seconds": 1.5, "exit": 0, "diagnostic_counts": {}}
        emitted, removed = self.run_agent(lambda *_: result)
        self.assertTrue(removed)
        self.assertEqual(
            emitted,
            [
                {
                    "per_agent": "pi",
                    "coverage": "compact",
                    "source_files": 3,
                    "source_bytes": 40,
                    "cold_ms": 1500,
                    "exit": 0,
                    "incomplete": None,
                    "diagnostic_counts": {},
                    "counters": {},
                    "sessions": 2,
                }
            ],
        )

    def test_index_command_selects_only_its_agent(self):
        calls = []

        def invoke(binary, index, env, args, timeout, deadline):
            calls.append(args)
            return {"seconds": 1, "exit": 0, "diagnostic_counts": {}}

        self.run_agent(invoke)
        self.assertEqual(calls, [["index", "--agent=pi"]])

    def test_fatal_exit_is_recorded_then_raised(self):
        result = {"seconds": 1, "exit": 2, "diagnostic_counts": {"fatal": 1}}
        with self.assertRaisesRegex(RuntimeError, "cli_fatal"):
            self.run_agent(lambda *_: result)

    def test_failure_is_recorded_then_reraised(self):
        def timeout(*_):
            raise TimeoutError

        emitted = []
        with mock.patch.object(benchmark, "emit", emitted.append):
            with self.assertRaises(TimeoutError):
                benchmark.attempt({"per_agent": "pi"}, timeout)
        self.assertEqual(
            [{k: v for k, v in e.items() if k != "elapsed_seconds"} for e in emitted],
            [{"per_agent": "pi", "failure": "TimeoutError"}],
        )


if __name__ == "__main__":
    unittest.main()
