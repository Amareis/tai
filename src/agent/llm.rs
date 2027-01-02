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
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{error, info, warn};

const MAX_RETRIES: usize = 3;
const MAX_WINDOW_CHARS: usize = 30_000;

const DRIVER_SYSTEM_PROMPT: &str = "\
You are `tai`, a terminal coding agent. You run in a continuous multi-turn tool-calling loop with persistent history (your memory between turns is preserved automatically).
Act through the provided tools (`exec`, `watch`, `file`, `close`, `ask`, `write`, `edit`, `task_complete`, `report_issue`). Do NOT write markdown code blocks or heredocs for commands — call the tools directly. Brief prose before tool calls is fine. Use `report_issue` (title, detail, optional severity) to record an unrelated side issue into the navigator backlog without abandoning your current task; it is never executed as a shell command and you get an ack on the next turn.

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
4. Context hygiene / planning structure: context reset (`reset_next_goal`), `task_order` for multi-task execution after recon data is available, or `backlog_updates` status updates (mark queued/active/done by backlog item id).

Multi-ticket / multi-task sessions (recon-driven ordering on the SAME main driver — there is NO separate sub-agent):
1. Reconnaissance FIRST: when given multiple tasks/subtasks, keep the driver in `explore` phase with NO implementation edits (use `direct` with `phase: \"explore\"` for this phase goal, never commands). Direct the driver to inspect the codebase for ALL tasks: read relevant files, locate dependencies and shared modules, and report concrete code findings per task (what exists, where, and what depends on what). Never let implementation begin blindly in prompt-listed order before recon findings are reported.
2. Dependency-based ordering AFTER recon data has been reported by driver: derive `task_order` (array of task identifiers, backlog item IDs like \"#2\", or short task labels in exact recommended execution order, first to last) grounded in real code dependencies/findings — group related edits and put shared foundations first — rather than blindly following prompt order.
3. Ordered reset to start execution: once `task_order` is derived, pass `reset_next_goal` (goal of the FIRST task in `task_order`, using `direct` so `directive` carries the ordered plan and recon-derived rationale concisely) TOGETHER with `task_order` so the SAME main driver starts execution from a clean reset context in that chosen order. Then keep executing remaining tasks on that same driver in `task_order` order (each subsequent task after prior task verified, optionally with its own `reset_next_goal` for clean context).
4. Track order across resets: keep `state_note` recording completed vs remaining items of `task_order` across later resets. Between tasks of a single-goal session without multi-task recon, let current subtask finish AND pass its tests before switching; update `phase_chain_summary` occasionally to fold your own older observation spans.

Phases meaning (milestones, not micro-instructions):
- `explore`: gather understanding — let driver read files and run baseline tests at its own pace; phase ends when key dependencies/structure are understood and driver has enough evidence to plan.
- `plan` / `implement`: driver owns implementation technique and step decomposition; you only track whether current milestone requirements are met and point out unaddressed requirements or scope drift.
- `verify`: milestone is verifying ALL task criteria (correct behavior, clean repo state, no stray artifacts). Verify criteria are stated by you; exact test commands are chosen by driver.

Context folding (`fold_summary`):
Use `fold_summary` ONLY to record an ALREADY completed, verified span — never push driver to close a phase just so you can fold. Format: dense facts (Summary, Evidence, Artifacts, Side effects, Open issues, Lessons), <=150 words.

You have PERSISTENT STATE (`nav` history, earlier decisions, `state_note`): do not re-litigate settled facts or flip strategy without new evidence. `state_note` <=60 words tracks confirmed facts, verified criteria and open risks.

STYLE: ultra-terse technical shorthand — keyword-dense fragments, exact paths/flags (no command scripts), arrows `->`, short bullets. `directive` <=50 words. When calling finish review, `finish_approved` boolean decides; on rejection put remaining unverified criteria in `directive` (or leave short fallback)." ;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LlmUsage {
    input: i64,
    cache_read: i64,
    cache_create: i64,
    output: i64,
}

impl LlmUsage {
    /// Real prompt size for the call: fresh input tokens plus cached-read input tokens.
    fn prompt_tokens(self) -> u64 {
        prompt_tokens_total(self.input, self.cache_read)
    }
}

#[derive(Debug, Clone, Default)]
struct LlmCallOutput {
    text: String,
    reasoning: String,
    tool_calls: Vec<Value>,
    usage: LlmUsage,
}

fn prompt_tokens_total(input_tokens: i64, cache_read_input_tokens: i64) -> u64 {
    let inp = u64::try_from(input_tokens.max(0)).unwrap_or(0);
    let cached = u64::try_from(cache_read_input_tokens.max(0)).unwrap_or(0);
    inp.saturating_add(cached)
}

/// Percentage of context window used; safe for `max_tokens == 0` and large values.
fn compute_context_pct(tokens: u64, max_tokens: u64) -> u64 {
    if max_tokens == 0 {
        return 0;
    }
    let pct = u128::from(tokens).saturating_mul(100) / u128::from(max_tokens);
    u64::try_from(pct).unwrap_or(u64::MAX)
}

const DEFAULT_DRIVER_MAX_CONTEXT_TOKENS: u64 = 262_144;

fn driver_max_context_tokens_from_env() -> u64 {
    std::env::var("TAI_DRIVER_MAX_TOKENS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_DRIVER_MAX_CONTEXT_TOKENS)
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
            BacklogStatus::Queued => "queued",
            BacklogStatus::Active => "active",
            BacklogStatus::Done => "done",
        }
    }

    fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "queued" => Some(Self::Queued),
            "active" => Some(Self::Active),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BacklogItem {
    id: usize,
    title: String,
    detail: String,
    severity: String,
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
    pending_issue_acks: Vec<String>,
    last_prompt_tokens: u64,
    current_task_order: Vec<String>,
}

fn add_backlog_item(
    backlog: &mut Vec<BacklogItem>,
    title: &str,
    detail: &str,
    severity: &str,
) -> BacklogItem {
    let id = backlog.iter().map(|it| it.id).max().unwrap_or(0) + 1;
    let item = BacklogItem {
        id,
        title: title.trim().to_string(),
        detail: detail.trim().to_string(),
        severity: severity.trim().to_string(),
        status: BacklogStatus::Queued,
    };
    backlog.push(item.clone());
    item
}

fn update_backlog_status(backlog: &mut [BacklogItem], id: usize, status: BacklogStatus) -> bool {
    if let Some(item) = backlog.iter_mut().find(|it| it.id == id) {
        item.status = status;
        true
    } else {
        false
    }
}

/// Compact backlog snapshot: one `#<id> [<status>] <title>` line per item.
fn format_backlog_snapshot(items: &[BacklogItem]) -> String {
    if items.is_empty() {
        return "Backlog: (empty — no recorded items)".to_string();
    }
    let mut out = String::from("Backlog:");
    for it in items {
        let _ = write!(out, "\n#{} [{}] {}", it.id, it.status.as_str(), it.title);
    }
    out
}

fn parse_backlog_id(v: &Value) -> Option<usize> {
    if let Some(n) = v.as_u64() {
        return usize::try_from(n).ok();
    }
    v.as_str()
        .map(str::trim)
        .and_then(|s| s.strip_prefix('#').unwrap_or(s).parse::<usize>().ok())
}

/// Parses optional `backlog_updates` array (`[{id, status}]`) from a navigator tool input.
fn parse_backlog_updates(input: &Value) -> Vec<(usize, BacklogStatus)> {
    let mut out = Vec::new();
    let Some(arr) = input.get("backlog_updates").and_then(Value::as_array) else {
        return out;
    };
    for entry in arr {
        let Some(id) = entry.get("id").and_then(parse_backlog_id) else {
            continue;
        };
        let status_str = str_field(entry, "status");
        if let Some(status) = BacklogStatus::from_str_opt(&status_str) {
            out.push((id, status));
        }
    }
    out
}

fn apply_backlog_updates(backlog: &mut [BacklogItem], updates: &[(usize, BacklogStatus)]) {
    for (id, status) in updates {
        update_backlog_status(backlog, *id, *status);
    }
}

/// Parses optional `task_order` string array from a navigator tool input (ignores non-strings/empties).
fn parse_task_order(input: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(arr) = input.get("task_order").and_then(Value::as_array) else {
        return out;
    };
    for v in arr {
        if let Some(s) = v.as_str() {
            let t = s.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
        }
    }
    out
}

