// Durable conversation store for basic-chat.
//
// The chat grain keeps conversations in an in-memory map (see `AppCtx`
// in main.rs); this module write-throughs every mutation to a SQLite
// file in the grain's private state dir so a hibernation / restart no
// longer wipes a user's history. The in-memory map stays the hot path
// and the borrow-friendly representation; the store is loaded lazily,
// once per user per process lifetime, on first access.
//
// Keyed by the stable `X-Darude-User-Id` — the same key
// the in-memory map uses. We never store names (the platform owns
// identity); only the user id, the per-user logical conversation id
// ("c1", "c2", ...), titles, message rows, and the debug record below.
//
// Compaction is non-destructive. The `messages` table is the complete,
// untouched transcript. Two append-only side tables hold the debug
// record context compaction produces and consumes:
//   - `summaries`: every summary the compactor ever wrote, versioned
//     by `seq`. The newest covers a prefix of `covered` messages and
//     is what gets sent to the model in place of that prefix; the
//     older versions are kept purely so the history stays inspectable.
//   - `steps`: the agent loop's per-turn trace (model turns + tool
//     calls with their args and results), attached to the assistant
//     message that produced them.
//   - `contexts`: one prompt snapshot per agent turn — the exact
//     message list this grain sent to the model (personality, the
//     multi-user briefing, the live summary, the verbatim tail), plus
//     the reconstructed provider-side system prompt and the tool set
//     offered that turn. Attached to the assistant message the turn
//     produced, for the diagnostics UI.
//
// With no state dir (standalone / test runs without DARUDE_STATE_DIR)
// the store falls back to an in-memory SQLite db: every method still
// works, nothing persists across restart — i.e. exactly the old
// behavior.

use darude_runtime::now_millis;
use std::cell::RefCell;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::{Attachment, Conversation, Message, Step, SummaryState};

const DB_FILE: &str = "chat.db";

/// One persisted summary version, as served to the debug UI.
#[derive(Serialize)]
pub struct SummaryRow {
    pub seq: i64,
    /// Number of leading messages this summary folds in.
    pub covered: i64,
    pub content: String,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
}

/// One persisted agent step, as served to the debug UI.
#[derive(Serialize)]
pub struct StepRow {
    /// The assistant message (its index in the conversation) this step
    /// belongs to.
    #[serde(rename = "messageIdx")]
    pub message_idx: i64,
    #[serde(rename = "stepIdx")]
    pub step_idx: i64,
    /// "modelTurn" | "toolResult".
    pub kind: String,
    #[serde(rename = "toolName")]
    pub tool_name: String,
    #[serde(rename = "toolArgs")]
    pub tool_args: String,
    #[serde(rename = "toolLabel")]
    pub tool_label: String,
    #[serde(rename = "durationMs")]
    pub duration_ms: u32,
    pub content: String,
    #[serde(rename = "inputTokens")]
    pub input_tokens: i64,
    #[serde(rename = "outputTokens")]
    pub output_tokens: i64,
    /// Prompt-cache accounting on modelTurn steps, vendor-normalized:
    /// the portions of input_tokens served from / newly written to the
    /// prompt cache (0 when unreported). cacheRead/inputTokens is the
    /// turn's cache hit rate — the diagnostics use.
    #[serde(rename = "cacheReadTokens")]
    pub cache_read_tokens: i64,
    #[serde(rename = "cacheWriteTokens")]
    pub cache_write_tokens: i64,
    /// Binary payloads the tool result carried (base64), rendered in
    /// the tool badge / debug UI.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blobs: Vec<Attachment>,
}

/// One persisted per-turn prompt snapshot, as served to the
/// diagnostics UI. `data` is the JSON blob `record_context` stored:
/// `{model, basePrompt, messages, tools}`.
#[derive(Serialize)]
pub struct ContextRow {
    /// The assistant message (its index in the conversation) this
    /// turn produced.
    #[serde(rename = "messageIdx")]
    pub message_idx: i64,
    pub data: serde_json::Value,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
}

pub struct TaskRow {
    pub id: String,
    pub owner: String,
    pub conversation: String,
    pub request: usize,
    pub reply: Option<usize>,
    pub status: String,
    pub updated_at: i64,
}

pub struct Store {
    // basic-chat runs on a current-thread runtime / LocalSet, so a
    // !Send RefCell<Connection> behind an Rc is fine — every handler
    // and spawned task lives on the one thread.
    conn: RefCell<Connection>,
}

