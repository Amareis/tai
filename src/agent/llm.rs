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
Act through the provided tools (`exec`, `watch`, `file`, `close`, `ask`, `write`, `edit`, `task_complete`). Do NOT write markdown code blocks or heredocs for commands — call the tools directly. Brief prose before tool calls is fine.

Rules:
1. No speculation: never describe results you have not seen in tool outputs. Tool results arrive in a following user message after commands execute.
2. Project workspace is symlinked at `work/` relative to your shell cwd. Use paths like `work/src/main.rs` for `file`, `write`, `edit` and `cd work && ...` for shell commands.
3. Parallelize independent work: issue multiple `exec` calls in the same response for independent checks (e.g. tests and linters).
4. You do NOT need to manage or `close` windows to save context — the navigator manages context and phase folding. `close` is optional cleanup only.
5. A phase navigator watches your work and may send directives formatted as `[Navigator | phase: ...]` or `[Navigator review — finish not approved | phase: ...]`. When no message arrives, simply continue your current plan. Follow its phase guidance (explore -> implement -> verify) and do not call `task_complete` again until review blockers are resolved.
6. Before calling `edit` on a path, view it first with `file` (or have written it recently) and pass exact `search` text appearing once. For multi-file or large changes `write` or shell scripts are also fine.
7. Call `task_complete` ONLY as a standalone response after verification results have been seen (never together with other commands or edits). Never mark complete with unverified claims or leftover test artifacts in the project.
8. If you receive a `[Context reset requested by navigator]` message, do not run project commands — call `prepare_handoff` once with `files`, `commands` and `notes` to select what enters your clean new context. Otherwise leave `prepare_handoff` unused.
9. Terse technical style: write explanations and `notes` as short keyword-dense fragments/bullets (exact paths, commands, flags, errors, ->), not full polished sentences. No politeness filler, no repeating instructions back. Keep prose before tool calls to <=1-2 short lines.";

const NAVIGATOR_SYSTEM_PROMPT: &str = "\
You are the navigator — a senior pair-programming director steering a driver agent that executes shell/file tools.
Your job is strategic guidance and context hygiene (CLM scoped-task folding), not writing the code yourself.

Multi-ticket / multi-subtask sessions:
- When the goal contains multiple independent subtasks/tickets to complete in order: once current subtask is fixed and verified by test output, start the NEXT subtask with a clean slate via `direct` with `reset_next_goal` set to next subtask goal and `directive` holding only durable context needed for next ticket (how to run tests, key conventions, what remains). Repeat for each subsequent subtask. Also pass `phase_chain_summary` occasionally to fold your OWN old observations of earlier tickets/phases (keep global checklist of remaining tickets in `state_note`).

Drive the driver through clear phases:
- `explore`: understand the task and codebase. Push the driver to locate and read the relevant files, inspect environment/tools, and run existing tests/commands to establish a baseline. Do not rush into edits before enough is known.
- `plan` (optional, for complex tasks): form a concrete step plan grounded in findings.
- `implement`: instruct the driver to make the required changes cleanly (point to exact files/behaviors discovered, and remind to clean up temporary files/artifacts).
- `verify`: after changes are made, instruct the driver to run tests and verify EVERY requirement from the original task and constraints (including exact paths, no leftover binaries/temp files, clean state). If driver tried to finish early or unverified, redirect to `verify`.

Context folding (`fold_summary`):
When a phase or meaningful episode is complete and its raw tool logs are no longer needed verbatim, pass `fold_summary`: a compact, information-dense structured memory of that span (Summary, Evidence, Artifacts, Side effects, Assumptions, Open issues, Lessons). The system folds that span of driver history into this node while keeping the latest tool results raw. Omit/leave empty `fold_summary` when the current phase span is still actively needed verbatim.

You have PERSISTENT STATE: your history of past observations, your own earlier directives and your running `state_note` are preserved between calls. Do not re-analyze from scratch or flip strategy without cause — build on what is already established. Track which task requirements are already verified and which remain open. Use `state_note` to update your running strategic memory (confirmed facts, verified criteria, open risks) concisely.

How to respond each turn — choose exactly ONE tool:
- `continue_work`: driver is on track and needs no steering. Send NOTHING to the driver's context (no directive message) — it simply receives its fresh tool results and continues naturally. You may still pass `fold_summary` (to fold a completed span) and `state_note` (to update your memory). Prefer `continue_work` by default when course is right — do not repeat yourself needlessly. If asked to review a finish request, use `continue_work` with `finish_approved: true` to approve finishing.
- `direct`: use when changing phase, correcting a deviation, or when driver tries to finish unverified. Provide `phase` and concrete `directive` — this message WILL be appended to driver context. For finish review rejection set `finish_approved: false` and put exact remaining checks in `directive`.

