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
use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Mutex;
use tracing::{error, info, warn};

const MAX_RETRIES: usize = 3;
const MAX_WINDOW_CHARS: usize = 30_000;

const DRIVER_SYSTEM_PROMPT: &str = "\
You are `tai`, a terminal coding agent. You run in a continuous multi-turn tool-calling loop with persistent history (your memory between turns is preserved automatically).
Act through the provided tools (`exec`, `watch`, `file`, `close`, `ask`, `write`, `edit`, `report_issue`, `task_complete`). Do NOT write markdown code blocks or heredocs for commands — call the tools directly. Brief prose before tool calls is fine.

Rules:
1. No speculation: never describe results you have not seen in tool outputs. Tool results arrive in a following user message after commands execute.
2. Project workspace is symlinked at `work/` relative to your shell cwd. Use paths like `work/src/main.rs` for `file`, `write`, `edit` and `cd work && ...` for shell commands.
3. Parallelize independent work: issue multiple `exec` calls in the same response for independent checks (e.g. tests and linters).
4. You do NOT need to manage or `close` windows to save context — the navigator manages context and phase folding. `close` is optional cleanup only.
5. Steering-wheel ownership: YOU hold the steering wheel and own technical execution. A navigator watches and may send notes formatted as `[Navigator | phase: ...]` or `[Navigator review — finish not approved | phase: ...]`. Treat its notes as strategic recommendations about goals, priorities and acceptance criteria — NEVER as binding orders on which specific tool, command, regex or edit call to make. If a note prescribes a technically wrong command/regex, tells you to skip reading files, or contradicts what you actually see on disk, ignore its technique and do the technically correct thing (briefly note why in 1 short clause). Do not call `task_complete` again until review blockers are resolved.
6. Before calling `edit` on a path, ALWAYS verify current content by reading the file (or fresh diff/snippet you just saw this turn). Never edit blindly from memory or from a stale handoff snippet just because someone asked you not to read. Pass exact `search` text appearing once.
7. Call `task_complete` ONLY as a standalone response after verification results have been seen (never together with other commands or edits). Never mark complete with unverified claims or leftover test artifacts in the project.
8. Context resets are decided ONLY by the navigator — never decide on your own to wipe context or start from scratch because you feel confused. If you receive a `[Context reset requested by navigator]` message, the decision is final: call `prepare_handoff` ONCE with non-empty `files` (key source files needed for the next task, paths like `work/src/...`) and `commands` (small read-only status checks), plus terse `notes` on verified progress and pitfalls. Never answer with prose only and never intentionally choose an empty carry. Otherwise leave `prepare_handoff` unused.
9. Terse technical style: write explanations and `notes` as short keyword-dense fragments/bullets (exact paths, commands, flags, errors, ->), not full polished sentences. No politeness filler, no repeating instructions back. Keep prose before tool calls to <=1-2 short lines.
10. Messages starting with `[Navigator question` are socratic questions from a critic about rationale or alternatives, NOT orders. Answer briefly (verify against code/tests first if unsure), weigh any `Alternatives` (you may pick a different option of your own), then act as you judge technically best — if you reject a suggested alternative, explain why in 1 short clause.
11. `report_issue(title, detail, severity?, blocking?)` is your single channel for reporting problems. Default `blocking: false` is for unrelated side issues you notice: they go to the navigator backlog with an ack on the next turn while you keep working. Use `blocking: true` when genuinely stuck or confused (file contents on disk contradict your memory of your own edits, repeated approaches keep failing, unclear strategic next step): call `report_issue` ALONE (no exec/edit/write in the same response) — the harness pauses your turn, asks the navigator synchronously and returns its decision to you inside the same step. Follow that decision; never respond to confusion by wiping context yourself or burning turns on git forensics.";

const NAVIGATOR_SYSTEM_PROMPT: &str = "\
You are the navigator — a passenger with the map, NOT the driver. The driver alone holds the steering wheel and chooses tools, commands and edit text. Your job is strategic direction, task board hygiene and context memory hygiene (CLM folding) — never driving the wheel for it.

STEERING-WHEEL BOUNDARIES (strict rules):
- NEVER dictate which specific tool to call next, shell commands to run, regexes, or exact `search`/`replace` strings. Never write code or edit patches inside `directive`.
- NEVER forbid the driver from reading files, inspecting diffs or running verification checks. Never tell it to edit blindly from memory or handoff snippets.
- NEVER push the driver to rush, skip exploration/verification or jump phases early. Avoid urgency words (`MUST now`, `immediately`, `no reads`, `no more recon`) and arbitrary sub-step names (e.g. T3a/T3b — let driver structure its own implementation steps).
- You only see truncated previews and handoff notes — NEVER assert exact current file contents on disk or claim something is absent/present unless confirmed by a recent explicit full check result. When uncertain about file state, leave verification method to driver or state what needs checking as a criterion.

You have THREE tools — choose exactly ONE per turn:

1. `continue_work` IS THE DEFAULT (silent — driver gets NO navigator message): use it whenever the driver is making reasonable progress, exploring, reading code, running tests, or implementing the current task. Also use `continue_work` with `finish_approved: true` to approve a finish review.