impl Store {
    /// Open (or create) the conversation db under `state_dir`. With no
    /// state dir, use an in-memory db so the grain still runs (tests,
    /// unsandboxed) — it just won't survive a restart.
    pub fn open(state_dir: Option<&Path>) -> anyhow::Result<Self> {
        let conn = match state_dir {
            Some(dir) => Connection::open(dir.join(DB_FILE))?,
            None => Connection::open_in_memory()?,
        };
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS conversations (
               user_id    TEXT    NOT NULL,
               id         TEXT    NOT NULL,
               title      TEXT    NOT NULL,
               created_at INTEGER NOT NULL,
               seq        INTEGER NOT NULL,
               PRIMARY KEY (user_id, id)
             );
             CREATE TABLE IF NOT EXISTS messages (
               user_id         TEXT    NOT NULL,
               conversation_id TEXT    NOT NULL,
               idx             INTEGER NOT NULL,
               role            TEXT    NOT NULL,
               content         TEXT    NOT NULL,
               author          TEXT    NOT NULL DEFAULT '',
               author_id       TEXT    NOT NULL DEFAULT '',
               PRIMARY KEY (user_id, conversation_id, idx)
             );
             CREATE TABLE IF NOT EXISTS summaries (
               user_id         TEXT    NOT NULL,
               conversation_id TEXT    NOT NULL,
               seq             INTEGER NOT NULL,
               covered         INTEGER NOT NULL,
               content         TEXT    NOT NULL,
               created_at      INTEGER NOT NULL,
               PRIMARY KEY (user_id, conversation_id, seq)
             );
             CREATE TABLE IF NOT EXISTS steps (
               user_id         TEXT    NOT NULL,
               conversation_id TEXT    NOT NULL,
               message_idx     INTEGER NOT NULL,
               step_idx        INTEGER NOT NULL,
               kind            TEXT    NOT NULL,
               tool_name       TEXT    NOT NULL,
               tool_args       TEXT    NOT NULL,
               content         TEXT    NOT NULL,
               input_tokens    INTEGER NOT NULL,
               output_tokens   INTEGER NOT NULL,
               PRIMARY KEY (user_id, conversation_id, message_idx, step_idx)
             );
             CREATE TABLE IF NOT EXISTS contexts (
               user_id         TEXT    NOT NULL,
               conversation_id TEXT    NOT NULL,
               message_idx     INTEGER NOT NULL,
               data            TEXT    NOT NULL,
               created_at      INTEGER NOT NULL,
               PRIMARY KEY (user_id, conversation_id, message_idx)
             );
             CREATE TABLE IF NOT EXISTS tasks (
               id TEXT PRIMARY KEY, owner TEXT NOT NULL, conversation TEXT NOT NULL,
               request_idx INTEGER NOT NULL, reply_idx INTEGER,
               status TEXT NOT NULL, updated_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS tasks_by_reply ON tasks(conversation,reply_idx,owner);
             CREATE INDEX IF NOT EXISTS tasks_by_time ON tasks(updated_at DESC);
             CREATE TABLE IF NOT EXISTS task_events (task TEXT NOT NULL, data TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS task_events_by_task ON task_events(task);
             CREATE TABLE IF NOT EXISTS settings (
               user_id     TEXT NOT NULL PRIMARY KEY,
               personality TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS model_prefs (
               user_id  TEXT NOT NULL PRIMARY KEY,
               selected TEXT NOT NULL,
               recents  TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS reminders (
               memo_id         TEXT NOT NULL PRIMARY KEY,
               memo            TEXT NOT NULL,
               wake            TEXT NOT NULL,
               conversation_id TEXT NOT NULL,
               user_id         TEXT NOT NULL,
               user_name       TEXT NOT NULL,
               created_at      INTEGER NOT NULL
             );",
        )?;
        // Migrate older databases: `author` (message attribution for the
        // multi-user thread), `author_id` (the author's opaque user id,
        // for avatar display), `attachments` (base64 image/PDF
        // payloads, as a JSON array), and `model` (the provider-reported
        // model on assistant replies) were added after the initial
        // schema. `CREATE TABLE IF NOT EXISTS` won't add them, so ALTER
        // and ignore the "duplicate column" error on dbs that already
        // have them.
        for col in ["author", "author_id", "attachments", "model"] {
            if let Err(e) = conn.execute(
                &format!("ALTER TABLE messages ADD COLUMN {col} TEXT NOT NULL DEFAULT ''"),
                [],
            ) {
                let msg = e.to_string();
                if !msg.contains("duplicate column") {
                    return Err(e.into());
                }
            }
        }
        // Same treatment for `steps.blobs` (binary tool-result payloads,
        // as a JSON array of base64 attachments) and the per-message
        // creation timestamp (0 = stored before the column existed;
        // the UI hides the time for those).
        for stmt in [
            "ALTER TABLE steps ADD COLUMN tool_label TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE steps ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE steps ADD COLUMN blobs TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE messages ADD COLUMN created_at INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE messages ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT 0",
            // Tool handles the model expanded in this conversation (a
            // JSON string array). Replayed as AgentRequest.expandedHandles
            // so tool sets stay expanded across turns.
            "ALTER TABLE conversations ADD COLUMN expanded TEXT NOT NULL DEFAULT ''",
            // Prompt-cache accounting per model-turn step (0 before the
            // columns existed / when the vendor reports none).
            "ALTER TABLE steps ADD COLUMN cache_read_tokens INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE steps ADD COLUMN cache_write_tokens INTEGER NOT NULL DEFAULT 0",
            // Per-user agent step budget (0 = provider default).
            "ALTER TABLE settings ADD COLUMN max_steps INTEGER NOT NULL DEFAULT 0",
            // Optional review applies to new interactive tasks by this sender.
            "ALTER TABLE settings ADD COLUMN review_tools INTEGER NOT NULL DEFAULT 0",
        ] {
            if let Err(e) = conn.execute(stmt, []) {
                let msg = e.to_string();
                if !msg.contains("duplicate column") {
                    return Err(e.into());
                }
            }
        }
        Ok(Self { conn: RefCell::new(conn) })
    }

    pub fn start_task(
        &self,
        id: &str,
        owner: &str,
        conversation: &str,
        request: usize,
    ) -> rusqlite::Result<()> {
        self.conn.borrow().execute(
            "INSERT INTO tasks (id,owner,conversation,request_idx,status,updated_at)
             VALUES (?1,?2,?3,?4,'running',?5)",
            params![id, owner, conversation, request as i64, now_millis() as i64],
        )?;
        Ok(())
    }

    // A started call without a finish must stay unconfirmed across restarts.
    pub fn log_call(&self, task: &str, data: &serde_json::Value) -> rusqlite::Result<()> {
        self.conn
            .borrow()
            .execute("INSERT INTO task_events VALUES (?1,?2)", params![task, data.to_string()])?;
        Ok(())
    }

    pub fn call_log(&self, task: &str) -> rusqlite::Result<Vec<serde_json::Value>> {
        let conn = self.conn.borrow();
        let mut s = conn.prepare("SELECT data FROM task_events WHERE task=?1 ORDER BY rowid")?;
        let rows = s.query_map([task], |r| {
            let data: String = r.get(0)?;
            Ok(serde_json::json!({"t":"tool","d":serde_json::from_str::<serde_json::Value>(&data).unwrap_or_default()}))
        })?;
        rows.collect()
    }

    pub fn finish_task(&self, id: &str, status: &str, reply: usize) -> rusqlite::Result<()> {
        let mut conn = self.conn.borrow_mut();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE tasks SET status=?1,reply_idx=?2,updated_at=?3 WHERE id=?4",
            params![status, reply as i64, now_millis() as i64, id],
        )?;
        tx.execute("DELETE FROM task_events WHERE task=?1", [id])?;
        tx.commit()
    }

    pub fn tasks(&self) -> rusqlite::Result<Vec<TaskRow>> {
        fn message_index(column: usize, value: i64) -> rusqlite::Result<usize> {
            usize::try_from(value)
                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
        }

        let conn = self.conn.borrow();
        let mut s = conn.prepare(
            "SELECT id,owner,conversation,request_idx,reply_idx,status,updated_at FROM tasks
             WHERE status='running' OR id IN (SELECT id FROM tasks WHERE status!='running'
               ORDER BY updated_at DESC, rowid DESC LIMIT 60)
             ORDER BY (status='running') DESC, updated_at DESC, rowid DESC",
        )?;
        let rows = s.query_map([], |r| {
            Ok(TaskRow {
                id: r.get(0)?,
                owner: r.get(1)?,
                conversation: r.get(2)?,
                request: message_index(3, r.get(3)?)?,
                reply: r.get::<_, Option<i64>>(4)?.map(|v| message_index(4, v)).transpose()?,
                status: r.get(5)?,
                updated_at: r.get(6)?,
            })
        })?;
        rows.collect()
    }

    pub fn owns_reply(&self, user: &str, conversation: &str, reply: usize) -> bool {
        self.conn.borrow().query_row(
            "SELECT EXISTS (SELECT 1 FROM tasks WHERE owner=?1 AND conversation=?2 AND reply_idx=?3)",
            params![user,conversation,reply as i64],|r|r.get(0)).unwrap_or(false)
    }

    /// The user's selected model id and recently-used model ids (most
    /// recent first). Empty / `[]` if never set.
    pub fn get_model_prefs(&self, user_id: &str) -> rusqlite::Result<(String, Vec<String>)> {
        let row = self
            .conn
            .borrow()
            .query_row(
                "SELECT selected, recents FROM model_prefs WHERE user_id = ?1",
                params![user_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?;
        Ok(match row {
            Some((selected, recents)) => {
                (selected, serde_json::from_str(&recents).unwrap_or_default())
            }
            None => (String::new(), Vec::new()),
        })
    }

    /// Upsert the user's selected model + recents list.
    pub fn set_model_prefs(
        &self,
        user_id: &str,
        selected: &str,
        recents: &[String],
    ) -> rusqlite::Result<()> {
        let recents_json = serde_json::to_string(recents).unwrap_or_else(|_| "[]".to_string());
        self.conn.borrow().execute(
            "INSERT INTO model_prefs (user_id, selected, recents) VALUES (?1, ?2, ?3)
             ON CONFLICT(user_id) DO UPDATE SET
               selected = excluded.selected, recents = excluded.recents",
            params![user_id, selected, recents_json],
        )?;
        Ok(())
    }

    /// The user's configurable personality prompt, or empty if unset.
    pub fn get_personality(&self, user_id: &str) -> rusqlite::Result<String> {
        self.conn
            .borrow()
            .query_row(
                "SELECT personality FROM settings WHERE user_id = ?1",
                params![user_id],
                |r| r.get(0),
            )
            .optional()
            .map(|o| o.unwrap_or_default())
    }

    /// Set (or clear) the user's personality prompt.
    pub fn set_personality(&self, user_id: &str, personality: &str) -> rusqlite::Result<()> {
        self.conn.borrow().execute(
            "INSERT INTO settings (user_id, personality) VALUES (?1, ?2)
             ON CONFLICT(user_id) DO UPDATE SET personality = excluded.personality",
            params![user_id, personality],
        )?;
        Ok(())
    }

    pub fn review_tools(&self, user_id: &str) -> rusqlite::Result<bool> {
        self.conn
            .borrow()
            .query_row(
                "SELECT review_tools FROM settings WHERE user_id = ?1",
                params![user_id],
                |row| row.get(0),
            )
            .optional()
            .map(|value| value.unwrap_or(false))
    }

    pub fn set_review_tools(&self, user_id: &str, review: bool) -> rusqlite::Result<()> {
        self.conn.borrow().execute(
            "INSERT INTO settings (user_id, personality, review_tools) VALUES (?1, '', ?2)
             ON CONFLICT(user_id) DO UPDATE SET review_tools = excluded.review_tools",
            params![user_id, review],
        )?;
        Ok(())
    }

    /// The user's agent step budget per turn (0 = provider default).
    pub fn get_max_steps(&self, user_id: &str) -> rusqlite::Result<u32> {
        self.conn
            .borrow()
            .query_row("SELECT max_steps FROM settings WHERE user_id = ?1", params![user_id], |r| {
                r.get(0)
            })
            .optional()
            .map(|o| o.unwrap_or_default())
    }

    /// Set the user's agent step budget (0 resets to the provider default).
    pub fn set_max_steps(&self, user_id: &str, max_steps: u32) -> rusqlite::Result<()> {
        self.conn.borrow().execute(
            "INSERT INTO settings (user_id, personality, max_steps) VALUES (?1, '', ?2)
             ON CONFLICT(user_id) DO UPDATE SET max_steps = excluded.max_steps",
            params![user_id, max_steps],
        )?;
        Ok(())
    }

    /// Load a user's conversations (newest first) with their messages
    /// and current (latest) summary, and the next conversation seq to
    /// mint. The directory uses this same descending sequence order.
    /// The room reverses it on load to make new conversations append-only. `next_id` is
    /// `max(seq) + 1`, or 1 for a new user.
    pub fn load_user(&self, user_id: &str) -> rusqlite::Result<(Vec<Conversation>, u32)> {
        let conn = self.conn.borrow();
        let mut stmt = conn.prepare(
            "SELECT id, title, created_at, seq, expanded FROM conversations
             WHERE user_id = ?1 ORDER BY seq DESC",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;

        let mut conversations = Vec::new();
        let mut max_seq: i64 = 0;
        for row in rows {
            let (id, title, created_at, seq, expanded) = row?;
            max_seq = max_seq.max(seq);
            let messages = load_messages(&conn, user_id, &id)?;
            let summary = latest_summary(&conn, user_id, &id)?;
            conversations.push(Conversation {
                id,
                title,
                messages,
                created_at: created_at as u128,
                summary,
                expanded: serde_json::from_str(&expanded).unwrap_or_default(),
            });
        }
        Ok((conversations, (max_seq + 1) as u32))
    }

    /// Persist the set of tool handles the model has expanded in this
    /// conversation (stored as a JSON string array).
    pub fn update_expanded(
        &self,
        user_id: &str,
        conv_id: &str,
        handles: &[String],
    ) -> rusqlite::Result<()> {
        let json = serde_json::to_string(handles).unwrap_or_default();
        self.conn.borrow().execute(
            "UPDATE conversations SET expanded = ?3 WHERE user_id = ?1 AND id = ?2",
            params![user_id, conv_id, json],
        )?;
        Ok(())
    }

    /// Insert (or replace) a conversation row. The `seq` is the numeric
    /// part of the logical id ("c7" -> 7), which is monotonic per user.
    pub fn insert_conversation(&self, user_id: &str, c: &Conversation) -> rusqlite::Result<()> {
        let seq = seq_of(&c.id);
        self.conn.borrow().execute(
            "INSERT OR REPLACE INTO conversations (user_id, id, title, created_at, seq)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![user_id, c.id, c.title, c.created_at as i64, seq],
        )?;
        Ok(())
    }

    /// Append (or overwrite) one message at position `idx` in a
    /// conversation. `idx` is the message's index in the in-memory
    /// vec, so the store mirrors it exactly.
    pub fn append_message(
        &self,
        user_id: &str,
        conv_id: &str,
        idx: usize,
        m: &Message,
    ) -> rusqlite::Result<()> {
        let attachments = if m.attachments.is_empty() {
            String::new()
        } else {
            serde_json::to_string(&m.attachments).unwrap_or_default()
        };
        self.conn.borrow().execute(
            "INSERT OR REPLACE INTO messages
               (user_id, conversation_id, idx, role, content, author, author_id, attachments,
                model, created_at, duration_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                user_id,
                conv_id,
                idx as i64,
                m.role,
                m.content,
                m.author,
                m.author_id,
                attachments,
                m.model,
                m.created_at as i64,
                m.duration_ms as i64
            ],
        )?;
        Ok(())
    }

    /// Save an automatic first-message title or a collaborator's edit.
    pub fn update_title(&self, user_id: &str, conv_id: &str, title: &str) -> rusqlite::Result<()> {
        self.conn.borrow().execute(
            "UPDATE conversations SET title = ?3 WHERE user_id = ?1 AND id = ?2",
            params![user_id, conv_id, title],
        )?;
        Ok(())
    }

    /// Append a new summary version covering the first `covered`
    /// messages. Append-only: prior versions stay for inspection. The
    /// seq is allocated monotonically per conversation.
    pub fn insert_summary(
        &self,
        user_id: &str,
        conv_id: &str,
        covered: usize,
        content: &str,
    ) -> rusqlite::Result<()> {
        let conn = self.conn.borrow();
        let seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM summaries
             WHERE user_id = ?1 AND conversation_id = ?2",
            params![user_id, conv_id],
            |r| r.get(0),
        )?;
        conn.execute(
            "INSERT INTO summaries (user_id, conversation_id, seq, covered, content, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![user_id, conv_id, seq, covered as i64, content, now_millis()],
        )?;
        Ok(())
    }

    /// Record an agent turn's step trace, attached to the assistant
    /// message at `message_idx`.
    pub fn insert_steps(
        &self,
        user_id: &str,
        conv_id: &str,
        message_idx: usize,
        steps: &[Step],
    ) -> rusqlite::Result<()> {
        let conn = self.conn.borrow();
        for (i, s) in steps.iter().enumerate() {
            let blobs = if s.blobs.is_empty() {
                String::new()
            } else {
                serde_json::to_string(&s.blobs).unwrap_or_default()
            };
            conn.execute(
                "INSERT OR REPLACE INTO steps
                   (user_id, conversation_id, message_idx, step_idx, kind,
                    tool_name, tool_args, content, input_tokens, output_tokens, blobs,
                    cache_read_tokens, cache_write_tokens, tool_label, duration_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    user_id,
                    conv_id,
                    message_idx as i64,
                    i as i64,
                    s.kind,
                    s.tool_name,
                    s.tool_args,
                    s.content,
                    s.input_tokens as i64,
                    s.output_tokens as i64,
                    blobs,
                    s.cache_read_tokens as i64,
                    s.cache_write_tokens as i64,
                    s.tool_label,
                    s.duration_ms,
                ],
            )?;
        }
        Ok(())
    }

    /// Record the prompt snapshot for one agent turn, attached to the
    /// assistant message at `message_idx`. `data` is a JSON blob (see
    /// `context_snapshot` in main.rs).
    pub fn insert_context(
        &self,
        user_id: &str,
        conv_id: &str,
        message_idx: usize,
        data: &str,
    ) -> rusqlite::Result<()> {
        self.conn.borrow().execute(
            "INSERT OR REPLACE INTO contexts
               (user_id, conversation_id, message_idx, data, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![user_id, conv_id, message_idx as i64, data, now_millis()],
        )?;
        Ok(())
    }

    /// Every recorded prompt snapshot for a conversation, in turn
    /// order — what the diagnostics UI renders per agent turn.
    pub fn all_contexts(&self, user_id: &str, conv_id: &str) -> rusqlite::Result<Vec<ContextRow>> {
        let conn = self.conn.borrow();
        let mut stmt = conn.prepare(
            "SELECT message_idx, data, created_at FROM contexts
             WHERE user_id = ?1 AND conversation_id = ?2 ORDER BY message_idx ASC",
        )?;
        let rows = stmt.query_map(params![user_id, conv_id], |r| {
            let data: String = r.get(1)?;
            Ok(ContextRow {
                message_idx: r.get(0)?,
                data: serde_json::from_str(&data).unwrap_or(serde_json::Value::String(data)),
                created_at: r.get(2)?,
            })
        })?;
        rows.collect()
    }

    /// Every summary version for a conversation, oldest first — the
    /// non-destructive compaction record for the debug UI.
    pub fn all_summaries(&self, user_id: &str, conv_id: &str) -> rusqlite::Result<Vec<SummaryRow>> {
        let conn = self.conn.borrow();
        let mut stmt = conn.prepare(
            "SELECT seq, covered, content, created_at FROM summaries
             WHERE user_id = ?1 AND conversation_id = ?2 ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![user_id, conv_id], |r| {
            Ok(SummaryRow {
                seq: r.get(0)?,
                covered: r.get(1)?,
                content: r.get(2)?,
                created_at: r.get(3)?,
            })
        })?;
        rows.collect()
    }

    /// Every recorded agent step for a conversation, in turn + step
    /// order — the tool input/output record for the debug UI.
    pub fn all_steps(&self, user_id: &str, conv_id: &str) -> rusqlite::Result<Vec<StepRow>> {
        self.steps_in_range(user_id, conv_id, 0, i64::MAX as usize)
    }

    /// The steps attached to assistant messages in `[start, end)` —
    /// the windowed variant the lazy-loading chat log uses, so a tail
    /// fetch doesn't drag every old tool result (and its base64
    /// blobs) over the wire.
    pub fn steps_in_range(
        &self,
        user_id: &str,
        conv_id: &str,
        start: usize,
        end: usize,
    ) -> rusqlite::Result<Vec<StepRow>> {
        let conn = self.conn.borrow();
        let mut stmt = conn.prepare(
            "SELECT message_idx, step_idx, kind, tool_name, tool_args,
                    content, input_tokens, output_tokens, blobs,
                    cache_read_tokens, cache_write_tokens, tool_label, duration_ms
             FROM steps WHERE user_id = ?1 AND conversation_id = ?2
               AND message_idx >= ?3 AND message_idx < ?4
             ORDER BY message_idx ASC, step_idx ASC",
        )?;
        let rows = stmt.query_map(params![user_id, conv_id, start as i64, end as i64], |r| {
            let blobs: String = r.get(8)?;
            Ok(StepRow {
                message_idx: r.get(0)?,
                step_idx: r.get(1)?,
                kind: r.get(2)?,
                tool_name: r.get(3)?,
                tool_args: r.get(4)?,
                content: r.get(5)?,
                input_tokens: r.get(6)?,
                output_tokens: r.get(7)?,
                cache_read_tokens: r.get(9)?,
                cache_write_tokens: r.get(10)?,
                tool_label: r.get(11)?,
                duration_ms: r.get(12)?,
                blobs: serde_json::from_str(&blobs).unwrap_or_default(),
            })
        })?;
        rows.collect()
    }

    // --- Durable self-notifications (reminders) ------------------------
    // A reminder is the agent-side half of a durable held cap: it maps a
    // restore key (`memo_id`, == the SturdyRef objectId) to the instruction
    // (`memo`) to replay when the callback fires, plus where to replay it.
    // See platformd-rs/docs/durable-held-caps.md ("irreducible residue").

    pub fn insert_reminder(&self, r: &ReminderRow) -> rusqlite::Result<()> {
        self.conn.borrow().execute(
            "INSERT OR REPLACE INTO reminders
               (memo_id, memo, wake, conversation_id, user_id, user_name, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                r.memo_id,
                r.memo,
                r.wake,
                r.conversation_id,
                r.user_id,
                r.user_name,
                r.created_at
            ],
        )?;
        Ok(())
    }

    pub fn get_reminder(&self, memo_id: &str) -> rusqlite::Result<Option<ReminderRow>> {
        let conn = self.conn.borrow();
        let mut stmt = conn.prepare(
            "SELECT memo_id, memo, wake, conversation_id, user_id, user_name, created_at
             FROM reminders WHERE memo_id = ?1",
        )?;
        let mut rows = stmt.query_map(params![memo_id], ReminderRow::from_row)?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    /// Drop a reminder (on Watch.stop / forget). Idempotent.
    /// Not wired to any caller yet — kept for the stop/forget path.
    #[allow(dead_code)]
    pub fn delete_reminder(&self, memo_id: &str) -> rusqlite::Result<()> {
        self.conn.borrow().execute("DELETE FROM reminders WHERE memo_id = ?1", params![memo_id])?;
        Ok(())
    }

    /// All reminders, newest first (for a /reminders listing / debugging).
    /// Not wired to any caller yet — kept as the debugging entry point.
    #[allow(dead_code)]
    pub fn all_reminders(&self) -> rusqlite::Result<Vec<ReminderRow>> {
        let conn = self.conn.borrow();
        let mut stmt = conn.prepare(
            "SELECT memo_id, memo, wake, conversation_id, user_id, user_name, created_at
             FROM reminders ORDER BY created_at DESC",
        )?;
        let rows = stmt.query_map([], ReminderRow::from_row)?;
        rows.collect()
    }
}

/// A durable self-notification's stored half.
#[derive(Clone, Debug, PartialEq)]
pub struct ReminderRow {
    pub memo_id: String,
    pub memo: String,
    pub wake: String,
    pub conversation_id: String,
    pub user_id: String,
    pub user_name: String,
    pub created_at: i64,
}

impl ReminderRow {
    fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(ReminderRow {
            memo_id: r.get(0)?,
            memo: r.get(1)?,
            wake: r.get(2)?,
            conversation_id: r.get(3)?,
            user_id: r.get(4)?,
            user_name: r.get(5)?,
            created_at: r.get(6)?,
        })
    }
}

fn load_messages(
    conn: &Connection,
    user_id: &str,
    conv_id: &str,
) -> rusqlite::Result<Vec<Message>> {
    let mut stmt = conn.prepare(
        "SELECT role, content, author, author_id, attachments, model, created_at, duration_ms
         FROM messages
         WHERE user_id = ?1 AND conversation_id = ?2 ORDER BY idx ASC",
    )?;
    let rows = stmt.query_map(params![user_id, conv_id], |r| {
        let attachments: String = r.get(4)?;
        Ok(Message {
            role: r.get(0)?,
            content: r.get(1)?,
            attachments: serde_json::from_str(&attachments).unwrap_or_default(),
            author: r.get(2)?,
            author_id: r.get(3)?,
            model: r.get(5)?,
            created_at: r.get::<_, i64>(6)? as u64,
            duration_ms: r.get::<_, i64>(7)? as u64,
            tool_calls: Vec::new(),
            tool_results: Vec::new(),
        })
    })?;
    rows.collect()
}

/// The newest summary for a conversation, if any — the one compaction
/// currently builds context from.
fn latest_summary(
    conn: &Connection,
    user_id: &str,
    conv_id: &str,
) -> rusqlite::Result<Option<SummaryState>> {
    conn.query_row(
        "SELECT covered, content FROM summaries
         WHERE user_id = ?1 AND conversation_id = ?2 ORDER BY seq DESC LIMIT 1",
        params![user_id, conv_id],
        |r| Ok(SummaryState { covered: r.get::<_, i64>(0)? as usize, content: r.get(1)? }),
    )
    .optional()
}

/// Numeric part of a logical conversation id ("c12" -> 12). The id is
/// always `c<n>` (see `UserState::fresh`); anything unexpected maps to
/// 0, which only affects list ordering, never correctness.
fn seq_of(id: &str) -> i64 {
    id.trim_start_matches('c').parse().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: &str) -> Message {
        Message::text(role, content, "", "")
    }

    fn conv(id: &str, title: &str) -> Conversation {
        Conversation {
            id: id.into(),
            title: title.into(),
            messages: vec![],
            created_at: 0,
            summary: None,
            expanded: vec![],
        }
    }

    fn step(kind: &str, tool: &str, args: &str, content: &str) -> Step {
        Step {
            kind: kind.into(),
            tool_name: tool.into(),
            tool_args: args.into(),
            tool_label: "Web".into(),
            duration_ms: 245,
            content: content.into(),
            input_tokens: 1,
            output_tokens: 2,
            cache_read_tokens: 3,
            cache_write_tokens: 4,
            blobs: Vec::new(),
        }
    }

    #[test]
    fn task_indices_round_trip_and_reject_negative_values() {
        let store = Store::open(None).unwrap();
        store.start_task("task", "owner", "c1", 2).unwrap();
        let running = store.tasks().unwrap().pop().unwrap();
        assert_eq!((running.request, running.reply), (2, None));
        store.finish_task("task", "completed", 3).unwrap();
        assert_eq!(store.tasks().unwrap()[0].reply, Some(3));
        store.conn.borrow().execute("UPDATE tasks SET reply_idx = -1", []).unwrap();
        assert!(matches!(store.tasks(), Err(rusqlite::Error::IntegralValueOutOfRange(4, -1))));
    }

    #[test]
    fn round_trips_conversations_and_messages() {
        let store = Store::open(None).unwrap();
        store.insert_conversation("u1", &conv("c1", "new chat")).unwrap();
        store.append_message("u1", "c1", 0, &msg("user", "hello")).unwrap();
        store.append_message("u1", "c1", 1, &msg("assistant", "hi there")).unwrap();
        store.update_title("u1", "c1", "hello").unwrap();

        let (convs, next_id) = store.load_user("u1").unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].title, "hello");
        assert_eq!(convs[0].messages.len(), 2);
        assert_eq!(convs[0].messages[0].content, "hello");
        assert_eq!(convs[0].messages[1].role, "assistant");
        // The creation timestamp survives the round trip (stamped by
        // Message::text at construction).
        assert!(convs[0].messages[0].created_at > 0);
        assert_eq!(next_id, 2);

        // An agent turn's duration round-trips too.
        let mut timed = msg("assistant", "took a while");
        timed.duration_ms = 23000;
        store.append_message("u1", "c1", 2, &timed).unwrap();
        let (convs, _) = store.load_user("u1").unwrap();
        assert_eq!(convs[0].messages[2].duration_ms, 23000);
        assert_eq!(convs[0].messages[0].duration_ms, 0);
    }

    #[test]
    fn message_author_round_trips() {
        // The multi-user attribution: a user message keeps its author's
        // display name across a store round-trip; assistant messages
        // carry none.
        let store = Store::open(None).unwrap();
        store.insert_conversation("room", &conv("c1", "t")).unwrap();
        let user = Message::text("user", "hi", "Alice", "opaque-alice");
        store.append_message("room", "c1", 0, &user).unwrap();
        store.append_message("room", "c1", 1, &msg("assistant", "hello")).unwrap();

        let (convs, _) = store.load_user("room").unwrap();
        assert_eq!(convs[0].messages[0].author, "Alice");
        assert_eq!(convs[0].messages[0].author_id, "opaque-alice");
        assert_eq!(convs[0].messages[1].author, "");
        assert_eq!(convs[0].messages[1].author_id, "");
    }

    #[test]
    fn attachments_round_trip() {
        let store = Store::open(None).unwrap();
        store.insert_conversation("u1", &conv("c1", "t")).unwrap();
        let mut m = msg("user", "look at this");
        m.attachments.push(crate::Attachment {
            mime_type: "image/png".into(),
            file_name: "a.png".into(),
            data: "aGVsbG8=".into(),
            thumb: String::new(),
        });
        store.append_message("u1", "c1", 0, &m).unwrap();
        store.append_message("u1", "c1", 1, &msg("assistant", "nice")).unwrap();

        let (convs, _) = store.load_user("u1").unwrap();
        let got = &convs[0].messages[0].attachments;
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].mime_type, "image/png");
        assert_eq!(got[0].file_name, "a.png");
        assert_eq!(got[0].data, "aGVsbG8=");
        assert!(convs[0].messages[1].attachments.is_empty());
    }