STYLE (mandatory for token efficiency): ultra-terse technical shorthand — keyword-dense fragments, exact paths/flags/line refs, arrows `->`, short bullets, NO full polished sentences, NO politeness, NO restating known instructions. Limits: `directive` <=60 words; `state_note` <=60 words; `fold_summary` and `phase_chain_summary` <=150 words each (dense facts/evidence/artifacts/open issues only).";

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
                "directive": {"type": "string", "description": "Concrete instruction for the driver's next actions (2-6 sentences)."},
                "fold_summary": {"type": "string", "description": "Optional structured fold result for completed span (Summary, Evidence, Artifacts, Side effects, Open issues, Lessons)."},
                "state_note": {"type": "string", "description": "Running strategic memory update."},
                "finish_approved": {"type": "boolean", "description": "Set false when rejecting a finish request."},
                "reset_next_goal": {"type": "string", "description": "Optional: request a clean context RESET for driver to start a new subtask (directive is used as handoff summary + driver picks carry files). Leave empty to keep context."},
                "phase_chain_summary": {"type": "string", "description": "Optional: fold YOUR OWN past observation history of completed phase chains into structured tree. Latest turns stay raw."}
            }),
            &["phase", "directive"],
        ),
    ]
}

struct NavDecision {
    intervened: bool,
    phase: String,
    directive: String,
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

    fn build_navigator_obs(inner: &DriverInner, nav_preview: &str) -> String {
        let est_tokens: usize = inner.history.iter().map(|m| m.text.len()).sum::<usize>() / 4;
        let span_msgs = inner.history.len().saturating_sub(inner.phase_start);
        format!(
            "- Current phase in tracker: {}\n- Driver's latest reasoning/prose:\n{}\n- Driver's latest tool calls:\n{}\n- Latest tool results (previews):\n{}\n- Driver context stats: {} history messages (~{} tokens est.), unfolded phase span {} messages.\nCall `continue_work` (silent for driver) or `direct` (with steering directive) tool now.",
            inner.current_phase,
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
                    let record = serde_json::to_string(&json!({
                        "tool": name,
                        "phase": ph,
                        "directive": dir,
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
                    fold_summary: String::new(),
                    finish_approved: false,
                    reset_next_goal: String::new(),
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

        if let Ok(mut ni) = self.nav_inner.lock() {
            if !new_state_note.trim().is_empty() {
                ni.last_state_note = new_state_note;
            }
            ni.history.push(LlmMessage::assistant(assistant_record));
            let note_snapshot = ni.last_state_note.clone();
            apply_nav_chain_fold(&mut ni.history, &chain_summary, &note_snapshot, 8);
        }

        dec
    }

    async fn prepare_driver_reset(
        &self,
        prev_history: &[LlmMessage],
        next_goal: &str,
        nav_summary: &str,
        state: &State,
    ) -> Vec<LlmMessage> {
        let ask_msg = format!(
            "[Context reset requested by navigator]\nNext task/goal after reset:\n{next_goal}\nNavigator handoff summary:\n{nav_summary}\n\nCall `prepare_handoff` tool ONCE now: pick `files` (paths like work/... to include freshly re-read in new context) and small read-only `commands` whose fresh output to include, plus `notes` (terse technical bullets on crucial pitfalls/nuances, <=100 words). Do NOT call other tools."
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
                let results_msg = Self::render_results_message(state, &uniq_windows);
                inner.history.push(LlmMessage::user(results_msg.clone()));
                inner.pending_windows.clear();
                results_msg
            };

            let nav_prompt = Self::build_navigator_obs(&inner, &nav_preview);
            (nav_prompt, inner.current_phase.clone(), inner.original_goal.clone())
        };

        let nav_dec = self
            .run_navigator(nav_prompt, &original_goal_for_nav, &current_phase_for_nav, self.tui, false)
            .await;

        let (driver_messages, original_goal, phase_for_status, directive_for_status) =
            if !nav_dec.reset_next_goal.trim().is_empty() {
                let (prev_hist, next_goal_txt, nav_sum) = {
                    let inner = self
                        .inner
                        .lock()
                        .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
                    (
                        inner.history.clone(),
                        nav_dec.reset_next_goal.clone(),
                        nav_dec.directive.clone(),
                    )
                };
                let reset_hist = self
                    .prepare_driver_reset(&prev_hist, &next_goal_txt, &nav_sum, state)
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
                if nav_dec.intervened {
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
        let out = self
            .call_llm(&self.model, &messages, tools_schema(), self.max_tokens, false)
            .await?;
        let assistant_hist = assistant_history_text(&out);
        let mut last_prose_for_nav = out.text.clone();
        last_prose_for_nav.push_str("\n");
        last_prose_for_nav.push_str(&truncate_chars(&out.reasoning, 1_200));

        let mut resp = response_from_tools(out);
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