/// Matches an `order` token (numeric "1"/"#1" or case-insensitive title/label substring) to a backlog item.
fn order_token_matches_item(token: &str, item: &BacklogItem) -> bool {
    let t = token.trim();
    if t.is_empty() {
        return false;
    }
    let numeric = t.strip_prefix('#').unwrap_or(t);
    if !numeric.is_empty()
        && numeric.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = numeric.parse::<usize>()
    {
        return item.id == n;
    }
    let lower_t = t.to_ascii_lowercase();
    let lower_title = item.title.to_ascii_lowercase();
    if lower_title.contains(&lower_t) {
        return true;
    }
    // Allow labels like "#2 fix parser" or "2. fix parser" via numeric prefix.
    let prefix_num: String = t
        .trim_start_matches('#')
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if !prefix_num.is_empty()
        && let Ok(n) = prefix_num.parse::<usize>()
        && item.id == n
    {
        return true;
    }
    false
}

/// Reorders `Queued` backlog items by `order` (matched by numeric id or case-insensitive title substring).
/// Rule: `Active` items stay first (in their existing relative order), then matched `Queued` items in
/// `order` sequence, then unmatched `Queued` items at the end preserving their previous relative order.
/// Non-queued/non-active items (e.g. `Done`) keep their relative order after active items.
/// Returns the resulting ordered list of queued item labels (`"#<id> <title>"`).
fn apply_task_order(backlog: &mut Vec<BacklogItem>, order: &[String]) -> Vec<String> {
    if !order.is_empty() {
        let mut active_items: Vec<BacklogItem> = Vec::new();
        let mut other_non_queued: Vec<BacklogItem> = Vec::new();
        let mut queued_pool: Vec<BacklogItem> = Vec::new();
        for it in backlog.drain(..) {
            match it.status {
                BacklogStatus::Active => active_items.push(it),
                BacklogStatus::Queued => queued_pool.push(it),
                BacklogStatus::Done => other_non_queued.push(it),
            }
        }

        let mut matched_queued: Vec<BacklogItem> = Vec::new();
        for token in order {
            let found_pos = queued_pool
                .iter()
                .position(|it| order_token_matches_item(token, it));
            if let Some(pos) = found_pos
                && let Some(it) = queued_pool.get(pos).cloned()
            {
                matched_queued.push(it);
                queued_pool.remove(pos);
            }
        }

        backlog.extend(active_items);
        backlog.extend(other_non_queued);
        backlog.extend(matched_queued);
        backlog.extend(queued_pool);
    }

    backlog
        .iter()
        .filter(|it| it.status == BacklogStatus::Queued)
        .map(|it| format!("#{} {}", it.id, it.title))
        .collect()
}

/// Formats the ordered execution plan block for observations / handoff (empty string if empty).
fn format_ordered_plan_block(task_order: &[String]) -> String {
    if task_order.is_empty() {
        return String::new();
    }
    let mut out = String::from("Ordered execution plan (from code recon):");
    for (i, item) in task_order.iter().enumerate() {
        let _ = write!(out, " {}. {}", i + 1, item);
    }
    out
}

/// Pure handoff body for a clean driver context reset (includes handoff + backlog + ordered plan + notes + carry).
fn build_reset_handoff_text(
    next_goal: &str,
    nav_summary: &str,
    backlog: &[BacklogItem],
    task_order: &[String],
    driver_notes: &str,
    carry_body: &str,
) -> String {
    let plan_block = format_ordered_plan_block(task_order);
    let plan_section = if plan_block.is_empty() {
        String::new()
    } else {
        format!("Ordered execution plan:\n{plan_block}\n\n")
    };
    format!(
        "[Context reset — clean handoff to next task/phase]\nNext task:\n{next_goal}\n\nNavigator handoff summary:\n{nav_summary}\n\nCurrent backlog snapshot:\n{backlog_snap}\n\n{plan_section}Your own notes from previous context:\n{driver_notes}\n\nFreshly read carried files and command outputs:\n{carry_body}",
        backlog_snap = format_backlog_snapshot(backlog)
    )
}

/// Builds the post-reset `driver_history` preserving `[system, first user]` verbatim.
/// Returns `(history, phase_start)` with `phase_start == history.len()`.
fn build_reset_history(
    prev_history: &[LlmMessage],
    next_goal: &str,
    handoff_text: &str,
) -> (Vec<LlmMessage>, usize) {
    let sys_msg = prev_history
        .first()
        .cloned()
        .unwrap_or_else(|| LlmMessage::system(DRIVER_SYSTEM_PROMPT));
    let init_msg = prev_history
        .get(1)
        .cloned()
        .unwrap_or_else(|| LlmMessage::user(format!("Original task:\n{next_goal}")));
    let history = vec![sys_msg, init_msg, LlmMessage::user(handoff_text.to_string())];
    let phase_start = history.len();
    (history, phase_start)
}

fn issue_ack_text(item: &BacklogItem) -> String {
    format!(
        "Issue #{} recorded in navigator backlog — continue your current task",
        item.id
    )
}

fn extract_report_issue_calls(tool_calls: &[Value]) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for c in tool_calls {
        if c.get("name").and_then(Value::as_str) != Some("report_issue") {
            continue;
        }
        let input = c.get("input").cloned().unwrap_or(Value::Null);
        let title = str_field(&input, "title");
        let detail = str_field(&input, "detail");
        let severity = str_field(&input, "severity");
        if !title.trim().is_empty() || !detail.trim().is_empty() {
            out.push((title, detail, severity));
        }
    }
    out
}

/// Pure helper: records `report_issue` tool calls into the backlog and queues ack strings
/// for the next driver user message. Returns the number of items added.
fn record_report_issue_calls(
    backlog: &mut Vec<BacklogItem>,
    pending_acks: &mut Vec<String>,
    tool_calls: &[Value],
) -> usize {
    let extracted = extract_report_issue_calls(tool_calls);
    let mut count = 0;
    for (title, detail, severity) in extracted {
        let item = add_backlog_item(backlog, &title, &detail, &severity);
        pending_acks.push(issue_ack_text(&item));
        count += 1;
    }
    count
}

/// Pure helper: drains queued backlog ack strings into a user message body.
/// Preserves user/assistant alternation for ack-only turns with no executable windows.
fn append_pending_acks(user_body: &mut String, pending_acks: &mut Vec<String>, has_exec_windows: bool) {
    if pending_acks.is_empty() {
        return;
    }
    let acks = std::mem::take(pending_acks).join("\n");
    if user_body.trim().is_empty() {
        user_body.push_str(&acks);
    } else {
        user_body.push_str("\n\n");
        user_body.push_str(&acks);
    }
    if !has_exec_windows {
        user_body.push_str("\n\n(No shell/file segments were executed for `report_issue`; it only records into the navigator backlog. Continue your current task.)");
    }
}

struct NavInner {
    initialized: bool,
    steps: usize,
    history: Vec<LlmMessage>,
    last_state_note: String,
}

impl NavInner {
    fn new() -> Self {
        Self {
            initialized: false,
            steps: 0,
            history: Vec::new(),
            last_state_note: String::new(),
        }
    }
}

const FINISH_REVIEW_TIMEOUT_SECS: u64 = 90;
const HARD_CONTEXT_RESET_PCT: u64 = 75;

#[derive(Debug, Clone)]
struct NavObsRequest {
    obs: String,
    original_goal: String,
    current_phase: String,
}

struct FinishNavRequest {
    obs: String,
    original_goal: String,
    current_phase: String,
    reply: oneshot::Sender<NavDecision>,
}

enum NavJob {
    Observe(NavObsRequest),
    Finish {
        obs: String,
        original_goal: String,
        current_phase: String,
    },
}

struct NavWorkerHandle {
    obs_tx: watch::Sender<Option<NavObsRequest>>,
    finish_tx: mpsc::UnboundedSender<FinishNavRequest>,
    ready_decisions: mpsc::UnboundedReceiver<NavDecision>,
}

/// Hard context guard: triggers reset before overflowing while async navigator lags.
fn needs_hard_context_reset(last_prompt_tokens: u64, max_tokens: u64) -> bool {
    last_prompt_tokens > 0 && max_tokens > 0 && compute_context_pct(last_prompt_tokens, max_tokens) >= HARD_CONTEXT_RESET_PCT
}

