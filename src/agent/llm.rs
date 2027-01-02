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
use std::collections::{HashMap, VecDeque};
use std::fmt::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

const MAX_RETRIES: usize = 3;
const MAX_WINDOW_CHARS: usize = 30_000;
const FINISH_REVIEW_TIMEOUT: Duration = Duration::from_secs(90);
const HARD_CONTEXT_GUARD_PCT: u64 = 75;
const MAX_BLOCKING_REPORTS_PER_STEP: usize = 2;

const DRIVER_SYSTEM_PROMPT: &str = "\
You are `tai`, a terminal coding agent. You run in a continuous multi-turn tool-calling loop with persistent history (your memory between turns is preserved automatically).
Act through the provided tools (`exec`, `watch`, `file`, `close`, `ask`, `write`, `edit`, `report_issue`, `task_complete`). Do NOT write markdown code blocks or heredocs for commands — call the tools directly. Brief prose before tool calls is fine.
Use `report_issue` (title, detail, optional severity, optional blocking) for problems: default `blocking: false` records an unrelated side issue into the task backlog without pausing work; `blocking: true` pauses your turn to get the navigator's decision synchronously. It is never executed as a shell command.

Rules:
1. No speculation: never describe results you have not seen in tool outputs. Tool results arrive in a following user message after commands execute.
2. Project workspace is symlinked at `work/` relative to your shell cwd. Use paths like `work/src/main.rs` for `file`, `write`, `edit` and `cd work && ...` for shell commands.
3. Parallelize independent work: issue multiple `exec` calls in the same response for independent checks (e.g. tests and linters).
4. You do NOT need to manage or `close` windows to save context — the navigator manages context and phase folding. `close` is optional cleanup only.
5. Steering-wheel ownership: YOU hold the steering wheel and own technical execution. A navigator watches and may send notes formatted as `[Navigator | phase: ...]` or `[Navigator review — finish not approved | phase: ...]`. Treat its notes as strategic recommendations about goals, priorities and acceptance criteria — NEVER as binding orders on which specific tool, command, regex or edit call to make. If a note prescribes a technically wrong command/regex, tells you to skip reading files, or contradicts what you actually see on disk, ignore its technique and do the technically correct thing (briefly note why in 1 short clause). Do not call `task_complete` again until review blockers are resolved.
6. Before calling `edit` on a path, ALWAYS verify current content by reading the file (or fresh diff/snippet you just saw this turn). Never edit blindly from memory or from a stale handoff snippet just because someone asked you not to read. Pass exact `search` text appearing once.
7. Call `task_complete` ONLY as a standalone response after verification results have been seen (never together with other commands or edits). Never mark complete with unverified claims or leftover test artifacts in the project.
8. Context resets are decided ONLY by the navigator — never decide on your own to wipe context or start from scratch because you feel confused. If you receive a `[Context reset requested by navigator]` message, the decision is final: do not run project commands, call `prepare_handoff` ONCE with non-empty `files` (paths like `work/src/...`) and small read-only `commands` plus terse `notes` on verified progress and pitfalls. Never answer with prose only and never intentionally choose an empty carry. Otherwise leave `prepare_handoff` unused.
9. Terse technical style: write explanations and `notes` as short keyword-dense fragments/bullets (exact paths, commands, flags, errors, ->), not full polished sentences. No politeness filler, no repeating instructions back. Keep prose before tool calls to <=1-2 short lines.
10. Messages starting with `[Navigator question` are socratic questions from a critic about rationale or alternatives, NOT orders. Answer briefly (verify against code/tests first if unsure), weigh any `Alternatives` (you may pick a different option of your own), then act as you judge technically best — if you reject a suggested alternative, explain why in 1 short clause.
11. Use `report_issue` with `blocking: true` ONLY when genuinely stuck or confused (file contents on disk contradict your memory of your own edits, repeated approaches keep failing, unclear strategic next step): call `report_issue` ALONE (no exec/edit/write in the same response) — the harness pauses your turn, asks the navigator synchronously and returns its decision to you inside the same step. Follow that decision; never respond to confusion by wiping context yourself or burning turns on git forensics or replaying session logs.
12. Implement in small compiling slices, never design a whole complex subsystem purely in thought: keep per-turn reasoning focused on the immediate next action (aim <150 words of thinking before a tool call), read fresh code and apply one small edit or run one check right away. Never emit turns that are only internal deliberation with no tool call.";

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
- Finish review rejection: driver requested finish without sufficient evidence or with possible leftover artifacts -> set `finish_approved: false` and state only which acceptance criteria remain unverified (driver chooses the exact commands to verify).
- Context hygiene / planning structure: context reset (`reset_next_goal`), `task_order` for multi-task execution after recon data is available, or `backlog` status updates.
- Blocking driver report (`## Driver BLOCKING report_issue` observation): driver is paused mid-turn waiting for your answer. Respond with `direct` (goal/approach category/criteria) or `ask_driver` or `reset_next_goal` (if clean reset genuinely needed) — NEVER a bare silent `continue_work` on a blocking report.
- Blocking handoff review (`BLOCKING HANDOFF REVIEW` observation): reset is already decided and driver gave empty/invalid carry. In `directive` name concisely which files/facts/criteria MUST be carried into handoff (or justify minimal carry) — never dictate shell scripts.

Multi-task / multi-ticket ordering policy (`task_order`):
- When the goal contains MULTIPLE tasks/subtasks, FIRST keep the driver in `explore` phase with NO implementation edits (use `direct` with `phase: \"explore\"` and a strategic `directive` asking the driver to inspect the codebase for ALL tasks — read relevant files, locate shared modules/dependencies and report concrete code findings per task; driver chooses its own tools/commands and you must never dictate specific tool calls, commands, regexes or search/replace strings, nor forbid file reads). Do NOT let the driver blindly implement tasks in prompt-listed order before recon.
- Once the driver has reported recon code findings for all tasks, derive `task_order` (ordered array of task labels or backlog IDs, first to last) grounded in real code dependencies and shared foundations rather than prompt order: group related edits, put shared foundations/data structures first. Pass `task_order` together with `reset_next_goal` set to the goal of the FIRST task in `task_order` (and include the ordered plan plus brief dependency rationale in `directive` / handoff summary) so the SAME main driver starts execution from a clean reset context in that chosen order. Never forbid the driver from reading fresh code before editing, and never push it to rush/skip verification.
- On later turns and resets, keep `state_note` tracking the current `task_order`, which ordered tasks are completed vs remaining, and pass `task_order` (or `reset_next_goal` for the next task in that order) to preserve the plan. Update `phase_chain_summary` occasionally to fold your own older observation spans. Otherwise use `continue_work` silently while the driver progresses reasonably within the current ordered task.

Phases meaning (milestones, not micro-instructions):
- `explore`: gather understanding — let driver read files and run baseline tests at its own pace; phase ends when key dependencies/structure are understood and driver has enough evidence to plan.
- `plan` / `implement`: driver owns implementation technique and step decomposition; you only track whether current milestone requirements are met and point out unaddressed requirements or scope drift.
- `verify`: milestone is verifying ALL task criteria (correct behavior, clean repo state, no stray artifacts). Verify criteria are stated by you; exact test commands are chosen by driver.

Context folding (`fold_summary`):
Use `fold_summary` ONLY to record an ALREADY completed, verified span — never push driver to close a phase just so you can fold. Format: dense facts (Summary, Evidence, Artifacts, Side effects, Open issues, Lessons), <=150 words.
For YOUR OWN observation history hygiene: observe `nav_context_tokens` / `nav_context_pct` in each observation — when `nav_context_pct` exceeds ~25% or completed phase chains accumulate, pass `phase_chain_summary` (structured tree of completed phases + global checklist + current `task_order` progress) so your older observation messages fold into one node. Do not leave your history growing indefinitely.

You have PERSISTENT STATE (`nav` history, earlier decisions, `state_note`): do not re-litigate settled facts or flip strategy without new evidence. `state_note` <=60 words tracks confirmed facts, verified criteria and open risks.

STYLE: ultra-terse technical shorthand — keyword-dense fragments, exact paths/flags (no command scripts), arrows `->`, short bullets. `question` <=50 words, `directive` <=50 words. When calling finish review, `finish_approved` boolean decides; on rejection put remaining unverified criteria in `directive` (or leave short fallback)." ;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BacklogStatus {
    Queued,
    Active,
    Done,
}

