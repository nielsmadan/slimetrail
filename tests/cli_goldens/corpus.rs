use rusqlite::Connection;
use serde_json::json;
use std::{
    fs::{self, File, OpenOptions},
    io::Write as _,
    path::Path,
    time::{Duration, SystemTime},
};

const CLAUDE: &str = "claude/projects/project/claude-canonical.jsonl";
pub(super) const HELD: &str = "claude/projects/project/held.jsonl";
pub(super) const OPENCODE: &str = "data/opencode/opencode.db";
const FIXTURE_MTIME: u64 = 1_786_363_200;

pub(super) fn write(root: &Path, path: &str, data: impl AsRef<[u8]>) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, data).unwrap();
    set_mtime(&path, FIXTURE_MTIME);
}

fn set_mtime(path: &Path, seconds: u64) {
    File::open(path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

pub(super) fn append_claude(root: &Path, data: &[u8], seconds_after_fixture_mtime: u64) {
    let path = root.join(CLAUDE);
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(data)
        .unwrap();
    set_mtime(&path, FIXTURE_MTIME + seconds_after_fixture_mtime);
}

fn database(root: &Path, path: &str, schema: &str, rows: &str) {
    write(root, path, "");
    let path = root.join(path);
    {
        let db = Connection::open(&path).unwrap();
        db.execute_batch(schema).unwrap();
        db.execute_batch(rows).unwrap();
    }
    set_mtime(&path, FIXTURE_MTIME);
}

pub(super) fn populate(root: &Path) {
    write(
        root,
        CLAUDE,
        concat!(
            include_str!("../fixtures/jsonl/claude.jsonl"),
            include_str!("../fixtures/cli-goldens/claude-wrappers.jsonl"),
        ),
    );
    let child = json!({
        "type": "user", "sessionId": "claude-canonical", "agentId": "worker",
        "uuid": "worker-prompt", "cwd": "/fixture/project",
        "timestamp": "2026-08-10T10:22:00Z", "message": {"content": "needle child prompt"}
    });
    write(
        root,
        "claude/projects/project/claude-canonical/subagents/agent-worker.jsonl",
        format!("{child}\n"),
    );
    let held = json!({
        "type": "user", "sessionId": "held", "uuid": "held-prompt", "cwd": "/fixture/project",
        "timestamp": "2026-08-10T10:23:00Z", "message": {"content": "needle excludedphrase"}
    });
    write(root, HELD, format!("{held}\n"));

    let packed = ruzstd::encoding::compress_to_vec(
        include_bytes!("../fixtures/jsonl/codex.jsonl").as_slice(),
        ruzstd::encoding::CompressionLevel::Fastest,
    );
    write(
        root,
        "codex/sessions/2026/08/10/rollout-child.jsonl.zst",
        packed,
    );
    write(
        root,
        "codex/sessions/2026/08/10/rollout-root-thread.jsonl",
        concat!(
            r#"{"type":"session_meta","payload":{"id":"root-thread","cwd":"/fixture/project","source":"cli"}}"#,
            "\n",
            r#"{"type":"response_item","timestamp":"2026-08-10T10:04:00Z","payload":{"type":"message","role":"user","content":"needle root prompt"}}"#,
            "\n",
            r#"{"type":"response_item","timestamp":"2026-08-10T10:06:00Z","payload":{"type":"message","role":"assistant","content":"Checking the root"}}"#,
            "\n",
        ),
    );
    write(
        root,
        "cursor/projects/project/agent-transcripts/cursor-main/cursor-main.jsonl",
        include_str!("../fixtures/jsonl/cursor.jsonl"),
    );
    write(
        root,
        "cursor-config/chats/project/cursor-main/meta.json",
        r#"{"cwd":"/fixture/project","title":"Cursor title","createdAtMs":1786356360000,"updatedAtMs":1786356480000}"#,
    );
    write(
        root,
        ".factory/sessions/project/droid-canonical.jsonl",
        include_str!("../fixtures/jsonl/droid.jsonl"),
    );
    write(
        root,
        "pi/sessions/project/pi-canonical.jsonl",
        include_str!("../fixtures/jsonl/pi.jsonl"),
    );

    write(root, "antigravity/conversations/agy-main.pb", "synthetic");
    write(
        root,
        "antigravity/brain/agy-main/.system_generated/logs/transcript_full.jsonl",
        concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-08-10T10:00:00Z","content":"<USER_REQUEST>needle antigravity café 🦀</USER_REQUEST>"}"#,
            "\n",
        ),
    );
    database(
        root,
        "antigravity/conversation_summaries.db",
        include_str!("../fixtures/antigravity-summary-schema.sql"),
        r#"INSERT INTO conversation_summaries(conversation_id,title,step_count,last_modified_time,workspace_uris)
            VALUES('agy-main','Antigravity title',1,'2026-08-10 10:00:00+00:00','["file:///fixture/project"]');"#,
    );
    database(
        root,
        "devin/cli/sessions.db",
        include_str!("../fixtures/devin-schema.sql"),
        r#"INSERT INTO sessions VALUES('devin-main','/fixture/project','Devin title',1786356600,1786356900,1,0);
           INSERT INTO message_nodes(session_id,node_id,parent_node_id,chat_message,created_at,metadata)
           VALUES('devin-main',1,NULL,'{"role":"user","content":"needle devin café 🦀","metadata":{"is_user_input":true,"telemetry":{"source":"user"}}}',1786356660,'{}');"#,
    );
    database(
        root,
        OPENCODE,
        include_str!("../fixtures/opencode-schema.sql"),
        r#"INSERT INTO session_v2(id,directory,path,title,time_created,time_updated)
           VALUES('opencode-main','/fixture/project','','OpenCode title',1786356900000,1786357200000);
           INSERT INTO session_message(id,session_id,type,seq,time_created,time_updated,data)
           VALUES('oc-message','opencode-main','user',1,1786356901000,1786356901000,'{"text":"needle opencode café 🦀","time":{"created":1786356901000}}');"#,
    );
}

fn add_rows(root: &Path, path: &str, rows: &str) {
    let path = root.join(path);
    Connection::open(&path)
        .unwrap()
        .execute_batch(rows)
        .unwrap();
    set_mtime(&path, FIXTURE_MTIME);
}

pub(super) fn add_native_database_sessions(root: &Path) {
    database(
        root,
        "antigravity/conversations/agy-native.db",
        include_str!("../fixtures/antigravity-steps-schema.sql"),
        include_str!("../fixtures/cli-goldens/antigravity-native.sql"),
    );
    add_rows(
        root,
        "antigravity/conversation_summaries.db",
        r#"INSERT INTO conversation_summaries(conversation_id,title,step_count,last_modified_time,workspace_uris)
            VALUES('agy-native','Native database title',2,'2026-08-10 10:02:00+00:00','["file:///fixture/project"]');"#,
    );
    add_rows(
        root,
        "devin/cli/sessions.db",
        r#"INSERT INTO subagent_heads VALUES('devin-main','helper',22,1786356840);
           INSERT INTO message_nodes(session_id,node_id,parent_node_id,chat_message,created_at,metadata) VALUES
           ('devin-main',21,NULL,'{"role":"user","content":"dbcase devin task","metadata":{"is_user_input":true,"telemetry":{"source":"subagent_task"}}}',1786356780,'{}'),
           ('devin-main',22,21,'{"role":"assistant","content":"dbcase devin reply","metadata":{"telemetry":{"source":"assistant"}}}',1786356840,'{}');"#,
    );
    add_rows(
        root,
        OPENCODE,
        r#"INSERT INTO session_v2(id,parent_id,directory,path,title,time_created,time_updated)
           VALUES('opencode-child','opencode-main','/fixture/project','','Child title',1786356960000,1786357020000);
           INSERT INTO session_message(id,session_id,type,seq,time_created,time_updated,data)
           VALUES('oc-child-message','opencode-child','user',1,1786356961000,1786356961000,'{"text":"dbcase opencode child","time":{"created":1786356961000}}');"#,
    );
}

pub(super) fn add_archive(root: &Path) {
    write(
        root,
        "data/ringleader/archive/project/claude-archived.jsonl",
        r#"{"type":"user","sessionId":"claude-archived","uuid":"archive-prompt","cwd":"/fixture/project","timestamp":"2026-08-10T10:24:00Z","message":{"content":"archivecase standalone transcript"}}"#
            .to_owned() + "\n",
    );
    write(
        root,
        "data/ringleader/archive/project/claude-canonical.jsonl",
        r#"{"type":"user","sessionId":"claude-canonical","uuid":"duplicate-prompt","cwd":"/fixture/project","timestamp":"2026-08-10T10:25:00Z","message":{"content":"archivecase duplicate transcript"}}"#
            .to_owned() + "\n",
    );
}

pub(super) fn add_wrapper_first_sessions(root: &Path) {
    write(
        root,
        "claude/projects/project/reminder-first.jsonl",
        include_str!("../fixtures/cli-goldens/claude-reminder-first.jsonl"),
    );
    write(
        root,
        "codex/sessions/2026/08/10/rollout-environment-first.jsonl",
        include_str!("../fixtures/cli-goldens/codex-environment-first.jsonl"),
    );
}
