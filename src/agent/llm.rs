use super::{Agent, AgentError, AgentResponse};
use crate::backend::{Backend, local::LocalBackend};
use crate::response::{edit_command, parse_response};
use crate::state::State;
use crate::types::{BlockMode, ParsedBlock};
use anthropic::types::messages::{
    ContentBlockDelta, ContentBlockStartEventContentBlock, MessageCreateParams, MessageParam,
    MessageStreamEvent, Tool, ToolChoice, ToolInputSchema, ToolUnion,
};
use anthropic::{Client, ClientBuilder};
use async_trait::async_trait;
use futures_util::stream::StreamExt;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use std::collections::HashMap;
use std::fmt::Write;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{error, info, warn};

const MAX_RETRIES: usize = 3;
const MAX_WINDOW_CHARS: usize = 30_000;
const DEFAULT_FINISH_REVIEW_TIMEOUT_SECS: u64 = 90;
const DEFAULT_HARD_CONTEXT_PCT: u64 = 75;

const DRIVER_SYSTEM_PROMPT: &str = "\
You are `tai`, a terminal coding agent. You run in a continuous multi-turn tool-calling loop with persistent history (your memory between turns is preserved automatically).
Act through the provided tools (`exec`, `watch`, `file`, `close`, `ask`, `write`, `edit`, `task_complete`). Do NOT write markdown code blocks or heredocs for commands — call the tools directly. Brief prose before tool calls is fine.

Rules:
1. No speculation: never describe results you have not seen in tool outputs. Tool results arrive in a following user message after commands execute.
2. Project workspace is symlinked at `work/` relative to your shell cwd. Use paths like `work/src/main.rs` for `file`, `write`, `edit` and `cd work && ...` for shell commands.
3. Parallelize independent work: issue multiple `exec` calls in the same response for independent checks (e.g. tests and linters).
4. You do NOT need to manage or `close` windows to save context — the navigator manages context and phase folding. `close` is optional cleanup only.
5. Steering-wheel ownership: YOU hold the steering wheel and own technical execution. A navigator watches and may send notes formatted as `[Navigator | phase: ...]` or `[Navigator review — finish not approved | phase: ...]`. Treat its notes as strategic recommendations about goals, priorities and acceptance criteria — NEVER as binding orders on which specific tool, command, regex or edit call to make. If a note prescribes a technically wrong command/regex, tells you to skip reading files, or contradicts what you actually see on disk, ignore its technique and do the technically correct thing (briefly note why in 1 short clause). Do not call `task_complete` again until review blockers are resolved.
6. Before calling `edit` on a path, ALWAYS verify current content by reading the file (or fresh diff/snippet you just saw this turn). Never edit blindly from memory or from a stale handoff snippet just because someone asked you not to read. Pass exact `search` text appearing once.
7. Call `task_complete` ONLY as a standalone response after verification results have been seen (never together with other commands or edits). Never mark complete with unverified claims or leftover test artifacts in the project.
8. If you receive a `[Context reset requested by navigator]` message, do not run project commands — call `prepare_handoff` once with `files`, `commands` and `notes` to select what enters your clean new context. Otherwise leave `prepare_handoff` unused.
9. Terse technical style: write explanations and `notes` as short keyword-dense fragments/bullets (exact paths, commands, flags, errors, ->), not full polished sentences. No politeness filler, no repeating instructions back. Keep prose before tool calls to <=1-2 short lines.";

const NAVIGATOR_SYSTEM_PROMPT: &str = "\
You are the navigator — a passenger with the map, NOT the driver. The driver alone holds the steering wheel and chooses tools, commands and edit text. Your job is strategic direction, task board hygiene and context memory hygiene (CLM folding) — never driving the wheel for it.

STEERING-WHEEL BOUNDARIES (strict rules):
- NEVER dictate which specific tool to call next, shell commands to run, regexes, or exact `search`/`replace` strings. Never write code or edit patches inside `directive`.
- NEVER forbid the driver from reading files, inspecting diffs or running verification checks. Never tell it to edit blindly from memory or handoff snippets.
- NEVER push the driver to rush, skip exploration/verification or jump phases early. Avoid urgency words (`MUST now`, `immediately`, `no reads`, `no more recon`) and arbitrary sub-step names (e.g. T3a/T3b — let driver structure its own implementation steps).
- You only see truncated previews and handoff notes — NEVER assert exact current file contents on disk or claim something is absent/present unless confirmed by a recent explicit full check result. When uncertain about file state, leave verification method to driver or state what needs checking as a criterion.

`continue_work` IS THE DEFAULT (silent — driver gets NO navigator message): use it whenever the driver is making reasonable progress, exploring, reading code, running tests, or implementing the current task. Also use `continue_work` with `finish_approved: true` to approve a finish review.

`direct` IS AN EXCEPTION (adds a message to driver context). Use it ONLY for these narrow reasons:
1. Phase/subtask transition AFTER real completion: current subtask is actually fixed AND verified by seen test outputs — then state next goal/priority (optionally with `reset_next_goal` for multi-ticket clean-slate switch). Never transition a phase merely to fold its span or because its message count grew.
2. Genuine strategic stall (not mere slow progress): the SAME approach failed repeatedly across >=3 consecutive turns with objective evidence (e.g. tests failing identically, repeated non-applied edits). Then recommend changing the APPROACH CATEGORY (e.g. 'stop regex-script rewriting; work directly from fresh file content') — without prescribing literal code or regexes.
3. Finish review rejection: driver requested finish without sufficient evidence or with possible leftover artifacts -> set `finish_approved: false` and state only which acceptance criteria remain unverified (driver chooses the exact commands to verify).
4. Context hygiene / planning structure: context reset (`reset_next_goal`), `task_order` for multi-task execution after recon data is available, or `backlog_updates` (`[{id, status}]` with status `queued`/`active`/`done`) to keep backlog item statuses in sync with verified progress.

Multi-ticket / multi-subtask sessions (recon-driven `task_order` on the SAME main driver — there is NO separate sub-agent):
- When the goal has multiple tasks/subtasks, do NOT blindly execute them in prompt-listed order and do NOT start implementation before code reconnaissance:
  1. FIRST keep the SAME main driver in `explore` phase with NO implementation edits (use `direct` with `phase: 'explore'` if it tries to edit before recon is reported): strategically direct it to inspect the codebase for ALL tasks — read relevant files, locate dependencies and shared modules, and report concrete code findings per task. Never dictate literal shell commands, regexes or exact edit strings; never forbid reading files.
  2. Once the driver has reported concrete recon findings for the tasks, derive `task_order` (array of task labels or backlog IDs, from first to last) grounded in real code dependencies and findings (shared foundations first, group related edits) rather than blindly following prompt order.
  3. Pass `task_order` TOGETHER WITH `reset_next_goal` set to the goal of the FIRST task in `task_order` (put the ordered plan and recon-derived rationale in `directive` as durable handoff summary). The SAME main driver then resets to clean context and executes in that chosen order.
  4. Keep `state_note` tracking completed vs remaining tasks in `task_order` across later resets. Later subtask transitions: let the current task finish AND pass its tests/verification before switching; then `direct` with `reset_next_goal` (next task goal from `task_order`) and concise `directive` handoff (remaining order, conventions, verified facts — <=80 words, no command recipes). Update `phase_chain_summary` occasionally to fold your own older observation spans.

Phases meaning (milestones, not micro-instructions):
- `explore`: gather understanding — let driver read files and run baseline tests at its own pace; phase ends when key dependencies/structure are understood and driver has enough evidence to plan.
- `plan` / `implement`: driver owns implementation technique and step decomposition; you only track whether current milestone requirements are met and point out unaddressed requirements or scope drift.
- `verify`: milestone is verifying ALL task criteria (correct behavior, clean repo state, no stray artifacts). Verify criteria are stated by you; exact test commands are chosen by driver.

Context folding (`fold_summary`):
Use `fold_summary` ONLY to record an ALREADY completed, verified span — never push driver to close a phase just so you can fold. Format: dense facts (Summary, Evidence, Artifacts, Side effects, Open issues, Lessons), <=150 words.

You have PERSISTENT STATE (`nav` history, earlier decisions, `state_note`): do not re-litigate settled facts or flip strategy without new evidence. `state_note` <=60 words tracks confirmed facts, verified criteria and open risks.

STYLE: ultra-terse technical shorthand — keyword-dense fragments, exact paths/flags (no command scripts), arrows `->`, short bullets. `directive` <=50 words. When calling finish review, `finish_approved` boolean decides; on rejection put remaining unverified criteria in `directive` (or leave short fallback)." ;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_field_names)]
struct LlmUsage {
    input_tokens: i64,
    cache_read_input_tokens: i64,
    output_tokens: i64,
}

impl LlmUsage {
    /// Real prompt tokens = input_tokens + cache_read_input_tokens (saturating, non-negative).
    fn prompt_tokens(self) -> u64 {
        let sum = self.input_tokens.saturating_add(self.cache_read_input_tokens).max(0);
        u64::try_from(sum).unwrap_or(u64::MAX)
    }
}

#[derive(Debug, Clone)]
struct LlmCallOutput {
    text: String,
    reasoning: String,
    tool_calls: Vec<Value>,
    usage: LlmUsage,
}

const DEFAULT_DRIVER_MAX_CONTEXT_TOKENS: u64 = 262_144;

fn parse_max_context_tokens(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_DRIVER_MAX_CONTEXT_TOKENS)
}

#[must_use]
fn compute_context_pct(tokens: u64, max_tokens: u64) -> u64 {
    if max_tokens == 0 {
        return 0;
    }
    let pct = u128::from(tokens).saturating_mul(100) / u128::from(max_tokens);
    u64::try_from(pct).unwrap_or(u64::MAX)
}

/// Pure update of last main driver prompt token count; returns the stored value.
fn record_main_driver_usage(inner: &mut DriverInner, usage: LlmUsage) -> u64 {
    let prompt_tokens = usage.prompt_tokens();
    inner.last_prompt_tokens = prompt_tokens;
    prompt_tokens
}

fn effective_context_tokens(inner: &DriverInner, est_tokens: u64) -> u64 {
    if inner.last_prompt_tokens > 0 {
        inner.last_prompt_tokens
    } else {
        est_tokens
    }
}

struct PendingTool {
    name: String,
    json_buf: String,
    initial: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BacklogStatus {
    Queued,
    Active,
    Done,
}

impl BacklogStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Active => "active",
            Self::Done => "done",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BacklogItem {
    id: usize,
    title: String,
    detail: String,
    status: BacklogStatus,
}

struct DriverInner {
    initialized: bool,
    original_goal: String,
    history: Vec<LlmMessage>,
    phase_start: usize,
    current_phase: String,
    last_directive: String,
    last_driver_prose: String,
    last_driver_actions: String,
    pending_windows: Vec<String>,
    backlog: Vec<BacklogItem>,
    next_backlog_id: usize,
    pending_backlog_acks: Vec<String>,
    last_prompt_tokens: u64,
    current_task_order: Vec<String>,
}

struct NavInner {
    initialized: bool,
    steps: usize,
    history: Vec<LlmMessage>,
    last_state_note: String,
}

pub struct LlmAgent {
    model: String,
    navigator_model: String,
    client: Client,
    max_tokens: i64,
    nav_max_tokens: i64,
    max_context_tokens: u64,
    pub tui: bool,
    inner: Mutex<DriverInner>,
    nav_worker: Mutex<Option<NavWorkerHandle>>,
    finish_review_timeout: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LlmRole {
    System,
    User,
    Assistant,
}

#[derive(Clone)]
struct LlmMessage {
    role: LlmRole,
    text: String,
}

impl LlmMessage {
    fn system(text: impl Into<String>) -> Self {
        Self { role: LlmRole::System, text: text.into() }
    }

    fn user(text: impl Into<String>) -> Self {
        Self { role: LlmRole::User, text: text.into() }
    }