#[allow(dead_code)]
impl BacklogStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Active => "active",
            Self::Done => "done",
        }
    }

    #[must_use]
    fn from_str_opt(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "queued" | "queue" | "pending" => Some(Self::Queued),
            "active" | "in_progress" | "in-progress" => Some(Self::Active),
            "done" | "complete" | "completed" => Some(Self::Done),
            _ => None,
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

/// Appends a new `Queued` backlog item with monotonically increasing ID (starting at 1).
/// Returns the assigned ID.
#[must_use]
fn add_backlog_item(items: &mut Vec<BacklogItem>, title: &str, detail: &str) -> usize {
    let next_id = items.iter().map(|i| i.id).max().unwrap_or(0).saturating_add(1);
    items.push(BacklogItem {
        id: next_id,
        title: title.trim().to_string(),
        detail: detail.trim().to_string(),
        status: BacklogStatus::Queued,
    });
    next_id
}

#[allow(dead_code)]
#[must_use]
fn update_backlog_status(items: &mut [BacklogItem], id: usize, status: BacklogStatus) -> bool {
    if let Some(item) = items.iter_mut().find(|i| i.id == id) {
        item.status = status;
        true
    } else {
        false
    }
}

#[must_use]
fn issue_ack_text(id: usize) -> String {
    format!("Issue #{id} recorded in navigator backlog — continue your current task")
}

/// Records all `report_issue` tool calls into `backlog` and returns acknowledgement strings.
/// Never produces `ParsedBlock`s.
#[must_use]
fn process_report_issue_calls(tool_calls: &[Value], backlog: &mut Vec<BacklogItem>) -> Vec<String> {
    let mut acks = Vec::new();
    for call in tool_calls {
        if call.get("name").and_then(Value::as_str) != Some("report_issue") {
            continue;
        }
        let input = call.get("input").cloned().unwrap_or(Value::Null);
        if input.get("blocking").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let title = str_field(&input, "title");
        let detail = str_field(&input, "detail");
        let severity = str_field(&input, "severity");
        let detail_with_sev = if severity.trim().is_empty() {
            detail
        } else {
            format!("{} (severity: {})", detail, severity.trim())
        };
        let id = add_backlog_item(backlog, &title, &detail_with_sev);
        acks.push(issue_ack_text(id));
    }
    acks
}

/// Возвращает форматированные тексты только БЛОКИРУЮЩИХ `report_issue` вызовов (их не кладут в бэклог).
#[must_use]
fn extract_blocking_issue_reports(tool_calls: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for call in tool_calls {
        if call.get("name").and_then(Value::as_str) != Some("report_issue") {
            continue;
        }
        let input = call.get("input").cloned().unwrap_or(Value::Null);
        if !input.get("blocking").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let title = str_field(&input, "title");
        let detail = str_field(&input, "detail");
        let severity = str_field(&input, "severity");
        out.push(format!(
            "Title: {title}\nSeverity: {}\nDetail:\n{detail}",
            if severity.trim().is_empty() { "unspecified" } else { severity.trim() }
        ));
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

#[must_use]
fn format_nav_self_stats(last_nav_tokens: u64, max_nav_tokens: u64, nav_hist_msgs: usize) -> String {
    if last_nav_tokens == 0 {
        return format!(
            "- Navigator own context: nav_context_tokens=0 (before first nav call), nav_max_context_tokens={max_nav_tokens}, nav_context_pct=0%, nav_history_messages={nav_hist_msgs}. Manage your own context with phase_chain_summary when spans complete."
        );
    }
    let pct = compute_context_pct(last_nav_tokens, max_nav_tokens);
    format!(
        "- Navigator own context: nav_context_tokens={last_nav_tokens} (real last nav prompt), nav_max_context_tokens={max_nav_tokens}, nav_context_pct={pct}%, nav_history_messages={nav_hist_msgs}. When nav_context_pct grows above ~25% or completed phase chains accumulate, include `phase_chain_summary` to fold your own older observations."
    )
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

/// Merges pending acknowledgements into the next `user` message text and clears them.
#[must_use]
fn drain_acks_into_message(base: &str, pending_acks: &mut Vec<String>) -> String {
    if pending_acks.is_empty() {
        return base.to_string();
    }
    let block = pending_acks.join("\n");
    pending_acks.clear();
    if base.trim().is_empty() {
        block
    } else {
        format!("{block}\n\n{base}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BacklogStatusUpdate {
    id: usize,
    status: BacklogStatus,
}

/// Formats a compact task backlog snapshot (`#1 [done] title` lines) for observations and handoffs.
#[must_use]
fn format_backlog_snapshot(items: &[BacklogItem]) -> String {
    if items.is_empty() {
        return "Backlog: (empty — no recorded issues or subtasks)".to_string();
    }
    let mut out = String::from("Backlog items (#id [status] title):");
    for item in items {
        let _ = writeln!(out, "\n#{} [{}] {}", item.id, item.status.as_str(), item.title);
    }
    out
}

fn backlog_updates_schema() -> Value {
    json!({
        "type": "array",
        "description": "Optional task backlog status updates from the backlog snapshot (id, status).",
        "items": {
            "type": "object",
            "properties": {
                "id": {"type": "integer", "description": "Backlog item numeric ID (e.g. 1 for #1)."},
                "status": {"type": "string", "enum": ["queued", "active", "done"]}
            },
            "required": ["id", "status"]
        }
    })
}

/// Parses `backlog_updates` from a navigator tool input object. Ignores malformed entries
/// (non-positive/missing id or unknown status).
#[must_use]
fn parse_backlog_updates(input: &Value) -> Vec<BacklogStatusUpdate> {
    let Some(arr) = input.get("backlog_updates").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in arr {
        let Some(raw_id) = entry.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let Ok(id) = usize::try_from(raw_id) else {
            continue;
        };
        if id == 0 {
            continue;
        }
        let status_raw = entry.get("status").and_then(Value::as_str).unwrap_or("");
        if let Some(status) = BacklogStatus::from_str_opt(status_raw) {
            out.push(BacklogStatusUpdate { id, status });
        }
    }
    out
}

/// Applies navigator status updates to matching backlog items; returns number of items updated.
#[must_use]
fn apply_backlog_updates(items: &mut [BacklogItem], updates: &[BacklogStatusUpdate]) -> usize {
    let mut applied = 0;
    for u in updates {
        if update_backlog_status(items, u.id, u.status) {
            applied += 1;
        }
    }
    applied
}

fn task_order_schema() -> Value {
    json!({
        "type": "array",
        "description": "Optional ordered list of task identifiers / backlog IDs (e.g. '2', '#1') or short task labels in exact recommended execution order (first to last), derived from code recon dependencies. Leave empty to keep current order.",
        "items": {"type": "string"}
    })
}

/// Parses optional `task_order` string array from a navigator tool input JSON value.
/// Trims entries, skips empty/non-string values, preserves given order.
#[must_use]
fn parse_task_order(input: &Value) -> Vec<String> {
    let Some(arr) = input.get("task_order").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Matches one `order` entry against a backlog item:
/// numeric strings (`"1"`, `"#1"`) match exact `id`; otherwise case-insensitive title substring.
fn backlog_item_matches_token(item: &BacklogItem, raw_token: &str) -> bool {
    let token = raw_token.trim();
    if token.is_empty() {
        return false;
    }
    let numeric_part = token.strip_prefix('#').unwrap_or(token).trim();
    if !numeric_part.is_empty()
        && numeric_part.chars().all(|c| c.is_ascii_digit())
        && let Ok(id) = numeric_part.parse::<usize>()
        && id != 0
    {
        return item.id == id;
    }
    let needle = token.to_lowercase();
    !needle.is_empty() && item.title.to_lowercase().contains(&needle)
}

/// Reorders `backlog` items deterministically according to `order`.
/// Matching: pure numeric tokens (`"1"`) or `#`-prefixed numeric tokens (`"#1"`) match exact
/// `item.id` (so `"1"` never substring-matches `"Task 10"`); other tokens match case-insensitive
/// substrings of `item.title`. First matching token wins and each item is placed at most once.
/// Rule for resulting vector order:
/// - `Active` items stay first, in their existing relative order (even if listed later in `order`).
/// - `Done` items follow `Active` items (completed work stays visible but is never re-queued).
/// - Matched `Queued` items follow in the exact sequence given by `order`.
/// - Unmatched `Queued` items go last, preserving their previous relative order.
///
/// An empty (or all-blank) `order` leaves `backlog` completely unchanged.
/// Returns the resulting ordered list of `Queued` item labels (`"#id title"`).
#[must_use]
fn apply_task_order(backlog: &mut Vec<BacklogItem>, order: &[String]) -> Vec<String> {
    if order.iter().all(|t| t.trim().is_empty()) {
        return backlog
            .iter()
            .filter(|i| i.status == BacklogStatus::Queued)
            .map(|i| format!("#{} {}", i.id, i.title))
            .collect();
    }

    let queued: Vec<BacklogItem> = backlog
        .iter()
        .filter(|i| i.status == BacklogStatus::Queued)
        .cloned()
        .collect();
    let mut used = vec![false; queued.len()];
    let mut ordered_queued: Vec<BacklogItem> = Vec::with_capacity(queued.len());

    for token in order {
        for (idx, item) in queued.iter().enumerate() {
            if used.get(idx).copied().unwrap_or(true) {
                continue;
            }
            if backlog_item_matches_token(item, token) {
                if let Some(slot) = used.get_mut(idx) {
                    *slot = true;
                }
                ordered_queued.push(item.clone());
                break;
            }
        }
    }
    for (idx, item) in queued.into_iter().enumerate() {
        if !used.get(idx).copied().unwrap_or(true) {
            ordered_queued.push(item);
        }
    }

    let mut rebuilt: Vec<BacklogItem> = Vec::with_capacity(backlog.len());
    // Active items stay first; Done items kept ahead of pending queue (never executed).
    for status in [BacklogStatus::Active, BacklogStatus::Done] {
        rebuilt.extend(backlog.iter().filter(|i| i.status == status).cloned());
    }
    rebuilt.extend(ordered_queued);
    *backlog = rebuilt;

    backlog
        .iter()
        .filter(|i| i.status == BacklogStatus::Queued)
        .map(|i| format!("#{} {}", i.id, i.title))
        .collect()
}

/// Updates persistent `current_task_order` in driver state from a non-empty `order`.
/// Empty (or all-blank) `order` preserves the existing `current_task_order` across turns.
/// Returns `true` when `current_task_order` was updated.
#[must_use]
fn update_current_task_order(current: &mut Vec<String>, order: &[String]) -> bool {
    let cleaned: Vec<String> = order
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if cleaned.is_empty() {
        return false;
    }
    *current = cleaned;
    true
}

/// Formats the explicit ordered execution plan block for reset handoffs (empty when no plan).
#[must_use]
fn format_ordered_plan_block(current_task_order: &[String]) -> String {
    let items: Vec<&String> = current_task_order
        .iter()
        .filter(|s| !s.trim().is_empty())
        .collect();
    if items.is_empty() {
        return String::new();
    }
    let mut out = String::from("Ordered execution plan (from code recon):");
    for (idx, item) in items.iter().enumerate() {
        let _ = write!(out, "\n{}. {}", idx + 1, item.trim());
    }
    out
}

/// Builds the clean post-reset handoff `user` message text (pure helper, no I/O).
#[must_use]
fn build_reset_handoff_text(
    next_goal: &str,
    nav_summary: &str,
    backlog_snapshot: &str,
    driver_notes: &str,
    carry_body: &str,
    current_task_order: &[String],
) -> String {
    let plan_block = format_ordered_plan_block(current_task_order);
    let plan_section = if plan_block.is_empty() {
        String::new()
    } else {
        format!("\n\n{plan_block}")
    };
    format!(
        "[Context reset — clean handoff to next task/phase]\nNext task:\n{next_goal}\n\nNavigator handoff summary:\n{nav_summary}{plan_section}\n\nCurrent backlog snapshot:\n{backlog_snapshot}\n\nYour own notes from previous context:\n{driver_notes}\n\nFreshly read carried files and command outputs:\n{carry_body}"
    )
}

const DEFAULT_DRIVER_MAX_TOKENS: u64 = 262_144;

#[allow(clippy::struct_field_names)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct LlmUsage {
    input_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    output_tokens: i64,
}

#[must_use]
fn last_prompt_tokens_from_usage(usage: LlmUsage) -> u64 {
    let sum = usage
        .input_tokens
        .saturating_add(usage.cache_read_input_tokens)
        .max(0);
    u64::try_from(sum).unwrap_or(0)
}

#[must_use]
fn resolve_driver_context_tokens(last_prompt_tokens: u64, est_tokens: u64) -> u64 {
    if last_prompt_tokens > 0 {
        last_prompt_tokens
    } else {
        est_tokens
    }
}

/// Hard context guard triggers at >= 75% of the configured real prompt-token limit.
#[must_use]
fn needs_hard_context_guard(last_prompt_tokens: u64, max_context_tokens: u64) -> bool {
    if last_prompt_tokens == 0 || max_context_tokens == 0 {
        return false;
    }
    u128::from(last_prompt_tokens) * 100
        >= u128::from(max_context_tokens) * u128::from(HARD_CONTEXT_GUARD_PCT)
}

#[must_use]
fn compute_context_pct(tokens: u64, max_tokens: u64) -> u64 {
    if max_tokens == 0 {
        return 0;
    }
    let pct = (u128::from(tokens) * 100) / u128::from(max_tokens);
    u64::try_from(pct).unwrap_or(u64::MAX)
}

#[must_use]
fn parse_max_context_tokens(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_DRIVER_MAX_TOKENS)
}

struct LlmCallOutput {
    text: String,
    reasoning: String,
    tool_calls: Vec<Value>,
    usage: LlmUsage,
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
    pending_acks: Vec<String>,
    last_call_receipt: String,
    last_prompt_tokens: u64,
    current_task_order: Vec<String>,
}

struct NavInner {
    initialized: bool,
    steps: usize,
    history: Vec<LlmMessage>,
    last_prompt_tokens: u64,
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
    nav_inner: Arc<Mutex<NavInner>>,
    backlog: Arc<Mutex<Vec<BacklogItem>>>,
    max_context_tokens: u64,
    nav_max_context_tokens: u64,
    nav_worker: OnceLock<NavWorkerHandle>,
    consecutive_finish_timeouts: AtomicU32,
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
            "Report a problem (never a shell command). Default blocking=false: record side issue into navigator backlog and get ack next turn without pausing. blocking=true: pause your turn and synchronously get navigator's decision in this same step (call ALONE, no shell/edit tools).",
            json!({
                "title": {"type": "string", "description": "Short summary of the issue."},
                "detail": {"type": "string", "description": "Details/evidence of the issue, what happened and what you already tried."},
                "severity": {"type": "string", "description": "Optional severity, e.g. low, medium, high."},
                "blocking": {"type": "boolean", "description": "false (default): non-blocking backlog entry + next-turn ack. true: synchronous blocking navigator decision returned inside this same step."}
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
                "phase_chain_summary": {"type": "string", "description": "Optional: fold YOUR OWN past observation history of completed phase chains into a compact structured tree of completed phases + global checklist. Latest turns stay raw."},
                "backlog_updates": backlog_updates_schema(),
                "task_order": task_order_schema()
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
                "backlog_updates": backlog_updates_schema(),
                "task_order": task_order_schema()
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
                "fold_summary": {"type": "string", "description": "Optional structured fold result for an ALREADY completed verified span."},
                "backlog_updates": backlog_updates_schema(),
                "task_order": task_order_schema()
            }),
            &["question"],
        ),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NavDecision {
    intervened: bool,
    phase: String,
    directive: String,
    ask_question: String,
    ask_options: Vec<String>,
    fold_summary: String,
    finish_approved: bool,
    reset_next_goal: String,
    backlog_updates: Vec<BacklogStatusUpdate>,
    task_order: Vec<String>,
}

#[derive(Debug, Clone)]
struct NavJobRequest {
    obs: String,
    original_goal: String,
    current_phase: String,
    finish_mode: bool,
    report_mode: bool,
}

struct NavJob {
    req: NavJobRequest,
    reply: Option<oneshot::Sender<NavDecision>>,
}

/// Shared mailbox between `LlmAgent::step` (driver thread) and the single spawned navigator worker.
/// - Driver -> worker: single coalescing slot (`pending`); newer unconsumed normal observations
///   overwrite older ones so the worker always processes the latest driver state with zero backlog lag.
/// - Worker -> driver: FIFO queue (`decisions`) of completed normal `NavDecision`s, drained
///   non-blockingly by `step()`. Finish reviews bypass this queue via dedicated `oneshot` reply.
/// - Wakeups: `Notify::notify_one()` stores a permit when no one is waiting, so `notified()`
///   never misses a wakeup and never busy-loops.
struct NavMailbox {
    /// Coalescing slot for normal observations (latest unconsumed wins).
    pending: Mutex<Option<NavJob>>,
    /// Priority slot for finish reviews so they never wait behind normal observations.
    finish_pending: Mutex<Option<NavJob>>,
    decisions: Mutex<VecDeque<NavDecision>>,
    notify: tokio::sync::Notify,
    close_notify: tokio::sync::Notify,
    closed: AtomicBool,
}

impl NavMailbox {
    fn new() -> Self {
        Self {
            pending: Mutex::new(None),
            finish_pending: Mutex::new(None),
            decisions: Mutex::new(VecDeque::new()),
            notify: tokio::sync::Notify::new(),
            close_notify: tokio::sync::Notify::new(),
            closed: AtomicBool::new(false),
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Marks mailbox closed and wakes worker (both idle sleep and any in-flight job).
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Ok(mut slot) = self.pending.lock() {
            slot.take();
        }
        if let Ok(mut slot) = self.finish_pending.lock() {
            slot.take();
        }
        self.close_notify.notify_waiters();
        self.notify.notify_waiters();
        self.notify.notify_one();
    }

    /// Resolves once `close()` is called. Registers interest before re-checking `closed`
    /// so a concurrent `close()` cannot be missed.
    async fn wait_closed(&self) {
        if self.is_closed() {
            return;
        }
        let notified = self.close_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_closed() {
            return;
        }
        notified.await;
    }

    /// Submits a normal observation into the coalescing slot.
    /// Returns `true` when it replaced an older unconsumed observation.
    fn submit_observation(&self, req: NavJobRequest) -> bool {
        if self.is_closed() {
            return false;
        }
        let mut replaced = false;
        if let Ok(mut slot) = self.pending.lock() {
            replaced = slot.is_some();
            *slot = Some(NavJob { req, reply: None });
        }
        self.notify.notify_one();
        replaced
    }

    /// Submits a finish review job with a dedicated `oneshot` reply channel into the priority
    /// finish slot. Any superseded finish sender is dropped (receiver resolves immediately).
    fn submit_finish_review(&self, mut req: NavJobRequest) -> oneshot::Receiver<NavDecision> {
        req.finish_mode = true;
        self.submit_priority(req)
    }

    /// Priority slot with dedicated `oneshot` reply for arbitrary synchronous jobs
    /// (finish reviews, blocking `report_issue` consultations, handoff reviews).
    fn submit_priority(&self, req: NavJobRequest) -> oneshot::Receiver<NavDecision> {
        let (tx, rx) = oneshot::channel();
        if let Ok(mut slot) = self.finish_pending.lock() {
            *slot = Some(NavJob { req, reply: Some(tx) });
        } else {
            drop(tx);
        }
        self.notify.notify_one();
        rx
    }

    fn has_pending_job(&self) -> bool {
        let normal = self.pending.lock().map(|s| s.is_some()).unwrap_or(false);
        let fin = self.finish_pending.lock().map(|s| s.is_some()).unwrap_or(false);
        normal || fin
    }

    fn take_job(&self) -> Option<NavJob> {
        if self.is_closed() {
            return None;
        }
        if let Ok(mut slot) = self.finish_pending.lock()
            && let Some(job) = slot.take()
        {
            return Some(job);
        }
        self.pending.lock().ok().and_then(|mut slot| slot.take())
    }

    fn push_decision(&self, dec: NavDecision) {
        if let Ok(mut q) = self.decisions.lock() {
            q.push_back(dec);
        }
    }

    fn drain_decisions(&self) -> Vec<NavDecision> {
        let mut out = Vec::new();
        if let Ok(mut q) = self.decisions.lock() {
            out.extend(q.drain(..));
        }
        out
    }
}

/// Applies ready normal `NavDecision`s synchronously to driver state.
/// ONLY called from `step()` at turn boundaries — never from the background worker.
fn apply_nav_decisions_to_driver(inner: &mut DriverInner, decisions: &[NavDecision]) {
    for dec in decisions {
        if !dec.reset_next_goal.trim().is_empty() {
            continue;
        }
        let old_start = inner.phase_start;
        inner.phase_start = apply_fold(&mut inner.history, old_start, &dec.fold_summary);
        if !dec.phase.is_empty() {
            inner.current_phase = dec.phase.clone();
        }
        if !dec.ask_question.trim().is_empty() {
            inner.last_directive = format!(
                "Answered navigator question: {}",
                truncate_chars(&dec.ask_question, 120)
            );
            inner.history.push(LlmMessage::user(format_navigator_question(
                &dec.ask_question,
                &dec.ask_options,
            )));
        } else if dec.intervened && !dec.directive.trim().is_empty() {
            inner.last_directive = dec.directive.clone();
            let cur_phase = inner.current_phase.clone();
            inner.history.push(LlmMessage::user(format!(
                "[Navigator | phase: {cur_phase}]\n{}",
                dec.directive
            )));
        }
    }
}

/// Single background worker loop. Sleeps on `Notify` when idle (zero busy-loop), coalesces
/// pending normal observations via `take_job()` on `NavMailbox`, exits cleanly on `close()`.
async fn run_nav_worker_loop<F, Fut>(mailbox: Arc<NavMailbox>, mut process: F)
where
    F: FnMut(NavJobRequest) -> Fut,
    Fut: std::future::Future<Output = NavDecision>,
{
    while !mailbox.is_closed() {
        if let Some(job) = mailbox.take_job() {
            let finish_mode = job.req.finish_mode;
            let dec = tokio::select! {
                biased;
                () = mailbox.wait_closed() => break,
                d = process(job.req) => d,
            };
            if mailbox.is_closed() {
                break;
            }
            if let Some(reply) = job.reply {
                let _ = reply.send(dec);
            } else if !finish_mode {
                mailbox.push_decision(dec);
            }
            continue;
        }
        // Register interest BEFORE re-checking state to avoid missing a wakeup between
        // `take_job()` returning None and awaiting `notified()`.
        let notified = mailbox.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if mailbox.is_closed() {
            break;
        }
        let has_pending = mailbox.has_pending_job();
        if has_pending {
            continue;
        }
        tokio::select! {
            biased;
            () = mailbox.wait_closed() => break,
            () = notified => {}
        }
    }
}

struct NavWorkerHandle {
    mailbox: Arc<NavMailbox>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for NavWorkerHandle {
    fn drop(&mut self) {
        self.mailbox.close();
        if let Ok(mut guard) = self.join.lock()
            && let Some(h) = guard.take()
        {
            h.abort();
        }
    }
}

async fn bounded_finish_wait<F>(fut: F, timeout_dur: Duration) -> Option<NavDecision>
where
    F: std::future::Future<Output = Result<NavDecision, oneshot::error::RecvError>>,
{
    tokio::time::timeout(timeout_dur, fut).await.ok()?.ok()
}

/// Documented timeout fallback policy (never hangs forever, never silently approves unverified work on first failure):
/// - 1st consecutive timeout: REJECT once with actionable note so driver re-verifies and can request review again.
/// - 2nd consecutive timeout (navigator still unreachable): APPROVE on timeout so a stalled navigator cannot deadlock completion.
#[must_use]
fn finish_timeout_decision(consecutive_timeouts: u32, timeout_dur: Duration) -> NavDecision {
    let approve = consecutive_timeouts >= 2;
    let secs = timeout_dur.as_secs();
    if approve {
        info!(
            "finish review timed out after {secs}s (consecutive timeout #{consecutive_timeouts}) — fallback policy: approve on repeated timeout"
        );
        NavDecision {
            intervened: false,
            phase: "verify".to_string(),
            directive: String::new(),
            ask_question: String::new(),
            ask_options: Vec::new(),
            fold_summary: String::new(),
            finish_approved: true,
            reset_next_goal: String::new(),
            backlog_updates: Vec::new(),
            task_order: Vec::new(),
        }
    } else {
        info!(
            "finish review timed out after {secs}s — fallback policy: reject once and ask driver to confirm verification"
        );
        NavDecision {
            intervened: true,
            phase: "verify".to_string(),
            directive: format!(
                "Navigator finish review timed out after {secs}s (fallback: reject once). Confirm verification commands and clean workspace state are in recent outputs, then request task_complete again (a repeated timeout falls back to approve)."
            ),
            ask_question: String::new(),
            ask_options: Vec::new(),
            fold_summary: String::new(),
            finish_approved: false,
            reset_next_goal: String::new(),
            backlog_updates: Vec::new(),
            task_order: Vec::new(),
        }
    }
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

/// Factual user-side receipt of what native tools the driver called on the previous turn.
/// Placed in the NEXT user message (never assistant role) so the model does not imitate a text call syntax.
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

/// Pre-check only `EditCommand` parse status. `search` matching/uniqueness is checked by core
/// against FRESH disk content in `apply_response` (never stale window `outputs`).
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
                phase_start: 0,
                current_phase: "explore".into(),
                last_directive: String::new(),
                last_driver_prose: String::new(),
                last_driver_actions: String::new(),
                pending_windows: Vec::new(),
                pending_acks: Vec::new(),
                last_call_receipt: String::new(),
                last_prompt_tokens: 0,
                current_task_order: Vec::new(),
            }),
            nav_inner: Arc::new(Mutex::new(NavInner {
                initialized: false,
                steps: 0,
                history: Vec::new(),
                last_prompt_tokens: 0,
                last_state_note: String::new(),
                ask_streak: 0,
            })),
            backlog: Arc::new(Mutex::new(Vec::new())),
            max_context_tokens: parse_max_context_tokens(std::env::var("TAI_DRIVER_MAX_TOKENS").ok().as_deref()),
            nav_max_context_tokens: parse_max_context_tokens(std::env::var("TAI_NAV_MAX_TOKENS").ok().as_deref()),
            nav_worker: OnceLock::new(),
            consecutive_finish_timeouts: AtomicU32::new(0),
        })
    }

    fn apply_task_order_to_driver(&self, order: &[String]) {
        let non_empty: Vec<String> = order
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if non_empty.is_empty() {
            return;
        }
        if let Ok(mut items) = self.backlog.lock() {
            let _ = apply_task_order(&mut items, &non_empty);
        } else {
            warn!("backlog lock poisoned; ordering current_task_order recorded without backlog reorder");
        }
        if let Ok(mut inner) = self.inner.lock() {
            if update_current_task_order(&mut inner.current_task_order, &non_empty) {
                info!("navigator task_order applied ({} items): {}", non_empty.len(), non_empty.join(" -> "));
            }
        } else {
            warn!("driver state lock poisoned; dropping current_task_order update");
        }
    }

    fn apply_navigator_backlog_updates(&self, updates: &[BacklogStatusUpdate]) {
        if updates.is_empty() {
            return;
        }
        if let Ok(mut items) = self.backlog.lock() {
            let n = apply_backlog_updates(&mut items, updates);
            if n > 0 {
                info!("navigator backlog_updates applied: {n} item statuses updated");
            }
        } else {
            warn!("backlog lock poisoned; dropping navigator backlog_updates");
        }
    }

    fn record_issue_calls_into_backlog(&self, tool_calls: &[Value]) {
        if !tool_calls.iter().any(|c| c.get("name").and_then(Value::as_str) == Some("report_issue")) {
            return;
        }
        let acks = if let Ok(mut items) = self.backlog.lock() {
            process_report_issue_calls(tool_calls, &mut items)
        } else {
            warn!("backlog lock poisoned; dropping report_issue entries");
            Vec::new()
        };
        if acks.is_empty() {
            return;
        }
        if let Ok(mut inner) = self.inner.lock() {
            inner.pending_acks.extend(acks);
        } else {
            warn!("driver state lock poisoned; dropping report_issue acks");
        }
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

    fn build_navigator_obs(
        inner: &DriverInner,
        nav_preview: &str,
        max_context_tokens: u64,
        backlog: &[BacklogItem],
        ask_streak: usize,
    ) -> String {
        let est_tokens = u64::try_from(
            inner.history.iter().map(|m| m.text.len()).sum::<usize>() / 4,
        )
        .unwrap_or(0);
        let tokens = resolve_driver_context_tokens(inner.last_prompt_tokens, est_tokens);
        let pct = compute_context_pct(tokens, max_context_tokens);
        let source = if inner.last_prompt_tokens > 0 { "real" } else { "est" };
        let span_msgs = inner.history.len().saturating_sub(inner.phase_start);
        format!(
            "- Current phase in tracker: {}\n- Current task_order: {}\n- {}\n- Driver's latest reasoning/prose:\n{}\n- Driver's latest tool calls:\n{}\n- Latest tool results (previews):\n{}\n- Driver context: driver_context_tokens={} ({}) driver_max_context_tokens={} context_pct={}% ({} history messages, unfolded phase span {} messages).\n- Consecutive ask_driver streak: {ask_streak} (max 3 on same issue).\nCall `continue_work`, `ask_driver` or `direct` tool now; optional `backlog_updates` sets backlog item statuses (queued/active/done) and optional `task_order` sets multi-task execution order after recon.",
            inner.current_phase,
            if inner.current_task_order.is_empty() { "(not set)".to_string() } else { inner.current_task_order.join(" -> ") },
            format_backlog_snapshot(backlog),
            truncate_chars(&inner.last_driver_prose, 1_800),
            truncate_chars(&inner.last_driver_actions, 2_000),
            truncate_chars(nav_preview, 4_000),
            tokens,
            source,
            max_context_tokens,
            pct,
            inner.history.len(),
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
        call_llm_with_client(&self.client, self.tui, model, messages, tools, max_tokens, tool_choice).await
    }

    /// Lazily spawns the single background navigator worker (`'static`, owns its state via
    /// `NavWorkerRuntime` + cloned `Client`). Subsequent calls reuse the same worker.
    fn ensure_nav_worker(&self) -> Arc<NavMailbox> {
        let handle = self.nav_worker.get_or_init(|| {
            let mailbox = Arc::new(NavMailbox::new());
            let runtime = Arc::new(NavWorkerRuntime {
                client: self.client.clone(),
                model: self.navigator_model.clone(),
                max_tokens: self.nav_max_tokens,
                tui: self.tui,
                nav_inner: Arc::clone(&self.nav_inner),
            });
            let worker_mailbox = Arc::clone(&mailbox);
            let join = tokio::spawn(async move {
                run_nav_worker_loop(worker_mailbox, move |req| {
                    let rt = Arc::clone(&runtime);
                    async move { rt.run_job(req).await }
                })
                .await;
            });
            NavWorkerHandle {
                mailbox: Arc::clone(&mailbox),
                join: Mutex::new(Some(join)),
            }
        });
        Arc::clone(&handle.mailbox)
    }

    /// Synchronous bounded wait for finish review verdict with documented fallback policy
    /// (see `finish_timeout_decision`: 1st timeout rejects once, 2nd consecutive timeout approves).
    async fn request_finish_review(&self, req: NavJobRequest, timeout_dur: Duration) -> NavDecision {
        let mailbox = self.ensure_nav_worker();
        let rx = mailbox.submit_finish_review(req);
        if let Some(dec) = bounded_finish_wait(rx, timeout_dur).await {
            self.consecutive_finish_timeouts.store(0, Ordering::Relaxed);
            dec
        } else {
            let n = self.consecutive_finish_timeouts.fetch_add(1, Ordering::Relaxed) + 1;
            finish_timeout_decision(n, timeout_dur)
        }
    }

    /// Bounded synchronous priority consultation with the background navigator worker
    /// (used for blocking `report_issue` and empty-handoff review; never uses finish timeout policy).
    async fn request_priority_nav(&self, req: NavJobRequest, timeout_dur: Duration) -> Option<NavDecision> {
        let mailbox = self.ensure_nav_worker();
        let rx = mailbox.submit_priority(req);
        bounded_finish_wait(rx, timeout_dur).await
    }

    /// Main driver LLM call with inline circuit-breaker for thinking-only max_tokens truncations.
    /// Empty (0 text, 0 tool_calls) responses are NEVER pushed into persistent driver history —
    /// instead a bounded retry with ToolChoice::any() forces one native tool call in the same step.
    async fn call_driver_with_recovery(&self, messages: &[LlmMessage]) -> Result<LlmCallOutput, AgentError> {
        let mut out = self.call_llm(&self.model, messages, tools_schema(), self.max_tokens, None).await?;
        let mut attempts = 0usize;
        while out.tool_calls.is_empty() && out.text.trim().is_empty() && attempts < 3 {
            attempts += 1;
            warn!(
                "driver empty thinking-only response (max_tokens cut) — inline forced-tool recovery attempt {attempts}/3"
            );
            let mut rmsgs = messages.to_vec();
            rmsgs.push(LlmMessage::user(
                "Harness recovery: your previous response hit max_tokens inside internal reasoning and emitted NO text and NO tool calls. Do NOT re-plan the whole subsystem in thought. Keep any reasoning under 80 words and emit ONE small concrete native tool call right now (read a relevant file or apply the smallest next edit).".to_string(),
            ));
            match self
                .call_llm(&self.model, &rmsgs, tools_schema(), self.max_tokens, Some(ToolChoice::any()))
                .await
            {
                Ok(ro) => out = ro,
                Err(e) => {
                    warn!("inline recovery LLM call failed: {e}");
                    break;
                }
            }
        }
        if attempts > 0 {
            info!(
                "driver empty-response inline recovery finished after {attempts} attempt(s), recovered_tool_calls={}",
                out.tool_calls.len()
            );
        }
        Ok(out)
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

    #[allow(clippy::too_many_arguments)]
    async fn prepare_driver_reset(
        &self,
        prev_history: &[LlmMessage],
        next_goal: &str,
        nav_summary: &str,
        backlog_snapshot: &str,
        current_task_order: &[String],
        original_goal: &str,
        state: &State,
    ) -> Vec<LlmMessage> {
        let plan_block = format_ordered_plan_block(current_task_order);
        let plan_note = if plan_block.is_empty() {
            String::new()
        } else {
            format!("\n\n{plan_block}")
        };
        let ask_msg = format!(
            "[Context reset requested by navigator]\nNext task/goal after reset:\n{next_goal}\nNavigator handoff summary:\n{nav_summary}{plan_note}\n\n{backlog_snapshot}\n\nThis reset decision is FINAL and belongs to the navigator — do NOT refuse it, do NOT try to start from an empty context and do NOT run project commands. Call `prepare_handoff` ONCE now with non-empty `files` (paths like work/... to re-read fresh in new context), small read-only `commands` (status checks) and `notes` (terse technical bullets on verified progress/pitfalls, <=100 words)."
        );
        let mut prep_msgs = prev_history.to_vec();
        prep_msgs.push(LlmMessage::user(ask_msg));

        let (got_tool, mut files, mut commands, mut driver_notes) = self.call_prepare_handoff(&prep_msgs).await;

        if !got_tool || handoff_carry_is_empty(&files, &commands) {
            warn!(
                "invalid/empty handoff (got_tool={got_tool}, files={}, commands={}) — running blocking navigator handoff review",
                files.len(),
                commands.len()
            );
            let review_obs = format!(
                "BLOCKING HANDOFF REVIEW — driver produced an INVALID or EMPTY handoff for the context reset you requested (got_prepare_handoff_tool={got_tool}, carry_files={}, carry_commands={}).\nNext goal after reset:\n{next_goal}\nYour handoff summary so far:\n{nav_summary}\n\nIn `directive` name concisely which concrete files/facts/criteria MUST be carried into the new handoff so context is NOT blind (or explicitly justify minimal carry with detailed notes). Do NOT dictate shell scripts.",
                files.len(),
                commands.len(),
            );
            let review_note = match self
                .request_priority_nav(
                    NavJobRequest {
                        obs: review_obs,
                        original_goal: original_goal.to_string(),
                        current_phase: "verify".to_string(),
                        finish_mode: false,
                        report_mode: false,
                    },
                    FINISH_REVIEW_TIMEOUT,
                )
                .await
            {
                Some(dec) if !dec.directive.trim().is_empty() => dec.directive.trim().to_string(),
                _ => "Select concrete non-empty `files` relevant to the next task and add specific technical `notes`.".to_string(),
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
        if handoff_carry_is_empty(&files, &commands) {
            warn!("handoff still has 0 files and 0 commands after review — injecting git status/diff fallback");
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
                driver_notes = "Driver gave empty notes after reset review; rely on fresh git status/diff below, carried outputs and original goal.".to_string();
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
        let handoff_msg = LlmMessage::user(build_reset_handoff_text(
            next_goal,
            nav_summary,
            backlog_snapshot,
            &driver_notes,
            &carry_body,
            current_task_order,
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
async fn call_llm_with_client(
    client: &Client,
    tui: bool,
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
            cache_creation_input_tokens: cache_create,
            output_tokens: out_tok,
        },
    })
}



/// Owned `'static` state for the single background navigator worker.
/// Holds cloned `Client` and shared `nav_inner` ONLY — never touches `DriverInner` or `driver_history`.
struct NavWorkerRuntime {
    client: Client,
    model: String,
    max_tokens: i64,
    tui: bool,
    nav_inner: Arc<Mutex<NavInner>>,
}

impl NavWorkerRuntime {
    async fn run_job(&self, req: NavJobRequest) -> NavDecision {
        let NavJobRequest {
            obs,
            original_goal,
            current_phase,
            finish_mode,
            report_mode,
        } = req;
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
            } else if report_mode {
                ni.history.push(LlmMessage::user(format!(
                    "## Driver BLOCKING report_issue — answer what driver should do next\n{obs}"
                )));
            } else {
                let step_no = ni.steps + 1;
                ni.history.push(LlmMessage::user(format!(
                    "## Observation #{step_no} (new driver progress only)\n{obs}"
                )));
            }
            ni.steps += 1;
            ni.history.clone()
        } else {
            fallback_messages
        };

        let call_res = call_llm_with_client(
            &self.client,
            self.tui,
            &self.model,
            &messages,
            navigate_tool_schema(),
            self.max_tokens,
            Some(ToolChoice::any()),
        )
        .await;

        let (dec, assistant_record, new_state_note, chain_summary) = match call_res {
            Ok(out) => {
                if let Ok(mut ni) = self.nav_inner.lock() {
                    ni.last_prompt_tokens = last_prompt_tokens_from_usage(out.usage);
                }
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
                        ph = current_phase.clone();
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
                            backlog_updates: parse_backlog_updates(&input),
                            task_order: parse_task_order(&input),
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
                        phase: current_phase.clone(),
                        directive: fallback_dir.clone(),
                        ask_question: String::new(),
                        ask_options: Vec::new(),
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
                    phase: current_phase,
                    directive: "Navigator temporarily unavailable. Continue toward the original goal using explore -> implement -> verify discipline.".to_string(),
                    ask_question: String::new(),
                    ask_options: Vec::new(),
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

        if self.tui {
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
}



#[async_trait]
impl Agent for LlmAgent {
    async fn step(&self, state: &State) -> Result<AgentResponse, AgentError> {
        // Spawn background navigator worker once (lazy); normal turns never await it.
        let mailbox = self.ensure_nav_worker();

        // Drain ready normal decisions NON-BLOCKINGLY at turn boundary.
        let ready = mailbox.drain_decisions();
        for dec in &ready {
            self.apply_navigator_backlog_updates(&dec.backlog_updates);
            self.apply_task_order_to_driver(&dec.task_order);
        }
        let mut non_reset = Vec::new();
        let mut pending_reset: Option<NavDecision> = None;
        for dec in ready {
            if dec.reset_next_goal.trim().is_empty() {
                non_reset.push(dec);
            } else {
                pending_reset = Some(dec);
            }
        }

        let nav_preview = {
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
                let init_msg = drain_acks_into_message(&init_body, &mut inner.pending_acks);
                inner.history = vec![
                    LlmMessage::system(DRIVER_SYSTEM_PROMPT),
                    LlmMessage::user(init_msg.clone()),
                ];
                inner.phase_start = inner.history.len();
                inner.initialized = true;
                inner.pending_windows.clear();
                init_msg
            } else {
                let mut uniq_windows: Vec<String> = Vec::new();
                for w in &inner.pending_windows {
                    if !uniq_windows.contains(w) {
                        uniq_windows.push(w.clone());
                    }
                }
                let mut results_base = Self::render_results_message(state, &uniq_windows);
                if !inner.last_call_receipt.is_empty() {
                    results_base = format!("{}\n\n{results_base}", inner.last_call_receipt);
                    inner.last_call_receipt.clear();
                }
                let results_msg = drain_acks_into_message(&results_base, &mut inner.pending_acks);
                inner.history.push(LlmMessage::user(results_msg.clone()));
                inner.pending_windows.clear();
                results_msg
            };

            // Apply drained non-reset decisions synchronously inside `step()` only.
            if !non_reset.is_empty() {
                apply_nav_decisions_to_driver(&mut inner, &non_reset);
            }
            nav_preview
        };

        // Hard real-token context guard: reset before overflowing context even when navigator lags.
        let guard_last_tokens = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
            inner.last_prompt_tokens
        };
        let hard_guard = needs_hard_context_guard(guard_last_tokens, self.max_context_tokens);
        let reset_request: Option<(String, String, Option<NavDecision>)> = if hard_guard {
            let pct = compute_context_pct(guard_last_tokens, self.max_context_tokens);
            info!(
                "hard context guard triggered: last_prompt_tokens={} ({pct}% of max {}) — triggering driver context reset",
                guard_last_tokens, self.max_context_tokens
            );
            let next_goal = {
                let inner = self
                    .inner
                    .lock()
                    .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
                let queued_title = self
                    .backlog
                    .lock()
                    .ok()
                    .and_then(|items| {
                        items
                            .iter()
                            .find(|i| i.status == BacklogStatus::Active)
                            .or_else(|| items.iter().find(|i| i.status == BacklogStatus::Queued))
                            .map(|i| format!("#{} {}", i.id, i.title))
                    })
                    .unwrap_or_default();
                if queued_title.is_empty() {
                    format!("Continue original goal within compacted context: {}", inner.original_goal)
                } else {
                    format!("Continue backlog item {queued_title} toward original goal: {}", inner.original_goal)
                }
            };
            let summary = format!(
                "Hard context guard triggered at {guard_last_tokens} real prompt tokens ({pct}% of {} limit). Driver context was proactively compacted before overflow; continue current verified progress without repeating completed work.",
                self.max_context_tokens
            );
            Some((next_goal, summary, None))
        } else if let Some(dec) = pending_reset {
            Some((dec.reset_next_goal.clone(), dec.directive.clone(), Some(dec)))
        } else {
            None
        };

        if let Some((next_goal_txt, nav_sum, dec_opt)) = reset_request {
            let (prev_hist, orig_goal_for_reset) = {
                let inner = self
                    .inner
                    .lock()
                    .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
                (inner.history.clone(), inner.original_goal.clone())
            };
            let backlog_snapshot = self
                .backlog
                .lock()
                .map(|items| format_backlog_snapshot(&items))
                .unwrap_or_else(|_| "Backlog: (unavailable)".to_string());
            let current_order = self
                .inner
                .lock()
                .map(|inner| inner.current_task_order.clone())
                .unwrap_or_default();
            let reset_hist = self
                .prepare_driver_reset(
                    &prev_hist,
                    &next_goal_txt,
                    &nav_sum,
                    &backlog_snapshot,
                    &current_order,
                    &orig_goal_for_reset,
                    state,
                )
                .await;
            let mut inner = self
                .inner
                .lock()
                .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
            inner.history = reset_hist;
            if !inner.pending_acks.is_empty() {
                let base = inner.history.last().map_or_else(String::new, |m| m.text.clone());
                let merged = drain_acks_into_message(&base, &mut inner.pending_acks);
                if let Some(last) = inner.history.last_mut() {
                    last.text = merged;
                }
            }
            inner.phase_start = inner.history.len();
            inner.last_prompt_tokens = 0;
            if let Some(dec) = dec_opt {
                if !dec.phase.is_empty() {
                    inner.current_phase = dec.phase;
                }
                inner.last_directive = if dec.directive.trim().is_empty() {
                    format!("Work on new task after context reset: {next_goal_txt}")
                } else {
                    dec.directive
                };
            } else {
                inner.last_directive = format!("Continue after hard context guard reset: {next_goal_txt}");
            }
        }

        // Build observation from latest driver state and submit NON-BLOCKINGLY into coalescing slot.
        let backlog_items_snapshot = self
            .backlog
            .lock()
            .map(|items| items.clone())
            .unwrap_or_default();
        let (nav_prompt, current_phase_for_nav, original_goal_for_nav) = {
            let inner = self
                .inner
                .lock()
                .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
            let ask_streak = self.nav_inner.lock().map(|ni| ni.ask_streak).unwrap_or(0);
            (
                Self::build_navigator_obs(
                    &inner,
                    &nav_preview,
                    self.max_context_tokens,
                    &backlog_items_snapshot,
                    ask_streak,
                ),
                inner.current_phase.clone(),
                inner.original_goal.clone(),
            )
        };
        let nav_prompt = {
            let (nav_toks, nav_msgs) = self
                .nav_inner
                .lock()
                .map(|ni| (ni.last_prompt_tokens, ni.history.len()))
                .unwrap_or((0, 0));
            format!("{nav_prompt}\n{}", format_nav_self_stats(nav_toks, self.nav_max_context_tokens, nav_msgs))
        };
        mailbox.submit_observation(NavJobRequest {
            obs: nav_prompt.clone(),
            original_goal: original_goal_for_nav.clone(),
            current_phase: current_phase_for_nav.clone(),
            finish_mode: false,
            report_mode: false,
        });

        let (mut messages, original_goal, phase_for_status, directive_for_status) = {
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

        let mut assistant_hist: String;
        let mut last_prose_for_nav: String;
        let mut resp: AgentResponse;
        let mut report_rounds_used = 0usize;
        let mut tail_push_assistant = true;
        let mut final_receipt: String;

        loop {
            let out = self.call_driver_with_recovery(&messages).await?;
            let prompt_tokens = last_prompt_tokens_from_usage(out.usage);
            if let Ok(mut inner) = self.inner.lock() {
                inner.last_prompt_tokens = prompt_tokens;
            }
            self.record_issue_calls_into_backlog(&out.tool_calls);
            final_receipt = build_driver_turn_receipt(&out.tool_calls);
            let blocking_reports = extract_blocking_issue_reports(&out.tool_calls);

            assistant_hist = assistant_history_text(&out);
            last_prose_for_nav = out.text.clone();
            last_prose_for_nav.push('\n');
            last_prose_for_nav.push_str(&truncate_chars(&out.reasoning, 1_200));

            if blocking_reports.is_empty() {
                resp = response_from_tools(out);
                info!(
                    "llm step: driver produced {} segments (tool bridge), complete={}, task {} bytes",
                    resp.segments.len(),
                    resp.complete,
                    resp.task.len()
                );
                messages.push(LlmMessage::assistant(assistant_hist.clone()));
                break;
            }

            // Blocking report pauses the turn: no executable segments from this response run.
            let mut round_resp = response_from_tools(out);
            round_resp.segments.clear();
            round_resp.complete = false;
            messages.push(LlmMessage::assistant(assistant_hist.clone()));
            if let Ok(mut inner) = self.inner.lock() {
                inner.history.push(LlmMessage::assistant(assistant_hist.clone()));
            }

            if report_rounds_used >= MAX_BLOCKING_REPORTS_PER_STEP {
                let limit_msg = "[Report limit for this turn reached] You already made the maximum blocking report_issue calls in this step. Proceed on the next turn with concrete verification (read fresh code, run focused tests) without immediate further report_issue calls.".to_string();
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
                "driver blocking report_issue #{}: {} bytes -> synchronous priority navigator consultation",
                report_rounds_used,
                report_text.len()
            );
            if self.tui {
                println!("\n[DRIVER BLOCKING report_issue] {}\n", truncate_chars(&report_text, 500));
            }

            let report_obs = format!(
                "Driver explicitly called `report_issue` with `blocking: true` and is PAUSED until you answer (no commands from its report turn were executed). Give a concrete strategic decision: `direct` (approach/goal/criteria, <=50 words, no shell commands or regexes), `ask_driver` (if you need one clarification), or `reset_next_goal` + `directive` handoff summary (if clean context reset genuinely helps). Do NOT answer a blocking report with a bare silent `continue_work`.\n\nDriver's report:\n{report_text}\n\nLatest context before report:\n{nav_prompt}"
            );
            let verdict = self
                .request_priority_nav(
                    NavJobRequest {
                        obs: report_obs,
                        original_goal: original_goal_for_nav.clone(),
                        current_phase: current_phase_for_nav.clone(),
                        finish_mode: false,
                        report_mode: true,
                    },
                    FINISH_REVIEW_TIMEOUT,
                )
                .await;

            if let Some(dec) = verdict {
                self.apply_navigator_backlog_updates(&dec.backlog_updates);
                self.apply_task_order_to_driver(&dec.task_order);
                if !dec.reset_next_goal.trim().is_empty() {
                    let bsnap = self
                        .backlog
                        .lock()
                        .map(|items| format_backlog_snapshot(&items))
                        .unwrap_or_else(|_| "Backlog: (unavailable)".to_string());
                    let torder = self
                        .inner
                        .lock()
                        .map(|inner| inner.current_task_order.clone())
                        .unwrap_or_default();
                    let prev_hist = messages.clone();
                    let reset_hist = self
                        .prepare_driver_reset(
                            &prev_hist,
                            &dec.reset_next_goal,
                            &dec.directive,
                            &bsnap,
                            &torder,
                            &original_goal_for_nav,
                            state,
                        )
                        .await;
                    messages = reset_hist.clone();
                    let mut inner = self
                        .inner
                        .lock()
                        .map_err(|_| AgentError::Llm("driver state lock poisoned".into()))?;
                    inner.history = reset_hist;
                    inner.phase_start = inner.history.len();
                    inner.last_prompt_tokens = 0;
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
            } else {
                let fallback_msg = "[Navigator answer to your report_issue (blocking) — no navigator reply within timeout]\nNavigator did not answer in time. Proceed conservatively using fresh file reads and focused tests on disk (not memory); keep current context and make small verifiable steps.".to_string();
                messages.push(LlmMessage::user(fallback_msg.clone()));
                if let Ok(mut inner) = self.inner.lock() {
                    inner.history.push(LlmMessage::user(fallback_msg));
                }
            }
        }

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
            let re_prompt_tokens = last_prompt_tokens_from_usage(re_out.usage);
            if let Ok(mut inner) = self.inner.lock() {
                inner.last_prompt_tokens = re_prompt_tokens;
            }
            self.record_issue_calls_into_backlog(&re_out.tool_calls);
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
            resp.heredoc_violations.clear();
            resp.edit_parse_errors.clear();
        }

        let mut rejected_finish_task: Option<String> = None;
        if resp.complete {
            let finish_summary = resp.task.clone();
            let windows: Vec<String> = state.segments.iter().map(|s| s.window.clone()).collect();
            let preview = truncate_chars(&Self::render_results_message(state, &windows), 5_000);
            let finish_obs = format!(
                "Driver requested task_complete with summary:\n{}\n\nRecent window outputs (previews):\n{}\nDecide: if every task requirement is genuinely verified by seen outputs and workspace is clean of stray artifacts, call continue_work with finish_approved=true. Otherwise call direct (or continue_work with finish_approved=false and specify exact blockers) to tell driver what to check/fix first.",
                truncate_chars(&finish_summary, 2_500),
                preview
            );
            let review = self
                .request_finish_review(
                    NavJobRequest {
                        obs: finish_obs,
                        original_goal: original_goal_for_nav,
                        current_phase: "verify".to_string(),
                        finish_mode: true,
                        report_mode: false,
                    },
                    FINISH_REVIEW_TIMEOUT,
                )
                .await;
            self.apply_navigator_backlog_updates(&review.backlog_updates);
            self.apply_task_order_to_driver(&review.task_order);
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
            "<<'SEARCH'
wrong line
SEARCH
<<'REPLACE'
REPLACED
REPLACE",
        )
        .unwrap();
        let segments = vec![ParsedBlock {
            window: "main.rs".into(),
            mode: BlockMode::Edit(Some(cmd)),
            content: String::new(),
            prose: None,
            dashboard: false,
        }];
        let outputs = std::collections::HashMap::new();
        assert!(check_edit_violations(&segments, &outputs).is_empty(), "core validates search on fresh disk, not window cache");
    }

    #[test]
    fn test_assistant_history_text_keeps_prose_clean_and_receipt_in_user() {
        let out = LlmCallOutput {
            text: "Applying fix".into(),
            reasoning: String::new(),
            tool_calls: vec![json!({"name": "edit", "input": {"path": "work/a.rs", "search": "foo", "replace": "y"}})],
            usage: LlmUsage::default(),
        };
        assert_eq!(assistant_history_text(&out), "Applying fix");
        let receipt = build_driver_turn_receipt(&out.tool_calls);
        assert!(receipt.contains("edit (path="));
        assert!(receipt.contains("work/a.rs"));

        let zero = LlmCallOutput { text: "just prose".into(), reasoning: String::new(), tool_calls: Vec::new(), usage: LlmUsage::default() };
        assert_eq!(assistant_history_text(&zero), "just prose");
        assert!(build_driver_turn_receipt(&[]).contains("NO native tool calls"));
    }

    #[test]
    fn test_format_nav_self_stats() {
        let line = format_nav_self_stats(52_000, 262_144, 36);
        assert!(line.contains("nav_context_tokens=52000"));
        assert!(line.contains("nav_context_pct=19%"));
        assert!(line.contains("phase_chain_summary"));
        let zero = format_nav_self_stats(0, 262_144, 3);
        assert!(zero.contains("nav_context_tokens=0 (before first nav call)"));
    }

    #[test]
    fn test_blocking_report_issue_split_from_backlog() {
        let calls = vec![
            json!({"name": "report_issue", "input": {"title": "Side bug", "detail": "details"}}),
            json!({"name": "report_issue", "input": {"title": "Blocked on edit", "detail": "disk differs", "blocking": true}}),
        ];
        let mut backlog: Vec<BacklogItem> = Vec::new();
        let acks = process_report_issue_calls(&calls, &mut backlog);
        assert_eq!(backlog.len(), 1);
        assert_eq!(acks.len(), 1);
        let blocking = extract_blocking_issue_reports(&calls);
        assert_eq!(blocking.len(), 1);
        assert!(blocking[0].contains("disk differs"));

        let out = LlmCallOutput {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: calls,
            usage: LlmUsage::default(),
        };
        assert_eq!(response_from_tools(out).segments.len(), 0);
    }

    #[test]
    fn test_parse_prepare_handoff_input_and_empty_rule() {
        let (f, c, n) = parse_prepare_handoff_input(&json!({"files": [" work/src/x.rs "], "commands": [], "notes": "note"}));
        assert_eq!(f, vec!["work/src/x.rs".to_string()]);
        assert_eq!(c.len(), 0);
        assert!(!n.is_empty());
        assert!(!handoff_carry_is_empty(&f, &c));
        assert!(handoff_carry_is_empty(&[], &[]), "0 files and 0 commands is empty even with notes");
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

    #[test]
    fn test_report_issue_in_static_tools_schema() {
        let schema1 = serde_json::to_value(tools_schema()).unwrap();
        let schema2 = serde_json::to_value(tools_schema()).unwrap();
        assert_eq!(schema1, schema2, "tools_schema must be static across calls");
        let arr = schema1.as_array().unwrap();
        let tool = arr
            .iter()
            .find(|t| t.get("name").and_then(Value::as_str) == Some("report_issue"))
            .expect("report_issue tool present in static schema");
        let input_schema = tool.get("input_schema").unwrap();
        let props = input_schema.get("properties").unwrap();
        assert_eq!(props.get("title").and_then(|v| v.get("type")).and_then(Value::as_str), Some("string"));
        assert_eq!(props.get("detail").and_then(|v| v.get("type")).and_then(Value::as_str), Some("string"));
        assert_eq!(props.get("severity").and_then(|v| v.get("type")).and_then(Value::as_str), Some("string"));
        let req: Vec<&str> = input_schema
            .get("required")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(req.contains(&"title") && req.contains(&"detail"));
        assert!(!req.contains(&"severity"));
    }

    #[test]
    fn test_report_issue_never_produces_shell_segments() {
        let calls = vec![
            json!({"name": "report_issue", "input": {"title": "Flaky parser", "detail": "Found edge case in parser", "severity": "low"}}),
        ];
        let mut backlog = Vec::new();
        let acks = process_report_issue_calls(&calls, &mut backlog);
        assert_eq!(backlog.len(), 1);
        assert_eq!(acks.len(), 1);
        assert!(acks[0].contains("Issue #1"));

        let resp_only = response_from_tools(LlmCallOutput {
            text: String::new(),
            reasoning: String::new(),
            usage: LlmUsage::default(),
            tool_calls: calls.clone(),
        });
        assert!(resp_only.segments.is_empty(), "report_issue must not emit segments");
        assert!(!resp_only.complete);

        // Mixed with executable calls: interception removes report_issue before Server sees segments,
        // and response_from_tools itself also never maps report_issue to a segment.
        let mixed = vec![
            calls[0].clone(),
            json!({"name": "exec", "input": {"title": "build", "command": "cargo build"}}),
        ];
        let _ = process_report_issue_calls(&mixed, &mut backlog);
        assert_eq!(backlog.len(), 2);
        let resp_mixed = response_from_tools(LlmCallOutput {
            text: "checking".into(),
            reasoning: String::new(),
            usage: LlmUsage::default(),
            tool_calls: mixed,
        });
        assert_eq!(resp_mixed.segments.len(), 1);
        assert_eq!(resp_mixed.segments[0].window, "build");
        assert!(matches!(resp_mixed.segments[0].mode, BlockMode::Exec));
    }

    #[test]
    fn test_backlog_ids_increment_and_status_updates() {
        let mut items = Vec::new();
        let id1 = add_backlog_item(&mut items, "First issue", "detail 1");
        let id2 = add_backlog_item(&mut items, "Second issue", "detail 2");
        let id3 = add_backlog_item(&mut items, "Third issue", "detail 3");
        assert_eq!((id1, id2, id3), (1, 2, 3));
        assert!(items.iter().all(|i| i.status == BacklogStatus::Queued));

        assert!(update_backlog_status(&mut items, 2, BacklogStatus::Active));
        assert_eq!(items[1].status, BacklogStatus::Active);
        assert!(update_backlog_status(&mut items, 2, BacklogStatus::Done));
        assert_eq!(items[1].status, BacklogStatus::Done);
        assert!(update_backlog_status(&mut items, 1, BacklogStatus::Active));
        assert_eq!(items[0].status, BacklogStatus::Active);
        assert!(update_backlog_status(&mut items, 1, BacklogStatus::Queued));
        assert_eq!(items[0].status, BacklogStatus::Queued);
        assert_eq!(items[2].status, BacklogStatus::Queued);
        assert!(!update_backlog_status(&mut items, 99, BacklogStatus::Done));
        assert_eq!(BacklogStatus::Done.as_str(), "done");
        assert_eq!(BacklogStatus::from_str_opt("ACTIVE"), Some(BacklogStatus::Active));
    }

    #[test]
    fn test_pending_acks_in_next_user_message() {
        let mut backlog = Vec::new();
        let mut pending_acks = Vec::new();
        let calls = vec![
            json!({"name": "report_issue", "input": {"title": "A", "detail": "da"}}),
            json!({"name": "report_issue", "input": {"title": "B", "detail": "db"}}),
        ];
        pending_acks.extend(process_report_issue_calls(&calls, &mut backlog));
        assert_eq!(pending_acks.len(), 2);

        let next_user = drain_acks_into_message(
            "Tool results from executed commands:\n### [test]\nok",
            &mut pending_acks,
        );
        assert!(next_user.contains("Issue #1 recorded in navigator backlog — continue your current task"));
        assert!(next_user.contains("Issue #2 recorded in navigator backlog — continue your current task"));
        assert!(next_user.contains("### [test]"));
        assert!(pending_acks.is_empty(), "acks drained exactly once");

        let following_user = drain_acks_into_message("plain results", &mut pending_acks);
        assert_eq!(following_user, "plain results");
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

    fn make_driver_inner_for_test() -> DriverInner {
        DriverInner {
            initialized: true,
            original_goal: "goal".into(),
            history: vec![
                LlmMessage::system("sys"),
                LlmMessage::user("Original task:\ngoal"),
                LlmMessage::user("abcd".repeat(100)),
            ],
            phase_start: 3,
            current_phase: "implement".into(),
            last_directive: String::new(),
            last_driver_prose: "prose".into(),
            last_driver_actions: "actions".into(),
            pending_windows: Vec::new(),
            pending_acks: Vec::new(),
            last_call_receipt: String::new(),
            last_prompt_tokens: 0,
            current_task_order: Vec::new(),
        }
    }

    fn sample_nav_req(obs: &str, finish_mode: bool) -> NavJobRequest {
        NavJobRequest {
            obs: obs.to_string(),
            original_goal: "goal".into(),
            current_phase: "implement".into(),
            finish_mode,
            report_mode: false,
        }
    }

    fn sample_decision(directive: &str, approved: bool) -> NavDecision {
        NavDecision {
            intervened: !directive.is_empty(),
            phase: "implement".into(),
            directive: directive.to_string(),
            ask_question: String::new(),
            ask_options: Vec::new(),
            fold_summary: String::new(),
            finish_approved: approved,
            reset_next_goal: String::new(),
            backlog_updates: Vec::new(),
            task_order: Vec::new(),
        }
    }

    #[test]
    fn test_apply_nav_decisions_applies_ask_driver_in_step_boundary() {
        let mut inner = make_driver_inner_for_test();
        let mut ask = sample_decision("", false);
        ask.ask_question = "Why is this ordering better than prompt order?".to_string();
        ask.ask_options = vec!["dependency order".to_string(), "size order".to_string()];
        apply_nav_decisions_to_driver(&mut inner, &[ask]);
        let last = inner.history.last().map(|m| m.text.as_str()).unwrap_or("");
        assert!(last.contains("[Navigator question"));
        assert!(last.contains("Why is this ordering better than prompt order?"));
        assert!(last.contains("- dependency order"));
        assert!(inner.last_directive.contains("Answered navigator question"));

        let mut resetting = sample_decision("", false);
        resetting.reset_next_goal = "next task".to_string();
        resetting.ask_question = "Should not be delivered on reset".to_string();
        let before_len = inner.history.len();
        apply_nav_decisions_to_driver(&mut inner, &[resetting]);
        assert_eq!(inner.history.len(), before_len);
    }

    #[test]
    fn test_compute_context_pct_and_token_parsing() {
        assert_eq!(compute_context_pct(100, 0), 0);
        assert_eq!(compute_context_pct(0, 1_000), 0);
        assert_eq!(compute_context_pct(500, 1_000), 50);
        assert_eq!(compute_context_pct(750, 1_000), 75);
        assert_eq!(compute_context_pct(2_000, 1_000), 200);
        assert_eq!(compute_context_pct(u64::MAX, 1), u64::MAX);

        let usage = LlmUsage {
            input_tokens: 1_200,
            cache_read_input_tokens: 48_800,
            cache_creation_input_tokens: 300,
            output_tokens: 50,
        };
        assert_eq!(last_prompt_tokens_from_usage(usage), 50_000);
        assert_eq!(last_prompt_tokens_from_usage(LlmUsage::default()), 0);
        assert_eq!(
            last_prompt_tokens_from_usage(LlmUsage {
                input_tokens: -5,
                cache_read_input_tokens: 2,
                ..LlmUsage::default()
            }),
            0
        );
        assert_eq!(resolve_driver_context_tokens(50_000, 123), 50_000);
        assert_eq!(resolve_driver_context_tokens(0, 123), 123);

        assert_eq!(parse_max_context_tokens(None), 262_144);
        assert_eq!(parse_max_context_tokens(Some("50000")), 50_000);
        assert_eq!(parse_max_context_tokens(Some("bad")), 262_144);
        assert_eq!(parse_max_context_tokens(Some("0")), 262_144);

        assert!(!needs_hard_context_guard(74_999, 100_000));
        assert!(needs_hard_context_guard(75_000, 100_000));
        assert!(needs_hard_context_guard(90_000, 100_000));
        assert!(!needs_hard_context_guard(0, 100_000));
        assert!(!needs_hard_context_guard(90_000, 0));

        let mut inner = make_driver_inner_for_test();
        let est_only = LlmAgent::build_navigator_obs(&inner, "preview", 1_000, &[], 0);
        assert!(est_only.contains("(est)"));
        assert!(est_only.contains("driver_max_context_tokens=1000"));
        assert!(est_only.contains("context_pct="));

        inner.last_prompt_tokens = 250;
        let real_obs = LlmAgent::build_navigator_obs(&inner, "preview", 1_000, &[], 0);
        assert!(real_obs.contains("driver_context_tokens=250 (real)"));
        assert!(real_obs.contains("driver_max_context_tokens=1000"));
        assert!(real_obs.contains("context_pct=25%"));
    }

    #[tokio::test]
    async fn test_mailbox_coalescing_keeps_latest_observation() {
        tokio::time::timeout(Duration::from_millis(500), async {
            let mb = NavMailbox::new();
            assert!(!mb.submit_observation(sample_nav_req("obs-1", false)));
            assert!(mb.submit_observation(sample_nav_req("obs-2", false)));
            assert!(mb.submit_observation(sample_nav_req("obs-3", false)));

            let job = mb.take_job().expect("job present");
            assert_eq!(job.req.obs, "obs-3");
            assert!(job.reply.is_none());
            assert!(mb.take_job().is_none(), "slot drained; no multi-turn lag");

            // Finish review uses priority slot and never clobbers pending normal obs,
            // and is taken before normal obs.
            assert!(!mb.submit_observation(sample_nav_req("normal-after", false)));
            let rx = mb.submit_finish_review(sample_nav_req("finish", true));
            let fin_job = mb.take_job().expect("finish job prioritized");
            assert!(fin_job.req.finish_mode);
            assert_eq!(fin_job.req.obs, "finish");
            let fin_reply = fin_job.reply.expect("finish reply sender");
            fin_reply.send(sample_decision("", true)).unwrap();
            assert!(rx.await.unwrap().finish_approved);

            let norm_job = mb.take_job().expect("normal job still queued");
            assert_eq!(norm_job.req.obs, "normal-after");
            assert!(mb.take_job().is_none());
        })
        .await
        .expect("coalescing test timed out");
    }

    #[tokio::test]
    async fn test_nonblocking_decision_drain_and_sync_application() {
        tokio::time::timeout(Duration::from_millis(200), async {
            let mb = NavMailbox::new();
            assert!(mb.drain_decisions().is_empty());
            assert!(mb.drain_decisions().is_empty(), "empty queue returns immediately");

            mb.push_decision(NavDecision {
                intervened: true,
                phase: "verify".into(),
                directive: "Check edge cases".into(),
                ask_question: String::new(),
                ask_options: Vec::new(),
                fold_summary: "Summary: phase 1 done".into(),
                finish_approved: false,
                reset_next_goal: String::new(),
                backlog_updates: Vec::new(),
                task_order: Vec::new(),
            });
            mb.push_decision(NavDecision {
                intervened: false,
                phase: "verify".into(),
                directive: String::new(),
                ask_question: String::new(),
                ask_options: Vec::new(),
                fold_summary: String::new(),
                finish_approved: false,
                reset_next_goal: "next task".into(),
                backlog_updates: Vec::new(),
                task_order: Vec::new(),
            });

            let ready = mb.drain_decisions();
            assert_eq!(ready.len(), 2);
            assert!(mb.drain_decisions().is_empty());

            let mut inner = make_driver_inner_for_test();
            apply_nav_decisions_to_driver(&mut inner, &ready);
            assert_eq!(inner.current_phase, "verify");
            assert_eq!(inner.last_directive, "Check edge cases");
            assert!(
                inner.history.iter().any(|m| m.text.contains("Check edge cases")),
                "directive pushed synchronously into driver_history"
            );
            assert!(
                !inner.history.iter().any(|m| m.text.contains("next task")),
                "reset decisions are not applied inline by non-reset helper"
            );
        })
        .await
        .expect("nonblocking drain test timed out");
    }

    #[tokio::test]
    async fn test_worker_loop_coalesces_while_busy_and_exits_cleanly_on_close() {
        tokio::time::timeout(Duration::from_secs(3), async {
            let mb = Arc::new(NavMailbox::new());
            let (started_tx, started_rx) = oneshot::channel::<()>();
            let (release_tx, release_rx) = oneshot::channel::<()>();
            let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<String>();

            let release_rx = std::sync::Mutex::new(Some(release_rx));
            let started_tx = std::sync::Mutex::new(Some(started_tx));

            let loop_mb = Arc::clone(&mb);
            let join = tokio::spawn(run_nav_worker_loop(loop_mb, move |req| {
                let obs = req.obs.clone();
                let _ = seen_tx.send(obs);
                let release_rx = release_rx.lock().ok().and_then(|mut g| g.take());
                let started_tx = started_tx.lock().ok().and_then(|mut g| g.take());
                async move {
                    if let Some(stx) = started_tx {
                        let _ = stx.send(());
                        if let Some(rrx) = release_rx {
                            let _ = rrx.await;
                        }
                    }
                    NavDecision {
                        intervened: false,
                        phase: "implement".into(),
                        directive: String::new(),
                        ask_question: String::new(),
                        ask_options: Vec::new(),
                        fold_summary: String::new(),
                        finish_approved: false,
                        reset_next_goal: String::new(),
                        backlog_updates: Vec::new(),
                        task_order: Vec::new(),
                    }
                }
            }));

            // First job taken and processing (blocks on barrier).
            mb.submit_observation(sample_nav_req("obs-1", false));
            started_rx.await.unwrap();
            assert_eq!(seen_rx.recv().await.as_deref(), Some("obs-1"));

            // While worker is busy on obs-1, two newer observations coalesce -> only obs-3 survives.
            assert!(!mb.submit_observation(sample_nav_req("obs-2", false)));
            assert!(mb.submit_observation(sample_nav_req("obs-3", false)));

            release_tx.send(()).unwrap();
            assert_eq!(seen_rx.recv().await.as_deref(), Some("obs-3"));
            // No backlog lag: nothing else should be processed.
            assert!(tokio::time::timeout(Duration::from_millis(50), seen_rx.recv()).await.is_err());
            assert_eq!(mb.drain_decisions().len(), 2);

            // Close without abort: worker must exit cleanly on its own.
            mb.close();
            tokio::time::timeout(Duration::from_secs(1), join)
                .await
                .expect("worker did not exit within 1s of close")
                .expect("worker join succeeded");
        })
        .await
        .expect("worker coalescing test timed out");
    }

    #[tokio::test]
    async fn test_worker_idle_sleeps_and_close_cancels_inflight_job() {
        tokio::time::timeout(Duration::from_secs(3), async {
            // 1) Idle worker must not spin CPU (zero calls when no observations).
            let mb = Arc::new(NavMailbox::new());
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let calls_in = Arc::clone(&calls);
            let loop_mb = Arc::clone(&mb);
            let join = tokio::spawn(run_nav_worker_loop(loop_mb, move |_req| {
                calls_in.fetch_add(1, Ordering::SeqCst);
                async move { sample_decision("", false) }
            }));
            tokio::time::sleep(Duration::from_millis(40)).await;
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            assert!(!join.is_finished());
            mb.close();
            tokio::time::timeout(Duration::from_secs(1), join).await.unwrap().unwrap();

            // 2) In-flight job blocked forever must be dropped/cancelled cleanly when mailbox closes.
            let mb2 = Arc::new(NavMailbox::new());
            let loop_mb2 = Arc::clone(&mb2);
            let join2 = tokio::spawn(run_nav_worker_loop(loop_mb2, move |_req| async move {
                std::future::pending::<()>().await;
                sample_decision("", false)
            }));
            let rx = mb2.submit_finish_review(sample_nav_req("finish", true));
            tokio::task::yield_now().await;
            mb2.close();
            tokio::time::timeout(Duration::from_secs(1), join2).await.unwrap().unwrap();
            // Dropped oneshot sender -> receiver resolves Err immediately rather than hanging.
            assert!(rx.await.is_err());
        })
        .await
        .expect("idle sleep / close cancellation test timed out");
    }

    #[tokio::test]
    async fn test_worker_handle_drop_closes_mailbox_and_aborts_task() {
        let mb = Arc::new(NavMailbox::new());
        let loop_mb = Arc::clone(&mb);
        let join = tokio::spawn(run_nav_worker_loop(loop_mb, move |_req| async move {
            sample_decision("", false)
        }));
        let handle = NavWorkerHandle {
            mailbox: Arc::clone(&mb),
            join: Mutex::new(Some(join)),
        };
        drop(handle);
        assert!(mb.is_closed());
    }

    #[tokio::test]
    async fn test_bounded_finish_wait_and_timeout_fallback_policy() {
        tokio::time::timeout(Duration::from_secs(2), async {
            let never = std::future::pending::<Result<NavDecision, oneshot::error::RecvError>>();
            assert!(bounded_finish_wait(never, Duration::from_millis(20)).await.is_none());

            let ready = futures_util::future::ready(Ok(sample_decision("", true)));
            let got = bounded_finish_wait(ready, Duration::from_millis(50)).await;
            assert!(got.is_some_and(|d| d.finish_approved));

            let (tx, rx) = oneshot::channel::<NavDecision>();
            drop(tx);
            assert!(bounded_finish_wait(rx, Duration::from_secs(1)).await.is_none());

            let first_timeout = finish_timeout_decision(1, Duration::from_secs(90));
            assert!(!first_timeout.finish_approved);
            assert!(first_timeout.intervened);

            let second_timeout = finish_timeout_decision(2, Duration::from_secs(90));
            assert!(second_timeout.finish_approved);
            assert!(!second_timeout.intervened);
        })
        .await
        .expect("finish timeout test timed out");
    }

    #[tokio::test]
    async fn test_tokio_coalescing_two_observations_before_processing_yields_latest() {
        tokio::time::timeout(Duration::from_secs(2), async {
            let mailbox = Arc::new(NavMailbox::new());
            assert!(!mailbox.submit_observation(sample_nav_req("obs-first", false)));
            assert!(mailbox.submit_observation(sample_nav_req("obs-second-latest", false)));
            assert_eq!(mailbox.pending.lock().unwrap().as_ref().map(|j| j.req.obs.as_str()), Some("obs-second-latest"));
            assert_eq!(mailbox.take_job().map(|j| j.req.obs), Some("obs-second-latest".to_string()));
            assert!(mailbox.take_job().is_none());
        })
        .await
        .expect("coalescing test timed out");
    }

    #[tokio::test]
    async fn test_tokio_nonblocking_drain_empty_and_populated_queue() {
        tokio::time::timeout(Duration::from_secs(1), async {
            let mailbox = Arc::new(NavMailbox::new());
            // Empty drain returns immediately without awaiting worker.
            let drained = tokio::time::timeout(Duration::from_millis(50), async { mailbox.drain_decisions() })
                .await
                .expect("empty drain blocked");
            assert!(drained.is_empty());

            mailbox.push_decision(sample_decision("keep going", false));
            let drained2 = tokio::time::timeout(Duration::from_millis(50), async { mailbox.drain_decisions() })
                .await
                .expect("populated drain blocked");
            assert_eq!(drained2.len(), 1);
            assert_eq!(drained2[0].directive, "keep going");
            assert!(mailbox.drain_decisions().is_empty());
        })
        .await
        .expect("nonblocking drain test timed out");
    }

    #[test]
    fn test_backlog_snapshot_format_and_obs_integration() {
        assert!(format_backlog_snapshot(&[]).contains("Backlog:"));
        let mut items: Vec<BacklogItem> = Vec::new();
        let _ = add_backlog_item(&mut items, "Fix parser bug", "detail 1");
        let _ = add_backlog_item(&mut items, "Add tests", "detail 2");
        let _ = add_backlog_item(&mut items, "Clean docs", "detail 3");
        assert!(update_backlog_status(&mut items, 1, BacklogStatus::Done));
        assert!(update_backlog_status(&mut items, 3, BacklogStatus::Active));

        let snap = format_backlog_snapshot(&items);
        assert!(snap.contains("#1 [done] Fix parser bug"), "snap: {snap}");
        assert!(snap.contains("#2 [queued] Add tests"), "snap: {snap}");
        assert!(snap.contains("#3 [active] Clean docs"), "snap: {snap}");
        assert_eq!(snap.lines().filter(|l| l.starts_with('#')).count(), 3);

        let inner = make_driver_inner_for_test();
        let obs = LlmAgent::build_navigator_obs(&inner, "preview", 10_000, &items, 0);
        assert!(obs.contains("#1 [done] Fix parser bug"));
        assert!(obs.contains("#2 [queued] Add tests"));
        assert!(obs.contains("#3 [active] Clean docs"));
        assert!(obs.contains("backlog_updates"));
    }

    #[test]
    fn test_backlog_updates_schema_static_and_parse_apply() {
        // Schema present from turn 1 on BOTH tools, identical across calls, with enum statuses.
        let schema1 = navigate_tool_schema();
        let schema2 = navigate_tool_schema();
        assert_eq!(
            serde_json::to_value(&schema1).unwrap(),
            serde_json::to_value(&schema2).unwrap()
        );
        assert_eq!(schema1.len(), 3);
        for tool in &schema1 {
            let val = serde_json::to_value(tool).unwrap();
            let props = val
                .pointer("/custom/input_schema/properties")
                .or_else(|| val.pointer("/input_schema/properties"))
                .expect("input_schema properties present");
            let bu = props.get("backlog_updates").expect("backlog_updates field static");
            let statuses = bu.pointer("/items/properties/status/enum").unwrap();
            assert_eq!(statuses, &json!(["queued", "active", "done"]));
            assert_eq!(bu.pointer("/items/required").unwrap(), &json!(["id", "status"]));
        }

        // Parsing valid + skipping malformed entries.
        let input = json!({
            "backlog_updates": [
                {"id": 2, "status": "active"},
                {"id": 1, "status": "done"},
                {"id": 3, "status": "queued"},
                {"id": 99, "status": "done"},
                {"id": 0, "status": "done"},
                {"id": -1, "status": "done"},
                {"id": 4, "status": "bogus"},
                {"status": "done"}
            ]
        });
        let updates = parse_backlog_updates(&input);
        assert_eq!(updates.len(), 4);
        assert!(parse_backlog_updates(&json!({})).is_empty());
        assert!(parse_backlog_updates(&json!({"backlog_updates": "bad"})).is_empty());

        let mut items: Vec<BacklogItem> = Vec::new();
        for t in ["t1", "t2", "t3", "t4"] {
            let _ = add_backlog_item(&mut items, t, "d");
        }
        let _ = update_backlog_status(&mut items, 1, BacklogStatus::Active);
        let applied = apply_backlog_updates(&mut items, &updates);
        assert_eq!(applied, 3, "only existing IDs 1,2,3 update; 99 missing");
        assert_eq!(items[0].status, BacklogStatus::Done);
        assert_eq!(items[1].status, BacklogStatus::Active);
        assert_eq!(items[2].status, BacklogStatus::Queued);
        assert_eq!(items[3].status, BacklogStatus::Queued);

        // Decisions carry backlog_updates and non-reset application never touches history roles.
        let mut dec = sample_decision("", false);
        assert!(dec.backlog_updates.is_empty());
        dec.backlog_updates = updates.clone();
        assert_eq!(dec.backlog_updates[0].id, 2);
    }

    #[test]
    fn test_reset_handoff_text_contains_backlog_and_nav_summary() {
        let mut items: Vec<BacklogItem> = Vec::new();
        let _ = add_backlog_item(&mut items, "Implement T4", "backlog handoff");
        let _ = add_backlog_item(&mut items, "Side issue", "recorded via report_issue");
        let _ = update_backlog_status(&mut items, 1, BacklogStatus::Done);
        let _ = update_backlog_status(&mut items, 2, BacklogStatus::Active);
        let snap = format_backlog_snapshot(&items);

        let text = build_reset_handoff_text(
            "Next goal: T5",
            "NAV_SUMMARY_MARKER: T1-T4 verified",
            &snap,
            "NOTES_MARKER: keep clippy clean",
            "### FRESH FILE work/src/agent/llm.rs\nCARRY_MARKER",
            &[],
        );
        assert!(text.contains("#1 [done] Implement T4"));
        assert!(text.contains("#2 [active] Side issue"));
        assert!(text.contains("Navigator handoff summary:\nNAV_SUMMARY_MARKER: T1-T4 verified"));
        assert!(text.contains("NOTES_MARKER: keep clippy clean"));
        assert!(text.contains("CARRY_MARKER"));
        assert!(text.contains("Next task:\nNext goal: T5"));

        // Verify prefix/phase_start invariant of assembling clean post-reset history.
        let prev = vec![
            LlmMessage::system(DRIVER_SYSTEM_PROMPT),
            LlmMessage::user("Original task:\nimmutable goal"),
            LlmMessage::user("old context"),
        ];
        let new_hist = vec![
            prev.first().cloned().unwrap(),
            prev.get(1).cloned().unwrap(),
            LlmMessage::user(text),
        ];
        assert_eq!(new_hist[0].text, prev[0].text);
        assert_eq!(new_hist[1].text, prev[1].text);
        assert!(matches!(new_hist[0].role, LlmRole::System));
        assert!(matches!(new_hist[1].role, LlmRole::User));
        let phase_start = new_hist.len();
        assert_eq!(phase_start, 3);
        assert!(new_hist.last().unwrap().text.contains("Current backlog snapshot:"));
    }

    fn sample_queued_backlog(titles: &[&str]) -> Vec<BacklogItem> {
        let mut items = Vec::new();
        for t in titles {
            let _ = add_backlog_item(&mut items, t, "test detail");
        }
        items
    }

    fn queued_ids(items: &[BacklogItem]) -> Vec<usize> {
        items
            .iter()
            .filter(|i| i.status == BacklogStatus::Queued)
            .map(|i| i.id)
            .collect()
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn test_task_order_schema_static_and_navigator_prompt_policy() {
        let s1 = navigate_tool_schema();
        let s2 = navigate_tool_schema();
        assert_eq!(s1.len(), 3);
        assert_eq!(
            serde_json::to_value(&s1).unwrap(),
            serde_json::to_value(&s2).unwrap(),
            "navigator tool schema must be static from turn 1"
        );
        for tool in &s1 {
            let val = serde_json::to_value(tool).unwrap();
            let props = val
                .pointer("/custom/input_schema/properties")
                .or_else(|| val.pointer("/input_schema/properties"))
                .expect("properties present");
            let to = props.get("task_order").expect("task_order present on both nav tools");
            assert_eq!(to.get("type").and_then(Value::as_str), Some("array"));
            assert_eq!(
                to.pointer("/items/type").and_then(Value::as_str),
                Some("string")
            );
            let req = val
                .pointer("/custom/input_schema/required")
                .or_else(|| val.pointer("/input_schema/required"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            assert!(
                !req.iter().any(|r| r.as_str() == Some("task_order")),
                "task_order must be optional"
            );
        }

        // Driver tools stay unchanged (task_order belongs only on navigator tools).
        let driver_tools = tools_schema();
        assert!(driver_tools.iter().all(|t| {
            let val = serde_json::to_value(t).unwrap();
            let name = val
                .pointer("/custom/name")
                .or_else(|| val.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            name != "task_order"
        }));

        // Recon-first policy + steering-wheel boundaries present in static prompt.
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("MULTIPLE tasks/subtasks"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("FIRST keep the driver in `explore` phase with NO implementation edits"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("report concrete code findings per task"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("derive `task_order`"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("grounded in real code dependencies"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("`reset_next_goal` set to the goal of the FIRST task in `task_order`"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("`state_note` tracking the current `task_order`"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("NEVER dictate which specific tool to call next"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("NEVER forbid the driver from reading files"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("NEVER push the driver to rush"));
        assert!(NAVIGATOR_SYSTEM_PROMPT.contains("`continue_work` IS THE DEFAULT"));
    }

    #[test]
    fn test_parse_task_order_from_json_and_into_nav_decision() {
        let input = json!({
            "task_order": ["  #3 ", "Token Usage", "", "   ", 42, null, "Fix parser"]
        });
        let parsed = parse_task_order(&input);
        assert_eq!(parsed, strings(&["#3", "Token Usage", "Fix parser"]));

        assert!(parse_task_order(&json!({})).is_empty());
        assert!(parse_task_order(&json!({"task_order": null})).is_empty());
        assert!(parse_task_order(&json!({"task_order": "not-array"})).is_empty());
        assert!(parse_task_order(&json!({"task_order": []})).is_empty());

        // Same extraction path as NavWorkerRuntime::run_job -> NavDecision.
        let mut dec = sample_decision("Recon-derived order after code findings", false);
        dec.phase = "explore".into();
        dec.reset_next_goal = "Start first task in recon order".into();
        dec.task_order = parse_task_order(&input);
        assert_eq!(dec.task_order, strings(&["#3", "Token Usage", "Fix parser"]));
        assert!(!dec.reset_next_goal.is_empty());
    }

    #[test]
    fn test_apply_task_order_by_numeric_and_hash_ids() {
        let mut items = sample_queued_backlog(&["Alpha", "Beta", "Gamma", "Delta", "Epsilon"]);
        let result = apply_task_order(&mut items, &strings(&["3", "#1", "5"]));
        assert_eq!(queued_ids(&items), vec![3, 1, 5, 2, 4]);
        assert_eq!(
            result,
            strings(&["#3 Gamma", "#1 Alpha", "#5 Epsilon", "#2 Beta", "#4 Delta"])
        );

        // Pure numeric token matches exact ID only, never title substring ("1" must not match "Task 10").
        let mut items2 = sample_queued_backlog(&["Task 10", "Task 1", "Task 2"]);
        // ids are 1 ("Task 10"), 2 ("Task 1"), 3 ("Task 2").
        let _ = apply_task_order(&mut items2, &strings(&["2"]));
        assert_eq!(queued_ids(&items2), vec![2, 1, 3]);
    }

    #[test]
    fn test_apply_task_order_by_title_substring_case_insensitive() {
        let mut items = sample_queued_backlog(&[
            "Fix Parser Bug",
            "Add Async Worker",
            "Token Usage Tracking",
            "Update Docs",
        ]);
        let _ = apply_task_order(
            &mut items,
            &strings(&["token USAGE", "parser", "aSyNc wOrKeR"]),
        );
        assert_eq!(queued_ids(&items), vec![3, 1, 2, 4]);

        // Partial substring matching also works.
        let mut items2 = sample_queued_backlog(&["Write tests", "Refactor module", "Update docs"]);
        let _ = apply_task_order(&mut items2, &strings(&["refact", "docs"]));
        assert_eq!(queued_ids(&items2), vec![2, 3, 1]);
    }

    #[test]
    fn test_apply_task_order_unmatched_and_duplicates_preserved() {
        let mut items = sample_queued_backlog(&["one", "two", "three", "four", "five"]);
        // "parser"/duplicate overlap matched once; unmatched queued stay last in prior relative order.
        let mut overlap = sample_queued_backlog(&["Parser A", "Parser B", "Worker C", "Docs D"]);
        let _ = apply_task_order(
            &mut overlap,
            &strings(&["parser b", "Parser", "nonexistent", "99"]),
        );
        assert_eq!(queued_ids(&overlap), vec![2, 1, 3, 4]);

        let before_ids: Vec<usize> = items.iter().map(|i| i.id).collect();
        let _ = apply_task_order(&mut items, &strings(&["four", "no-such-task"]));
        assert_eq!(queued_ids(&items), vec![4, 1, 2, 3, 5]);
        assert_eq!(before_ids.len(), items.len(), "no items lost or duplicated");
    }

    #[test]
    fn test_apply_task_order_active_first_and_empty_order_unchanged() {
        // Empty order leaves backlog completely unchanged (including statuses and positions).
        let mut base = sample_queued_backlog(&["t1", "t2", "t3"]);
        let _ = update_backlog_status(&mut base, 2, BacklogStatus::Active);
        let before = base.clone();
        let ret_empty = apply_task_order(&mut base, &[]);
        assert_eq!(base, before);
        assert_eq!(ret_empty, strings(&["#1 t1", "#3 t3"]));
        let _ = apply_task_order(&mut base, &strings(&["  ", ""]));
        assert_eq!(base, before);

        // Active items stay first even when omitted from order or listed last.
        let mut items = sample_queued_backlog(&["t1", "t2", "t3", "t4"]);
        let _ = update_backlog_status(&mut items, 3, BacklogStatus::Active);
        let _ = update_backlog_status(&mut items, 1, BacklogStatus::Done);
        let _ = apply_task_order(&mut items, &strings(&["t4", "t3", "t2"]));
        assert_eq!(items[0].id, 3);
        assert_eq!(items[0].status, BacklogStatus::Active);
        assert_eq!(items[1].id, 1, "Done items follow Active items");
        assert_eq!(items[1].status, BacklogStatus::Done);
        assert_eq!(queued_ids(&items), vec![4, 2]);
    }

    #[test]
    fn test_task_order_updates_current_task_order_persists_and_appears_in_obs_and_handoff() {
        let mut inner = make_driver_inner_for_test();
        assert!(inner.current_task_order.is_empty());

        let mut backlog = sample_queued_backlog(&[
            "Implement async worker",
            "Add usage struct",
            "Wire reset handoff",
        ]);

        // Simulate navigator decision from recon JSON -> step() application.
        let nav_input = json!({"task_order": ["Add usage struct", "#3", "Implement async worker"]});
        let mut dec = sample_decision("Recon found usage struct is a shared dependency", false);
        dec.task_order = parse_task_order(&nav_input);
        assert!(update_current_task_order(
            &mut inner.current_task_order,
            &dec.task_order
        ));
        let _ = apply_task_order(&mut backlog, &dec.task_order);

        assert_eq!(
            inner.current_task_order,
            strings(&["Add usage struct", "#3", "Implement async worker"])
        );
        assert_eq!(queued_ids(&backlog), vec![2, 3, 1]);

        // Empty subsequent decision preserves current_task_order across later turns.
        assert!(!update_current_task_order(&mut inner.current_task_order, &[]));
        assert!(!update_current_task_order(&mut inner.current_task_order, &strings(&["  "])));
        assert_eq!(inner.current_task_order.len(), 3);

        // Observations surface persistent current_task_order + backlog order to navigator.
        let obs = LlmAgent::build_navigator_obs(&inner, "preview", 10_000, &backlog, 2);
        assert!(obs.contains("Current task_order: Add usage struct -> #3 -> Implement async worker"));
        let pos_usage = obs.find("#2 [queued] Add usage struct").unwrap();
        let pos_handoff = obs.find("#3 [queued] Wire reset handoff").unwrap();
        assert!(pos_usage < pos_handoff);

        // Reset handoff includes explicit ordered plan + backlog + recon rationale when non-empty.
        let snap = format_backlog_snapshot(&backlog);
        let handoff = build_reset_handoff_text(
            "Start first task in task_order: Add usage struct",
            "Recon rationale: usage struct shared by worker and reset",
            &snap,
            "notes: preserve prefix",
            "### FRESH FILE work/src/agent/llm.rs\ncode",
            &inner.current_task_order,
        );
        assert!(handoff.contains("Ordered execution plan (from code recon):"));
        assert!(handoff.contains("1. Add usage struct\n2. #3\n3. Implement async worker"));
        assert!(handoff.contains("Recon rationale: usage struct shared by worker and reset"));
        assert!(handoff.contains("#2 [queued] Add usage struct"));
        assert!(handoff.contains("notes: preserve prefix"));
        assert!(handoff.contains("code"));

        // When current_task_order is empty, ordered plan block is omitted.
        let handoff_empty = build_reset_handoff_text(
            "next goal",
            "summary",
            &snap,
            "notes",
            "carry",
            &[],
        );
        assert!(!handoff_empty.contains("Ordered execution plan (from code recon):"));
        assert_eq!(format_ordered_plan_block(&[]), "");
    }
}