/// Non-blocking drain of ready background navigator decisions. Never waits.
fn drain_ready_decisions(rx: &mut mpsc::UnboundedReceiver<NavDecision>) -> Vec<NavDecision> {
    let mut out = Vec::new();
    while let Ok(dec) = rx.try_recv() {
        out.push(dec);
    }
    out
}

/// Applies a non-reset background decision to driver history. Called ONLY from `step()`
/// at synchronous turn boundaries so roles and message order never race with the worker.
fn apply_drained_decision(inner: &mut DriverInner, dec: &NavDecision) {
    apply_backlog_updates(&mut inner.backlog, &dec.backlog_updates);
    if !dec.task_order.is_empty() {
        apply_task_order(&mut inner.backlog, &dec.task_order);
        inner.current_task_order = dec.task_order.clone();
        info!("navigator task_order applied ({} entries) to backlog queue and current_task_order", dec.task_order.len());
    }
    if !dec.fold_summary.trim().is_empty() {
        let old_start = inner.phase_start;
        inner.phase_start = apply_fold(&mut inner.history, old_start, &dec.fold_summary);
    }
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

fn fallback_approved_review(reason: &str) -> NavDecision {
    NavDecision {
        intervened: false,
        phase: "verify".to_string(),
        directive: reason.to_string(),
        fold_summary: String::new(),
        finish_approved: true,
        reset_next_goal: String::new(),
        backlog_updates: Vec::new(),
        task_order: Vec::new(),
    }
}

/// Bounded wait for finish review verdict.
/// Fallback policy: APPROVE on timeout or closed worker channel (and log info), so a slow or
/// dead background navigator never hangs `task_complete` forever.
async fn await_finish_verdict(
    reply_rx: oneshot::Receiver<NavDecision>,
    timeout_dur: Duration,
) -> (NavDecision, bool) {
    match tokio::time::timeout(timeout_dur, reply_rx).await {
        Ok(Ok(dec)) => (dec, false),
        Ok(Err(_canceled)) => {
            info!("navigator finish review worker closed before verdict; approving task_complete per closed-channel fallback policy");
            (
                fallback_approved_review(
                    "Navigator worker unavailable; approved by finish-review fallback policy. Verify all requirements independently before finishing.",
                ),
                true,
            )
        }
        Err(_elapsed) => {
            info!(
                "navigator finish review timed out after {}ms; approving task_complete per timeout fallback policy",
                timeout_dur.as_millis()
            );
            (
                fallback_approved_review(
                    "Navigator finish review timed out; approved by timeout fallback. Run thorough verification of all task requirements independently.",
                ),
                true,
            )
        }
    }
}

/// Generic background navigator loop (testable with mock handler closures).
/// - Observation updates come over a `watch` channel: newer observations overwrite unconsumed
///   ones so only the LATEST pending driver state is processed after a slow call.
/// - Finish review requests have priority (`biased` select) and reply over `oneshot`.
/// - Sleeps on channels (no busy-loop); exits cleanly when senders drop or `dec_tx` closes.
async fn run_nav_worker_loop<F, Fut>(
    mut obs_rx: watch::Receiver<Option<NavObsRequest>>,
    mut finish_rx: mpsc::UnboundedReceiver<FinishNavRequest>,
    dec_tx: mpsc::UnboundedSender<NavDecision>,
    mut handler: F,
) where
    F: FnMut(NavJob) -> Fut + Send,
    Fut: std::future::Future<Output = NavDecision> + Send,
{
    loop {
        tokio::select! {
            biased;
            fin = finish_rx.recv() => {
                let Some(req) = fin else {
                    break;
                };
                let dec = handler(NavJob::Finish {
                    obs: req.obs,
                    original_goal: req.original_goal,
                    current_phase: req.current_phase,
                }).await;
                let _ = req.reply.send(dec);
                // Drop any unconsumed pre-finish observations: driver already finished turn.
                while obs_rx.has_changed().unwrap_or(false) {
                    let _ = obs_rx.borrow_and_update();
                }
            }
            changed = obs_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let latest = {
                    let guard = obs_rx.borrow_and_update();
                    guard.clone()
                };
                if let Some(req) = latest {
                    let dec = handler(NavJob::Observe(req)).await;
                    if dec_tx.send(dec).is_err() {
                        break;
                    }
                }
            }
        }
    }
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
        tool_def(
            "report_issue",
            "Report an unrelated side problem to the task backlog without abandoning your current task. Never executed as a shell command; you get an ack in the next user message.",
            json!({
                "title": {"type": "string", "description": "Short summary of the side issue."},
                "detail": {"type": "string", "description": "Details/evidence of the issue and context."},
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
                "backlog_updates": {"type": "array", "description": "Optional backlog status updates by item id.", "items": {"type": "object", "properties": {"id": {"type": "integer"}, "status": {"type": "string", "enum": ["queued", "active", "done"]}}, "required": ["id", "status"]}},
                "task_order": {"type": "array", "description": "Optional ordered list of task identifiers / backlog item IDs or short task labels in exact recommended execution order (first to last), derived from code recon dependencies. Include together with reset_next_goal when starting ordered multi-task execution.", "items": {"type": "string"}}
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
                "backlog_updates": {"type": "array", "description": "Optional backlog status updates by item id.", "items": {"type": "object", "properties": {"id": {"type": "integer"}, "status": {"type": "string", "enum": ["queued", "active", "done"]}}, "required": ["id", "status"]}},
                "task_order": {"type": "array", "description": "Optional ordered list of task identifiers / backlog item IDs or short task labels in exact recommended execution order (first to last), derived from code recon dependencies. Include together with reset_next_goal when starting ordered multi-task execution.", "items": {"type": "string"}}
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
    backlog_updates: Vec<(usize, BacklogStatus)>,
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
            // `report_issue` (intercepted into backlog) and `prepare_handoff` never become segments.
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
        let max_context_tokens = driver_max_context_tokens_from_env();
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
                pending_issue_acks: Vec::new(),
                last_prompt_tokens: 0,
                current_task_order: Vec::new(),
            }),
            nav_worker: Mutex::new(None),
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
        let est_tokens: u64 = u64::try_from(inner.history.iter().map(|m| m.text.len()).sum::<usize>() / 4)
            .unwrap_or(u64::MAX);
        let context_tokens = if inner.last_prompt_tokens > 0 {
            inner.last_prompt_tokens
        } else {
            est_tokens
        };
        let context_pct = compute_context_pct(context_tokens, max_context_tokens);
        let token_source = if inner.last_prompt_tokens > 0 { "real last call usage" } else { "char/4 estimate before first driver call" };
        let span_msgs = inner.history.len().saturating_sub(inner.phase_start);
        let plan_block = format_ordered_plan_block(&inner.current_task_order);
        let plan_section = if plan_block.is_empty() {
            String::from("Current task_order: (none chosen yet)\n")
        } else {
            format!("Current task_order: {}\n{plan_block}\n", inner.current_task_order.join(" -> "))
        };
        format!(
            "- Current phase in tracker: {}\n- Driver context tokens: driver_context_tokens={} ({}) driver_max_context_tokens={} context_pct={}%\nCurrent backlog snapshot:\n{}\n{plan_section}- Driver's latest reasoning/prose:\n{}\n- Driver's latest tool calls:\n{}\n- Latest tool results (previews):\n{}\n- Driver context stats: {} history messages, unfolded phase span {} messages.\nCall `continue_work` (silent for driver) or `direct` (with steering directive, optional `backlog_updates` for backlog item statuses) tool now.",
            inner.current_phase,
            context_tokens,
            token_source,
            max_context_tokens,
            context_pct,
            format_backlog_snapshot(&inner.backlog),
            truncate_chars(&inner.last_driver_prose, 1_800),
            truncate_chars(&inner.last_driver_actions, 2_000),
            truncate_chars(nav_preview, 4_000),
            inner.history.len(),
            span_msgs,
        )
    }

    /// Lazily spawns the single background navigator worker on first step.
    /// Worker owns cloned `Client` and `NavInner` (`'static`), keeping `LlmAgent` `Send + Sync`.
    fn ensure_nav_worker(&self) -> Result<(), AgentError> {
        let mut slot = self
            .nav_worker
            .lock()
            .map_err(|_| AgentError::Llm("nav worker lock poisoned".into()))?;
        if slot.is_some() {
            return Ok(());
        }
        let (obs_tx, obs_rx) = watch::channel(None);
        let (finish_tx, finish_rx) = mpsc::unbounded_channel();
        let (dec_tx, dec_rx) = mpsc::unbounded_channel();

        let client = self.client.clone();
        let model = self.navigator_model.clone();
        let nav_max_tokens = self.nav_max_tokens;
        let tui = self.tui;
        let nav_inner = std::sync::Arc::new(tokio::sync::Mutex::new(NavInner::new()));

        // Detach task: dropping JoinHandle does not abort; loop exits when channels close.
        drop(tokio::spawn(async move {
            run_nav_worker_loop(obs_rx, finish_rx, dec_tx, move |job| {
                let client = client.clone();
                let model = model.clone();
                let nav_inner = std::sync::Arc::clone(&nav_inner);
                async move {
                    let (req, finish_mode) = match job {
                        NavJob::Observe(obs_req) => (obs_req, false),
                        NavJob::Finish {
                            obs,
                            original_goal,
                            current_phase,
                        } => (
                            NavObsRequest {
                                obs,
                                original_goal,
                                current_phase,
                            },
                            true,
                        ),
                    };
                    run_navigator_call(
                        &client,
                        &model,
                        nav_max_tokens,
                        tui,
                        &nav_inner,
                        req,
                        finish_mode,
                    )
                    .await
                }
            })
            .await;
        }));

        *slot = Some(NavWorkerHandle {
            obs_tx,
            finish_tx,
            ready_decisions: dec_rx,
        });
        info!("background navigator worker spawned (model={})", self.navigator_model);
        Ok(())
    }

    /// Non-blocking communication with background navigator at a turn boundary:
    /// drains ready decisions and submits latest observation (coalescing via `watch`).
    fn drain_and_submit_obs(&self, req: NavObsRequest) -> Vec<NavDecision> {
        if let Ok(mut guard) = self.nav_worker.lock()
            && let Some(handle) = guard.as_mut()
        {
            let ready = drain_ready_decisions(&mut handle.ready_decisions);
            if let Err(e) = handle.obs_tx.send(Some(req)) {
                warn!("navigator observation channel closed ({e}); continuing without background update");
            }
            return ready;
        }
        Vec::new()
    }

    /// Bounded synchronous wait for finish review verdict via background worker.
    /// Fallback policy on timeout or worker unavailability: APPROVE and log info so session never hangs.
    async fn request_finish_review(
        &self,
        obs: String,
        original_goal: String,
        current_phase: String,
        timeout_dur: Duration,
    ) -> NavDecision {
        let (reply_tx, reply_rx) = oneshot::channel();
        let send_res = {
            match self.nav_worker.lock() {
                Ok(guard) => match guard.as_ref() {
                    Some(handle) => handle
                        .finish_tx
                        .send(FinishNavRequest {
                            obs,
                            original_goal,
                            current_phase,
                            reply: reply_tx,
                        })
                        .map_err(|_| ()),
                    None => Err(()),
                },
                Err(_) => Err(()),
            }
        };
        if send_res.is_err() {
            info!("navigator finish review worker unavailable; approving task_complete per unavailable-worker fallback policy");
            return fallback_approved_review(
                "Navigator worker unavailable for finish review; approved by fallback policy. Verify all task requirements independently before finishing.",
            );
        }
        let (dec, _used_fallback) = await_finish_verdict(reply_rx, timeout_dur).await;
        dec
    }
}