    #[test]
    fn empty_user_starts_at_seq_one() {
        let store = Store::open(None).unwrap();
        let (convs, next_id) = store.load_user("nobody").unwrap();
        assert!(convs.is_empty());
        assert_eq!(next_id, 1);
    }

    #[test]
    fn newest_conversation_sorts_first() {
        let store = Store::open(None).unwrap();
        store.insert_conversation("u1", &conv("c1", "first")).unwrap();
        store.insert_conversation("u1", &conv("c2", "second")).unwrap();
        store.insert_conversation("u1", &conv("c3", "third")).unwrap();

        let (convs, next_id) = store.load_user("u1").unwrap();
        let titles: Vec<&str> = convs.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, vec!["third", "second", "first"]);
        assert_eq!(next_id, 4);
    }

    #[test]
    fn survives_reopen() {
        // The durability feature: a second Store opened on the same
        // file (a grain restart) sees everything the first one wrote,
        // including the latest summary and the step trace.
        let dir = std::env::temp_dir().join(format!("darude-chat-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join(DB_FILE));

        {
            let store = Store::open(Some(&dir)).unwrap();
            store.insert_conversation("u1", &conv("c1", "new chat")).unwrap();
            store.append_message("u1", "c1", 0, &msg("user", "remember me")).unwrap();
            store.update_title("u1", "c1", "remember me").unwrap();
            store.insert_summary("u1", "c1", 1, "user said remember me").unwrap();
            store
                .insert_steps("u1", "c1", 1, &[step("toolResult", "rustpad_getText", "{}", "ok")])
                .unwrap();
        } // drop: connection closed, like a process exit

        let store = Store::open(Some(&dir)).unwrap();
        let (convs, next_id) = store.load_user("u1").unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].title, "remember me");
        assert_eq!(convs[0].messages[0].content, "remember me");
        let summary = convs[0].summary.as_ref().unwrap();
        assert_eq!(summary.covered, 1);
        assert_eq!(summary.content, "user said remember me");
        assert_eq!(next_id, 2);

        let steps = store.all_steps("u1", "c1").unwrap();
        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].tool_name, "rustpad_getText");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summaries_are_versioned_and_non_destructive() {
        let store = Store::open(None).unwrap();
        store.insert_conversation("u1", &conv("c1", "t")).unwrap();
        store.insert_summary("u1", "c1", 2, "first fold").unwrap();
        store.insert_summary("u1", "c1", 5, "second fold").unwrap();

        // Both versions are kept...
        let all = store.all_summaries("u1", "c1").unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].seq, 1);
        assert_eq!(all[0].content, "first fold");
        assert_eq!(all[1].seq, 2);
        assert_eq!(all[1].covered, 5);

        // ...but load uses only the newest.
        let (convs, _) = store.load_user("u1").unwrap();
        let s = convs[0].summary.as_ref().unwrap();
        assert_eq!(s.covered, 5);
        assert_eq!(s.content, "second fold");
    }

    #[test]
    fn steps_recorded_per_turn_in_order() {
        let store = Store::open(None).unwrap();
        store.insert_conversation("u1", &conv("c1", "t")).unwrap();
        store
            .insert_steps(
                "u1",
                "c1",
                3,
                &[
                    step("modelTurn", "", "", "thinking"),
                    step("toolResult", "web_fetch", "{\"url\":\"x\"}", "{\"body\":\"y\"}"),
                ],
            )
            .unwrap();

        let steps = store.all_steps("u1", "c1").unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].message_idx, 3);
        assert_eq!(steps[0].step_idx, 0);
        assert_eq!(steps[0].kind, "modelTurn");
        // Cache accounting round-trips per step.
        assert_eq!(steps[0].cache_read_tokens, 3);
        assert_eq!(steps[0].cache_write_tokens, 4);
        assert_eq!(steps[1].tool_name, "web_fetch");
        assert_eq!(steps[1].tool_label, "Web");
        assert_eq!(steps[1].duration_ms, 245);
        assert_eq!(steps[1].tool_args, "{\"url\":\"x\"}");
    }

    #[test]
    fn contexts_round_trip_per_turn() {
        let store = Store::open(None).unwrap();
        store.insert_conversation("u1", &conv("c1", "t")).unwrap();
        let snap1 = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#;
        let snap2 = r#"{"model":"","messages":[{"role":"system","content":"be terse"}]}"#;
        store.insert_context("u1", "c1", 1, snap1).unwrap();
        store.insert_context("u1", "c1", 3, snap2).unwrap();

        let rows = store.all_contexts("u1", "c1").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].message_idx, 1);
        assert_eq!(rows[0].data["model"], "gpt-4o");
        assert_eq!(rows[1].message_idx, 3);
        assert_eq!(rows[1].data["messages"][0]["content"], "be terse");

        // Re-recording a turn replaces its snapshot, not stacks it.
        store.insert_context("u1", "c1", 1, snap2).unwrap();
        assert_eq!(store.all_contexts("u1", "c1").unwrap().len(), 2);
    }

    #[test]
    fn step_blobs_round_trip() {
        let store = Store::open(None).unwrap();
        store.insert_conversation("u1", &conv("c1", "t")).unwrap();
        let mut s =
            step("toolResult", "photoprism_getThumbnail", "{}", "{\"blob\":\"<blob://1>\"}");
        s.blobs.push(Attachment {
            mime_type: "image/jpeg".into(),
            file_name: "cat.jpg".into(),
            data: "aGVsbG8=".into(),
            thumb: String::new(),
        });
        store.insert_steps("u1", "c1", 0, &[s, step("modelTurn", "", "", "done")]).unwrap();

        let rows = store.all_steps("u1", "c1").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].blobs.len(), 1);
        assert_eq!(rows[0].blobs[0].mime_type, "image/jpeg");
        assert_eq!(rows[0].blobs[0].data, "aGVsbG8=");
        assert!(rows[1].blobs.is_empty());
    }

    #[test]
    fn personality_round_trips_and_is_per_user() {
        let store = Store::open(None).unwrap();
        assert_eq!(store.get_personality("u1").unwrap(), "");
        store.set_personality("u1", "talk like a pirate").unwrap();
        store.set_personality("u2", "be terse").unwrap();
        assert_eq!(store.get_personality("u1").unwrap(), "talk like a pirate");
        assert_eq!(store.get_personality("u2").unwrap(), "be terse");
        // Upsert overwrites.
        store.set_personality("u1", "be formal").unwrap();
        assert_eq!(store.get_personality("u1").unwrap(), "be formal");
    }

    #[test]
    fn model_prefs_round_trip() {
        let store = Store::open(None).unwrap();
        assert_eq!(store.get_model_prefs("u1").unwrap(), (String::new(), vec![]));
        store
            .set_model_prefs("u1", "gpt-4o", &["gpt-4o".into(), "claude-opus-4-8".into()])
            .unwrap();
        let (sel, recents) = store.get_model_prefs("u1").unwrap();
        assert_eq!(sel, "gpt-4o");
        assert_eq!(recents, vec!["gpt-4o".to_string(), "claude-opus-4-8".to_string()]);
    }

    #[test]
    fn users_are_isolated() {
        let store = Store::open(None).unwrap();
        store.insert_conversation("a", &conv("c1", "a-chat")).unwrap();
        store.insert_conversation("b", &conv("c1", "b-chat")).unwrap();
        store.append_message("a", "c1", 0, &msg("user", "secret-a")).unwrap();

        let (b_convs, _) = store.load_user("b").unwrap();
        assert_eq!(b_convs.len(), 1);
        assert_eq!(b_convs[0].title, "b-chat");
        assert!(b_convs[0].messages.is_empty());
    }
}