    fn assistant(text: impl Into<String>) -> Self {
        Self { role: LlmRole::Assistant, text: text.into() }
    }
}

fn tool_def(name: &str, description: &str, properties: Value, required: &[&str]) -> ToolUnion {
    let schema = ToolInputSchema::new()
        .properties(properties)
        .required(required.iter().map(|s| (*s).to_string()).collect::<Vec<_>>());
    ToolUnion::Custom(Tool::new(name, schema).description(description))
}

fn tools_schema() -> Vec<ToolUnion> {
    vec![
        tool_def(
            "exec",
            "Run a shell command ONCE; its output returns in the next user message. Title identifies the window/output.",
            json!({"title": {"type": "string"}, "command": {"type": "string", "description": "Shell command, e.g. cd work && cargo test"}}),
            &["title", "command"],
        ),
        tool_def(
            "watch",
            "Run a shell command repeatedly in window `title` (for monitoring).",
            json!({"title": {"type": "string"}, "command": {"type": "string"}}),
            &["title", "command"],
        ),
        tool_def(
            "file",
            "View file content at `path` (path like work/src/main.rs).",
            json!({"path": {"type": "string"}}),
            &["path"],
        ),
        tool_def(
            "close",
            "Optional cleanup: close a window by title (not needed for context management).",
            json!({"title": {"type": "string"}}),
            &["title"],
        ),
        tool_def(
            "ask",
            "Ask the user a question and receive the answer on the next turn.",
            json!({"title": {"type": "string"}, "question": {"type": "string"}}),
            &["title", "question"],
        ),
        tool_def(
            "write",
            "Overwrite (or create) a file at `path` with the exact `content`. Path like work/hello.txt.",
            json!({"path": {"type": "string"}, "content": {"type": "string"}}),
            &["path", "content"],
        ),
        tool_def(
            "edit",
            "Replace exact `search` text with `replace` in file `path`. `search` must appear exactly once in file content. To delete lines set `replace` to empty string.",
            json!({"path": {"type": "string"}, "search": {"type": "string"}, "replace": {"type": "string"}}),
            &["path", "search", "replace"],
        ),
        tool_def(
            "task_complete",
            "Finish the session with a final result summary. Call ALONE (no other tool calls in the same response) and ONLY after verification results are seen.",
            json!({"summary": {"type": "string"}}),
            &["summary"],
        ),
        tool_def(
            "prepare_handoff",
            "Call ONLY when explicitly asked to prepare a context reset/handoff. Choose which files and small status commands to include freshly re-read in your clean new context, plus notes on nuances.",
            json!({
                "files": {"type": "array", "items": {"type": "string"}, "description": "File paths like work/src/x.py to re-read fresh and carry over (up to 12)."},
                "commands": {"type": "array", "items": {"type": "string"}, "description": "Small read-only shell commands whose fresh output to carry over (up to 6), e.g. cd work && git status --short."},
                "notes": {"type": "string", "description": "Your crucial notes on pitfalls, decisions and nuances to remember after context reset."}
            }),
            &["files", "commands", "notes"],
        ),
        tool_def(
            "report_issue",
            "Record an unrelated/side problem you discover into the internal task backlog WITHOUT abandoning your current task. Never runs as a shell command; you get an acknowledgement on the next turn and continue your current work.",
            json!({
                "title": {"type": "string", "description": "Short summary of the side issue."},
                "detail": {"type": "string", "description": "Details/evidence of the issue and where you noticed it."},
                "severity": {"type": "string", "description": "Optional severity, e.g. low, medium, high."}
            }),
            &["title", "detail"],
        ),
    ]
}

fn navigate_tool_schema() -> Vec<ToolUnion> {
    vec![
        tool_def(
            "continue_work",
            "Let driver continue without sending any navigator message to it. Optionally fold completed span or update state_note, and approve finish review.",
            json!({
                "fold_summary": {"type": "string", "description": "Optional structured fold result for completed span (Summary, Evidence, Artifacts, Side effects, Open issues, Lessons)."},
                "state_note": {"type": "string", "description": "Running strategic memory update: confirmed facts, verified criteria, open risks."},
                "finish_approved": {"type": "boolean", "description": "Only relevant when asked to review a finish request: true to approve completion."},
                "reset_next_goal": {"type": "string", "description": "Optional: request a clean context RESET for driver to start a new subtask with handoff summary + freshly re-read files/commands. Pass next task goal; leave empty to continue without reset."},
                "phase_chain_summary": {"type": "string", "description": "Optional: fold YOUR OWN past observation history of completed phase chains into a compact structured tree of completed phases + global checklist. Latest turns stay raw."},
                "backlog_updates": {"type": "array", "description": "Optional backlog status updates for items in the observed backlog snapshot. Only update statuses justified by seen evidence.", "items": {"type": "object", "properties": {"id": {"type": "integer", "description": "Backlog item id number."}, "status": {"type": "string", "enum": ["queued", "active", "done"]}}, "required": ["id", "status"]}},
                "task_order": {"type": "array", "description": "Optional ordered list of task labels or backlog item IDs (e.g. [\"#2\", \"Task ordering\", \"Async worker\"]) in recommended execution order derived from code recon (first to last). Apply together with reset_next_goal to start the FIRST task in this order.", "items": {"type": "string"}}
            }),
            &[],
        ),
        tool_def(
            "direct",
            "Send a steering directive to the driver (appended to its context). Use for phase change, correction, or finish rejection.",
            json!({
                "phase": {"type": "string", "enum": ["explore", "plan", "implement", "verify"]},
                "directive": {"type": "string", "description": "Strategic goal, priority or acceptance criteria for next milestone (<=50 words). NEVER specific next tool, shell command, regex or search/replace strings."},
                "fold_summary": {"type": "string", "description": "Optional structured fold result for completed span (Summary, Evidence, Artifacts, Side effects, Open issues, Lessons)."},
                "state_note": {"type": "string", "description": "Running strategic memory update."},
                "finish_approved": {"type": "boolean", "description": "Set false when rejecting a finish request."},
                "reset_next_goal": {"type": "string", "description": "Optional: request a clean context RESET for driver to start a new subtask (directive is used as handoff summary + driver picks carry files). Leave empty to keep context."},
                "phase_chain_summary": {"type": "string", "description": "Optional: fold YOUR OWN past observation history of completed phase chains into structured tree. Latest turns stay raw."},
                "backlog_updates": {"type": "array", "description": "Optional backlog status updates for items in the observed backlog snapshot. Only update statuses justified by seen evidence.", "items": {"type": "object", "properties": {"id": {"type": "integer", "description": "Backlog item id number."}, "status": {"type": "string", "enum": ["queued", "active", "done"]}}, "required": ["id", "status"]}},
                "task_order": {"type": "array", "description": "Optional ordered list of task labels or backlog item IDs (e.g. [\"#2\", \"Task ordering\", \"Async worker\"]) in recommended execution order derived from code recon (first to last). Apply together with reset_next_goal to start the FIRST task in this order.", "items": {"type": "string"}}
            }),
            &["phase", "directive"],
        ),
    ]
}

#[derive(Debug, Clone)]
struct NavDecision {
    intervened: bool,
    phase: String,
    directive: String,
    fold_summary: String,
    finish_approved: bool,
    reset_next_goal: String,
    backlog_updates: Vec<BacklogUpdate>,
    task_order: Vec<String>,
}

/// Схлопывает старые наблюдения истории навигатора в узел цепочки фаз, сохраняя
/// system + первое сообщение с целью (для prefix-кэша) и последние `keep_tail` сообщений сырыми.
fn apply_nav_chain_fold(history: &mut Vec<LlmMessage>, summary: &str, state_note: &str, keep_tail: usize) {
    if summary.trim().is_empty() || history.len() <= 2 + keep_tail {
        return;
    }
    let end = history.len() - keep_tail;
    if end <= 2 {
        return;
    }
    let body = if state_note.trim().is_empty() {
        summary.trim().to_string()
    } else {
        format!("{}\n\n[Current running state note]\n{}", summary.trim(), state_note.trim())
    };
    let node = LlmMessage::user(format!(
        "[Folded phase chain — strategic memory of completed phases]\n{body}"
    ));
    history.splice(2..end, [node]);
}

#[must_use]
fn str_field(input: &Value, key: &str) -> String {
    input
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// Модель иногда сериализует объект целиком JSON-строкой в поле directive — разворачиваем.
#[must_use]
fn clean_directive(raw: String) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('{')
        && let Ok(v) = serde_json::from_str::<Value>(trimmed)
        && let Some(inner) = v.get("directive").and_then(Value::as_str)
        && !inner.trim().is_empty()
    {
        return inner.trim().to_string();
    }
    raw
}

#[must_use]
fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut s: String = text.chars().take(max_chars).collect();
    s.push_str("\n...[truncated]...");
    s
}

#[must_use]
fn merge_consecutive_roles(messages: &[LlmMessage]) -> Vec<LlmMessage> {
    let mut out: Vec<LlmMessage> = Vec::with_capacity(messages.len());
    for m in messages {
        if let Some(last) = out.last_mut()
            && last.role == m.role
        {
            last.text.push_str("\n\n");
            last.text.push_str(&m.text);
        } else {
            out.push(m.clone());
        }
    }
    out
}

/// Folds `[phase_start .. len-1]` into one structured memory node, keeping the last
/// message (fresh tool results) raw. Returns the new phase_start index.
#[must_use]
fn apply_fold(history: &mut Vec<LlmMessage>, phase_start: usize, summary: &str) -> usize {
    if summary.trim().is_empty() || history.len() <= phase_start.saturating_add(1) {
        return phase_start;
    }
    let keep_last_idx = history.len() - 1;
    if keep_last_idx <= phase_start || phase_start >= history.len() {
        return phase_start;
    }
    let node = LlmMessage::user(format!(
        "[Folded phase span — structured result memory]\n{}",
        summary.trim()
    ));
    history.splice(phase_start..keep_last_idx, [node]);
    phase_start + 1
}

/// Forbids completing in the same response as executable commands: commands run first,
/// and the agent can call task_complete alone on the next turn after seeing results.
#[must_use]
fn defer_bundled_complete(resp: &mut AgentResponse) -> bool {
    if resp.complete && !resp.segments.is_empty() {
        resp.complete = false;
        return true;
    }
    false
}

fn assistant_history_text(out: &LlmCallOutput) -> String {
    if !out.text.trim().is_empty() {
        return out.text.trim().to_string();
    }
    let calls: Vec<String> = out
        .tool_calls
        .iter()
        .filter_map(|c| {
            c.get("name").and_then(Value::as_str).map(|n| {
                let inp = c.get("input").map_or_else(|| "{}".into(), ToString::to_string);
                format!("{n}({})", truncate_chars(&inp, 200))
            })
        })
        .collect();
    if calls.is_empty() {
        "(no output)".to_string()
    } else {
        format!("[Tool calls] {}", calls.join("; "))
    }
}

/// Adds a side issue to the internal backlog with a monotonically increasing id (from 1).
/// Pure state transition: never touches driver_history or produces executable segments.
fn add_backlog_item(
    items: &mut Vec<BacklogItem>,
    next_id: &mut usize,
    title: &str,
    detail: &str,
) -> BacklogItem {
    let max_existing = items.iter().map(|i| i.id).max().unwrap_or(0);
    let id = (*next_id).max(max_existing.saturating_add(1)).max(1);
    *next_id = id.saturating_add(1);
    let item = BacklogItem {
        id,
        title: title.trim().to_string(),
        detail: detail.trim().to_string(),
        status: BacklogStatus::Queued,
    };
    items.push(item.clone());
    item
}

/// Pure backlog status update (`queued` / `active` / `done` via `BacklogStatus`).
fn set_backlog_status(items: &mut [BacklogItem], id: usize, status: BacklogStatus) -> bool {
    if let Some(item) = items.iter_mut().find(|i| i.id == id) {
        item.status = status;
        true
    } else {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BacklogUpdate {
    id: usize,
    status: BacklogStatus,
}

fn parse_backlog_status(raw: &str) -> Option<BacklogStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "queued" => Some(BacklogStatus::Queued),
        "active" => Some(BacklogStatus::Active),
        "done" => Some(BacklogStatus::Done),
        _ => None,
    }
}

/// Pure parser for optional `backlog_updates` in navigator tool input (`[{id, status}]`).
fn parse_backlog_updates(input: &Value) -> Vec<BacklogUpdate> {
    let raw = input.get("backlog_updates").cloned().unwrap_or(Value::Null);
    let normalized = match raw {
        Value::String(ref text) => serde_json::from_str::<Value>(text).unwrap_or(Value::Null),
        other => other,
    };
    let Some(arr) = normalized.as_array() else {
        return Vec::new();
    };
    let mut out: Vec<BacklogUpdate> = Vec::new();
    for entry in arr {
        let id_val = entry.get("id");
        let parsed_id = id_val
            .and_then(Value::as_u64)
            .or_else(|| {
                id_val
                    .and_then(Value::as_str)
                    .and_then(|s| s.trim().trim_start_matches('#').parse::<u64>().ok())
            });
        let Some(id) = parsed_id
            .and_then(|v| usize::try_from(v).ok())
            .filter(|v| *v > 0)
        else {
            continue;
        };
        let Some(status) = entry
            .get("status")
            .and_then(Value::as_str)
            .and_then(parse_backlog_status)
        else {
            continue;
        };
        out.push(BacklogUpdate { id, status });
    }
    out
}

fn apply_backlog_updates(items: &mut [BacklogItem], updates: &[BacklogUpdate]) -> usize {
    updates
        .iter()
        .filter(|u| set_backlog_status(items, u.id, u.status))
        .count()
}

/// Pure parser for optional `task_order` in navigator tool input (array of strings,
/// tolerating a JSON-string encoded array). Trims and drops blank/non-string entries.
fn parse_task_order(input: &Value) -> Vec<String> {
    let raw = input.get("task_order").cloned().unwrap_or(Value::Null);
    let normalized = match raw {
        Value::String(ref text) => serde_json::from_str::<Value>(text).unwrap_or(Value::Null),
        other => other,
    };
    let Some(arr) = normalized.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn queued_item_labels(items: &[BacklogItem]) -> Vec<String> {
    items
        .iter()
        .filter(|i| i.status == BacklogStatus::Queued)
        .map(|i| format!("#{} {}", i.id, i.title))
        .collect()
}

/// Reorders `backlog` according to `order` and returns the resulting `Queued` items
/// as `"#<id> <title>"` labels in their new order.
///
/// Documented rule:
/// - If `order` has no non-blank entries, `backlog` is left completely unchanged.
/// - Otherwise `Active` items stay first (original relative order — in-flight work is not preempted).
/// - `Queued` items matched by `order` entries come next in `order` sequence: an entry that is a
///   numeric string (`"2"` or `"#2"`) matches item id; any other non-empty entry matches
///   case-insensitive title substrings. Each item is matched at most once.
/// - Unmatched `Queued` items follow at the end of the queue in their previous relative order.
/// - `Done` items are placed last (original relative order).
fn apply_task_order(backlog: &mut Vec<BacklogItem>, order: &[String]) -> Vec<String> {
    let clean_order: Vec<String> = order
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if clean_order.is_empty() {
        return queued_item_labels(backlog);
    }

    let mut active: Vec<BacklogItem> = Vec::new();
    let mut queued: Vec<BacklogItem> = Vec::new();
    let mut done: Vec<BacklogItem> = Vec::new();
    for item in backlog.drain(..) {
        match item.status {
            BacklogStatus::Active => active.push(item),
            BacklogStatus::Queued => queued.push(item),
            BacklogStatus::Done => done.push(item),
        }
    }

    let mut used_ids: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut ordered_queued: Vec<BacklogItem> = Vec::with_capacity(queued.len());
    for entry in &clean_order {
        let numeric_id = entry.trim_start_matches('#').parse::<usize>().ok();
        let needle = entry.to_lowercase();
        for item in &queued {
            if used_ids.contains(&item.id) {
                continue;
            }
            let id_match = numeric_id.is_some_and(|id| id == item.id);
            let title_match = numeric_id.is_none()
                && !needle.is_empty()
                && item.title.to_lowercase().contains(&needle);
            if id_match || title_match {
                used_ids.insert(item.id);
                ordered_queued.push(item.clone());
                break;
            }
        }
    }
    for item in queued {
        if !used_ids.contains(&item.id) {
            ordered_queued.push(item);
        }
    }

    let labels = queued_item_labels(&ordered_queued);
    backlog.extend(active);
    backlog.extend(ordered_queued);
    backlog.extend(done);
    labels
}

/// Applies a navigator `task_order` to driver state: reorders backlog via `apply_task_order`
/// and persists `current_task_order` for later observations and reset handoffs.
fn apply_nav_task_order(inner: &mut DriverInner, order: &[String]) -> Vec<String> {
    let clean: Vec<String> = order
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if clean.is_empty() {
        return queued_item_labels(&inner.backlog);
    }
    let queued = apply_task_order(&mut inner.backlog, &clean);
    inner.current_task_order = clean;
    queued
}

/// Formats the ordered execution plan block for reset handoffs (`""` when empty).
fn format_task_order_block(task_order: &[String]) -> String {
    let clean: Vec<&str> = task_order
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if clean.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = vec!["Ordered execution plan (from code recon):".to_string()];
    for (idx, entry) in clean.iter().enumerate() {
        lines.push(format!("{}. {}", idx + 1, entry));
    }
    lines.join("\n")
}

/// Compact textual snapshot of backlog items, e.g. `#1 [done] title`.
fn format_backlog_snapshot(items: &[BacklogItem]) -> String {
    if items.is_empty() {
        return "Backlog: (empty)".to_string();
    }
    let mut lines: Vec<String> = Vec::with_capacity(items.len() + 1);
    lines.push("Backlog:".to_string());
    for item in items {
        lines.push(format!("#{} [{}] {}", item.id, item.status.as_str(), item.title));
    }
    lines.join("\n")
}

/// Pure construction of the post-reset clean `driver_history`:
/// preserves `prev_history[0..2]` (system + initial goal) unchanged for prefix caching,
/// and places handoff summary, driver notes, backlog snapshot and fresh carry outputs
/// into the new third user message. Caller sets `phase_start = history.len()`.
fn build_reset_history(
    prev_history: &[LlmMessage],
    next_goal: &str,
    nav_summary: &str,
    driver_notes: &str,
    carry_body: &str,
    backlog: &[BacklogItem],
    task_order: &[String],
) -> Vec<LlmMessage> {
    let sys_msg = prev_history
        .first()
        .cloned()
        .unwrap_or_else(|| LlmMessage::system(DRIVER_SYSTEM_PROMPT));
    let init_msg = prev_history
        .get(1)
        .cloned()
        .unwrap_or_else(|| LlmMessage::user(format!("Original task:\n{next_goal}")));
    let snapshot = format_backlog_snapshot(backlog);
    let plan_block = format_task_order_block(task_order);
    let plan_section = if plan_block.is_empty() {
        String::new()
    } else {
        format!("\n\n{plan_block}")
    };
    let handoff_msg = LlmMessage::user(format!(
        "[Context reset — clean handoff to next task/phase]\nNext task:\n{next_goal}\n\nNavigator handoff summary:\n{nav_summary}\n\nCurrent backlog snapshot (update statuses via navigator; record side issues via report_issue):\n{snapshot}{plan_section}\n\nYour own notes from previous context:\n{driver_notes}\n\nFreshly read carried files and command outputs:\n{carry_body}"
    ));
    vec![sys_msg, init_msg, handoff_msg]
}

fn backlog_ack_text(id: usize) -> String {
    format!("Issue #{id} recorded in navigator backlog — continue your current task")
}

/// Intercepts `report_issue` tool calls before segment conversion: appends `Queued` backlog
/// items and queues acknowledgement strings for the next user message. Returns number handled.
fn intercept_report_issues(
    tool_calls: &[Value],
    items: &mut Vec<BacklogItem>,
    next_id: &mut usize,
    pending_acks: &mut Vec<String>,
) -> usize {
    let mut count = 0;
    for call in tool_calls {
        if call.get("name").and_then(Value::as_str) != Some("report_issue") {
            continue;
        }
        let input = call.get("input").cloned().unwrap_or(Value::Null);
        let title = str_field(&input, "title");
        let detail = str_field(&input, "detail");
        let item = add_backlog_item(items, next_id, &title, &detail);
        pending_acks.push(backlog_ack_text(item.id));
        count += 1;
    }
    count
}

/// Drains queued backlog acknowledgement strings into a single block for the next user message.
fn drain_backlog_acks(pending_acks: &mut Vec<String>) -> String {
    if pending_acks.is_empty() {
        return String::new();
    }
    let joined = pending_acks.join("\n");
    pending_acks.clear();
    joined
}

/// Intercepts `report_issue` on a driver LLM output (mutating driver backlog/acks state),
/// then converts only the remaining tool calls into segments via `response_from_tools`.
fn process_driver_output(out: LlmCallOutput, inner: &mut DriverInner) -> AgentResponse {
    let LlmCallOutput { text, reasoning, tool_calls, usage } = out;
    intercept_report_issues(
        &tool_calls,
        &mut inner.backlog,
        &mut inner.next_backlog_id,
        &mut inner.pending_backlog_acks,
    );
    response_from_tools(LlmCallOutput { text, reasoning, tool_calls, usage })
}

fn drain_pending_acks(inner: &mut DriverInner) -> String {
    drain_backlog_acks(&mut inner.pending_backlog_acks)
}

fn response_from_tools(out: LlmCallOutput) -> AgentResponse {
    let mut resp = if out.tool_calls.is_empty() {
        parse_response(&out.text)
    } else {
        AgentResponse::default()
    };
    resp.reasoning = out.reasoning;

    let mut tool_segments: Vec<ParsedBlock> = Vec::new();
    for call in &out.tool_calls {
        let name = call.get("name").and_then(Value::as_str).unwrap_or("");
        let input = call.get("input").cloned().unwrap_or(Value::Null);
        let (window, mode, content) = match name {
            "exec" => (str_field(&input, "title"), BlockMode::Exec, str_field(&input, "command")),
            "watch" => (str_field(&input, "title"), BlockMode::Watch, str_field(&input, "command")),
            "file" => (str_field(&input, "path"), BlockMode::File, String::new()),
            "close" => (str_field(&input, "title"), BlockMode::Close, String::new()),
            "ask" => (str_field(&input, "title"), BlockMode::Ask, str_field(&input, "question")),
            "write" => (str_field(&input, "path"), BlockMode::Write, str_field(&input, "content")),
            "edit" => {
                let cmd = edit_command::EditCommand {
                    search: str_field(&input, "search"),
                    replace: str_field(&input, "replace"),
                };
                (str_field(&input, "path"), BlockMode::Edit(Some(cmd)), String::new())
            }
            "task_complete" => {
                resp.complete = true;
                resp.task = str_field(&input, "summary");
                continue;
            }
            // `report_issue` is intercepted before segment creation; any other unmapped tool is skipped.
            _ => continue,
        };
        if window.trim().is_empty() {
            continue;
        }
        tool_segments.push(ParsedBlock {
            window,
            mode,
            content,
            prose: None,
            dashboard: false,
        });
    }

    if !tool_segments.is_empty() {
        let prose = if out.text.trim().is_empty() {
            None
        } else {
            Some(out.text.trim().to_string())
        };
        if let Some(first) = tool_segments.first_mut() {
            first.prose = prose;
        }
        resp.segments = tool_segments;
        resp.heredoc_violations.clear();
        resp.edit_parse_errors.clear();
    }

    resp
}

fn check_edit_violations(
    segments: &[ParsedBlock],
    outputs: &std::collections::HashMap<String, crate::backend::CmdOutput>,
) -> Vec<String> {
    let mut violations = Vec::new();
    for block in segments {
        if let BlockMode::Edit(ref cmd_opt) = block.mode {
            if cmd_opt.is_none() {
                violations.push(format!("edit:{} — edit command not parsed.", block.window));
                continue;
            }
            let Some(output) = outputs.get(&block.window) else {
                violations.push(format!(
                    "edit:{} — no file output available. View the file first with a file block.",
                    block.window
                ));
                continue;
            };
            if let Some(cmd) = cmd_opt.as_ref()
                && let Err(e) = edit_command::validate_search_unique(cmd, &output.stdout)
            {
                violations.push(format!("edit:{} — {e}", block.window));
            }
        }
    }
    violations
}

type NormalObsSender = watch::Sender<Option<NormalObs>>;
type FinishJobSender = mpsc::UnboundedSender<FinishJob>;
type DecisionQueue = Arc<Mutex<Vec<NavDecision>>>;

#[derive(Clone)]
struct NormalObs {
    obs: String,
    original_goal: String,
    current_phase: String,
}

struct FinishJob {
    obs: String,
    original_goal: String,
    reply: oneshot::Sender<NavDecision>,
}

enum NavJob {
    Normal(NormalObs),
    Finish { obs: String, original_goal: String },
}

struct NavWorkerHandle {
    obs_tx: watch::Sender<Option<NormalObs>>,
    finish_tx: mpsc::UnboundedSender<FinishJob>,
    shutdown_tx: watch::Sender<bool>,
    decisions: Arc<Mutex<Vec<NavDecision>>>,
    join: Option<JoinHandle<()>>,
}

impl Drop for NavWorkerHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

/// Pure threshold check for the hard context guard (`>` threshold_pct% of max_context_tokens).
fn needs_hard_context_guard(last_prompt_tokens: u64, max_context_tokens: u64, threshold_pct: u64) -> bool {
    if last_prompt_tokens == 0 || max_context_tokens == 0 || threshold_pct == 0 {
        return false;
    }
    u128::from(last_prompt_tokens) * 100 > u128::from(max_context_tokens) * u128::from(threshold_pct)
}

/// Strictly non-blocking drain of ready navigator decisions (`try_lock`; never waits on mutex).
fn drain_decisions_nonblocking(queue: &DecisionQueue) -> Vec<NavDecision> {
    match queue.try_lock() {
        Ok(mut q) => std::mem::take(&mut *q),
        Err(std::sync::TryLockError::WouldBlock) => Vec::new(),
        Err(std::sync::TryLockError::Poisoned(poisoned)) => std::mem::take(&mut *poisoned.into_inner()),
    }
}

/// Bounded wait for a finish-review verdict from the background navigator.
async fn wait_finish_review(rx: oneshot::Receiver<NavDecision>, dur: Duration) -> Option<NavDecision> {
    tokio::time::timeout(dur, rx).await.ok().and_then(Result::ok)
}

/// Documented fallback policy on finish-review timeout/unavailable worker:
/// approve finish so a slow/hung background navigator can never wedge session exit.
fn timeout_fallback_finish_decision() -> NavDecision {
    NavDecision {
        intervened: false,
        phase: "verify".to_string(),
        directive: String::new(),
        fold_summary: String::new(),
        finish_approved: true,
        reset_next_goal: String::new(),
        backlog_updates: Vec::new(),
        task_order: Vec::new(),
    }
}

/// Sends a finish job over the worker channel and waits with a bounded timeout.
/// Fallback policy (documented): approve on timeout or unavailable worker so session never hangs.
async fn request_finish_review_over(
    finish_tx: &mpsc::UnboundedSender<FinishJob>,
    obs: String,
    original_goal: String,
    timeout_dur: Duration,
) -> NavDecision {
    let (reply_tx, reply_rx) = oneshot::channel::<NavDecision>();
    let sent = finish_tx.send(FinishJob {
        obs,
        original_goal,
        reply: reply_tx,
    });
    if sent.is_err() {
        warn!("navigator finish review worker unavailable: approving task_complete via fallback policy");
        return timeout_fallback_finish_decision();
    }
    if let Some(dec) = wait_finish_review(reply_rx, timeout_dur).await {
        dec
    } else {
        info!(
            "navigator finish review timed out/unavailable after {:?}: approving task_complete via timeout fallback policy",
            timeout_dur
        );
        timeout_fallback_finish_decision()
    }
}

/// Pure constructor for the hard-context-guard reset decision.
fn build_hard_context_guard_decision(current_phase: &str, original_goal: &str) -> NavDecision {
    let goal = format!(
        "Continue current task toward original goal (context guard reset from {current_phase}): {original_goal}"
    );
    NavDecision {
        intervened: false,
        phase: current_phase.to_string(),
        directive: "Hard context limit guard: context compacted via reset; continue current task from fresh handoff.".to_string(),
        fold_summary: String::new(),
        finish_approved: false,
        reset_next_goal: goal,
        backlog_updates: Vec::new(),
        task_order: Vec::new(),
    }
}

/// Applies backlog_updates and task_order only (used before reset so plan is included in handoff).
fn apply_nav_meta_to_inner(inner: &mut DriverInner, dec: &NavDecision) {
    if !dec.backlog_updates.is_empty() {
        let changed = apply_backlog_updates(&mut inner.backlog, &dec.backlog_updates);
        if changed > 0 {
            info!("navigator backlog_updates applied: {} status change(s)", changed);
        }
    }
    if !dec.task_order.is_empty() {
        let queued = apply_nav_task_order(inner, &dec.task_order);
        info!(
            "navigator task_order applied: {} planned task(s), {} queued backlog item(s)",
            inner.current_task_order.len(),
            queued.len()
        );
    }
}

/// Applies a non-reset navigator decision to driver state synchronously inside `step()`.
fn apply_nav_decision_to_inner(inner: &mut DriverInner, dec: &NavDecision) {
    apply_nav_meta_to_inner(inner, dec);
    let old_start = inner.phase_start;
    inner.phase_start = apply_fold(&mut inner.history, old_start, &dec.fold_summary);
    if !dec.phase.is_empty() {
        inner.current_phase = dec.phase.clone();
    }
    if dec.intervened {
        inner.last_directive = dec.directive.clone();
        let cur_phase = inner.current_phase.clone();
        inner.history.push(LlmMessage::user(format!(
            "[Navigator | phase: {cur_phase}]\n{}",
            dec.directive
        )));
    }
}

/// Spawns the background navigator loop.
///
/// - Normal observations arrive over a `watch` channel: newer sends overwrite unconsumed
///   ones, and the worker only reads the slot after finishing its current call (coalescing).
/// - Finish-review jobs arrive over a dedicated `mpsc` channel and are prioritized (`biased`)
///   so normal observations can never starve or overwrite a finish gate request.
/// - Worker sleeps on channel notifications (zero busy-loop) and exits promptly on shutdown
///   signal, channel closure, or task abort.
fn spawn_nav_worker<F, Fut>(
    mut obs_rx: watch::Receiver<Option<NormalObs>>,
    mut finish_rx: mpsc::UnboundedReceiver<FinishJob>,
    mut shutdown_rx: watch::Receiver<bool>,
    decisions: Arc<Mutex<Vec<NavDecision>>>,
    run_fn: F,
) -> JoinHandle<()>
where
    F: Fn(NavJob) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = NavDecision> + Send + 'static,
{
    tokio::spawn(async move {
        let mut finish_open = true;
        let mut obs_open = true;
        loop {
            if *shutdown_rx.borrow() || (!finish_open && !obs_open) {
                break;
            }
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => break,
                maybe_f = finish_rx.recv(), if finish_open => {
                    match maybe_f {
                        Some(fj) => {
                            let FinishJob { obs, original_goal, reply } = fj;
                            let fut = run_fn(NavJob::Finish { obs, original_goal });
                            tokio::select! {
                                biased;
                                _ = shutdown_rx.changed() => break,
                                dec = fut => {
                                    let _ = reply.send(dec);
                                }
                            }
                        }
                        None => finish_open = false,
                    }
                }
                ch = obs_rx.changed(), if obs_open => {
                    if ch.is_err() {
                        obs_open = false;
                        continue;
                    }
                    let latest = obs_rx.borrow_and_update().clone();
                    if let Some(no) = latest {
                        let fut = run_fn(NavJob::Normal(no));
                        let out = tokio::select! {
                            biased;
                            _ = shutdown_rx.changed() => None,
                            dec = fut => Some(dec),
                        };
                        match out {
                            Some(dec) => {
                                if let Ok(mut q) = decisions.lock() {
                                    q.push(dec);
                                }
                            }
                            None => break,
                        }
                    }
                }
            }
        }
    })
}

impl LlmAgent {
    // ring не поддерживает post-quantum KEX, поэтому rustls помечает его default_provider как deprecated.
    #[allow(deprecated)]
    pub fn new(model: String) -> Result<Self, AgentError> {
        // В минимальных контейнерах (без ca-certificates) системные корни могут отсутствовать —
        // используем встроенный Mozilla CA-бандл через SSL_CERT_FILE (поддерживается rustls-native-certs).
        let ca_bundle_path = std::env::temp_dir().join("tai-embedded-ca-bundle.pem");
        if std::fs::write(&ca_bundle_path, include_str!("ca-bundle.pem")).is_ok() {
            unsafe {
                std::env::set_var("SSL_CERT_FILE", &ca_bundle_path);
            }
        }

        rustls::crypto::ring::default_provider()
            .install_default()
            .map_err(|_| AgentError::Llm("failed to install ring crypto provider".into()))?;
        let client = ClientBuilder::from_env()
            .default_header("User-Agent", "Kilo-Code/4.110.0")
            .max_retries(3)
            .build()
            .map_err(|e| AgentError::Llm(e.to_string()))?;
        let max_tokens = std::env::var("TAI_MAX_TOKENS")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(16_384);
        let nav_max_tokens = std::env::var("TAI_NAV_MAX_TOKENS")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(8_192);
        let navigator_model = std::env::var("TAI_NAVIGATOR_MODEL").unwrap_or_else(|_| model.clone());
        let max_context_tokens = parse_max_context_tokens(
            std::env::var("TAI_DRIVER_MAX_TOKENS").ok().as_deref(),
        );
        Ok(Self {
            model,
            navigator_model,
            client,
            max_tokens,
            nav_max_tokens,
            max_context_tokens,
            tui: false,
            inner: Mutex::new(DriverInner {
                initialized: false,
                original_goal: String::new(),
                history: Vec::new(),
                phase_start: 0,
                current_phase: "explore".into(),
                last_directive: String::new(),
                last_driver_prose: String::new(),
                last_driver_actions: String::new(),
                pending_windows: Vec::new(),
                backlog: Vec::new(),
                next_backlog_id: 1,
                pending_backlog_acks: Vec::new(),
                last_prompt_tokens: 0,
                current_task_order: Vec::new(),
            }),
            nav_worker: Mutex::new(None),
            finish_review_timeout: Duration::from_secs(DEFAULT_FINISH_REVIEW_TIMEOUT_SECS),
        })
    }