async fn call_llm(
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
            input: in_tok,
            cache_read,
            cache_create,
            output: out_tok,
        },
    })
}



fn fallback_nav_decision_tuple(current_phase: &str, finish_mode: bool) -> (NavDecision, String, String, String) {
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

fn parse_nav_call_output(
    out: &LlmCallOutput,
    current_phase: &str,
    finish_mode: bool,
) -> (NavDecision, String, String, String) {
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
        let backlog_updates = parse_backlog_updates(&input);
        let task_order = parse_task_order(&input);
        let record = serde_json::to_string(&json!({
            "tool": name,
            "phase": ph,
            "directive": dir,
            "folded": !fs.trim().is_empty(),
            "reset": !r_next.trim().is_empty(),
            "finish_approved": fa,
            "backlog_updates": backlog_updates.iter().map(|(id, st)| format!("#{id}:{}", st.as_str())).collect::<Vec<_>>(),
            "task_order": task_order,
        }))
        .unwrap_or_else(|_| format!("{name}: {dir}"));
        return (
            NavDecision {
                intervened,
                phase: ph,
                directive: dir,
                fold_summary: fs,
                finish_approved: fa,
                reset_next_goal: r_next,
                backlog_updates,
                task_order,
            },
            record,
            sn,
            p_chain,
        );
    }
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

async fn run_navigator_call(
    client: &Client,
    model: &str,
    nav_max_tokens: i64,
    tui: bool,
    nav_inner: &tokio::sync::Mutex<NavInner>,
    req: NavObsRequest,
    finish_mode: bool,
) -> NavDecision {
    let current_phase = req.current_phase.clone();
    let messages = {
        let mut ni = nav_inner.lock().await;
        if !ni.initialized {
            let init_msg = format!(
                "You are guiding a driver agent over a long session. Below is the immutable original task goal and the first observation of the driver's work. Your own past directives and observations stay in your history across turns — use them and your `state_note` to build persistent strategic memory.\n\n# Original immutable task goal\n{}\n\n# Initial observation\n{}",
                req.original_goal, req.obs
            );
            ni.history = vec![
                LlmMessage::system(NAVIGATOR_SYSTEM_PROMPT),
                LlmMessage::user(init_msg),
            ];
            ni.initialized = true;
        } else if finish_mode {
            ni.history.push(LlmMessage::user(format!(
                "## Finish review request from driver (decide finish_approved)\n{}",
                req.obs
            )));
        } else {
            let step_no = ni.steps + 1;
            ni.history.push(LlmMessage::user(format!(
                "## Observation #{step_no} (new driver progress only)\n{}",
                req.obs
            )));
        }
        ni.steps += 1;
        ni.history.clone()
    };

    let call_res = call_llm(
        client,
        tui,
        model,
        &messages,
        navigate_tool_schema(),
        nav_max_tokens,
        true,
    )
    .await;

    let (dec, assistant_record, new_state_note, chain_summary) = match call_res {
        Ok(out) => parse_nav_call_output(&out, &current_phase, finish_mode),
        Err(e) => {
            warn!("navigator call failed: {e}; using fallback directive");
            fallback_nav_decision_tuple(&current_phase, finish_mode)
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

    {
        let mut ni = nav_inner.lock().await;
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
    async fn prepare_driver_reset(
        &self,
        prev_history: &[LlmMessage],
        next_goal: &str,
        nav_summary: &str,
        backlog: &[BacklogItem],
        task_order: &[String],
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
        match call_llm(
            &self.client,
            self.tui,
            &self.model,
            &prep_msgs,
            tools_schema(),
            self.max_tokens,
            false,
        )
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

        let handoff_text = build_reset_handoff_text(
            next_goal,
            nav_summary,
            backlog,
            task_order,
            &driver_notes,
            &carry_body,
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

        build_reset_history(prev_history, next_goal, &handoff_text).0
    }
}

impl LlmAgent {
    /// Applies a context reset synchronously at a turn boundary inside `step()`.
    async fn perform_driver_reset(
        &self,
        next_goal: &str,
        nav_summary: &str,
        new_phase: &str,
        state: &State,
    ) -> Result<(), AgentError> {
        let (prev_hist, backlog_snap_items, task_order_snap) = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
            (
                inner.history.clone(),
                inner.backlog.clone(),
                inner.current_task_order.clone(),
            )
        };
        let reset_hist = self
            .prepare_driver_reset(
                &prev_hist,
                next_goal,
                nav_summary,
                &backlog_snap_items,
                &task_order_snap,
                state,
            )
            .await;
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
        inner.history = reset_hist;
        inner.phase_start = inner.history.len();
        if !new_phase.trim().is_empty() {
            inner.current_phase = new_phase.to_string();
        }
        inner.last_directive = format!("Work on new task after context reset: {next_goal}");
        // History was compacted; avoid re-triggering hard guard on stale pre-reset token count.
        inner.last_prompt_tokens = 0;
        Ok(())
    }
}

#[async_trait]
impl Agent for LlmAgent {
    async fn step(&self, state: &State) -> Result<AgentResponse, AgentError> {
        self.ensure_nav_worker()?;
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
                init_body
            } else {
                let mut uniq_windows: Vec<String> = Vec::new();
                for w in &inner.pending_windows {
                    if !uniq_windows.contains(w) {
                        uniq_windows.push(w.clone());
                    }
                }
                let mut results_msg = Self::render_results_message(state, &uniq_windows);
                let has_exec_windows = !uniq_windows.is_empty();
                append_pending_acks(&mut results_msg, &mut inner.pending_issue_acks, has_exec_windows);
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

        // Non-blocking: drain ready background decisions and coalesce-submit latest observation.
        let ready = self.drain_and_submit_obs(NavObsRequest {
            obs: nav_prompt,
            original_goal: original_goal_for_nav.clone(),
            current_phase: current_phase_for_nav.clone(),
        });
        if !ready.is_empty() {
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
            for dec in &ready {
                apply_drained_decision(&mut inner, dec);
            }
        }

        let pending_reset = ready
            .iter()
            .rev()
            .find(|d| !d.reset_next_goal.trim().is_empty())
            .map(|d| (d.reset_next_goal.clone(), d.directive.clone(), d.phase.clone()));

        if let Some((next_goal_txt, nav_sum, phase)) = pending_reset {
            self.perform_driver_reset(&next_goal_txt, &nav_sum, &phase, state)
                .await?;
        } else if needs_hard_context_reset(last_prompt_tokens, self.max_context_tokens) {
            info!(
                "hard context guard triggered: last_prompt_tokens={} max_context_tokens={} (>= {}%); requesting driver context reset",
                last_prompt_tokens, self.max_context_tokens, HARD_CONTEXT_RESET_PCT
            );
            let guard_summary = format!(
                "Hard context guard reset at {last_prompt_tokens}/{max_tokens} tokens (>= {HARD_CONTEXT_RESET_PCT}%) before context overflow while background navigator runs asynchronously. Continue toward the original goal and current phase; preserve verified progress and next concrete milestone in handoff notes.",
                max_tokens = self.max_context_tokens
            );
            self.perform_driver_reset(
                &original_goal_for_nav,
                &guard_summary,
                &current_phase_for_nav,
                state,
            )
            .await?;
        }

        let (driver_messages, original_goal, phase_for_status, directive_for_status) = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
            (
                inner.history.clone(),
                inner.original_goal.clone(),
                inner.current_phase.clone(),
                inner.last_directive.clone(),
            )
        };

        let mut messages = driver_messages;
        let out = call_llm(
            &self.client,
            self.tui,
            &self.model,
            &messages,
            tools_schema(),
            self.max_tokens,
            false,
        )
        .await?;
        let assistant_hist = assistant_history_text(&out);
        let mut last_prose_for_nav = out.text.clone();
        last_prose_for_nav.push_str("\n");
        last_prose_for_nav.push_str(&truncate_chars(&out.reasoning, 1_200));

        if let Ok(mut guard) = self.inner.lock() {
            let inner = &mut *guard;
            inner.last_prompt_tokens = out.usage.prompt_tokens();
            let added = record_report_issue_calls(
                &mut inner.backlog,
                &mut inner.pending_issue_acks,
                &out.tool_calls,
            );
            if added > 0 {
                info!("llm step: recorded {} report_issue item(s) into backlog", added);
            }
        }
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

            let re_out = call_llm(
                &self.client,
                self.tui,
                &self.model,
                &messages,
                tools_schema(),
                self.max_tokens,
                false,
            )
            .await?;
            let re_hist = assistant_history_text(&re_out);
            if let Ok(mut guard) = self.inner.lock() {
                let inner = &mut *guard;
                inner.last_prompt_tokens = re_out.usage.prompt_tokens();
                record_report_issue_calls(
                    &mut inner.backlog,
                    &mut inner.pending_issue_acks,
                    &re_out.tool_calls,
                );
            }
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
                .request_finish_review(
                    finish_obs,
                    original_goal_for_nav.clone(),
                    "verify".to_string(),
                    Duration::from_secs(FINISH_REVIEW_TIMEOUT_SECS),
                )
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
            usage: LlmUsage::default(),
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
            usage: LlmUsage::default(),
        });
        assert!(defer_bundled_complete(&mut resp));
        assert!(!resp.complete);
        assert_eq!(resp.segments.len(), 1);

        let mut only_finish = response_from_tools(LlmCallOutput {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: vec![json!({"name": "task_complete", "input": {"summary": "done"}})],
            usage: LlmUsage::default(),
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

    #[test]
    fn test_report_issue_static_tool_schema() {
        let tools = tools_schema();
        let report_tools: Vec<&Tool> = tools
            .iter()
            .filter_map(|t| match t {
                ToolUnion::Custom(tool) if tool.name == "report_issue" => Some(tool),
                _ => None,
            })
            .collect();
        assert_eq!(report_tools.len(), 1);
        if let Some(tool) = report_tools.first() {
            let schema_json = serde_json::to_value(&tool.input_schema).unwrap();
            let required: Vec<&str> = schema_json
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            assert!(required.contains(&"title"));
            assert!(required.contains(&"detail"));
            assert!(!required.contains(&"severity"));
            let props = schema_json.get("properties");
            assert!(props.and_then(|v| v.get("severity")).is_some());
            assert!(props.and_then(|v| v.get("title")).is_some());
            assert!(props.and_then(|v| v.get("detail")).is_some());
        }
        let names_a: Vec<&str> = tools
            .iter()
            .filter_map(|t| match t {
                ToolUnion::Custom(tool) => Some(tool.name.as_str()),
                _ => None,
            })
            .collect();
        let tools_b = tools_schema();
        let names_b: Vec<&str> = tools_b
            .iter()
            .filter_map(|t| match t {
                ToolUnion::Custom(tool) => Some(tool.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names_a, names_b);
    }

    #[test]
    fn test_report_issue_never_produces_shell_segments() {
        let only_issue = response_from_tools(LlmCallOutput {
            text: "Noting a side issue".into(),
            reasoning: String::new(),
            tool_calls: vec![json!({
                "name": "report_issue",
                "input": {"title": "Flaky unrelated test", "detail": "fails on main too", "severity": "low"}
            })],
            usage: LlmUsage::default(),
        });
        assert!(only_issue.segments.is_empty());
        assert!(!only_issue.complete);

        let mixed = response_from_tools(LlmCallOutput {
            text: "Working".into(),
            reasoning: String::new(),
            tool_calls: vec![
                json!({"name": "report_issue", "input": {"title": "Side bug", "detail": "details"}}),
                json!({"name": "exec", "input": {"title": "test", "command": "cargo test"}}),
            ],
            usage: LlmUsage::default(),
        });
        assert_eq!(mixed.segments.len(), 1);
        assert!(matches!(mixed.segments[0].mode, BlockMode::Exec));
        assert_eq!(mixed.segments[0].window, "test");
    }

    #[test]
    fn test_backlog_ids_increment_and_status_transitions() {
        let mut backlog: Vec<BacklogItem> = Vec::new();
        let a = add_backlog_item(&mut backlog, "  First  ", "detail 1", "high");
        let b = add_backlog_item(&mut backlog, "Second", "detail 2", "");
        let c = add_backlog_item(&mut backlog, "Third", "detail 3", "medium");
        assert_eq!((a.id, b.id, c.id), (1, 2, 3));
        assert_eq!(a.title, "First");
        assert!(backlog.iter().all(|it| it.status == BacklogStatus::Queued));

        assert!(update_backlog_status(&mut backlog, 2, BacklogStatus::Active));
        assert!(update_backlog_status(&mut backlog, 1, BacklogStatus::Done));
        assert_eq!(backlog.get(1).map(|it| it.status), Some(BacklogStatus::Active));
        assert_eq!(backlog.get(1).map(|it| it.status.as_str()), Some("active"));
        assert_eq!(backlog.get(0).map(|it| it.status.as_str()), Some("done"));
        assert_eq!(backlog.get(2).map(|it| it.status.as_str()), Some("queued"));
        assert!(!update_backlog_status(&mut backlog, 99, BacklogStatus::Done));

        let d = add_backlog_item(&mut backlog, "Fourth", "detail 4", "");
        assert_eq!(d.id, 4);
    }

    #[test]
    fn test_report_issue_ack_text_generated_for_next_user_message() {
        let mut backlog: Vec<BacklogItem> = Vec::new();
        let mut pending_acks: Vec<String> = Vec::new();
        let calls = vec![
            json!({"name": "report_issue", "input": {"title": "Issue A", "detail": "dA"}}),
            json!({"name": "exec", "input": {"title": "ls", "command": "ls"}}),
            json!({"name": "report_issue", "input": {"title": "Issue B", "detail": "dB", "severity": "high"}}),
        ];
        let n = record_report_issue_calls(&mut backlog, &mut pending_acks, &calls);
        assert_eq!(n, 2);
        assert_eq!(backlog.len(), 2);
        assert_eq!(pending_acks.len(), 2);
        assert!(pending_acks[0].contains("Issue #1") && pending_acks[0].contains("backlog"));
        assert!(pending_acks[0].contains("continue your current task"));
        assert!(pending_acks[1].contains("Issue #2"));

        // Next turn with executable window results: acks appended and drained.
        let mut user_msg = "Tool results from executed commands:\n...".to_string();
        append_pending_acks(&mut user_msg, &mut pending_acks, true);
        assert!(user_msg.contains("Issue #1") && user_msg.contains("Issue #2"));
        assert!(pending_acks.is_empty());

        let mut next_msg = "Tool results:".to_string();
        append_pending_acks(&mut next_msg, &mut pending_acks, true);
        assert_eq!(next_msg, "Tool results:");
    }

    #[test]
    fn test_report_issue_ack_only_turn_preserves_user_assistant_alternation() {
        let mut backlog: Vec<BacklogItem> = Vec::new();
        let mut pending_acks: Vec<String> = Vec::new();
        let calls = vec![json!({
            "name": "report_issue",
            "input": {"title": "Side issue", "detail": "unrelated failure"}
        })];
        record_report_issue_calls(&mut backlog, &mut pending_acks, &calls);
        assert!(response_from_tools(LlmCallOutput {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: calls,
            usage: LlmUsage::default(),
        }).segments.is_empty());

        let mut hist = vec![
            LlmMessage::system("sys"),
            LlmMessage::user("initial goal"),
            LlmMessage::assistant("report_issue(...)"),
        ];
        let mut body = LlmAgent::render_results_message(&State::default(), &[]);
        append_pending_acks(&mut body, &mut pending_acks, false);
        hist.push(LlmMessage::user(body));

        let merged = merge_consecutive_roles(&hist);
        assert_eq!(merged.len(), 4);
        assert_eq!(merged.last().map(|m| m.role == LlmRole::User), Some(true));
        assert!(merged.last().is_some_and(|m| m.text.contains("Issue #1") && m.text.contains("report_issue")));
    }

    #[test]
    fn test_compute_context_pct_edges() {
        assert_eq!(compute_context_pct(0, 262_144), 0);
        assert_eq!(compute_context_pct(131_072, 262_144), 50);
        assert_eq!(compute_context_pct(262_144, 262_144), 100);
        assert_eq!(compute_context_pct(300_000, 262_144), 114);
        assert_eq!(compute_context_pct(100, 0), 0);
        assert_eq!(compute_context_pct(0, 0), 0);
        assert_eq!(compute_context_pct(u64::MAX, 1), u64::MAX);
    }

    #[test]
    fn test_prompt_tokens_accumulation_and_obs_metrics() {
        let u = LlmUsage {
            input: 120,
            cache_read: 1_880,
            cache_create: 300,
            output: 45,
        };
        assert_eq!(u.prompt_tokens(), 2_000);
        assert_eq!(prompt_tokens_total(-5, 100), 100);
        assert_eq!(prompt_tokens_total(10, -3), 10);

        let mut inner = DriverInner {
            initialized: true,
            original_goal: "goal".into(),
            history: vec![LlmMessage::system("sys"), LlmMessage::user("hello world")],
            phase_start: 2,
            current_phase: "explore".into(),
            last_directive: String::new(),
            last_driver_prose: "p".into(),
            last_driver_actions: "a".into(),
            pending_windows: Vec::new(),
            backlog: Vec::new(),
            pending_issue_acks: Vec::new(),
            last_prompt_tokens: 0,
            current_task_order: Vec::new(),
        };
        // Before any driver LLM call: falls back to char/4 estimate
        let obs0 = LlmAgent::build_navigator_obs(&inner, "preview", 1_000);
        assert!(obs0.contains("driver_context_tokens=3 (char/4 estimate"));
        assert!(obs0.contains("context_pct=0%"));
        assert!(obs0.contains("driver_max_context_tokens=1000 context_pct=0%"));

        // After a driver call with real prompt tokens: uses real last_prompt_tokens
        inner.last_prompt_tokens = u.prompt_tokens();
        let obs1 = LlmAgent::build_navigator_obs(&inner, "preview", 10_000);
        assert!(obs1.contains("driver_context_tokens=2000 (real last call usage)"));
        assert!(obs1.contains("driver_max_context_tokens=10000 context_pct=20%"));
    }

    fn sample_nav_decision(tag: &str) -> NavDecision {
        NavDecision {
            intervened: true,
            phase: "implement".into(),
            directive: format!("directive-{tag}"),
            fold_summary: String::new(),
            finish_approved: false,
            reset_next_goal: String::new(),
            backlog_updates: Vec::new(),
            task_order: Vec::new(),
        }
    }

    #[tokio::test]
    async fn test_nav_worker_coalesces_observations_to_latest() {
        let (obs_tx, obs_rx) = watch::channel(None);
        let (fin_tx, fin_rx) = mpsc::unbounded_channel::<FinishNavRequest>();
        let (dec_tx, mut dec_rx) = mpsc::unbounded_channel::<NavDecision>();

        let (started_tx, started_rx) = oneshot::channel::<()>();
        let started_slot = std::sync::Arc::new(std::sync::Mutex::new(Some(started_tx)));
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let release_worker = std::sync::Arc::clone(&release);

        let worker = tokio::spawn(run_nav_worker_loop(obs_rx, fin_rx, dec_tx, move |job| {
            let release = std::sync::Arc::clone(&release_worker);
            let started_slot = std::sync::Arc::clone(&started_slot);
            async move {
                match job {
                    NavJob::Observe(req) => {
                        if req.obs == "obs-1" {
                            if let Ok(mut guard) = started_slot.lock()
                                && let Some(tx) = guard.take()
                            {
                                let _ = tx.send(());
                            }
                            release.notified().await;
                        }
                        sample_nav_decision(&req.obs)
                    }
                    NavJob::Finish { .. } => sample_nav_decision("unexpected-finish"),
                }
            }
        }));

        tokio::time::timeout(Duration::from_secs(2), async {
            obs_tx.send(Some(NavObsRequest {
                obs: "obs-1".into(),
                original_goal: "g".into(),
                current_phase: "explore".into(),
            })).unwrap();
            started_rx.await.unwrap();

            // While worker is busy on obs-1, push obs-2 then obs-3: watch slot keeps latest.
            for tag in ["obs-2", "obs-3"] {
                obs_tx.send(Some(NavObsRequest {
                    obs: tag.into(),
                    original_goal: "g".into(),
                    current_phase: "explore".into(),
                })).unwrap();
            }
            release.notify_one();

            let d1 = dec_rx.recv().await.unwrap();
            assert_eq!(d1.directive, "directive-obs-1");
            let d2 = dec_rx.recv().await.unwrap();
            assert_eq!(d2.directive, "directive-obs-3");
            // No queued obs-2 decision should arrive; worker sleeps cleanly.
            assert!(tokio::time::timeout(Duration::from_millis(60), dec_rx.recv()).await.is_err());
        })
        .await
        .expect("coalescing test timed out");

        drop(obs_tx);
        drop(fin_tx);
        tokio::time::timeout(Duration::from_secs(2), worker)
            .await
            .expect("worker did not exit after senders dropped")
            .unwrap();
    }

    #[tokio::test]
    async fn test_drain_ready_decisions_non_blocking_and_applies() {
        let (dec_tx, mut dec_rx) = mpsc::unbounded_channel();
        let drained_empty = tokio::time::timeout(Duration::from_millis(50), async {
            drain_ready_decisions(&mut dec_rx)
        })
        .await
        .expect("empty drain must return immediately");
        assert!(drained_empty.is_empty());

        dec_tx.send(sample_nav_decision("a")).unwrap();
        let mut fold_dec = sample_nav_decision("fold");
        fold_dec.fold_summary = "completed span".into();
        dec_tx.send(fold_dec).unwrap();

        let drained = drain_ready_decisions(&mut dec_rx);
        assert_eq!(drained.len(), 2);
        assert!(drain_ready_decisions(&mut dec_rx).is_empty());

        let mut inner = DriverInner {
            initialized: true,
            original_goal: "g".into(),
            history: vec![
                LlmMessage::system("sys"),
                LlmMessage::user("goal"),
                LlmMessage::assistant("a1"),
                LlmMessage::user("u1"),
                LlmMessage::assistant("a2"),
            ],
            phase_start: 2,
            current_phase: "explore".into(),
            last_directive: String::new(),
            last_driver_prose: String::new(),
            last_driver_actions: String::new(),
            pending_windows: Vec::new(),
            backlog: Vec::new(),
            pending_issue_acks: Vec::new(),
            last_prompt_tokens: 0,
            current_task_order: Vec::new(),
        };
        for dec in &drained {
            apply_drained_decision(&mut inner, dec);
        }
        assert_eq!(inner.current_phase, "implement");
        assert_eq!(inner.last_directive, "directive-fold");
        assert_eq!(inner.history.first().map(|m| m.text.as_str()), Some("sys"));
        assert_eq!(inner.history.get(1).map(|m| m.text.as_str()), Some("goal"));
        assert!(inner.history.last().is_some_and(|m| m.text.contains("directive-fold")));
    }

    #[tokio::test]
    async fn test_finish_verdict_timeout_and_hard_context_guard() {
        // Timeout fallback approves quickly and logs; never hangs.
        let (_tx, rx) = oneshot::channel::<NavDecision>();
        let (dec, used_fallback) = tokio::time::timeout(
            Duration::from_secs(1),
            await_finish_verdict(rx, Duration::from_millis(30)),
        )
        .await
        .expect("finish verdict timeout helper must be bounded");
        assert!(used_fallback);
        assert!(dec.finish_approved);

        // Closed channel fallback also approves.
        let (tx2, rx2) = oneshot::channel::<NavDecision>();
        drop(tx2);
        let (dec2, used_fb2) = await_finish_verdict(rx2, Duration::from_millis(30)).await;
        assert!(used_fb2 && dec2.finish_approved);

        // Real verdict passes through untouched.
        let (tx3, rx3) = oneshot::channel::<NavDecision>();
        let mut reject = sample_nav_decision("reject");
        reject.finish_approved = false;
        tx3.send(reject).unwrap();
        let (dec3, used_fb3) = await_finish_verdict(rx3, Duration::from_millis(30)).await;
        assert!(!used_fb3 && !dec3.finish_approved);

        assert!(!needs_hard_context_reset(0, 262_144));
        assert!(!needs_hard_context_reset(196_600, 262_144));
        assert!(needs_hard_context_reset(196_608, 262_144));
        assert!(!needs_hard_context_reset(500_000, 0));
    }

    #[test]
    fn test_backlog_snapshot_and_status_updates() {
        let empty = format_backlog_snapshot(&[]);
        assert!(empty.contains("Backlog:"));
        assert!(empty.contains("empty"));

        let mut backlog = Vec::new();
        add_backlog_item(&mut backlog, "fix parser", "detail 1", "high");
        add_backlog_item(&mut backlog, "add tests", "detail 2", "low");
        add_backlog_item(&mut backlog, "update docs", "detail 3", "");

        let updates = parse_backlog_updates(&json!({
            "backlog_updates": [
                {"id": 1, "status": "done"},
                {"id": "#2", "status": "active"},
                {"id": "3", "status": "QUEUED"},
                {"id": 99, "status": "active"},
                {"id": "bad", "status": "done"},
                {"id": 2, "status": "bogus"},
                {"id": 2},
                "not-an-object"
            ]
        }));
        assert_eq!(updates.len(), 4);
        assert!(parse_backlog_updates(&json!({})).is_empty());
        assert!(parse_backlog_updates(&json!({"backlog_updates": "nope"})).is_empty());

        apply_backlog_updates(&mut backlog, &updates);
        assert_eq!(backlog.get(0).map(|i| i.status), Some(BacklogStatus::Done));
        assert_eq!(backlog.get(1).map(|i| i.status), Some(BacklogStatus::Active));
        assert_eq!(backlog.get(2).map(|i| i.status), Some(BacklogStatus::Queued));

        let snap = format_backlog_snapshot(&backlog);
        assert!(snap.contains("#1 [done] fix parser"));
        assert!(snap.contains("#2 [active] add tests"));
        assert!(snap.contains("#3 [queued] update docs"));

        // Schema is static and carries backlog_updates in both navigator tools from turn 1.
        let schemas = navigate_tool_schema();
        assert_eq!(schemas.len(), 2);
        for t in &schemas {
            let ToolUnion::Custom(tool) = t else { continue };
            let schema_json = serde_json::to_value(&tool.input_schema).unwrap();
            assert!(schema_json.get("properties").and_then(|p| p.get("backlog_updates")).is_some());
            let req: Vec<&str> = schema_json
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            assert!(!req.contains(&"backlog_updates"));
        }
        let again = navigate_tool_schema();
        assert_eq!(
            serde_json::to_string(&schemas).ok(),
            serde_json::to_string(&again).ok()
        );

        // Parsing from NavDecision tool call and applying via apply_drained_decision.
        let out = LlmCallOutput {
            tool_calls: vec![json!({
                "name": "direct",
                "input": {
                    "phase": "implement",
                    "directive": "Focus on active item",
                    "backlog_updates": [{"id": 1, "status": "active"}, {"id": 2, "status": "done"}]
                }
            })],
            ..Default::default()
        };
        let (dec, _rec, _sn, _pc) = parse_nav_call_output(&out, "explore", false);
        assert_eq!(dec.backlog_updates.len(), 2);

        let mut inner = DriverInner {
            initialized: true,
            original_goal: "goal".into(),
            history: vec![LlmMessage::system("sys"), LlmMessage::user("goal")],
            phase_start: 2,
            current_phase: "explore".into(),
            last_directive: String::new(),
            last_driver_prose: String::new(),
            last_driver_actions: String::new(),
            pending_windows: Vec::new(),
            backlog: backlog.clone(),
            pending_issue_acks: Vec::new(),
            last_prompt_tokens: 0,
            current_task_order: Vec::new(),
        };
        inner.backlog.get_mut(0).map(|i| i.status = BacklogStatus::Queued);
        apply_drained_decision(&mut inner, &dec);
        assert_eq!(inner.backlog.get(0).map(|i| i.status), Some(BacklogStatus::Active));
        assert_eq!(inner.backlog.get(1).map(|i| i.status), Some(BacklogStatus::Done));

        // Backlog snapshot appears in navigator observations.
        inner.backlog = backlog;
        let obs = LlmAgent::build_navigator_obs(&inner, "preview", 10_000);
        assert!(obs.contains("Current backlog snapshot:"));
        assert!(obs.contains("#1 [done] fix parser"));
        assert!(obs.contains("#2 [active] add tests"));
    }

    #[test]
    fn test_reset_handoff_contains_backlog_and_summary_with_invariants() {
        let mut backlog = Vec::new();
        add_backlog_item(&mut backlog, "task one", "d1", "");
        add_backlog_item(&mut backlog, "task two", "d2", "");
        add_backlog_item(&mut backlog, "side bug", "d3", "");
        apply_backlog_updates(&mut backlog, &[
            (1, BacklogStatus::Done),
            (2, BacklogStatus::Active),
        ]);

        let handoff = build_reset_handoff_text(
            "Implement task two",
            "Recon summary: modules A and B share types; tests green for T1.",
            &backlog,
            &[],
            "Run cargo test --offline --lib; avoid dynamic tool schemas.",
            "### FRESH FILE work/src/lib.rs (exit 0)\nfn main() {}",
        );
        assert!(!handoff.contains("Ordered execution plan (from code recon):"));
        assert!(handoff.contains("Implement task two"));
        assert!(handoff.contains("Recon summary: modules A and B share types"));
        assert!(handoff.contains("Current backlog snapshot:"));
        assert!(handoff.contains("#1 [done] task one"));
        assert!(handoff.contains("#2 [active] task two"));
        assert!(handoff.contains("#3 [queued] side bug"));
        assert!(handoff.contains("Run cargo test --offline --lib"));
        assert!(handoff.contains("### FRESH FILE work/src/lib.rs"));

        let sys = LlmMessage::system("STATIC SYSTEM PROMPT");
        let init = LlmMessage::user("Original task: all 5 tasks in order");
        let prev = vec![
            sys.clone(),
            init.clone(),
            LlmMessage::assistant("old work"),
            LlmMessage::user("old results"),
        ];
        let (new_hist, phase_start) = build_reset_history(&prev, "Implement task two", &handoff);
        assert_eq!(phase_start, new_hist.len());
        assert_eq!(new_hist.len(), 3);
        assert!(new_hist.first().is_some_and(|m| m.role == sys.role && m.text == sys.text));
        assert!(new_hist.get(1).is_some_and(|m| m.role == init.role && m.text == init.text));
        assert_eq!(new_hist.last().map(|m| m.text.as_str()), Some(handoff.as_str()));
        assert!(new_hist.iter().all(|m| m.role != LlmRole::Assistant));
    }

    #[test]
    fn test_task_order_schema_parsing_and_persistence() {
        // Static schema in both navigator tools from turn 1, never required.
        let schemas = navigate_tool_schema();
        assert_eq!(schemas.len(), 2);
        for t in &schemas {
            let ToolUnion::Custom(tool) = t else {
                panic!("expected custom tool");
            };
            let v = serde_json::to_value(&tool.input_schema).unwrap_or(Value::Null);
            let props = v.get("properties");
            assert!(props.and_then(|p| p.get("task_order")).is_some());
            let items_type = props
                .and_then(|p| p.get("task_order"))
                .and_then(|to| to.get("items"))
                .and_then(|it| it.get("type"))
                .and_then(Value::as_str);
            assert_eq!(items_type, Some("string"));
            let required: Vec<&str> = v
                .get("required")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            assert!(!required.contains(&"task_order"));
        }
        assert_eq!(
            serde_json::to_string(&schemas).ok(),
            serde_json::to_string(&navigate_tool_schema()).ok()
        );

        // Parsing from JSON into NavDecision (filters non-strings and blanks).
        let out = LlmCallOutput {
            tool_calls: vec![json!({
                "name": "direct",
                "input": {
                    "phase": "explore",
                    "directive": "Recon findings: shared types in types.rs underpin parser and driver tasks; resolve foundation first.",
                    "reset_next_goal": "Task 1: shared types foundation",
                    "task_order": ["  #3 shared types ", "task one", "", 42, "task two"]
                }
            })],
            ..Default::default()
        };
        let (dec, _rec, _sn, _pc) = parse_nav_call_output(&out, "explore", false);
        assert_eq!(
            dec.task_order,
            vec![
                "#3 shared types".to_string(),
                "task one".to_string(),
                "task two".to_string()
            ]
        );

        // Missing or non-array task_order -> empty Vec.
        assert!(parse_task_order(&json!({})).is_empty());
        assert!(parse_task_order(&json!({"task_order": "one, two"})).is_empty());

        // apply_drained_decision updates current_task_order and reorders queued backlog.
        let mut backlog = Vec::new();
        add_backlog_item(&mut backlog, "task one", "d1", "");
        add_backlog_item(&mut backlog, "task two", "d2", "");
        add_backlog_item(&mut backlog, "shared types", "d3", "");
        let mut inner = DriverInner {
            initialized: true,
            original_goal: "goal".into(),
            history: vec![LlmMessage::system("sys"), LlmMessage::user("goal")],
            phase_start: 2,
            current_phase: "explore".into(),
            last_directive: String::new(),
            last_driver_prose: String::new(),
            last_driver_actions: String::new(),
            pending_windows: Vec::new(),
            backlog,
            pending_issue_acks: Vec::new(),
            last_prompt_tokens: 0,
            current_task_order: Vec::new(),
        };
        apply_drained_decision(&mut inner, &dec);
        assert_eq!(inner.current_task_order, dec.task_order);
        assert_eq!(
            inner.backlog.iter().map(|i| i.id).collect::<Vec<_>>(),
            vec![3, 1, 2]
        );

        // Observation exposes current_task_order and ordered plan.
        let obs = LlmAgent::build_navigator_obs(&inner, "preview", 10_000);
        assert!(obs.contains("Current task_order:"));
        assert!(obs.contains("#3 shared types -> task one -> task two"));
        assert!(obs.contains("Ordered execution plan (from code recon): 1. #3 shared types"));

        // Empty task_order in a later decision preserves previously stored order.
        let mut later = sample_nav_decision("later");
        later.task_order = Vec::new();
        apply_drained_decision(&mut inner, &later);
        assert_eq!(inner.current_task_order.len(), 3);
    }

    #[test]
    fn test_apply_task_order_matching_and_rules() {
        let make_backlog = || {
            let mut b = Vec::new();
            add_backlog_item(&mut b, "Alpha parser", "d", "");
            add_backlog_item(&mut b, "Beta lexer", "d", "");
            add_backlog_item(&mut b, "Gamma shared types", "d", "");
            add_backlog_item(&mut b, "Delta tests", "d", "");
            b
        };

        // Empty order leaves queue unchanged and returns current queued order.
        let mut b = make_backlog();
        let ids_before: Vec<usize> = b.iter().map(|i| i.id).collect();
        let q = apply_task_order(&mut b, &[]);
        assert_eq!(b.iter().map(|i| i.id).collect::<Vec<_>>(), ids_before);
        assert_eq!(q.len(), 4);
        assert!(q.first().is_some_and(|s| s.starts_with("#1 ")));

        // Numeric id strings ("3", "#4", "2") reorder queued items.
        let mut b = make_backlog();
        apply_task_order(
            &mut b,
            &["3".into(), "#4".into(), "2".into()],
        );
        assert_eq!(b.iter().map(|i| i.id).collect::<Vec<_>>(), vec![3, 4, 2, 1]);

        // Case-insensitive title substring matching + unmatched queued at end in prior relative order.
        let mut b = make_backlog();
        apply_task_order(
            &mut b,
            &["SHARED".into(), "beta".into(), "no-such-task".into()],
        );
        assert_eq!(b.iter().map(|i| i.id).collect::<Vec<_>>(), vec![3, 2, 1, 4]);

        // Active items stay first; Done items preserved; duplicate tokens don't duplicate items.
        let mut b = make_backlog();
        update_backlog_status(&mut b[..], 2, BacklogStatus::Active);
        update_backlog_status(&mut b[..], 1, BacklogStatus::Done);
        apply_task_order(&mut b, &["delta".into(), "#4".into(), "gamma".into()]);
        assert_eq!(b.iter().map(|i| i.id).collect::<Vec<_>>(), vec![2, 1, 4, 3]);
        assert_eq!(
            b.iter().map(|i| i.status).collect::<Vec<_>>(),
            vec![
                BacklogStatus::Active,
                BacklogStatus::Done,
                BacklogStatus::Queued,
                BacklogStatus::Queued,
            ]
        );
    }

    #[test]
    fn test_reset_handoff_includes_ordered_plan_when_non_empty() {
        let mut backlog = Vec::new();
        add_backlog_item(&mut backlog, "foundation", "d", "");
        add_backlog_item(&mut backlog, "feature", "d", "");
        apply_task_order(&mut backlog, &["2".into(), "1".into()]);

        let order = vec!["#2 feature".to_string(), "#1 foundation".to_string()];
        let handoff = build_reset_handoff_text(
            "#2 feature",
            "Code recon: feature module and foundation module interact via types.rs.",
            &backlog,
            &order,
            "Keep edits minimal",
            "carry body",
        );
        assert!(handoff.contains("Ordered execution plan (from code recon): 1. #2 feature 2. #1 foundation"));
        assert!(handoff.contains("Current backlog snapshot:"));
        assert!(handoff.contains("#2 [queued] feature"));
        assert!(handoff.contains("Code recon: feature module"));

        // Position check: ordered plan sits inside the handoff message body.
        let prev = vec![LlmMessage::system("s"), LlmMessage::user("orig goal")];
        let (hist, phase_start) = build_reset_history(&prev, "#2 feature", &handoff);
        assert_eq!(phase_start, hist.len());
        assert!(hist.get(2).is_some_and(|m| m.text.contains("Ordered execution plan (from code recon):")));
        assert_eq!(hist.get(1).map(|m| m.text.as_str()), Some("orig goal"));
    }

    #[test]
    fn test_navigator_prompt_has_multitask_recon_policy() {
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("Multi-ticket / multi-task sessions"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("Reconnaissance FIRST"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("SAME main driver"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("NO implementation edits"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("task_order"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("reset_next_goal"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("state_note"));
    }

    #[test]
    fn test_llm_agent_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<LlmAgent>();
    }
}