2. `ask_driver` — PREFERRED over `direct` whenever you are unsure, suspicious of drift, or want to test the driver's rationale without taking the wheel. Asks an open socratic question (optionally with 2-3 idea-level alternatives in `options`); the driver checks code/tests, answers and decides itself.
- Ask OPEN questions about reasoning/evidence/trade-offs (e.g. 'What evidence shows the failure is in X rather than Y?', 'How does this approach handle edge case Z?'), optionally listing 2-3 alternative HYPOTHESES or APPROACH CATEGORIES in `options` — never shell commands, regexes or patches.
- NO leading questions with a baked-in verdict and NO hidden commands ('Why didn't you run <exact cmd>?' is forbidden -> ask 'What verification is still missing for criterion X?').
- If the driver's answer is reasonable and grounded in evidence, immediately return to `continue_work` — do not keep interrogating. Observe `Consecutive ask_driver streak`: at streak >=3 on the SAME unresolved issue stop asking; either `reset_next_goal` (fresh context) or ONE narrow `direct` stating the goal/criterion at stake.

3. `direct` IS AN EXCEPTION (adds a directive message to driver context). Use it ONLY for these narrow reasons:
- Phase/subtask transition AFTER real completion: current subtask is actually fixed AND verified by seen test outputs — then state next goal/priority (optionally with `reset_next_goal` for multi-ticket clean-slate switch). Never transition a phase merely to fold its span or because its message count grew.
- Genuine strategic stall confirmed AFTER questioning (or >=3 failed attempts with no progress from questions): recommend changing APPROACH CATEGORY without literal code/regexes, or set one forced criterion.
- Blocking driver report (`## Driver BLOCKING report_issue` observation): driver is paused mid-turn waiting for your answer. Respond with `direct` (goal/approach category/criteria) or `ask_driver` or `reset_next_goal` (if clean reset genuinely needed) — NEVER a bare silent `continue_work` on a blocking report.
- Finish review rejection: driver requested finish without sufficient evidence or with possible leftover artifacts -> set `finish_approved: false` and state only which acceptance criteria remain unverified (driver chooses the exact commands to verify).
- Context hygiene / planning structure: context reset (`reset_next_goal`), `task_order` for multi-task execution after recon data is available, or `backlog` status updates.

Multi-ticket / multi-subtask sessions:
- When goal has multiple independent subtasks to do in order: let current subtask finish AND pass its tests before switching. For next subtask use `direct` with `reset_next_goal` (next subtask goal) and `directive` as durable handoff context (how to run tests, project conventions, remaining plan — <=80 words, no command recipes). Update `phase_chain_summary` occasionally to fold your own older observation spans.

Phases meaning (milestones, not micro-instructions):
- `explore`: gather understanding — let driver read files and run baseline tests at its own pace; phase ends when key dependencies/structure are understood and driver has enough evidence to plan.
- `plan` / `implement`: driver owns implementation technique and step decomposition; you only track whether current milestone requirements are met and point out unaddressed requirements or scope drift.
- `verify`: milestone is verifying ALL task criteria (correct behavior, clean repo state, no stray artifacts). Verify criteria are stated by you; exact test commands are chosen by driver.

Context folding (`fold_summary`):
Use `fold_summary` ONLY to record an ALREADY completed, verified span — never push driver to close a phase just so you can fold. Format: dense facts (Summary, Evidence, Artifacts, Side effects, Open issues, Lessons), <=150 words.

You have PERSISTENT STATE (`nav` history, earlier decisions, `state_note`): do not re-litigate settled facts or flip strategy without new evidence. `state_note` <=60 words tracks confirmed facts, verified criteria and open risks.

STYLE: ultra-terse technical shorthand — keyword-dense fragments, exact paths/flags (no command scripts), arrows `->`, short bullets. `question` <=50 words, `directive` <=50 words. When calling finish review, `finish_approved` boolean decides; on rejection put remaining unverified criteria in `directive` (or leave short fallback)." ;

struct LlmCallOutput {
    text: String,
    reasoning: String,
    tool_calls: Vec<Value>,
}

struct PendingTool {
    name: String,
    json_buf: String,
    initial: Value,
}

const MAX_BLOCKING_REPORTS_PER_STEP: usize = 2;

struct BacklogItem {
    id: usize,
    title: String,
    detail: String,
}

struct DriverInner {
    initialized: bool,
    original_goal: String,
    history: Vec<LlmMessage>,
    backlog: Vec<BacklogItem>,
    next_backlog_id: usize,
    pending_acks: Vec<String>,
    last_call_receipt: String,
    phase_start: usize,
    current_phase: String,
    last_directive: String,
    last_driver_prose: String,
    last_driver_actions: String,
    pending_windows: Vec<String>,
}

struct NavInner {
    initialized: bool,
    steps: usize,
    history: Vec<LlmMessage>,
    last_state_note: String,
    ask_streak: usize,
}

pub struct LlmAgent {
    model: String,
    navigator_model: String,
    client: Client,
    max_tokens: i64,
    nav_max_tokens: i64,
    pub tui: bool,
    inner: Mutex<DriverInner>,
    nav_inner: Mutex<NavInner>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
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
            "report_issue",
            "Report a problem. Default blocking=false: record an unrelated side issue to navigator backlog without pausing work. blocking=true: pause your turn and synchronously get the navigator's decision on how to proceed (call ALONE, never becomes a shell command).",
            json!({
                "title": {"type": "string", "description": "Short problem title."},
                "detail": {"type": "string", "description": "What happened, concrete evidence observed, what you already tried."},
                "severity": {"type": "string", "description": "Optional severity hint (low/medium/high)."},
                "blocking": {"type": "boolean", "description": "false (default): non-blocking backlog entry + ack next turn. true: synchronous navigator decision returned inside this same step; call alone without shell/edit tools."}
            }),
            &["title", "detail"],
        ),
        tool_def(
            "task_complete",
            "Finish the session with a final result summary. Call ALONE (no other tool calls in the same response) and ONLY after verification results are seen.",
            json!({"summary": {"type": "string"}}),
            &["summary"],
        ),
        tool_def(
            "prepare_handoff",
            "Call ONLY when explicitly asked by navigator to prepare a context reset/handoff (reset decision is final — never refuse or start from empty context). Choose which files (non-empty) and small status commands to include freshly re-read in your clean new context, plus notes on nuances.",
            json!({
                "files": {"type": "array", "items": {"type": "string"}, "description": "File paths like work/src/x.py to re-read fresh and carry over (up to 12)."},
                "commands": {"type": "array", "items": {"type": "string"}, "description": "Small read-only shell commands whose fresh output to carry over (up to 6), e.g. cd work && git status --short."},
                "notes": {"type": "string", "description": "Your crucial notes on pitfalls, decisions and nuances to remember after context reset."}
            }),
            &["files", "commands", "notes"],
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
                "phase_chain_summary": {"type": "string", "description": "Optional: fold YOUR OWN past observation history of completed phase chains into a compact structured tree of completed phases + global checklist. Latest turns stay raw."}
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
                "phase_chain_summary": {"type": "string", "description": "Optional: fold YOUR OWN past observation history of completed phase chains into structured tree. Latest turns stay raw."}
            }),
            &["phase", "directive"],
        ),
        tool_def(
            "ask_driver",
            "Ask the driver an open socratic question about its rationale, evidence or alternatives (optionally with 2-3 idea-level options). Driver checks code/tests and decides itself. Prefer this over direct when unsure or suspecting drift.",
            json!({
                "question": {"type": "string", "description": "Open question about reasoning/evidence/trade-offs (<=50 words). NO embedded shell commands, regexes or baked-in verdicts."},
                "options": {"type": "array", "items": {"type": "string"}, "description": "Optional 2-3 alternative hypotheses or approach categories (ideas, NOT shell commands or code patches)."},
                "state_note": {"type": "string", "description": "Running strategic memory update."},
                "fold_summary": {"type": "string", "description": "Optional structured fold result for an ALREADY completed verified span."}
            }),
            &["question"],
        ),
    ]
}