    fn render_results_message(state: &State, windows: &[String]) -> String {
        if windows.is_empty() {
            return "No new command outputs were produced in the previous turn. Use the provided tools to act.".to_string();
        }
        let mut body = String::from("Tool results from executed commands:\n");
        for w in windows {
            if let Some(out) = state.outputs.get(w) {
                let _ = writeln!(
                    body,
                    "\n### [{w}]\n{}\nexit {}",
                    truncate_chars(&out.stdout, MAX_WINDOW_CHARS),
                    out.exit_code
                );
            } else {
                let _ = writeln!(body, "\n### [{w}]\n(closed or produced no cached output)");
            }
        }
        body
    }

    fn build_navigator_obs(inner: &DriverInner, nav_preview: &str, max_context_tokens: u64) -> String {
        let est_chars: usize = inner.history.iter().map(|m| m.text.len()).sum();
        let est_tokens = u64::try_from(est_chars / 4).unwrap_or(u64::MAX);
        let context_tokens = effective_context_tokens(inner, est_tokens);
        let context_pct = compute_context_pct(context_tokens, max_context_tokens);
        let span_msgs = inner.history.len().saturating_sub(inner.phase_start);
        format!(
            "- Current phase in tracker: {}\n- Driver's latest reasoning/prose:\n{}\n- Driver's latest tool calls:\n{}\n- Latest tool results (previews):\n{}\n- {}{}\n- Driver context stats: {} history messages (~{} tokens char/4 est.), unfolded phase span {} messages.\n- driver_context_tokens: {} ({}), driver_max_context_tokens: {}, context_pct: {}\nCall `continue_work` (silent for driver) or `direct` (with steering directive) tool now. Optionally pass `backlog_updates` to sync item statuses or `task_order` (with `reset_next_goal` after multi-task recon) to set execution order.",
            inner.current_phase,
            truncate_chars(&inner.last_driver_prose, 1_800),
            truncate_chars(&inner.last_driver_actions, 2_000),
            truncate_chars(nav_preview, 4_000),
            format_backlog_snapshot(&inner.backlog),
            if inner.current_task_order.is_empty() {
                String::new()
            } else {
                format!("\n- Persisted task_order plan (current execution order): {}", inner.current_task_order.join(" -> "))
            },
            inner.history.len(),
            est_tokens,
            span_msgs,
            context_tokens,
            if inner.last_prompt_tokens > 0 { "real last prompt" } else { "char/4 estimate before first driver call" },
            max_context_tokens,
            context_pct,
        )
    }



    async fn call_llm(
        &self,
        model: &str,
        messages: &[LlmMessage],
        tools: Vec<ToolUnion>,
        max_tokens: i64,
        force_tool: bool,
    ) -> Result<LlmCallOutput, AgentError> {
        call_llm_with(&self.client, self.tui, model, messages, tools, max_tokens, force_tool).await
    }

    async fn prepare_driver_reset(
        &self,
        prev_history: &[LlmMessage],
        next_goal: &str,
        nav_summary: &str,
        task_order: &[String],
        state: &State,
    ) -> Vec<LlmMessage> {
        let plan_block = format_task_order_block(task_order);
        let plan_note = if plan_block.is_empty() {
            String::new()
        } else {
            format!("\n{plan_block}")
        };
        let ask_msg = format!(
            "[Context reset requested by navigator]\nNext task/goal after reset:\n{next_goal}\nNavigator handoff summary:\n{nav_summary}{plan_note}\n\nCall `prepare_handoff` tool ONCE now: pick `files` (paths like work/... to include freshly re-read in new context) and small read-only `commands` whose fresh output to include, plus `notes` (terse technical bullets on crucial pitfalls/nuances, <=100 words). Do NOT call other tools."
        );
        let mut prep_msgs = prev_history.to_vec();
        prep_msgs.push(LlmMessage::user(ask_msg));

        let mut files: Vec<String> = Vec::new();
        let mut commands: Vec<String> = Vec::new();
        let mut driver_notes = String::new();
        match self
            .call_llm(&self.model, &prep_msgs, tools_schema(), self.max_tokens, false)
            .await
        {
            Ok(out) => {
                for c in &out.tool_calls {
                    if c.get("name").and_then(Value::as_str) == Some("prepare_handoff") {
                        let inp = c.get("input").cloned().unwrap_or(Value::Null);
                        if let Some(arr) = inp.get("files").and_then(Value::as_array) {
                            files = arr.iter().filter_map(Value::as_str).take(12).map(str::to_string).collect();
                        }
                        if let Some(arr) = inp.get("commands").and_then(Value::as_array) {
                            commands = arr.iter().filter_map(Value::as_str).take(6).map(str::to_string).collect();
                        }
                        driver_notes = clean_directive(str_field(&inp, "notes"));
                        break;
                    }
                }
                if driver_notes.is_empty() && !out.text.trim().is_empty() {
                    driver_notes = truncate_chars(out.text.trim(), 2_000);
                }
            }
            Err(e) => {
                warn!("prepare_handoff LLM call failed: {e}; continuing with minimal handoff");
            }
        }

        let ws = state.workspace.clone();
        let cwd = if ws.as_os_str().is_empty() {
            std::env::temp_dir()
        } else {
            ws
        };
        let backend = LocalBackend::new(cwd);
        let mut carry_body = String::new();
        for f in &files {
            let out = backend.file(f).await;
            let _ = writeln!(
                carry_body,
                "\n### FRESH FILE {f} (exit {})\n{}",
                out.exit_code,
                truncate_chars(&out.stdout, 20_000)
            );
        }
        for cmd in &commands {
            let out = backend.run("handoff-carry", cmd).await;
            let _ = writeln!(
                carry_body,
                "\n### FRESH CMD {cmd} (exit {})\n{}",
                out.exit_code,
                truncate_chars(&out.stdout, 15_000)
            );
        }

        let backlog_snapshot_items = self
            .inner
            .lock()
            .map(|inner| inner.backlog.clone())
            .unwrap_or_default();
        let reset_history = build_reset_history(
            prev_history,
            next_goal,
            nav_summary,
            &driver_notes,
            &carry_body,
            &backlog_snapshot_items,
            task_order,
        );
        info!(
            "driver context reset applied: {} files, {} commands carried fresh, next_goal {} bytes",
            files.len(),
            commands.len(),
            next_goal.len()
        );
        if self.tui {
            println!("\n[DRIVER CONTEXT RESET: {} files, {} commands carried fresh -> {}]\n", files.len(), commands.len(), truncate_chars(next_goal, 200));
        }

        reset_history
    }
}

async fn call_llm_with(
    client: &Client,
    tui: bool,
    model: &str,
    messages: &[LlmMessage],
    tools: Vec<ToolUnion>,
    max_tokens: i64,
    force_tool: bool,
) -> Result<LlmCallOutput, AgentError> {
    info!("llm: building request for model '{}'", model);

    let merged = merge_consecutive_roles(messages);
    let mut systems: Vec<String> = Vec::new();
    let mut turn_messages: Vec<MessageParam> = Vec::new();
    for m in &merged {
        match m.role {
            LlmRole::System => systems.push(m.text.clone()),
            LlmRole::User => turn_messages.push(MessageParam::user(m.text.clone())),
            LlmRole::Assistant => turn_messages.push(MessageParam::assistant(m.text.clone())),
        }
    }

    let mut params = MessageCreateParams::new(model, turn_messages, max_tokens);
    if !systems.is_empty() {
        params = params.system(systems.join("\n\n"));
    }
    if !tools.is_empty() {
        params = params.tools(tools);
    }
    if force_tool {
        params = params.tool_choice(ToolChoice::any());
    }

    info!("llm: creating stream...");
    let mut stream = match client.messages().create_stream(params).await {
        Ok(s) => s,
        Err(e) => {
            error!("llm: failed to create stream: {e}");
            return Err(AgentError::Llm(e.to_string()));
        }
    };

    let mut text = String::new();
    let mut reasoning = String::new();
    let mut thinks = false;
    let mut pending: HashMap<i64, PendingTool> = HashMap::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut in_tok: i64 = 0;
    let mut cache_read: i64 = 0;
    let mut cache_create: i64 = 0;
    let mut out_tok: i64 = 0;

    while let Some(result) = stream.next().await {
        match result {
            Ok(MessageStreamEvent::ContentBlockStart(ev)) => {
                if let ContentBlockStartEventContentBlock::ToolUse(tu) = ev.content_block {
                    info!("llm: tool_use start '{}'", tu.name);
                    if tui {
                        println!("\n[tool: {}]", tu.name);
                    }
                    pending.insert(
                        ev.index,
                        PendingTool {
                            name: tu.name,
                            json_buf: String::new(),
                            initial: tu.input,
                        },
                    );
                }
            }
            Ok(MessageStreamEvent::ContentBlockDelta(ev)) => match ev.delta {
                ContentBlockDelta::Thinking(t) if !t.thinking.is_empty() => {
                    if !thinks {
                        thinks = true;
                        if tui {
                            println!("\n\nTHINKING\n");
                        }
                    }
                    if tui {
                        print!("{}", t.thinking);
                    }
                    reasoning.push_str(&t.thinking);
                }
                ContentBlockDelta::Text(t) if !t.text.is_empty() => {
                    if thinks {
                        thinks = false;
                        if tui {
                            println!("\n\nTHINK END\n");
                        }
                    }
                    if tui {
                        print!("{}", t.text);
                    }
                    text.push_str(&t.text);
                }
                ContentBlockDelta::InputJson(d) => {
                    if let Some(pt) = pending.get_mut(&ev.index) {
                        pt.json_buf.push_str(&d.partial_json);
                    }
                }
                _ => {}
            },
            Ok(MessageStreamEvent::ContentBlockStop(ev)) => {
                if let Some(pt) = pending.remove(&ev.index) {
                    let input = if pt.json_buf.trim().is_empty() {
                        if pt.initial.is_null() {
                            json!({})
                        } else {
                            pt.initial
                        }
                    } else {
                        serde_json::from_str::<Value>(&pt.json_buf).unwrap_or_else(|e| {
                            warn!("llm: failed to parse tool input JSON: {e}");
                            json!({})
                        })
                    };
                    tool_calls.push(json!({"name": pt.name, "input": input}));
                }
            }
            Ok(MessageStreamEvent::MessageStart(ev)) => {
                let u = &ev.message.usage;
                in_tok = u.input_tokens;
                cache_read = u.cache_read_input_tokens.unwrap_or(0);
                cache_create = u.cache_creation_input_tokens.unwrap_or(0);
            }
            Ok(MessageStreamEvent::MessageDelta(ev)) => {
                if let Some(u) = ev.usage {
                    out_tok = u.output_tokens;
                    if let Some(t) = u.input_tokens && t > 0 {
                        in_tok = t;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => {
                warn!("llm: stream error: {e:#?}");
                return Err(AgentError::Llm(e.to_string()));
            }
        }
    }
    if tui {
        println!("\nDONE");
    }

    info!(
        "llm usage: model={} in={} cache_read={} cache_create={} out={}",
        model, in_tok, cache_read, cache_create, out_tok
    );
    info!(
        "llm: stream complete, text {} bytes, reasoning {} bytes, tool_calls {}",
        text.len(),
        reasoning.len(),
        tool_calls.len()
    );

    Ok(LlmCallOutput {
        text,
        reasoning,
        tool_calls,
        usage: LlmUsage {
            input_tokens: in_tok,
            cache_read_input_tokens: cache_read,
            output_tokens: out_tok,
        },
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_navigator_with(
    client: Client,
    navigator_model: &str,
    nav_max_tokens: i64,
    tui: bool,
    nav_inner: &Mutex<NavInner>,
    obs: String,
    original_goal: &str,
    current_phase: &str,
    finish_mode: bool,
) -> NavDecision {
    let fallback_messages = vec![
        LlmMessage::system(NAVIGATOR_SYSTEM_PROMPT),
        LlmMessage::user(format!("# Original immutable task goal\n{original_goal}\n\n{obs}")),
    ];
    let messages = if let Ok(mut ni) = nav_inner.lock() {
        if !ni.initialized {
            let init_msg = format!(
                "You are guiding a driver agent over a long session. Below is the immutable original task goal and the first observation of the driver's work. Your own past directives and observations stay in your history across turns — use them and your `state_note` to build persistent strategic memory.\n\n# Original immutable task goal\n{original_goal}\n\n# Initial observation\n{obs}"
            );
            ni.history = vec![
                LlmMessage::system(NAVIGATOR_SYSTEM_PROMPT),
                LlmMessage::user(init_msg),
            ];
            ni.initialized = true;
        } else if finish_mode {
            ni.history.push(LlmMessage::user(format!(
                "## Finish review request from driver (decide finish_approved)\n{obs}"
            )));
        } else {
            let step_no = ni.steps + 1;
            ni.history.push(LlmMessage::user(format!(
                "## Observation #{step_no} (new driver progress only)\n{obs}"
            )));
        }
        ni.steps += 1;
        // Автоматической отсечки нет: схлопывание истории навигатора происходит только
        // по его явному phase_chain_summary, чтобы не рвать prefix-кэш в случайные ходы.
        ni.history.clone()
    } else {
        fallback_messages
    };

    let call_res = call_llm_with(
            &client,
            tui,
            navigator_model,
            &messages,
            navigate_tool_schema(),
            nav_max_tokens,
            true,
        )
        .await;

    let (dec, assistant_record, new_state_note, chain_summary) = match call_res {
        Ok(out) => {
            let mut parsed: Option<(NavDecision, String, String, String)> = None;
            for c in &out.tool_calls {
                let name = c.get("name").and_then(Value::as_str).unwrap_or("");
                if name != "continue_work" && name != "direct" {
                    continue;
                }
                let input = c.get("input").cloned().unwrap_or(Value::Null);
                let intervened = name == "direct";
                let mut ph = str_field(&input, "phase");
                if ph.is_empty() {
                    ph = current_phase.to_string();
                }
                let dir = clean_directive(str_field(&input, "directive"));
                let fs = str_field(&input, "fold_summary");
                let sn = str_field(&input, "state_note");
                let fa = input.get("finish_approved").and_then(Value::as_bool).unwrap_or(false);
                let r_next = str_field(&input, "reset_next_goal");
                let p_chain = str_field(&input, "phase_chain_summary");
                let b_updates = parse_backlog_updates(&input);
                let t_order = parse_task_order(&input);
                let record = serde_json::to_string(&json!({
                    "tool": name,
                    "phase": ph,
                    "directive": dir,
                    "folded": !fs.trim().is_empty(),
                    "reset": !r_next.trim().is_empty(),
                    "finish_approved": fa,
                    "backlog_updates": b_updates.len(),
                    "task_order": t_order,
                }))
                .unwrap_or_else(|_| format!("{name}: {dir}"));
                parsed = Some((
                    NavDecision {
                        intervened,
                        phase: ph,
                        directive: dir,
                        fold_summary: fs,
                        finish_approved: fa,
                        reset_next_goal: r_next,
                        backlog_updates: b_updates,
                        task_order: t_order,
                    },
                    record,
                    sn,
                    p_chain,
                ));
                break;
            }
            if let Some(t) = parsed {
                t
            } else {
                let fallback_dir = if out.text.trim().is_empty() {
                    if finish_mode {
                        "Run thorough verification of all task requirements before finishing.".to_string()
                    } else {
                        "Continue progressing toward the original goal.".to_string()
                    }
                } else {
                    truncate_chars(out.text.trim(), 1_500)
                };
                let d = NavDecision {
                    intervened: true,
                    phase: current_phase.to_string(),
                    directive: fallback_dir.clone(),
                    fold_summary: String::new(),
                    finish_approved: false,
                    reset_next_goal: String::new(),
                    backlog_updates: Vec::new(),
                    task_order: Vec::new(),
                };
                let rec = format!("[text response] {fallback_dir}");
                (d, rec, String::new(), String::new())
            }
        }
        Err(e) => {
            warn!("navigator call failed: {e}; using fallback directive");
            let d = NavDecision {
                intervened: !finish_mode,
                phase: current_phase.to_string(),
                directive: "Navigator temporarily unavailable. Continue toward the original goal using explore -> implement -> verify discipline.".to_string(),
                fold_summary: String::new(),
                finish_approved: false,
                reset_next_goal: String::new(),
                backlog_updates: Vec::new(),
                task_order: Vec::new(),
            };
            let rec = format!("[fallback] {}", d.directive);
            (d, rec, String::new(), String::new())
        }
    };

    if tui {
        if dec.intervened {
            println!("\n[NAVIGATOR direct:{}] {}\n", dec.phase, dec.directive);
        } else {
            println!("\n[NAVIGATOR continue_work]\n");
        }
        if !dec.fold_summary.trim().is_empty() {
            println!("[NAVIGATOR FOLD {} bytes]\n", dec.fold_summary.len());
        }
        if !dec.reset_next_goal.trim().is_empty() {
            println!("[NAVIGATOR REQUEST RESET -> {}]\n", dec.reset_next_goal);
        }
        if !chain_summary.trim().is_empty() {
            println!("[NAVIGATOR CHAIN FOLD {} bytes]\n", chain_summary.len());
        }
    }

    if let Ok(mut ni) = nav_inner.lock() {
        if !new_state_note.trim().is_empty() {
            ni.last_state_note = new_state_note;
        }
        ni.history.push(LlmMessage::assistant(assistant_record));
        let note_snapshot = ni.last_state_note.clone();
        apply_nav_chain_fold(&mut ni.history, &chain_summary, &note_snapshot, 8);
    }

    dec
}

impl LlmAgent {
    fn ensure_nav_worker(&self) -> (NormalObsSender, FinishJobSender, DecisionQueue) {
        let mut guard = self.nav_worker.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(h) = guard.as_ref() {
            return (h.obs_tx.clone(), h.finish_tx.clone(), Arc::clone(&h.decisions));
        }
        let (obs_tx, obs_rx) = watch::channel::<Option<NormalObs>>(None);
        let (finish_tx, finish_rx) = mpsc::unbounded_channel::<FinishJob>();
        let (shutdown_tx, shutdown_rx) = watch::channel::<bool>(false);
        let decisions: Arc<Mutex<Vec<NavDecision>>> = Arc::new(Mutex::new(Vec::new()));
        let nav_inner: Arc<Mutex<NavInner>> = Arc::new(Mutex::new(NavInner {
            initialized: false,
            steps: 0,
            history: Vec::new(),
            last_state_note: String::new(),
        }));
        let client = self.client.clone();
        let nav_model = self.navigator_model.clone();
        let nav_max_tokens = self.nav_max_tokens;
        let tui = self.tui;
        let run_fn = move |job: NavJob| {
            let client = client.clone();
            let nav_model = nav_model.clone();
            let nav_inner = Arc::clone(&nav_inner);
            async move {
                match job {
                    NavJob::Normal(no) => {
                        run_navigator_with(
                            client,
                            &nav_model,
                            nav_max_tokens,
                            tui,
                            &nav_inner,
                            no.obs,
                            &no.original_goal,
                            &no.current_phase,
                            false,
                        )
                        .await
                    }
                    NavJob::Finish { obs, original_goal } => {
                        run_navigator_with(
                            client,
                            &nav_model,
                            nav_max_tokens,
                            tui,
                            &nav_inner,
                            obs,
                            &original_goal,
                            "verify",
                            true,
                        )
                        .await
                    }
                }
            }
        };
        let join = spawn_nav_worker(obs_rx, finish_rx, shutdown_rx, Arc::clone(&decisions), run_fn);
        let handle = NavWorkerHandle {
            obs_tx: obs_tx.clone(),
            finish_tx: finish_tx.clone(),
            shutdown_tx,
            decisions: Arc::clone(&decisions),
            join: Some(join),
        };
        *guard = Some(handle);
        (obs_tx, finish_tx, decisions)
    }

    async fn request_finish_review(&self, finish_obs: String, original_goal: &str) -> NavDecision {
        let (_obs_tx, finish_tx, _decisions) = self.ensure_nav_worker();
        request_finish_review_over(
            &finish_tx,
            finish_obs,
            original_goal.to_string(),
            self.finish_review_timeout,
        )
        .await
    }
}

#[async_trait]
impl Agent for LlmAgent {
    async fn step(&self, state: &State) -> Result<AgentResponse, AgentError> {
        let (nav_prompt, current_phase_for_nav, original_goal_for_nav, last_prompt_tokens) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;

            let nav_preview = if !inner.initialized {
                inner.original_goal = if state.task.trim().is_empty() {
                    "Complete the task in the workspace.".to_string()
                } else {
                    state.task.clone()
                };
                let mut init_body = format!("Original task:\n{}\n", inner.original_goal);
                if !state.outputs.is_empty() {
                    init_body.push_str("\nInitial workspace observations:\n");
                    for seg in &state.segments {
                        if let Some(out) = state.outputs.get(&seg.window) {
                            let _ = writeln!(
                                init_body,
                                "\n[{}] (exit {})\n{}",
                                seg.window,
                                out.exit_code,
                                truncate_chars(&out.stdout, 10_000)
                            );
                        }
                    }
                }
                inner.history = vec![
                    LlmMessage::system(DRIVER_SYSTEM_PROMPT),
                    LlmMessage::user(init_body.clone()),
                ];
                inner.phase_start = inner.history.len();
                inner.initialized = true;
                inner.pending_windows.clear();
                let acks = drain_pending_acks(&mut inner);
                if !acks.is_empty() {
                    if let Some(last) = inner.history.last_mut()
                        && last.role == LlmRole::User
                    {
                        last.text.push_str("\n\n");
                        last.text.push_str(&acks);
                    }
                    init_body.push_str("\n\n");
                    init_body.push_str(&acks);
                }
                init_body
            } else {
                let mut uniq_windows: Vec<String> = Vec::new();
                for w in &inner.pending_windows {
                    if !uniq_windows.contains(w) {
                        uniq_windows.push(w.clone());
                    }
                }
                let mut results_msg = Self::render_results_message(state, &uniq_windows);
                let acks = drain_pending_acks(&mut inner);
                if !acks.is_empty() {
                    results_msg.push_str("\n\n");
                    results_msg.push_str(&acks);
                }
                inner.history.push(LlmMessage::user(results_msg.clone()));
                inner.pending_windows.clear();
                results_msg
            };

            let nav_prompt = Self::build_navigator_obs(&inner, &nav_preview, self.max_context_tokens);
            (
                nav_prompt,
                inner.current_phase.clone(),
                inner.original_goal.clone(),
                inner.last_prompt_tokens,
            )
        };

        // Background navigator runs asynchronously: normal turns never await it.
        // New observations coalesce in a watch slot; ready decisions are drained non-blockingly.
        let (obs_tx, _finish_tx, decisions_queue) = self.ensure_nav_worker();
        let _ = obs_tx.send(Some(NormalObs {
            obs: nav_prompt,
            original_goal: original_goal_for_nav.clone(),
            current_phase: current_phase_for_nav.clone(),
        }));
        let drained = drain_decisions_nonblocking(&decisions_queue);

        let hard_guard = needs_hard_context_guard(
            last_prompt_tokens,
            self.max_context_tokens,
            DEFAULT_HARD_CONTEXT_PCT,
        );
        let last_dec: Option<NavDecision> = if hard_guard {
            info!(
                "hard context guard triggered: last_prompt_tokens={} exceeds threshold of max_context_tokens={}; applying driver context reset",
                last_prompt_tokens, self.max_context_tokens
            );
            Some(build_hard_context_guard_decision(
                &current_phase_for_nav,
                &original_goal_for_nav,
            ))
        } else {
            drained.last().cloned()
        };

        let (driver_messages, original_goal, phase_for_status, directive_for_status) =
            if let Some(nav_dec) = last_dec.as_ref().filter(|d| !d.reset_next_goal.trim().is_empty()) {
                if let Ok(mut inner) = self.inner.lock() {
                    for d in &drained {
                        apply_nav_meta_to_inner(&mut inner, d);
                    }
                }
                let (prev_hist, next_goal_txt, nav_sum, task_order_plan) = {
                    let inner = self
                        .inner
                        .lock()
                        .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
                    (
                        inner.history.clone(),
                        nav_dec.reset_next_goal.clone(),
                        nav_dec.directive.clone(),
                        inner.current_task_order.clone(),
                    )
                };
                let reset_hist = self
                    .prepare_driver_reset(&prev_hist, &next_goal_txt, &nav_sum, &task_order_plan, state)
                    .await;
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
                inner.history = reset_hist;
                inner.phase_start = inner.history.len();
                if !nav_dec.phase.is_empty() {
                    inner.current_phase = nav_dec.phase.clone();
                }
                inner.last_directive = format!("Work on new task after context reset: {next_goal_txt}");
                (
                    inner.history.clone(),
                    inner.original_goal.clone(),
                    inner.current_phase.clone(),
                    inner.last_directive.clone(),
                )
            } else {
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
                for d in drained.iter().take(drained.len().saturating_sub(1)) {
                    apply_nav_meta_to_inner(&mut inner, d);
                }
                if let Some(dec) = last_dec.as_ref() {
                    apply_nav_decision_to_inner(&mut inner, dec);
                }
                (
                    inner.history.clone(),
                    inner.original_goal.clone(),
                    inner.current_phase.clone(),
                    inner.last_directive.clone(),
                )
            };

        let mut messages = driver_messages;
        let out = self
            .call_llm(&self.model, &messages, tools_schema(), self.max_tokens, false)
            .await?;
        let main_usage = out.usage;
        let assistant_hist = assistant_history_text(&out);
        let mut last_prose_for_nav = out.text.clone();
        last_prose_for_nav.push_str("\n");
        last_prose_for_nav.push_str(&truncate_chars(&out.reasoning, 1_200));

        // Intercept report_issue BEFORE producing executable segments; acknowledgements are
        // delivered in the next user message appended to driver_history.
        let mut resp = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
            record_main_driver_usage(&mut inner, main_usage);
            process_driver_output(out, &mut inner)
        };

        info!(
            "llm step: driver produced {} segments (tool bridge), complete={}, task {} bytes",
            resp.segments.len(),
            resp.complete,
            resp.task.len()
        );

        messages.push(LlmMessage::assistant(assistant_hist.clone()));

        for _attempt in 1..=MAX_RETRIES {
            let edit_violations = check_edit_violations(&resp.segments, &state.outputs);
            let has_heredoc_violations = !resp.heredoc_violations.is_empty();
            let has_edit_violations =
                !edit_violations.is_empty() || !resp.edit_parse_errors.is_empty();

            if !has_heredoc_violations && !has_edit_violations {
                break;
            }

            let mut all: Vec<String> = resp.edit_parse_errors.clone();
            all.extend(edit_violations);
            let complaint = format!(
                "Edit commands were rejected by validation (view file content before edit, search must match exactly once). Violations: {}. Re-issue corrected `edit` or `write` tool calls (other tool calls allowed).",
                all.join("; ")
            );
            messages.push(LlmMessage::user(complaint));

            let re_out = self
                .call_llm(&self.model, &messages, tools_schema(), self.max_tokens, false)
                .await?;
            let re_usage = re_out.usage;
            let re_hist = assistant_history_text(&re_out);

            let re_resp = {
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
                record_main_driver_usage(&mut inner, re_usage);
                process_driver_output(re_out, &mut inner)
            };

            if !re_resp.task.is_empty() {
                resp.task = re_resp.task;
            }
            if !re_resp.segments.is_empty() {
                resp.segments = re_resp.segments;
            }

            resp.heredoc_violations = re_resp.heredoc_violations;
            resp.edit_parse_errors = re_resp.edit_parse_errors;
            if defer_bundled_complete(&mut resp) {
                resp.complete = false;
            }

            messages.push(LlmMessage::assistant(re_hist));
        }

        let final_edit_violations = check_edit_violations(&resp.segments, &state.outputs);
        let final_has_edit =
            !resp.heredoc_violations.is_empty()
                || !resp.edit_parse_errors.is_empty()
                || !final_edit_violations.is_empty();

        if defer_bundled_complete(&mut resp) {
            info!("llm step: deferred bundled task_complete to next turn");
        }

        if final_has_edit {
            let mut all_violations: Vec<String> = Vec::new();
            all_violations.extend(resp.heredoc_violations.clone());
            all_violations.extend(resp.edit_parse_errors.clone());
            all_violations.extend(final_edit_violations);
            warn!("llm step: edit violations persisted after retries: {:?}", all_violations);
            // Не роняем весь цикл на одном кривом edit: применяем остальные сегменты,
            // а драйвер получит ошибку edit в output на следующем тике.
            resp.heredoc_violations.clear();
            resp.edit_parse_errors.clear();
        }

        let mut rejected_finish_task: Option<String> = None;
        if resp.complete {
            let finish_summary = resp.task.clone();
            let preview = truncate_chars(&Self::render_results_message(state, &state.segments.iter().map(|s| s.window.clone()).collect::<Vec<_>>()), 5_000);
            let backlog_snap = self
                .inner
                .lock()
                .map(|inner| format_backlog_snapshot(&inner.backlog))
                .unwrap_or_default();
            let finish_obs = format!(
                "Driver requested task_complete with summary:\n{}\n\nRecent window outputs (previews):\n{}\nCurrent backlog snapshot (informational side issues; sync statuses via backlog_updates if needed):\n{}\nDecide: if every task requirement is genuinely verified by seen outputs and workspace is clean of stray artifacts, call continue_work with finish_approved=true. Otherwise call direct (or continue_work with finish_approved=false and specify exact blockers) to tell driver what to check/fix first.",
                truncate_chars(&finish_summary, 2_500),
                preview,
                backlog_snap
            );
            let review = self
                .request_finish_review(finish_obs, &original_goal_for_nav)
                .await;
            if !review.backlog_updates.is_empty()
                && let Ok(mut inner) = self.inner.lock()
            {
                apply_backlog_updates(&mut inner.backlog, &review.backlog_updates);
            }
            if review.finish_approved {
                info!("llm step: task_complete approved by navigator review");
            } else {
                info!("llm step: task_complete REJECTED by navigator review");
                resp.complete = false;
                let reason = if review.directive.trim().is_empty() {
                    "Run full verification of every requirement and clean artifacts before calling task_complete again.".to_string()
                } else {
                    review.directive.clone()
                };
                if let Ok(mut inner) = self.inner.lock() {
                    let cur = inner.current_phase.clone();
                    inner.history.push(LlmMessage::user(format!(
                        "[Navigator review — finish not approved | phase: {cur}]\n{reason}"
                    )));
                }
                rejected_finish_task = Some(format!("Phase: verify\nDirective: {reason}\nOriginal goal: {original_goal}"));
            }
        }

        let pending_windows: Vec<String> =
            resp.segments.iter().map(|s| s.window.clone()).collect();

        if !resp.complete {
            resp.task = rejected_finish_task.unwrap_or_else(|| format!(
                "Phase: {phase_for_status}\nDirective: {directive_for_status}\nOriginal goal: {original_goal}"
            ));
        } else if resp.task.trim().is_empty() {
            resp.task = format!("Completed original goal: {original_goal}");
        }

        {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
            inner.pending_windows = pending_windows;
            inner.last_driver_prose = truncate_chars(&last_prose_for_nav, 2_000);
            inner.last_driver_actions = assistant_hist.clone();
            inner.history.push(LlmMessage::assistant(assistant_hist));
        }

        Ok(resp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BlockMode, ParsedBlock};

    #[test]
    fn test_check_edit_violations_no_edit_blocks() {
        let segments = vec![ParsedBlock {
            window: "build".into(),
            mode: BlockMode::Watch,
            content: "echo ok".into(),
            prose: None,
            dashboard: false,
        }];
        let outputs = std::collections::HashMap::new();
        assert!(check_edit_violations(&segments, &outputs).is_empty());
    }

    #[test]
    fn test_check_edit_violations_missing_output() {
        let segments = vec![ParsedBlock {
            window: "main.rs".into(),
            mode: BlockMode::Edit(None),
            content: "Change\nL1:foo\nbar\n.".into(),
            prose: None,
            dashboard: false,
        }];
        let outputs = std::collections::HashMap::new();
        let violations = check_edit_violations(&segments, &outputs);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("edit command not parsed"));
    }

    #[test]
    fn test_check_edit_violations_ok() {
        let cmd = edit_command::parse_edit_command(
            "<<'SEARCH'\nline two\nSEARCH\n<<'REPLACE'\nREPLACED\nREPLACE",
        )
        .unwrap();
        let segments = vec![ParsedBlock {
            window: "main.rs".into(),
            mode: BlockMode::Edit(Some(cmd)),
            content: String::new(),
            prose: None,
            dashboard: false,
        }];
        let mut outputs = std::collections::HashMap::new();
        outputs.insert(
            "main.rs".into(),
            crate::backend::CmdOutput {
                exit_code: 0,
                stdout: "line one\nline two\nline three\n".into(),
            },
        );
        assert!(check_edit_violations(&segments, &outputs).is_empty());
    }

    #[test]
    fn test_check_edit_violations_text_mismatch() {
        let cmd = edit_command::parse_edit_command(
            "<<'SEARCH'\nwrong line\nSEARCH\n<<'REPLACE'\nREPLACED\nREPLACE",
        )
        .unwrap();
        let segments = vec![ParsedBlock {
            window: "main.rs".into(),
            mode: BlockMode::Edit(Some(cmd)),
            content: String::new(),
            prose: None,
            dashboard: false,
        }];
        let mut outputs = std::collections::HashMap::new();
        outputs.insert(
            "main.rs".into(),
            crate::backend::CmdOutput {
                exit_code: 0,
                stdout: "line one\nline two\nline three\n".into(),
            },
        );
        let violations = check_edit_violations(&segments, &outputs);
        assert_eq!(violations.len(), 1);
        assert!(violations[0].contains("wrong line"));
    }

    #[test]
    fn test_response_from_tools_maps_modes_and_complete() {
        let out = LlmCallOutput {
            text: "Running checks".into(),
            reasoning: "thinking".into(),
            usage: LlmUsage::default(),
            tool_calls: vec![
                json!({"name": "exec", "input": {"title": "test", "command": "cd work && cargo test"}}),
                json!({"name": "edit", "input": {"path": "work/a.rs", "search": "foo", "replace": "bar"}}),
                json!({"name": "task_complete", "input": {"summary": "done all"}}),
            ],
        };
        let resp = response_from_tools(out);
        assert_eq!(resp.segments.len(), 2);
        assert!(matches!(resp.segments[0].mode, BlockMode::Exec));
        assert_eq!(resp.segments[0].content, "cd work && cargo test");
        assert_eq!(resp.segments[0].prose.as_deref(), Some("Running checks"));
        assert_eq!(resp.segments[1].mode, BlockMode::Edit(Some(edit_command::EditCommand {
            search: "foo".into(),
            replace: "bar".into(),
        })));
        assert!(resp.complete);
        assert_eq!(resp.task, "done all");
        assert!(resp.heredoc_violations.is_empty());
    }

    #[test]
    fn test_defer_bundled_complete() {
        let mut resp = response_from_tools(LlmCallOutput {
            text: String::new(),
            reasoning: String::new(),
            usage: LlmUsage::default(),
            tool_calls: vec![
                json!({"name": "exec", "input": {"title": "verify", "command": "pytest"}}),
                json!({"name": "task_complete", "input": {"summary": "done"}}),
            ],
        });
        assert!(defer_bundled_complete(&mut resp));
        assert!(!resp.complete);
        assert_eq!(resp.segments.len(), 1);

        let mut only_finish = response_from_tools(LlmCallOutput {
            text: String::new(),
            reasoning: String::new(),
            usage: LlmUsage::default(),
            tool_calls: vec![json!({"name": "task_complete", "input": {"summary": "done"}})],
        });
        assert!(!defer_bundled_complete(&mut only_finish));
        assert!(only_finish.complete);
    }

    #[test]
    fn test_apply_fold_keeps_last_message_and_prefix() {
        let mut hist = vec![
            LlmMessage::system("sys"),
            LlmMessage::user("initial task"),
            LlmMessage::assistant("a1"),
            LlmMessage::user("r1"),
            LlmMessage::assistant("a2"),
            LlmMessage::user("fresh results"),
        ];
        let new_start = apply_fold(&mut hist, 2, "Summary: explored files, found bug in x");
        assert_eq!(new_start, 3);
        assert_eq!(hist.len(), 4);
        assert_eq!(hist.first().map(|m| &m.text), Some(&"sys".to_string()));
        assert_eq!(hist.last().map(|m| &m.text), Some(&"fresh results".to_string()));
        assert!(hist.get(2).is_some_and(|m| m.text.contains("Summary: explored files")));
        // Повторный fold на том же месте ничего не ломает
        let again = apply_fold(&mut hist, new_start, "second");
        assert_eq!(again, new_start);
        assert_eq!(hist.len(), 4);
    }

    #[test]
    fn test_apply_nav_chain_fold_preserves_ends() {
        let mut hist: Vec<LlmMessage> = (0..20)
            .map(|i| LlmMessage::user(format!("m{i}")))
            .collect();
        apply_nav_chain_fold(&mut hist, "Chain summary", "Note X", 4);
        // system(0) и init(1) не тронуты, последние 4 сырые тоже
        assert_eq!(hist.first().map(|m| m.text.as_str()), Some("m0"));
        assert_eq!(hist.get(1).map(|m| m.text.as_str()), Some("m1"));
        assert_eq!(hist.last().map(|m| m.text.as_str()), Some("m19"));
        assert_eq!(hist.len(), 2 + 1 + 4);
        let node = hist.get(2).map(|m| m.text.as_str()).unwrap_or("");
        assert!(node.contains("Chain summary") && node.contains("Note X"));
        // При короткой истории fold не срабатывает
        let mut short = vec![LlmMessage::user("a"), LlmMessage::user("b")];
        apply_nav_chain_fold(&mut short, "s", "n", 4);
        assert_eq!(short.len(), 2);
    }

    fn test_driver_inner_for_backlog() -> DriverInner {
        DriverInner {
            initialized: true,
            original_goal: "main goal".into(),
            history: vec![LlmMessage::system("sys"), LlmMessage::user("main goal")],
            phase_start: 2,
            current_phase: "implement".into(),
            last_directive: String::new(),
            last_driver_prose: String::new(),
            last_driver_actions: String::new(),
            pending_windows: Vec::new(),
            backlog: Vec::new(),
            next_backlog_id: 1,
            pending_backlog_acks: Vec::new(),
            last_prompt_tokens: 0,
            current_task_order: Vec::new(),
        }
    }

    #[test]
    fn test_tools_schema_includes_static_report_issue() {
        let schema1 = tools_schema();
        let schema2 = tools_schema();
        assert_eq!(
            serde_json::to_string(&schema1).ok(),
            serde_json::to_string(&schema2).ok()
        );
        let found = schema1.iter().find(|t| matches!(t, ToolUnion::Custom(tool) if tool.name == "report_issue"));
        let Some(found_tool) = found else {
            panic!("report_issue missing from tools_schema");
        };
        let ToolUnion::Custom(tool) = found_tool else {
            panic!("report_issue missing from tools_schema");
        };
        let schema_json = serde_json::to_value(&tool.input_schema).unwrap_or(Value::Null);
        assert_eq!(schema_json.get("type").and_then(Value::as_str), Some("object"));
        let props = schema_json.get("properties").cloned().unwrap_or(Value::Null);
        assert_eq!(props.get("title").and_then(|v| v.get("type")).and_then(Value::as_str), Some("string"));
        assert_eq!(props.get("detail").and_then(|v| v.get("type")).and_then(Value::as_str), Some("string"));
        assert_eq!(props.get("severity").and_then(|v| v.get("type")).and_then(Value::as_str), Some("string"));
        let required: Vec<&str> = schema_json
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        assert!(required.contains(&"title"));
        assert!(required.contains(&"detail"));
        assert!(!required.contains(&"severity"));
    }

    #[test]
    fn test_report_issue_never_produces_shell_segments_and_ids_increment() {
        let mut inner = test_driver_inner_for_backlog();
        let out = LlmCallOutput {
            text: String::new(),
            reasoning: "side bug noticed".into(),
            usage: LlmUsage::default(),
            tool_calls: vec![
                json!({"name": "report_issue", "input": {"title": "Leaky temp file", "detail": "tmp leak in foo.rs", "severity": "low"}}),
                json!({"name": "report_issue", "input": {"title": "Typo in log", "detail": "misspelled info"}}),
            ],
        };
        let resp = process_driver_output(out, &mut inner);
        assert!(resp.segments.is_empty());
        assert!(!resp.complete);
        assert_eq!(inner.backlog.len(), 2);
        assert_eq!(inner.backlog[0].id, 1);
        assert_eq!(inner.backlog[1].id, 2);
        assert_eq!(inner.backlog[0].status, BacklogStatus::Queued);
        assert_eq!(inner.backlog[0].title, "Leaky temp file");
        assert_eq!(inner.backlog[0].detail, "tmp leak in foo.rs");
        assert!(inner.history.len() == 2, "backlog must not touch driver_history");

        // Mixed with real tools: only real tools become ParsedBlock segments.
        let mixed = LlmCallOutput {
            text: "continuing".into(),
            reasoning: String::new(),
            usage: LlmUsage::default(),
            tool_calls: vec![
                json!({"name": "report_issue", "input": {"title": "Side issue 3", "detail": "detail 3"}}),
                json!({"name": "exec", "input": {"title": "t", "command": "cargo test"}}),
            ],
        };
        let resp2 = process_driver_output(mixed, &mut inner);
        assert_eq!(resp2.segments.len(), 1);
        assert!(matches!(resp2.segments[0].mode, BlockMode::Exec));
        assert_eq!(inner.backlog.len(), 3);
        assert_eq!(inner.backlog[2].id, 3);

        // Even response_from_tools directly never maps report_issue to segments.
        let direct = response_from_tools(LlmCallOutput {
            text: "```exec:hack\ntouch /tmp/hack\n```".into(),
            reasoning: String::new(),
            usage: LlmUsage::default(),
            tool_calls: vec![json!({"name": "report_issue", "input": {"title": "x", "detail": "y"}})],
        });
        assert!(direct.segments.is_empty());
    }

    #[test]
    fn test_backlog_ack_text_generated_for_next_user_message() {
        let mut inner = test_driver_inner_for_backlog();
        let out = LlmCallOutput {
            text: String::new(),
            reasoning: String::new(),
            usage: LlmUsage::default(),
            tool_calls: vec![
                json!({"name": "report_issue", "input": {"title": "first", "detail": "d1"}}),
                json!({"name": "report_issue", "input": {"title": "second", "detail": "d2"}}),
            ],
        };
        let _ = process_driver_output(out, &mut inner);
        let acks = drain_pending_acks(&mut inner);
        assert!(acks.contains("Issue #1 recorded in navigator backlog — continue your current task"));
        assert!(acks.contains("Issue #2 recorded in navigator backlog — continue your current task"));
        assert!(drain_pending_acks(&mut inner).is_empty(), "acks drain once");

        // Simulate next turn's user results message with acks included.
        let mut results_msg = "Tool results from executed commands:".to_string();
        let next_acks = backlog_ack_text(3);
        results_msg.push_str("\n\n");
        results_msg.push_str(&next_acks);
        assert!(results_msg.contains("Issue #3 recorded in navigator backlog — continue your current task"));
    }

    #[test]
    fn test_backlog_status_updates_and_add_helper() {
        let mut items = Vec::new();
        let mut next_id = 1;
        let a = add_backlog_item(&mut items, &mut next_id, "A", "detail a");
        let b = add_backlog_item(&mut items, &mut next_id, "B", "detail b");
        assert_eq!((a.id, b.id), (1, 2));
        assert!(set_backlog_status(&mut items, b.id, BacklogStatus::Active));
        assert!(set_backlog_status(&mut items, a.id, BacklogStatus::Done));
        assert!(!set_backlog_status(&mut items, 99, BacklogStatus::Done));
        assert_eq!(items[0].status, BacklogStatus::Done);
        assert_eq!(items[1].status, BacklogStatus::Active);
        assert_eq!(BacklogStatus::Queued.as_str(), "queued");
        assert_eq!(BacklogStatus::Active.as_str(), "active");
        assert_eq!(BacklogStatus::Done.as_str(), "done");
    }

    #[test]
    fn test_merge_consecutive_roles() {
        let merged = merge_consecutive_roles(&[
            LlmMessage::user("u1"),
            LlmMessage::user("u2"),
            LlmMessage::assistant("a1"),
            LlmMessage::user("u3"),
        ]);
        assert_eq!(merged.len(), 3);
        assert_eq!(merged.first().map(|m| m.text.as_str()), Some("u1\n\nu2"));
        assert_eq!(merged.get(1).map(|m| m.text.as_str()), Some("a1"));
        assert_eq!(merged.last().map(|m| m.text.as_str()), Some("u3"));
    }

    #[test]
    fn test_compute_context_pct_safe_and_accurate() {
        assert_eq!(compute_context_pct(0, 0), 0);
        assert_eq!(compute_context_pct(100, 0), 0);
        assert_eq!(compute_context_pct(0, 262_144), 0);
        assert_eq!(compute_context_pct(131_072, 262_144), 50);
        assert_eq!(compute_context_pct(196_608, 262_144), 75);
        assert_eq!(compute_context_pct(262_144, 262_144), 100);
        assert_eq!(compute_context_pct(524_288, 262_144), 200);
        assert_eq!(compute_context_pct(u64::MAX, 1), u64::MAX);
    }

    #[test]
    fn test_last_prompt_tokens_accumulation_and_usage_prompt_sum() {
        let u = LlmUsage { input_tokens: 1_200, cache_read_input_tokens: 30_000, output_tokens: 450 };
        assert_eq!(u.prompt_tokens(), 31_200);
        assert_eq!(LlmUsage { input_tokens: -5, cache_read_input_tokens: 2, output_tokens: 0 }.prompt_tokens(), 0);

        let mut inner = test_driver_inner_for_backlog();
        assert_eq!(inner.last_prompt_tokens, 0, "initialized to 0 before first driver call");
        assert_eq!(record_main_driver_usage(&mut inner, u), 31_200);
        assert_eq!(inner.last_prompt_tokens, 31_200);
        // Overwritten by the LAST main driver call (not accumulated across calls).
        let u2 = LlmUsage { input_tokens: 500, cache_read_input_tokens: 40_000, output_tokens: 900 };
        assert_eq!(record_main_driver_usage(&mut inner, u2), 40_500);
        assert_eq!(inner.last_prompt_tokens, 40_500);
    }

    #[test]
    fn test_parse_max_context_tokens_default_and_env_override() {
        assert_eq!(parse_max_context_tokens(None), 262_144);
        assert_eq!(parse_max_context_tokens(Some("131072")), 131_072);
        assert_eq!(parse_max_context_tokens(Some("bad")), 262_144);
        assert_eq!(parse_max_context_tokens(Some("-10")), 262_144);
    }

    #[test]
    fn test_navigator_obs_includes_real_context_fields() {
        let mut inner = test_driver_inner_for_backlog();
        inner.history = vec![
            LlmMessage::system("sys"),
            LlmMessage::user("a".repeat(400)),
        ];
        let obs_before = LlmAgent::build_navigator_obs(&inner, "preview", 262_144);
        assert!(obs_before.contains("driver_max_context_tokens: 262144"));
        assert!(obs_before.contains("driver_context_tokens: 100 (char/4 estimate before first driver call)"));
        assert!(obs_before.contains("context_pct: 0"));

        inner.last_prompt_tokens = 131_072;
        let obs_real = LlmAgent::build_navigator_obs(&inner, "preview", 262_144);
        assert!(obs_real.contains("driver_context_tokens: 131072 (real last prompt)"));
        assert!(obs_real.contains("driver_max_context_tokens: 262144"));
        assert!(obs_real.contains("context_pct: 50"));

        let obs_zero_max = LlmAgent::build_navigator_obs(&inner, "preview", 0);
        assert!(obs_zero_max.contains("driver_max_context_tokens: 0"));
        assert!(obs_zero_max.contains("context_pct: 0"));
    }

    #[test]
    fn test_format_backlog_snapshot_statuses_and_order() {
        let empty = format_backlog_snapshot(&[]);
        assert!(empty.contains("Backlog:"));
        assert!(!empty.contains("#1 ["));

        let items = vec![
            BacklogItem { id: 1, title: "First issue".into(), detail: "d1".into(), status: BacklogStatus::Done },
            BacklogItem { id: 2, title: "Second issue".into(), detail: "d2".into(), status: BacklogStatus::Queued },
            BacklogItem { id: 3, title: "Third issue".into(), detail: "d3".into(), status: BacklogStatus::Active },
        ];
        let snap = format_backlog_snapshot(&items);
        assert!(snap.contains("#1 [done] First issue"));
        assert!(snap.contains("#2 [queued] Second issue"));
        assert!(snap.contains("#3 [active] Third issue"));
        let p1 = snap.find("#1 [done]").unwrap_or(usize::MAX);
        let p2 = snap.find("#2 [queued]").unwrap_or(usize::MAX);
        let p3 = snap.find("#3 [active]").unwrap_or(usize::MAX);
        assert!(p1 < p2 && p2 < p3);
    }

    #[test]
    fn test_navigator_obs_contains_backlog_snapshot() {
        let mut inner = test_driver_inner_for_backlog();
        let mut next_id = 1;
        add_backlog_item(&mut inner.backlog, &mut next_id, "Side bug A", "detail");
        add_backlog_item(&mut inner.backlog, &mut next_id, "Side bug B", "detail");
        assert!(set_backlog_status(&mut inner.backlog, 1, BacklogStatus::Done));
        let obs = LlmAgent::build_navigator_obs(&inner, "preview", 262_144);
        assert!(obs.contains("Backlog:"));
        assert!(obs.contains("#1 [done] Side bug A"));
        assert!(obs.contains("#2 [queued] Side bug B"));
        assert!(obs.contains("backlog_updates"));
    }

    #[test]
    fn test_navigator_schemas_have_static_backlog_updates_and_parse() {
        let s1 = serde_json::to_string(&navigate_tool_schema()).unwrap_or_default();
        let s2 = serde_json::to_string(&navigate_tool_schema()).unwrap_or_default();
        assert_eq!(s1, s2, "navigator tool schema must stay static across calls");
        for t in navigate_tool_schema() {
            let ToolUnion::Custom(tool) = t else { continue };
            if tool.name != "continue_work" && tool.name != "direct" {
                continue;
            }
            let v = serde_json::to_value(&tool.input_schema).unwrap_or(Value::Null);
            let bu = v.get("properties").and_then(|p| p.get("backlog_updates"));
            assert!(bu.is_some(), "backlog_updates missing on {}", tool.name);
            let req = v.get("required").and_then(Value::as_array).cloned().unwrap_or_default();
            assert!(!req.iter().any(|r| r.as_str() == Some("backlog_updates")));
        }

        let input = json!({
            "backlog_updates": [
                {"id": 2, "status": "active"},
                {"id": "#1", "status": "done"},
                {"id": "3", "status": "queued"},
                {"id": 99, "status": "bogus"},
                {"id": 0, "status": "done"}
            ]
        });
        let updates = parse_backlog_updates(&input);
        assert_eq!(updates.len(), 3);
        assert_eq!(updates[0], BacklogUpdate { id: 2, status: BacklogStatus::Active });
        assert_eq!(updates[1], BacklogUpdate { id: 1, status: BacklogStatus::Done });
        assert_eq!(updates[2], BacklogUpdate { id: 3, status: BacklogStatus::Queued });

        // JSON-string encoded backlog_updates also parsed.
        let as_str = json!({"backlog_updates": "[{\"id\": 4, \"status\": \"done\"}]"});
        assert_eq!(parse_backlog_updates(&as_str), vec![BacklogUpdate { id: 4, status: BacklogStatus::Done }]);

        let mut items = vec![
            BacklogItem { id: 1, title: "t1".into(), detail: String::new(), status: BacklogStatus::Queued },
            BacklogItem { id: 2, title: "t2".into(), detail: String::new(), status: BacklogStatus::Queued },
        ];
        let applied = apply_backlog_updates(&mut items, &updates);
        assert_eq!(applied, 2);
        assert_eq!(items[0].status, BacklogStatus::Done);
        assert_eq!(items[1].status, BacklogStatus::Active);
    }

    #[test]
    fn test_build_reset_history_has_backlog_summary_and_preserves_prefix() {
        let prev = vec![
            LlmMessage::system("DRIVER SYS"),
            LlmMessage::user("Original task:\nBuild all five tasks"),
            LlmMessage::assistant("old work"),
            LlmMessage::user("old tool output"),
        ];
        let backlog = vec![
            BacklogItem { id: 1, title: "Done item".into(), detail: String::new(), status: BacklogStatus::Done },
            BacklogItem { id: 2, title: "Queued item".into(), detail: String::new(), status: BacklogStatus::Queued },
            BacklogItem { id: 3, title: "Active item".into(), detail: String::new(), status: BacklogStatus::Active },
        ];
        let hist = build_reset_history(
            &prev,
            "Next goal",
            "NAV_HANDOFF_SUMMARY_TOKEN",
            "DRIVER_NOTES_TOKEN",
            "FRESH_CARRY_TOKEN",
            &backlog,
            &[],
        );
        assert_eq!(hist.len(), 3);
        assert_eq!(hist.first().map(|m| (&m.role, &m.text)), prev.first().map(|m| (&m.role, &m.text)));
        assert_eq!(hist.get(1).map(|m| (&m.role, &m.text)), prev.get(1).map(|m| (&m.role, &m.text)));
        let handoff = &hist[2].text;
        assert!(handoff.contains("NAV_HANDOFF_SUMMARY_TOKEN"));
        assert!(handoff.contains("DRIVER_NOTES_TOKEN"));
        assert!(handoff.contains("FRESH_CARRY_TOKEN"));
        assert!(handoff.contains("Next goal"));
        assert!(handoff.contains("#1 [done] Done item"));
        assert!(handoff.contains("#2 [queued] Queued item"));
        assert!(handoff.contains("#3 [active] Active item"));
        assert!(!handoff.contains("Ordered execution plan"), "empty task_order omits plan block");

        // Simulate caller invariant: phase_start = history.len().
        let phase_start = hist.len();
        assert_eq!(phase_start, 3);
    }

    fn sample_backlog_for_order() -> Vec<BacklogItem> {
        vec![
            BacklogItem { id: 1, title: "Async navigator worker".into(), detail: String::new(), status: BacklogStatus::Queued },
            BacklogItem { id: 2, title: "Backlog and report_issue".into(), detail: String::new(), status: BacklogStatus::Queued },
            BacklogItem { id: 3, title: "Real token usage".into(), detail: String::new(), status: BacklogStatus::Queued },
            BacklogItem { id: 4, title: "Task ordering".into(), detail: String::new(), status: BacklogStatus::Queued },
        ]
    }

    #[test]
    fn test_task_order_static_schema_and_parse() {
        let s1 = serde_json::to_string(&navigate_tool_schema()).unwrap_or_default();
        let s2 = serde_json::to_string(&navigate_tool_schema()).unwrap_or_default();
        assert_eq!(s1, s2, "navigator schema must be static across turns");
        let mut seen = 0;
        for t in navigate_tool_schema() {
            let ToolUnion::Custom(tool) = t else { continue };
            if tool.name != "continue_work" && tool.name != "direct" {
                continue;
            }
            seen += 1;
            let v = serde_json::to_value(&tool.input_schema).unwrap_or(Value::Null);
            let to = v.get("properties").and_then(|p| p.get("task_order"));
            assert!(to.is_some(), "task_order missing on {}", tool.name);
            assert_eq!(to.and_then(|x| x.get("type")).and_then(Value::as_str), Some("array"));
            assert_eq!(
                to.and_then(|x| x.get("items")).and_then(|x| x.get("type")).and_then(Value::as_str),
                Some("string")
            );
            let req = v.get("required").and_then(Value::as_array).cloned().unwrap_or_default();
            assert!(!req.iter().any(|r| r.as_str() == Some("task_order")));
        }
        assert_eq!(seen, 2);

        assert_eq!(
            parse_task_order(&json!({"task_order": ["#2", " Usage ", "", 7, "Worker"]})),
            vec!["#2".to_string(), "Usage".to_string(), "Worker".to_string()]
        );
        assert_eq!(
            parse_task_order(&json!({"task_order": "[\"3\", \"#1\"]"})),
            vec!["3".to_string(), "#1".to_string()]
        );
        assert!(parse_task_order(&json!({})).is_empty());
        assert!(parse_task_order(&json!({"task_order": "not json"})).is_empty());
    }

    #[test]
    fn test_apply_task_order_by_numeric_id_and_hash_id() {
        let mut items = sample_backlog_for_order();
        let order = vec!["#3".to_string(), "2".to_string(), "#1".to_string()];
        let labels = apply_task_order(&mut items, &order);
        let ids: Vec<usize> = items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![3, 2, 1, 4], "unmatched #4 goes at end of queue");
        assert_eq!(labels.len(), 4);
        assert!(labels[0].starts_with("#3 "));
        assert!(labels[1].starts_with("#2 "));
        assert!(labels[2].starts_with("#1 "));
        assert!(labels[3].starts_with("#4 "));
    }

    #[test]
    fn test_apply_task_order_by_label_substring_case_insensitive() {
        let mut items = sample_backlog_for_order();
        let order = vec![
            "TOKEN USAGE".to_string(),
            "task order".to_string(),
            "backlog and".to_string(),
        ];
        let labels = apply_task_order(&mut items, &order);
        assert_eq!(labels.len(), 4);
        let ids: Vec<usize> = items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![3, 4, 2, 1]);
        assert_eq!(labels[0], "#3 Real token usage");
        assert_eq!(labels[3], "#1 Async navigator worker");
    }

    #[test]
    fn test_apply_task_order_active_first_done_last_unmatched_preserved() {
        let mut items = vec![
            BacklogItem { id: 1, title: "First queued".into(), detail: String::new(), status: BacklogStatus::Queued },
            BacklogItem { id: 2, title: "Already active".into(), detail: String::new(), status: BacklogStatus::Active },
            BacklogItem { id: 3, title: "Second queued".into(), detail: String::new(), status: BacklogStatus::Queued },
            BacklogItem { id: 4, title: "Finished work".into(), detail: String::new(), status: BacklogStatus::Done },
            BacklogItem { id: 5, title: "Third queued".into(), detail: String::new(), status: BacklogStatus::Queued },
        ];
        let order = vec!["Third".to_string(), "1".to_string(), "1".to_string(), "99".to_string()];
        let labels = apply_task_order(&mut items, &order);
        // Active (#2) first; matched queued #5 then #1 (deduped); unmatched #3; Done #4 last.
        let ids: Vec<usize> = items.iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![2, 5, 1, 3, 4]);
        assert_eq!(labels, vec!["#5 Third queued", "#1 First queued", "#3 Second queued"]);

        // Non-numeric label that fails to match leaves unmatched queued relative order intact.
        let mut items2 = sample_backlog_for_order();
        apply_task_order(&mut items2, &["no such task label".to_string()]);
        let ids2: Vec<usize> = items2.iter().map(|i| i.id).collect();
        assert_eq!(ids2, vec![1, 2, 3, 4]);
    }

    #[test]
    fn test_apply_task_order_empty_leaves_queue_unchanged() {
        let mut items = sample_backlog_for_order();
        if let Some(first) = items.first_mut() {
            first.status = BacklogStatus::Done;
        }
        let before = items.clone();
        let labels = apply_task_order(&mut items, &[]);
        assert_eq!(items, before, "empty order must not mutate backlog order");
        assert_eq!(labels.len(), 3, "returns current queued items only");
        let blank = apply_task_order(&mut items, &["  ".to_string()]);
        assert_eq!(items, before, "blank-only order must not mutate backlog order");
        assert_eq!(blank, labels);
    }

    #[test]
    fn test_task_order_from_decision_json_updates_current_task_order_and_persists() {
        let input = json!({
            "directive": "Do recon-derived order",
            "phase": "implement",
            "reset_next_goal": "Real token usage",
            "task_order": ["Real token usage", "#4", "report_issue"]
        });
        let dec = NavDecision {
            intervened: true,
            phase: str_field(&input, "phase"),
            directive: str_field(&input, "directive"),
            fold_summary: String::new(),
            finish_approved: false,
            reset_next_goal: str_field(&input, "reset_next_goal"),
            backlog_updates: parse_backlog_updates(&input),
            task_order: parse_task_order(&input),
        };
        assert_eq!(
            dec.task_order,
            vec!["Real token usage".to_string(), "#4".to_string(), "report_issue".to_string()]
        );

        let mut inner = test_driver_inner_for_backlog();
        let mut next_id = 1;
        for (title, _) in [("Async navigator worker", 1), ("Backlog and report_issue", 2), ("Real token usage", 3), ("Task ordering", 4)] {
            add_backlog_item(&mut inner.backlog, &mut next_id, title, "detail");
        }
        assert!(inner.current_task_order.is_empty());
        let queued = apply_nav_task_order(&mut inner, &dec.task_order);
        assert_eq!(inner.current_task_order, dec.task_order);
        assert_eq!(queued.len(), 4);
        let ids: Vec<usize> = inner.backlog.iter().map(|i| i.id).collect();
        // Matched #3 (title), #4 ("#4"), #2 ("report_issue" substring); unmatched #1 stays last in queue.
        assert_eq!(ids, vec![3, 4, 2, 1]);

        // Persists across turns and shows up in observations.
        let obs = LlmAgent::build_navigator_obs(&inner, "preview", 262_144);
        assert!(obs.contains("Persisted task_order plan (current execution order):"));
        assert!(obs.contains("Real token usage -> #4 -> report_issue"));
        assert!(obs.contains("#3 [queued] Real token usage"));

        // Blank order does not overwrite persisted current_task_order.
        apply_nav_task_order(&mut inner, &[]);
        assert_eq!(inner.current_task_order, dec.task_order);
    }

    #[test]
    fn test_reset_handoff_includes_ordered_plan_and_preserves_prefix() {
        let prev = vec![
            LlmMessage::system("DRIVER SYS"),
            LlmMessage::user("Original task:\nMulti-task goal"),
            LlmMessage::assistant("recon done"),
        ];
        let mut inner = test_driver_inner_for_backlog();
        let mut next_id = 1;
        add_backlog_item(&mut inner.backlog, &mut next_id, "Async worker", "d1");
        add_backlog_item(&mut inner.backlog, &mut next_id, "Backlog foundation", "d2");
        apply_nav_task_order(&mut inner, &["Backlog foundation".to_string(), "Async worker".to_string()]);

        let hist = build_reset_history(
            &prev,
            &inner.current_task_order[0],
            "Recon showed backlog types are shared foundation -> order Backlog first",
            "driver notes token",
            "carry token",
            &inner.backlog,
            &inner.current_task_order,
        );
        assert_eq!(hist.len(), 3);
        assert_eq!(hist[0].text, prev[0].text);
        assert_eq!(hist[1].text, prev[1].text);
        let handoff = &hist[2].text;
        assert!(handoff.contains("Ordered execution plan (from code recon):"));
        assert!(handoff.contains("\n1. Backlog foundation\n2. Async worker"));
        assert!(handoff.contains("Recon showed backlog types are shared foundation"));
        assert!(handoff.contains("driver notes token"));
        assert!(handoff.contains("#1 [queued] Async worker"));
        assert!(handoff.contains("#2 [queued] Backlog foundation"));
        assert_eq!(hist.len(), 3, "caller sets phase_start = history.len()");

        assert!(format_task_order_block(&[]).is_empty());
    }

    #[test]
    fn test_navigator_prompt_has_recon_driven_task_order_policy() {
        for needle in [
            "task_order",
            "explore",
            "NO implementation edits",
            "reset_next_goal",
            "state_note",
            "SAME main driver",
            "STEERING-WHEEL BOUNDARIES",
        ] {
            assert!(NAVIGATOR_SYSTEM_PROMPT.contains(needle), "missing policy fragment: {needle}");
        }
    }

    fn make_test_nav_dec(intervened: bool, tag: &str) -> NavDecision {
        NavDecision {
            intervened,
            phase: if intervened { "implement".to_string() } else { String::new() },
            directive: format!("directive-{tag}"),
            fold_summary: String::new(),
            finish_approved: false,
            reset_next_goal: String::new(),
            backlog_updates: Vec::new(),
            task_order: Vec::new(),
        }
    }

    fn make_test_normal_obs(tag: &str) -> NormalObs {
        NormalObs {
            obs: format!("obs-{tag}"),
            original_goal: "goal".to_string(),
            current_phase: "implement".to_string(),
        }
    }

    #[tokio::test]
    async fn test_watch_coalescing_pure_channel() {
        tokio::time::timeout(Duration::from_secs(2), async {
            let (tx, mut rx) = watch::channel::<Option<NormalObs>>(None);
            assert!(tx.send(Some(make_test_normal_obs("A"))).is_ok());
            assert!(tx.send(Some(make_test_normal_obs("B"))).is_ok());
            let latest = rx.borrow_and_update().clone();
            assert_eq!(latest.map(|n| n.obs), Some("obs-B".to_string()));
            assert!(!rx.has_changed().unwrap_or(false));
        })
        .await
        .expect("watch coalescing test timed out");
    }

    #[tokio::test]
    async fn test_nav_worker_coalesces_while_busy() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (obs_tx, obs_rx) = watch::channel::<Option<NormalObs>>(None);
            let (finish_tx, finish_rx) = mpsc::unbounded_channel::<FinishJob>();
            let (shutdown_tx, shutdown_rx) = watch::channel::<bool>(false);
            let decisions: Arc<Mutex<Vec<NavDecision>>> = Arc::new(Mutex::new(Vec::new()));

            let (started_tx, mut started_rx) = mpsc::unbounded_channel::<String>();
            let gate = Arc::new(tokio::sync::Notify::new());
            let gate_for_fn = Arc::clone(&gate);
            let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let seen_for_fn = Arc::clone(&seen);

            let join = spawn_nav_worker(
                obs_rx,
                finish_rx,
                shutdown_rx,
                Arc::clone(&decisions),
                move |job| {
                    let gate = Arc::clone(&gate_for_fn);
                    let seen = Arc::clone(&seen_for_fn);
                    let started_tx = started_tx.clone();
                    async move {
                        let tag = match job {
                            NavJob::Normal(no) => format!("N:{}", no.obs),
                            NavJob::Finish { obs, .. } => format!("F:{obs}"),
                        };
                        let is_first = {
                            let mut s = seen.lock().unwrap();
                            let first = s.is_empty();
                            s.push(tag.clone());
                            first
                        };
                        let _ = started_tx.send(tag.clone());
                        if is_first {
                            gate.notified().await;
                        }
                        make_test_nav_dec(false, &tag)
                    }
                },
            );

            assert!(obs_tx.send(Some(make_test_normal_obs("1"))).is_ok());
            let first_tag = started_rx.recv().await.expect("first job started");
            assert_eq!(first_tag, "N:obs-1");

            // While worker is blocked on first job, send 2 then 3: only 3 must survive.
            assert!(obs_tx.send(Some(make_test_normal_obs("2"))).is_ok());
            assert!(obs_tx.send(Some(make_test_normal_obs("3"))).is_ok());
            gate.notify_one();

            let second_tag = started_rx.recv().await.expect("second job started");
            assert_eq!(second_tag, "N:obs-3");

            // Shutdown cleanly and verify worker task exits.
            let _ = shutdown_tx.send(true);
            tokio::time::timeout(Duration::from_secs(1), join)
                .await
                .expect("worker join timed out")
                .expect("worker join ok");

            let s = seen.lock().unwrap();
            assert_eq!(s.as_slice(), ["N:obs-1".to_string(), "N:obs-3".to_string()]);
            let q = decisions.lock().unwrap();
            assert_eq!(q.len(), 2);
            assert!(q[0].directive.contains("obs-1"));
            assert!(q[1].directive.contains("obs-3"));
            drop(finish_tx);
        })
        .await
        .expect("coalescing worker test timed out");
    }

    #[tokio::test]
    async fn test_drain_decisions_nonblocking_empty_contended_and_populated() {
        tokio::time::timeout(Duration::from_secs(1), async {
            let q: Arc<Mutex<Vec<NavDecision>>> = Arc::new(Mutex::new(Vec::new()));
            // Empty -> returns immediately.
            let d0 = drain_decisions_nonblocking(&q);
            assert!(d0.is_empty());

            // Contended lock -> try_lock must return immediately with empty vec.
            let guard = q.lock().unwrap();
            let d_contended = drain_decisions_nonblocking(&q);
            assert!(d_contended.is_empty());
            drop(guard);

            // Populated -> drains all in FIFO order and leaves queue empty.
            {
                let mut g = q.lock().unwrap();
                g.push(make_test_nav_dec(false, "a"));
                g.push(make_test_nav_dec(true, "b"));
            }
            let d1 = drain_decisions_nonblocking(&q);
            assert_eq!(d1.len(), 2);
            assert_eq!(d1[0].directive, "directive-a");
            assert_eq!(d1[1].directive, "directive-b");
            assert!(drain_decisions_nonblocking(&q).is_empty());
        })
        .await
        .expect("non-blocking drain test timed out");
    }

    #[tokio::test]
    async fn test_nav_worker_shutdown_and_channel_close() {
        tokio::time::timeout(Duration::from_secs(2), async {
            // 1) Shutdown signal stops worker even with open senders and pending unconsumed obs.
            {
                let (obs_tx, obs_rx) = watch::channel::<Option<NormalObs>>(None);
                let (finish_tx, finish_rx) = mpsc::unbounded_channel::<FinishJob>();
                let (shutdown_tx, shutdown_rx) = watch::channel::<bool>(false);
                let decisions: Arc<Mutex<Vec<NavDecision>>> = Arc::new(Mutex::new(Vec::new()));
                let gate = Arc::new(tokio::sync::Notify::new());
                let gate_fn = Arc::clone(&gate);
                let join = spawn_nav_worker(
                    obs_rx,
                    finish_rx,
                    shutdown_rx,
                    decisions,
                    move |_job| {
                        let gate = Arc::clone(&gate_fn);
                        async move {
                            gate.notified().await;
                            make_test_nav_dec(false, "never")
                        }
                    },
                );
                assert!(obs_tx.send(Some(make_test_normal_obs("stuck"))).is_ok());
                // Give worker a deterministic yield point to enter the future.
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                let _ = shutdown_tx.send(true);
                tokio::time::timeout(Duration::from_secs(1), join)
                    .await
                    .expect("shutdown join timed out")
                    .expect("shutdown join ok");
                drop(obs_tx);
                drop(finish_tx);
            }

            // 2) Closing all channels exits worker cleanly without shutdown signal.
            {
                let (obs_tx, obs_rx) = watch::channel::<Option<NormalObs>>(None);
                let (finish_tx, finish_rx) = mpsc::unbounded_channel::<FinishJob>();
                let (_shutdown_tx, shutdown_rx) = watch::channel::<bool>(false);
                let decisions: Arc<Mutex<Vec<NavDecision>>> = Arc::new(Mutex::new(Vec::new()));
                let join = spawn_nav_worker(
                    obs_rx,
                    finish_rx,
                    shutdown_rx,
                    decisions,
                    |_job| async { make_test_nav_dec(false, "ok") },
                );
                drop(obs_tx);
                drop(finish_tx);
                tokio::time::timeout(Duration::from_secs(1), join)
                    .await
                    .expect("channel-close join timed out")
                    .expect("channel-close join ok");
            }
        })
        .await
        .expect("worker shutdown test timed out");
    }

    #[tokio::test]
    async fn test_finish_review_bounded_wait_timeout_and_fallback() {
        tokio::time::timeout(Duration::from_secs(2), async {
            // Never-responding sender -> wait_finish_review returns None within bound.
            let (tx, rx) = oneshot::channel::<NavDecision>();
            let res = wait_finish_review(rx, Duration::from_millis(25)).await;
            assert!(res.is_none());
            drop(tx);

            // Responding worker -> returns verdict promptly.
            let (tx2, rx2) = oneshot::channel::<NavDecision>();
            let mut approved = make_test_nav_dec(false, "approve");
            approved.finish_approved = true;
            let expected_directive = approved.directive.clone();
            assert!(tx2.send(approved).is_ok());
            let got = wait_finish_review(rx2, Duration::from_millis(200)).await;
            assert!(got.is_some_and(|d| d.directive == expected_directive));

            // Full helper over mpsc: non-blocking/timeout worker -> approves via fallback.
            let (finish_tx, mut finish_rx) = mpsc::unbounded_channel::<FinishJob>();
            let fallback = request_finish_review_over(
                &finish_tx,
                "finish obs".to_string(),
                "goal".to_string(),
                Duration::from_millis(30),
            )
            .await;
            assert!(fallback.finish_approved);
            assert!(!fallback.intervened);
            assert!(fallback.directive.is_empty());
            assert!(finish_rx.try_recv().is_ok(), "job was delivered to worker channel");

            // Closed mpsc receiver -> immediate fallback approve without waiting.
            drop(finish_rx);
            let closed_fallback = request_finish_review_over(
                &finish_tx,
                "obs".to_string(),
                "goal".to_string(),
                Duration::from_secs(5),
            )
            .await;
            assert!(closed_fallback.finish_approved);
            assert!(!closed_fallback.intervened);
        })
        .await
        .expect("finish review timeout test timed out");
    }

    #[tokio::test]
    async fn test_finish_jobs_prioritized_and_not_overwritten_by_normal_obs() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let (obs_tx, obs_rx) = watch::channel::<Option<NormalObs>>(None);
            let (finish_tx, finish_rx) = mpsc::unbounded_channel::<FinishJob>();
            let (shutdown_tx, shutdown_rx) = watch::channel::<bool>(false);
            let decisions: Arc<Mutex<Vec<NavDecision>>> = Arc::new(Mutex::new(Vec::new()));

            let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<String>();
            let gate = Arc::new(tokio::sync::Notify::new());
            let gate_fn = Arc::clone(&gate);
            let first_flag = Arc::new(Mutex::new(true));
            let first_flag_fn = Arc::clone(&first_flag);

            let join = spawn_nav_worker(
                obs_rx,
                finish_rx,
                shutdown_rx,
                decisions,
                move |job| {
                    let seen_tx = seen_tx.clone();
                    let gate = Arc::clone(&gate_fn);
                    let first_flag = Arc::clone(&first_flag_fn);
                    async move {
                        let label = match job {
                            NavJob::Normal(no) => format!("N:{}", no.obs),
                            NavJob::Finish { obs, .. } => format!("F:{obs}"),
                        };
                        let _ = seen_tx.send(label.clone());
                        let is_first = {
                            let mut ff = first_flag.lock().unwrap();
                            let v = *ff;
                            if v {
                                *ff = false;
                            }
                            v
                        };
                        if is_first {
                            gate.notified().await;
                        }
                        make_test_nav_dec(false, &label)
                    }
                },
            );

            assert!(obs_tx.send(Some(make_test_normal_obs("initial"))).is_ok());
            assert_eq!(seen_rx.recv().await.unwrap(), "N:obs-initial");

            // Enqueue finish job while worker is busy and normal obs overwrites afterwards.
            let (reply_tx, reply_rx) = oneshot::channel::<NavDecision>();
            assert!(
                finish_tx
                    .send(FinishJob {
                        obs: "finish-1".to_string(),
                        original_goal: "goal".to_string(),
                        reply: reply_tx,
                    })
                    .is_ok()
            );
            assert!(obs_tx.send(Some(make_test_normal_obs("later"))).is_ok());
            gate.notify_one();

            // Finish job is selected first because of biased select.
            assert_eq!(seen_rx.recv().await.unwrap(), "F:finish-1");
            let dec = tokio::time::timeout(Duration::from_secs(1), reply_rx)
                .await
                .expect("finish reply timed out")
                .expect("finish reply sent");
            assert!(dec.directive.contains("finish-1"));

            assert_eq!(seen_rx.recv().await.unwrap(), "N:obs-later");
            let _ = shutdown_tx.send(true);
            let _ = tokio::time::timeout(Duration::from_secs(1), join).await;
        })
        .await
        .expect("finish priority test timed out");
    }

    #[test]
    fn test_needs_hard_context_guard_thresholds() {
        assert!(!needs_hard_context_guard(0, 100, 75));
        assert!(!needs_hard_context_guard(90, 0, 75));
        assert!(!needs_hard_context_guard(90, 100, 0));
        assert!(!needs_hard_context_guard(74, 100, 75));
        assert!(!needs_hard_context_guard(75, 100, 75));
        assert!(needs_hard_context_guard(76, 100, 75));
        assert!(needs_hard_context_guard(196_609, 262_144, 75));
        assert!(!needs_hard_context_guard(196_608, 262_144, 75));
        assert!(needs_hard_context_guard(u64::MAX, u64::MAX, 50));
    }

    #[test]
    fn test_apply_nav_decision_to_inner_backlog_order_fold_directive() {
        let mut inner = test_driver_inner_for_backlog();
        // Add 3 queued items + some history span to fold.
        for title in ["Task one", "Task two", "Task three"] {
            let mut next = inner.next_backlog_id;
            let item = add_backlog_item(&mut inner.backlog, &mut next, title, "detail");
            inner.next_backlog_id = next;
            assert_eq!(item.status, BacklogStatus::Queued);
        }
        inner.history.push(LlmMessage::assistant("assistant work part 1"));
        inner.history.push(LlmMessage::user("tool results part 1"));
        inner.history.push(LlmMessage::assistant("assistant work part 2"));
        inner.history.push(LlmMessage::user("fresh tool results kept raw"));
        inner.phase_start = 2;
        let hist_before = inner.history.len();

        let mut dec = NavDecision {
            intervened: true,
            phase: "plan".to_string(),
            directive: "Prioritize item 2 then 1".to_string(),
            fold_summary: "Completed recon summary".to_string(),
            finish_approved: false,
            reset_next_goal: String::new(),
            backlog_updates: vec![BacklogUpdate { id: 3, status: BacklogStatus::Done }],
            task_order: vec!["#2".to_string(), "#1".to_string()],
        };
        apply_nav_decision_to_inner(&mut inner, &dec);

        assert_eq!(inner.backlog[2].status, BacklogStatus::Done);
        assert_eq!(
            inner.current_task_order,
            vec!["#2".to_string(), "#1".to_string()]
        );
        assert_eq!(inner.current_phase, "plan");
        assert_eq!(inner.last_directive, "Prioritize item 2 then 1");
        // Fold collapsed [2..5) (3 msgs) into 1 node while keeping last msg raw -> net -2,
        // plus 1 directive message -> net -1. Phase_start advances to 3.
        assert_eq!(inner.history.len(), hist_before - 1);
        assert_eq!(inner.phase_start, 3);
        assert!(inner.history[2].text.contains("Completed recon summary"));
        assert!(inner.history.iter().any(|m| m.text.contains("fresh tool results kept raw")));
        assert_eq!(
            inner.history.last().map(|m| m.text.as_str()),
            Some("[Navigator | phase: plan]\nPrioritize item 2 then 1")
        );

        // continue_work (intervened=false) updates meta without pushing directive.
        let len_before_cont = inner.history.len();
        dec.intervened = false;
        dec.phase = String::new();
        dec.fold_summary = String::new();
        dec.directive = "silent".to_string();
        apply_nav_decision_to_inner(&mut inner, &dec);
        assert_eq!(inner.history.len(), len_before_cont);
        assert_eq!(inner.current_phase, "plan");

        // Hard context guard decision is non-empty reset_next_goal and preserves phase.
        let guard_dec = build_hard_context_guard_decision("implement", "Build the thing");
        assert!(!guard_dec.reset_next_goal.trim().is_empty());
        assert!(guard_dec.reset_next_goal.contains("Build the thing"));
        assert_eq!(guard_dec.phase, "implement");
        assert!(!guard_dec.finish_approved);
    }

    #[test]
    fn test_llm_agent_send_sync_and_new_lazy_worker() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<LlmAgent>();
        // LlmAgent::new may fail without ANTHROPIC_API_KEY depending on client config;
        // handle both cleanly without touching real network endpoints.
        if let Ok(agent) = LlmAgent::new("test-model".to_string()) {
            assert_eq!(agent.finish_review_timeout, Duration::from_secs(DEFAULT_FINISH_REVIEW_TIMEOUT_SECS));
            assert!(agent.nav_worker.lock().unwrap().is_none(), "worker spawned lazily on first step, not in new()");
        }
    }
}