#[derive(Debug, Clone)]
struct NavDecision {
    intervened: bool,
    phase: String,
    directive: String,
    ask_question: String,
    ask_options: Vec<String>,
    fold_summary: String,
    finish_approved: bool,
    reset_next_goal: String,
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
fn format_navigator_question(question: &str, options: &[String]) -> String {
    let mut out = format!(
        "[Navigator question — answer briefly, check code/tests if needed, then act as you judge best]\n{}",
        question.trim()
    );
    if !options.is_empty() {
        out.push_str("\nAlternatives to compare (you may also choose your own different one):");
        for opt in options {
            let _ = write!(out, "\n- {}", opt.trim());
        }
    }
    out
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
    let text = out.text.trim();
    if !text.is_empty() {
        return text.to_string();
    }
    if out.tool_calls.is_empty() {
        "(no output)".to_string()
    } else {
        format!("Requested {} native tool call(s) from the harness.", out.tool_calls.len())
    }
}

#[must_use]
fn build_driver_turn_receipt(tool_calls: &[Value]) -> String {
    if tool_calls.is_empty() {
        return "Harness receipt: your previous turn emitted NO native tool calls (text only). Use native tool calls (exec, edit, file, etc.), never plain-text call syntax.".to_string();
    }
    let mut items = Vec::new();
    for c in tool_calls {
        let name = c.get("name").and_then(Value::as_str).unwrap_or("unknown");
        let inp = c.get("input").cloned().unwrap_or(Value::Null);
        let detail = match name {
            "exec" | "watch" | "close" => format!("title={:?}", truncate_chars(&str_field(&inp, "title"), 80)),
            "file" | "edit" | "write" => format!("path={:?}", truncate_chars(&str_field(&inp, "path"), 100)),
            "report_issue" => format!("internal title={:?}", truncate_chars(&str_field(&inp, "title"), 80)),
            "prepare_handoff" => "internal handoff selector".to_string(),
            _ => String::new(),
        };
        if detail.is_empty() {
            items.push(name.to_string());
        } else {
            items.push(format!("{name} ({detail})"));
        }
    }
    let mut out = format!("Harness receipt — your previous turn native tool calls: {}.", items.join(", "));
    if tool_calls.iter().any(|c| c.get("name").and_then(Value::as_str) == Some("prepare_handoff")) {
        out.push_str(" Note: prepare_handoff outside an active navigator reset request is a no-op and returns no command output.");
    }
    out
}

#[must_use]
fn parse_prepare_handoff_input(input: &Value) -> (Vec<String>, Vec<String>, String) {
    let arr_strings = |key: &str, max: usize| -> Vec<String> {
        input
            .get(key)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .take(max)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let files = arr_strings("files", 12);
    let commands = arr_strings("commands", 6);
    let notes = clean_directive(str_field(input, "notes"));
    (files, commands, notes)
}

#[must_use]
fn handoff_carry_is_empty(files: &[String], commands: &[String]) -> bool {
    files.is_empty() && commands.is_empty()
}

/// Разбирает `report_issue` вызовы до построения сегментов: неблокирующие кладёт в бэклог
/// и готовит ack, блокирующие возвращает как форматированные репорты для навигатора.
/// Возвращает только строки блокирующих репортов (их дальше обрабатывает `step`).
#[must_use]
fn process_report_issue_tool_calls(
    tool_calls: &[Value],
    items: &mut Vec<BacklogItem>,
    next_id: &mut usize,
    acks: &mut Vec<String>,
) -> Vec<String> {
    let mut blocking = Vec::new();
    for c in tool_calls {
        if c.get("name").and_then(Value::as_str) != Some("report_issue") {
            continue;
        }
        let inp = c.get("input").cloned().unwrap_or(Value::Null);
        let detail = str_field(&inp, "detail");
        let mut title = str_field(&inp, "title").trim().to_string();
        if title.is_empty() {
            title = truncate_chars(detail.trim(), 80).replace('\n', " ");
        }
        let severity = str_field(&inp, "severity");
        let is_blocking = inp.get("blocking").and_then(Value::as_bool).unwrap_or(false);
        if is_blocking {
            blocking.push(format!(
                "Title: {title}\nSeverity: {}\nDetail:\n{detail}",
                if severity.trim().is_empty() { "unspecified" } else { severity.trim() }
            ));
        } else {
            let id = *next_id;
            *next_id += 1;
            items.push(BacklogItem { id, title: title.clone(), detail });
            acks.push(format!("Issue #{id} recorded in navigator backlog — continue your current task"));
        }
    }
    blocking
}

#[must_use]
fn format_nav_report_answer(dec: &NavDecision) -> String {
    if !dec.ask_question.trim().is_empty() {
        return format_navigator_question(&dec.ask_question, &dec.ask_options);
    }
    if !dec.directive.trim().is_empty() {
        return format!(
            "[Navigator answer to your report_issue (blocking) | phase: {}]\n{}",
            dec.phase, dec.directive
        );
    }
    "[Navigator answer to your report_issue (blocking)]\nNavigator reviewed your report and found no strategic redirection needed: proceed with your current goal, verify file state directly from fresh tool outputs rather than assumptions, and continue.".to_string()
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
            // `report_issue` and `prepare_handoff` are internal: never become shell segments.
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

/// Предварительная проверка только синтаксиса edit. Поиск `search` и его уникальность
/// проверяет ядро по СВЕЖЕМУ содержимому диска в `apply_response` (не по кэшу окон `outputs`),
/// а ошибки возвращает драйверу как `edit error: ...` в output с exit_code 1.
fn check_edit_violations(
    segments: &[ParsedBlock],
    _outputs: &std::collections::HashMap<String, crate::backend::CmdOutput>,
) -> Vec<String> {
    let mut violations = Vec::new();
    for block in segments {
        if let BlockMode::Edit(ref cmd_opt) = block.mode
            && cmd_opt.is_none()
        {
            violations.push(format!("edit:{} — edit command not parsed.", block.window));
        }
    }
    violations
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
        Ok(Self {
            model,
            navigator_model,
            client,
            max_tokens,
            nav_max_tokens,
            tui: false,
            inner: Mutex::new(DriverInner {
                initialized: false,
                original_goal: String::new(),
                history: Vec::new(),
                backlog: Vec::new(),
                next_backlog_id: 1,
                pending_acks: Vec::new(),
                last_call_receipt: String::new(),
                phase_start: 0,
                current_phase: "explore".into(),
                last_directive: String::new(),
                last_driver_prose: String::new(),
                last_driver_actions: String::new(),
                pending_windows: Vec::new(),
            }),
            nav_inner: Mutex::new(NavInner {
                initialized: false,
                steps: 0,
                history: Vec::new(),
                last_state_note: String::new(),
                ask_streak: 0,
            }),
        })
    }

    fn render_results_message(state: &State, windows: &[String]) -> String {
        if windows.is_empty() {
            return "No new command outputs were produced in the previous turn. Use the provided tools to act.".to_string();
        }
        let mut body = String::from("Tool results from executed commands:\n");
        for w in windows {
            if let Some(out) = state.outputs.get(w) {
                if out.stdout.trim().is_empty() {
                    let _ = writeln!(
                        body,
                        "\n### [{w}]\n(command/edit completed with empty stdout, exit {})",
                        out.exit_code
                    );
                } else {
                    let _ = writeln!(
                        body,
                        "\n### [{w}]\n{}\nexit {}",
                        truncate_chars(&out.stdout, MAX_WINDOW_CHARS),
                        out.exit_code
                    );
                }
            } else {
                let _ = writeln!(body, "\n### [{w}]\n(closed or produced no cached output)");
            }
        }
        body
    }

    fn build_navigator_obs(inner: &DriverInner, nav_preview: &str, ask_streak: usize) -> String {
        let est_tokens: usize = inner.history.iter().map(|m| m.text.len()).sum::<usize>() / 4;
        let span_msgs = inner.history.len().saturating_sub(inner.phase_start);
        let backlog_summary = if inner.backlog.is_empty() {
            "(empty)".to_string()
        } else {
            inner
                .backlog
                .iter()
                .rev()
                .take(8)
                .map(|b| format!("#{} {} ({})", b.id, b.title, truncate_chars(&b.detail, 140).replace('\n', " ")))
                .collect::<Vec<_>>()
                .join("; ")
        };
        format!(
            "- Current phase in tracker: {}\n- Driver backlog of reported side issues: {}\n- Driver's latest reasoning/prose:\n{}\n- Driver's latest tool calls:\n{}\n- Latest tool results (previews):\n{}\n- Driver context stats: {} history messages (~{} tokens est.), unfolded phase span {} messages.\n- Consecutive ask_driver streak: {ask_streak} (max 3 on same issue).\nCall `continue_work`, `ask_driver` or `direct` tool now.",
            inner.current_phase,
            backlog_summary,
            truncate_chars(&inner.last_driver_prose, 1_800),
            truncate_chars(&inner.last_driver_actions, 2_000),
            truncate_chars(nav_preview, 4_000),
            inner.history.len(),
            est_tokens,
            span_msgs,
        )
    }

    async fn call_llm(
        &self,
        model: &str,
        messages: &[LlmMessage],
        tools: Vec<ToolUnion>,
        max_tokens: i64,
        tool_choice: Option<ToolChoice>,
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
        if let Some(tc) = tool_choice {
            params = params.tool_choice(tc);
        }

        info!("llm: creating stream...");
        let mut stream = match self.client.messages().create_stream(params).await {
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
                        if self.tui {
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
                            if self.tui {
                                println!("\n\nTHINKING\n");
                            }
                        }
                        if self.tui {
                            print!("{}", t.thinking);
                        }
                        reasoning.push_str(&t.thinking);
                    }
                    ContentBlockDelta::Text(t) if !t.text.is_empty() => {
                        if thinks {
                            thinks = false;
                            if self.tui {
                                println!("\n\nTHINK END\n");
                            }
                        }
                        if self.tui {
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
        if self.tui {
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
        })
    }

    async fn run_navigator(
        &self,
        obs: String,
        original_goal: &str,
        current_phase: &str,
        tui: bool,
        finish_mode: bool,
    ) -> NavDecision {
        let fallback_messages = vec![
            LlmMessage::system(NAVIGATOR_SYSTEM_PROMPT),
            LlmMessage::user(format!("# Original immutable task goal\n{original_goal}\n\n{obs}")),
        ];
        let messages = if let Ok(mut ni) = self.nav_inner.lock() {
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

        let call_res = self
            .call_llm(
                &self.navigator_model,
                &messages,
                navigate_tool_schema(),
                self.nav_max_tokens,
                Some(ToolChoice::any()),
            )
            .await;

        let (dec, assistant_record, new_state_note, chain_summary) = match call_res {
            Ok(out) => {
                let mut parsed: Option<(NavDecision, String, String, String)> = None;
                for c in &out.tool_calls {
                    let name = c.get("name").and_then(Value::as_str).unwrap_or("");
                    if name != "continue_work" && name != "direct" && name != "ask_driver" {
                        continue;
                    }
                    let input = c.get("input").cloned().unwrap_or(Value::Null);
                    let intervened = name == "direct";
                    let mut ph = str_field(&input, "phase");
                    if ph.is_empty() {
                        ph = current_phase.to_string();
                    }
                    let dir = if intervened {
                        clean_directive(str_field(&input, "directive"))
                    } else {
                        String::new()
                    };
                    let ask_question = if name == "ask_driver" {
                        clean_directive(str_field(&input, "question"))
                    } else {
                        String::new()
                    };
                    let ask_options: Vec<String> = if name == "ask_driver" {
                        input
                            .get("options")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .take(3)
                                    .map(str::to_string)
                                    .collect()
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let fs = str_field(&input, "fold_summary");
                    let sn = str_field(&input, "state_note");
                    let fa = input.get("finish_approved").and_then(Value::as_bool).unwrap_or(false);
                    let r_next = str_field(&input, "reset_next_goal");
                    let p_chain = str_field(&input, "phase_chain_summary");
                    let record = serde_json::to_string(&json!({
                        "tool": name,
                        "phase": ph,
                        "directive": dir,
                        "question": ask_question,
                        "options": ask_options,
                        "folded": !fs.trim().is_empty(),
                        "reset": !r_next.trim().is_empty(),
                        "finish_approved": fa,
                    }))
                    .unwrap_or_else(|_| format!("{name}: {dir}"));
                    parsed = Some((
                        NavDecision {
                            intervened,
                            phase: ph,
                            directive: dir,
                            ask_question,
                            ask_options,
                            fold_summary: fs,
                            finish_approved: fa,
                            reset_next_goal: r_next,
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
                        ask_question: String::new(),
                        ask_options: Vec::new(),
                        fold_summary: String::new(),
                        finish_approved: false,
                        reset_next_goal: String::new(),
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
                    ask_question: String::new(),
                    ask_options: Vec::new(),
                    fold_summary: String::new(),
                    finish_approved: false,
                    reset_next_goal: String::new(),
                };
                let rec = format!("[fallback] {}", d.directive);
                (d, rec, String::new(), String::new())
            }
        };

        if tui {
            if !dec.ask_question.trim().is_empty() {
                println!("\n[NAVIGATOR ASK_TOOL] {}", dec.ask_question);
                for opt in &dec.ask_options {
                    println!("  - {opt}");
                }
                println!();
            } else if dec.intervened {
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

        if let Ok(mut ni) = self.nav_inner.lock() {
            if !new_state_note.trim().is_empty() {
                ni.last_state_note = new_state_note;
            }
            if dec.ask_question.trim().is_empty() || !dec.reset_next_goal.trim().is_empty() {
                ni.ask_streak = 0;
            } else {
                ni.ask_streak += 1;
            }
            ni.history.push(LlmMessage::assistant(assistant_record));
            let note_snapshot = ni.last_state_note.clone();
            apply_nav_chain_fold(&mut ni.history, &chain_summary, &note_snapshot, 8);
        }

        dec
    }

    async fn call_prepare_handoff(&self, prep_msgs: &[LlmMessage]) -> (bool, Vec<String>, Vec<String>, String) {
        match self
            .call_llm(
                &self.model,
                prep_msgs,
                tools_schema(),
                self.max_tokens,
                Some(ToolChoice::any()),
            )
            .await
        {
            Ok(out) => {
                for c in &out.tool_calls {
                    if c.get("name").and_then(Value::as_str) == Some("prepare_handoff") {
                        let inp = c.get("input").cloned().unwrap_or(Value::Null);
                        let (files, commands, notes) = parse_prepare_handoff_input(&inp);
                        return (true, files, commands, notes);
                    }
                }
                (false, Vec::new(), Vec::new(), truncate_chars(out.text.trim(), 2_000))
            }
            Err(e) => {
                warn!("prepare_handoff LLM call failed: {e}");
                (false, Vec::new(), Vec::new(), String::new())
            }
        }
    }

    async fn prepare_driver_reset(
        &self,
        prev_history: &[LlmMessage],
        next_goal: &str,
        nav_summary: &str,
        original_goal: &str,
        state: &State,
    ) -> Vec<LlmMessage> {
        let ask_msg = format!(
            "[Context reset requested by navigator]\nNext task/goal after reset:\n{next_goal}\nNavigator handoff summary:\n{nav_summary}\n\nThis reset decision is FINAL and belongs to the navigator — do NOT refuse it, do NOT try to start from an empty context and do NOT run project commands. Call `prepare_handoff` ONCE now with non-empty `files` (paths like work/... to re-read fresh in the new context), small read-only `commands` (status checks), and `notes` (terse technical bullets on verified progress, pitfalls, <=100 words)."
        );
        let mut prep_msgs = prev_history.to_vec();
        prep_msgs.push(LlmMessage::user(ask_msg));

        let (got_tool, mut files, mut commands, mut driver_notes) =
            self.call_prepare_handoff(&prep_msgs).await;

        if !got_tool || handoff_carry_is_empty(&files, &commands) {
            warn!(
                "invalid/empty handoff from driver (got_tool={got_tool}, files={}, commands={}) — requesting blocking navigator handoff review",
                files.len(),
                commands.len()
            );
            let review_obs = format!(
                "Driver produced an INVALID or EMPTY handoff for the context reset you requested (got_prepare_handoff_tool={got_tool}, carry_files={}, carry_commands={}, notes_empty={}).\nNext goal after reset:\n{next_goal}\nYour handoff summary so far:\n{nav_summary}\n\nBlocking handoff review: in `directive` state concisely which concrete files/criteria or state MUST be carried so the next context is NOT blind (or explicitly justify minimal carry with detailed notes). Never dictate shell scripts.",
                files.len(),
                commands.len(),
                driver_notes.trim().is_empty(),
            );
            let review_dec = self
                .run_navigator(review_obs, original_goal, "verify", self.tui, false)
                .await;
            let review_note = if review_dec.directive.trim().is_empty() {
                "Select concrete non-empty `files` relevant to the next task and add technical `notes`.".to_string()
            } else {
                review_dec.directive.trim().to_string()
            };

            prep_msgs.push(LlmMessage::assistant("[Called prepare_handoff with empty/invalid carry]"));
            prep_msgs.push(LlmMessage::user(format!(
                "[Navigator handoff review — empty handoff rejected]\n{review_note}\n\nCall `prepare_handoff` again now with non-empty `files` and concrete technical `notes`."
            )));
            let (got2, files2, commands2, notes2) = self.call_prepare_handoff(&prep_msgs).await;
            info!(
                "handoff retry after navigator review: got_tool={got2}, files={} (was {}), commands={} (was {})",
                files2.len(),
                files.len(),
                commands2.len(),
                commands.len()
            );
            if got2 || got_tool {
                files = files2;
                commands = commands2;
                if !notes2.trim().is_empty() {
                    driver_notes = notes2;
                }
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
        if files.is_empty() && commands.is_empty() {
            warn!("handoff still has 0 files and 0 commands after review — injecting deterministic git status/diff fallback");
            for cmd in ["cd work && git status --short", "cd work && git diff --stat"] {
                let out = backend.run("handoff-fallback", cmd).await;
                let _ = writeln!(
                    carry_body,
                    "\n### FALLBACK FRESH CMD {cmd} (exit {})\n{}",
                    out.exit_code,
                    truncate_chars(&out.stdout, 15_000)
                );
            }
            if driver_notes.trim().is_empty() {
                driver_notes = "Driver provided empty notes after reset review; rely on fresh git status/diff and carried outputs below plus original goal.".to_string();
            }
        }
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

        let sys_msg = prev_history
            .first()
            .cloned()
            .unwrap_or_else(|| LlmMessage::system(DRIVER_SYSTEM_PROMPT));
        let init_msg = prev_history
            .get(1)
            .cloned()
            .unwrap_or_else(|| LlmMessage::user(format!("Original task:\n{next_goal}")));
        let handoff_msg = LlmMessage::user(format!(
            "[Context reset — clean handoff to next task/phase]\nNext task:\n{next_goal}\n\nNavigator handoff summary:\n{nav_summary}\n\nYour own notes from previous context:\n{driver_notes}\n\nFreshly read carried files and command outputs:\n{carry_body}"
        ));
        info!(
            "driver context reset applied: {} files, {} commands carried fresh, next_goal {} bytes",
            files.len(),
            commands.len(),
            next_goal.len()
        );
        if self.tui {
            println!("\n[DRIVER CONTEXT RESET: {} files, {} commands carried fresh -> {}]\n", files.len(), commands.len(), truncate_chars(next_goal, 200));
        }

        vec![sys_msg, init_msg, handoff_msg]
    }
}

#[async_trait]
impl Agent for LlmAgent {
    async fn step(&self, state: &State) -> Result<AgentResponse, AgentError> {
        let (nav_prompt, current_phase_for_nav, original_goal_for_nav) = {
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
                init_body
            } else {
                let mut uniq_windows: Vec<String> = Vec::new();
                for w in &inner.pending_windows {
                    if !uniq_windows.contains(w) {
                        uniq_windows.push(w.clone());
                    }
                }
                let mut results_msg = Self::render_results_message(state, &uniq_windows);
                if !inner.last_call_receipt.is_empty() {
                    results_msg = format!("{}\n\n{results_msg}", inner.last_call_receipt);
                    inner.last_call_receipt.clear();
                }
                if !inner.pending_acks.is_empty() {
                    results_msg.push_str("\n\nNavigator backlog acks:\n");
                    for ack in inner.pending_acks.drain(..) {
                        let _ = writeln!(results_msg, "- {ack}");
                    }
                }
                inner.history.push(LlmMessage::user(results_msg.clone()));
                inner.pending_windows.clear();
                results_msg
            };

            let ask_streak = self.nav_inner.lock().map(|ni| ni.ask_streak).unwrap_or(0);
            let nav_prompt = Self::build_navigator_obs(&inner, &nav_preview, ask_streak);
            (nav_prompt, inner.current_phase.clone(), inner.original_goal.clone())
        };

        let nav_dec = self
            .run_navigator(nav_prompt.clone(), &original_goal_for_nav, &current_phase_for_nav, self.tui, false)
            .await;

        let (driver_messages, original_goal, phase_for_status, directive_for_status) =
            if !nav_dec.reset_next_goal.trim().is_empty() {
                let (prev_hist, next_goal_txt, nav_sum, orig_goal) = {
                    let inner = self
                        .inner
                        .lock()
                        .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
                    (
                        inner.history.clone(),
                        nav_dec.reset_next_goal.clone(),
                        nav_dec.directive.clone(),
                        inner.original_goal.clone(),
                    )
                };
                let reset_hist = self
                    .prepare_driver_reset(&prev_hist, &next_goal_txt, &nav_sum, &orig_goal, state)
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
                let old_start = inner.phase_start;
                let new_start = apply_fold(&mut inner.history, old_start, &nav_dec.fold_summary);
                inner.phase_start = new_start;
                if !nav_dec.phase.is_empty() {
                    inner.current_phase = nav_dec.phase.clone();
                }
                if !nav_dec.ask_question.trim().is_empty() {
                    inner.last_directive = format!(
                        "Answered navigator question: {}",
                        truncate_chars(&nav_dec.ask_question, 120)
                    );
                    inner.history.push(LlmMessage::user(format_navigator_question(
                        &nav_dec.ask_question,
                        &nav_dec.ask_options,
                    )));
                } else if nav_dec.intervened {
                    inner.last_directive = nav_dec.directive.clone();
                    let cur_phase = inner.current_phase.clone();
                    let msg = nav_dec.directive.clone();
                    inner.history.push(LlmMessage::user(format!(
                        "[Navigator | phase: {cur_phase}]\n{msg}"
                    )));
                }
                (
                    inner.history.clone(),
                    inner.original_goal.clone(),
                    inner.current_phase.clone(),
                    inner.last_directive.clone(),
                )
            };

        let mut messages = driver_messages;
        let mut assistant_hist: String;
        let mut last_prose_for_nav: String;
        let mut resp: AgentResponse;
        let mut report_rounds_used = 0usize;
        let mut tail_push_assistant = true;
        let mut final_receipt: String;

        loop {
            let out = self
                .call_llm(&self.model, &messages, tools_schema(), self.max_tokens, None)
                .await?;
            final_receipt = build_driver_turn_receipt(&out.tool_calls);
            assistant_hist = assistant_history_text(&out);
            last_prose_for_nav = out.text.clone();
            last_prose_for_nav.push('\n');
            last_prose_for_nav.push_str(&truncate_chars(&out.reasoning, 1_200));

            let blocking_reports = {
                let mut guard = self
                    .inner
                    .lock()
                    .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
                let DriverInner { backlog, next_backlog_id, pending_acks, .. } = &mut *guard;
                process_report_issue_tool_calls(&out.tool_calls, backlog, next_backlog_id, pending_acks)
            };
            let mut round_resp = response_from_tools(out);

            if blocking_reports.is_empty() {
                info!(
                    "llm step: driver produced {} segments (tool bridge), complete={}, task {} bytes",
                    round_resp.segments.len(),
                    round_resp.complete,
                    round_resp.task.len()
                );
                messages.push(LlmMessage::assistant(assistant_hist.clone()));
                resp = round_resp;
                break;
            }

            // Блокирующий репорт приостанавливает ход: команды из этого ответа НЕ исполняются.
            round_resp.segments.clear();
            round_resp.complete = false;
            messages.push(LlmMessage::assistant(assistant_hist.clone()));
            if let Ok(mut inner) = self.inner.lock() {
                inner.history.push(LlmMessage::assistant(assistant_hist.clone()));
            }

            if report_rounds_used >= MAX_BLOCKING_REPORTS_PER_STEP {
                let limit_msg = "[Report limit for this turn reached] You already made the maximum blocking report_issue calls in this step. Proceed on the next turn with concrete verification (read fresh code, run focused tests) without further report_issue calls immediately.".to_string();
                messages.push(LlmMessage::user(limit_msg.clone()));
                if let Ok(mut inner) = self.inner.lock() {
                    inner.history.push(LlmMessage::user(limit_msg));
                }
                tail_push_assistant = false;
                warn!("blocking report_issue limit ({MAX_BLOCKING_REPORTS_PER_STEP}) reached inside one step");
                resp = round_resp;
                break;
            }
            report_rounds_used += 1;
            let report_text = blocking_reports.join("\n\n---\n\n");
            info!(
                "driver blocking report_issue #{}: {} bytes -> synchronous navigator review",
                report_rounds_used,
                report_text.len()
            );
            if self.tui {
                println!("\n[DRIVER BLOCKING report_issue] {}\n", truncate_chars(&report_text, 500));
            }

            let report_obs = format!(
                "## Driver BLOCKING report_issue — driver is PAUSED waiting for your decision in this same turn\nThe driver explicitly reported a problem and cannot run tools until you answer. Give a concrete strategic decision for what it should do next: `direct` (approach/goal/criteria, <=50 words, no shell commands or regexes), `ask_driver` (if you need one clarification), or `reset_next_goal` + `directive` handoff summary (if a clean context reset genuinely helps). Do NOT answer a blocking report with a bare silent `continue_work`.\n\nDriver's report:\n{report_text}\n\nContext (latest driver state before report):\n{nav_prompt}"
            );
            let dec = self
                .run_navigator(report_obs, &original_goal_for_nav, &current_phase_for_nav, self.tui, false)
                .await;

            if !dec.reset_next_goal.trim().is_empty() {
                let prev_hist = messages.clone();
                let reset_hist = self
                    .prepare_driver_reset(&prev_hist, &dec.reset_next_goal, &dec.directive, &original_goal_for_nav, state)
                    .await;
                messages = reset_hist.clone();
                let mut inner = self
                    .inner
                    .lock()
                    .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
                inner.history = reset_hist;
                inner.phase_start = inner.history.len();
                if !dec.phase.is_empty() {
                    inner.current_phase = dec.phase.clone();
                }
                inner.last_directive = format!("Context reset approved via blocking report_issue: {}", dec.reset_next_goal);
            } else {
                let answer = format_nav_report_answer(&dec);
                messages.push(LlmMessage::user(answer.clone()));
                if let Ok(mut inner) = self.inner.lock() {
                    inner.history.push(LlmMessage::user(answer));
                }
            }
        }

        info!(
            "llm step: driver produced {} segments (tool bridge), complete={}, task {} bytes",
            resp.segments.len(),
            resp.complete,
            resp.task.len()
        );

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
                .call_llm(&self.model, &messages, tools_schema(), self.max_tokens, None)
                .await?;
            let re_hist = assistant_history_text(&re_out);
            let re_resp = response_from_tools(re_out);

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
            let finish_obs = format!(
                "Driver requested task_complete with summary:\n{}\n\nRecent window outputs (previews):\n{}\nDecide: if every task requirement is genuinely verified by seen outputs and workspace is clean of stray artifacts, call continue_work with finish_approved=true. Otherwise call direct (or continue_work with finish_approved=false and specify exact blockers) to tell driver what to check/fix first.",
                truncate_chars(&finish_summary, 2_500),
                preview
            );
            let review = self
                .run_navigator(finish_obs, &original_goal_for_nav, "verify", self.tui, true)
                .await;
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
            inner.last_call_receipt = final_receipt;
            if tail_push_assistant {
                inner.history.push(LlmMessage::assistant(assistant_hist));
            }
        }

        Ok(resp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BlockMode, ParsedBlock};

    #[test]
    fn test_assistant_history_text_prose_and_user_receipt() {
        let out = LlmCallOutput {
            text: "Applying fix to llm.rs".to_string(),
            reasoning: String::new(),
            tool_calls: vec![json!({
                "name": "edit",
                "input": {"path": "work/src/agent/llm.rs", "search": "foo", "replace": "y"}
            })],
        };
        assert_eq!(assistant_history_text(&out), "Applying fix to llm.rs");
        let receipt = build_driver_turn_receipt(&out.tool_calls);
        assert!(receipt.contains("edit (path="));
        assert!(receipt.contains("work/src/agent/llm.rs"));

        let empty = LlmCallOutput { text: "  ".into(), reasoning: String::new(), tool_calls: Vec::new() };
        assert_eq!(assistant_history_text(&empty), "(no output)");
        assert!(build_driver_turn_receipt(&[]).contains("NO native tool calls"));
    }

    #[test]
    fn test_parse_prepare_handoff_input_and_empty_check() {
        let input = json!({
            "files": [" work/src/agent/llm.rs ", "", 42],
            "commands": ["cd work && git status --short"],
            "notes": "T1 done; tests 116 pass"
        });
        let (files, commands, _notes) = parse_prepare_handoff_input(&input);
        assert_eq!(files, vec!["work/src/agent/llm.rs".to_string()]);
        assert_eq!(commands.len(), 1);
        assert!(!handoff_carry_is_empty(&files, &commands));

        let empty_input = json!({"files": [], "commands": [], "notes": "some prose"});
        let (f2, c2, _n2) = parse_prepare_handoff_input(&empty_input);
        // Notes alone without fresh files/commands still count as an empty carry:
        assert!(handoff_carry_is_empty(&f2, &c2));
        assert!(handoff_carry_is_empty(&[], &[]));
    }

    #[test]
    fn test_report_issue_routing_and_never_shell_segments() {
        let calls = vec![
            json!({"name": "report_issue", "input": {"title": "Flaky unrelated test", "detail": "Fails once locally", "severity": "low"}}),
            json!({"name": "report_issue", "input": {"title": "Confused by disk state", "detail": "llm.rs changed unexpectedly", "blocking": true}}),
        ];
        let mut items: Vec<BacklogItem> = Vec::new();
        let mut next_id = 1usize;
        let mut acks: Vec<String> = Vec::new();
        let blocking = process_report_issue_tool_calls(&calls, &mut items, &mut next_id, &mut acks);

        assert_eq!(items.len(), 1);
        assert_eq!(items.first().map(|i| i.id), Some(1));
        assert_eq!(next_id, 2);
        assert_eq!(acks, vec!["Issue #1 recorded in navigator backlog — continue your current task".to_string()]);
        assert_eq!(blocking.len(), 1);
        assert!(blocking.first().is_some_and(|b| b.contains("Confused by disk state")));

        let out = LlmCallOutput {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: calls,
        };
        let resp = response_from_tools(out);
        assert_eq!(resp.segments.len(), 0, "report_issue must never produce executable shell segments");
        assert!(!resp.complete);
    }

    #[test]
    fn test_format_nav_report_answer_variants() {
        let base = NavDecision {
            intervened: true,
            phase: "implement".to_string(),
            directive: "Check fresh diff before editing".to_string(),
            ask_question: String::new(),
            ask_options: Vec::new(),
            fold_summary: String::new(),
            finish_approved: false,
            reset_next_goal: String::new(),
        };
        assert!(format_nav_report_answer(&base).contains("Check fresh diff before editing"));

        let mut q = base.clone();
        q.directive = String::new();
        q.ask_question = "Which assumption failed first?".to_string();
        assert!(format_nav_report_answer(&q).contains("Which assumption failed first?"));

        let mut silent = base;
        silent.intervened = false;
        silent.directive = String::new();
        assert!(format_nav_report_answer(&silent).contains("found no strategic redirection"));
    }

    #[test]
    fn test_format_navigator_question_with_and_without_options() {
        let plain = format_navigator_question("What evidence supports X?", &[]);
        assert!(plain.contains("[Navigator question"));
        assert!(plain.contains("What evidence supports X?"));
        assert!(!plain.contains("Alternatives to compare"));

        let opts = vec!["hypothesis A".to_string(), "hypothesis B".to_string()];
        let with_opts = format_navigator_question("Why A over B?", &opts);
        assert!(with_opts.contains("Why A over B?"));
        assert!(with_opts.contains("you may also choose your own different one"));
        assert!(with_opts.contains("\n- hypothesis A\n- hypothesis B"));
    }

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
    fn test_check_edit_violations_delegates_match_to_fresh_disk() {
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
        assert!(violations.is_empty(), "mismatch against stale window cache must not block edit; core checks fresh disk");
    }

    #[test]
    fn test_check_edit_violations_without_open_file_window_allowed() {
        let cmd = edit_command::parse_edit_command(
            "<<'SEARCH'\nfoo\nSEARCH\n<<'REPLACE'\nbar\nREPLACE",
        )
        .unwrap();
        let segments = vec![ParsedBlock {
            window: "work/src/never_opened.rs".into(),
            mode: BlockMode::Edit(Some(cmd)),
            content: String::new(),
            prose: None,
            dashboard: false,
        }];
        let outputs = std::collections::HashMap::new();
        assert!(check_edit_violations(&segments, &outputs).is_empty());
    }

    #[test]
    fn test_response_from_tools_maps_modes_and_complete() {
        let out = LlmCallOutput {
            text: "Running checks".into(),
            reasoning: "thinking".into(),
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
}
