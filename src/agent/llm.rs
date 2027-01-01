use super::{Agent, AgentError, AgentResponse};
use crate::response::{edit_command, parse_response};
use crate::state::State;
use crate::types::{BlockMode, ParsedBlock};
use anthropic::types::messages::{
    ContentBlockDelta, ContentBlockStartEventContentBlock, MessageCreateParams, MessageParam,
    MessageStreamEvent, Tool, ToolInputSchema, ToolUnion,
};
use anthropic::{Client, ClientBuilder};
use async_trait::async_trait;
use futures_util::stream::StreamExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt::Write;
use tracing::{error, info, warn};

const TOOL_SYSTEM_NOTE: &str = "\
## Tool calling mode (mandatory)
Use the provided tools (`exec`, `watch`, `file`, `close`, `ask`, `write`, `edit`, `task_complete`) to act.
Do NOT write markdown code blocks or heredocs — call the tools directly. You may write brief prose explaining your actions.
Project files are under `work/` (symlink to the project root): use paths like `work/src/main.rs` for `file`, `write`, `edit` and `cd work && ...` for shell commands.
Before calling `edit` on a path, make sure you have viewed it with `file` (or just wrote it) in an earlier tick and pass exact `search` text that appears once.
Only call `task_complete` when the task is fully done and verified by results seen in previous ticks.";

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
            "Run a shell command ONCE in the session workspace; its output is cached and shown next tick. Title identifies the window.",
            json!({"title": {"type": "string"}, "command": {"type": "string", "description": "Shell command, e.g. cd work && cargo test"}}),
            &["title", "command"],
        ),
        tool_def(
            "watch",
            "Run a shell command every tick in window `title` (use for live status or repeated checks).",
            json!({"title": {"type": "string"}, "command": {"type": "string"}}),
            &["title", "command"],
        ),
        tool_def(
            "file",
            "Open a file window: show file content with line numbers every tick (path like work/src/main.rs). Required before `edit`.",
            json!({"path": {"type": "string"}}),
            &["path"],
        ),
        tool_def(
            "close",
            "Close a window by title to remove it from context.",
            json!({"title": {"type": "string"}}),
            &["title"],
        ),
        tool_def(
            "ask",
            "Ask the user a question and receive the answer on the next tick.",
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
            "Replace exact `search` text with `replace` in file `path`. `search` must appear exactly once in the file view. To delete lines set `replace` to empty string.",
            json!({"path": {"type": "string"}, "search": {"type": "string"}, "replace": {"type": "string"}}),
            &["path", "search", "replace"],
        ),
        tool_def(
            "task_complete",
            "Finish the session immediately with a final result summary. Call ONLY when the task is fully completed and verified.",
            json!({"summary": {"type": "string"}}),
            &["summary"],
        ),
    ]
}

fn str_field(input: &Value, key: &str) -> String {
    input
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn assistant_history_text(out: &LlmCallOutput) -> String {
    if !out.text.trim().is_empty() {
        return out.text.trim().to_string();
    }
    let calls: Vec<String> = out
        .tool_calls
        .iter()
        .filter_map(|c| {
            c.get("name")
                .and_then(Value::as_str)
                .map(|n| format!("{n}({})", c.get("input").map_or_else(|| "{}".into(), ToString::to_string)))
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

pub struct LlmAgent {
    model: String,
    client: Client,
    max_tokens: i64,
    pub tui: bool,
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
        Ok(Self {
            model,
            client,
            max_tokens,
            tui: false,
        })
    }
}

const MAX_RETRIES: usize = 3;

#[async_trait]
impl Agent for LlmAgent {
    #[allow(clippy::too_many_lines)]
    async fn step(&self, state: &State) -> Result<AgentResponse, AgentError> {
        let messages = state_to_messages(state);
        let out = self.call_llm(&messages, true).await?;
        let assistant_hist = assistant_history_text(&out);

        let mut resp = response_from_tools(out);
        info!(
            "llm step: parsed {} segments (tool bridge), complete={}, task {} bytes",
            resp.segments.len(),
            resp.complete,
            resp.task.len()
        );
        let mut re_messages = messages;
        re_messages.push(LlmMessage::assistant(assistant_hist));

        for attempt in 1..=MAX_RETRIES {
            let edit_violations = check_edit_violations(&resp.segments, &state.outputs);
            let has_heredoc_violations = !resp.heredoc_violations.is_empty();
            let has_edit_violations =
                !edit_violations.is_empty() || !resp.edit_parse_errors.is_empty();

            if !has_heredoc_violations && !has_edit_violations {
                break;
            }

            let mut complaint = String::new();
            if has_heredoc_violations {
                complaint.push_str(
                    "Write and edit blocks MUST use heredoc syntax: \
                     the content must start with <<'TAIDELIM' and end with TAIDELIM on its own line. \
                     Violations: ",
                );
                complaint.push_str(&resp.heredoc_violations.join(", "));
                complaint.push_str(". ");
            }
            if has_edit_violations {
                complaint.push_str(
                    "Edit block line references do not match the current file output, \
                     or edit commands could not be parsed. \
                     Each line reference must exactly match a line from the file view output. \
                     Violations: ",
                );
                let mut all: Vec<String> = resp.edit_parse_errors.clone();
                all.extend(edit_violations);
                complaint.push_str(&all.join(", "));
                complaint.push_str(". ");
            }
            complaint.push_str("Call `edit` or `write` tools again with corrected parameters. Fix the violating edits.");
            re_messages.push(LlmMessage::user(complaint.as_str()));

            let re_out = self.call_llm(&re_messages, true).await?;
            let re_hist = assistant_history_text(&re_out);
            let re_resp = response_from_tools(re_out);

            info!(
                "llm step: re-prompt attempt {}/{}, parsed {} segments",
                attempt,
                MAX_RETRIES,
                re_resp.segments.len()
            );

            if !re_resp.task.is_empty() {
                resp.task = re_resp.task;
            }

            // Collect windows that still have parse/heredoc errors in the re-response
            let bad_re_windows: std::collections::HashSet<String> = re_resp
                .heredoc_violations
                .iter()
                .chain(&re_resp.edit_parse_errors)
                .filter_map(|e| {
                    // e.g. "write:readme.md — ..." or "edit:src/main.rs — ..."
                    let prefix = e.split_once(" — ")?.0;
                    let (_, window) = prefix.split_once(':')?;
                    Some(window.to_string())
                })
                .collect();

            // Remove original segments for windows addressed by the re-response
            let re_windows: std::collections::HashSet<String> =
                re_resp.segments.iter().map(|s| s.window.clone()).collect();
            resp.segments.retain(|s| !re_windows.contains(&s.window));

            // Add clean segments from the re-response
            resp.segments.extend(
                re_resp
                    .segments
                    .into_iter()
                    .filter(|s| !bad_re_windows.contains(&s.window)),
            );

            // Update violations for next check
            resp.heredoc_violations = re_resp.heredoc_violations;
            resp.edit_parse_errors = re_resp.edit_parse_errors;

            re_messages.push(LlmMessage::assistant(re_hist));
        }

        // Final validation after all retries
        let final_edit_violations = check_edit_violations(&resp.segments, &state.outputs);
        let final_has_heredoc = !resp.heredoc_violations.is_empty();
        let final_has_edit =
            !final_edit_violations.is_empty() || !resp.edit_parse_errors.is_empty();

        if final_has_heredoc || final_has_edit {
            let mut all_violations: Vec<String> = Vec::new();
            all_violations.extend(resp.heredoc_violations);
            all_violations.extend(resp.edit_parse_errors);
            all_violations.extend(final_edit_violations);
            return Err(AgentError::InvalidResponse(all_violations));
        }

        if !resp.complete {
            info!("llm step: generating task summary...");
            let task_messages = build_task_messages(state, &resp);
            match self.call_llm(&task_messages, false).await {
                Ok(task_out) => {
                    info!(
                        "llm step: task summary generated ({} bytes)",
                        task_out.text.len()
                    );
                    resp.task = task_out.text.trim().to_string();
                }
                Err(e) => {
                    warn!("failed to generate task summary: {e}");
                }
            }
        }

        Ok(resp)
    }
}

impl LlmAgent {
    async fn call_llm(
        &self,
        messages: &[LlmMessage],
        use_tools: bool,
    ) -> Result<LlmCallOutput, AgentError> {
        info!("llm: building request for model '{}' (tools={})", self.model, use_tools);

        let mut systems: Vec<String> = Vec::new();
        let mut turn_messages: Vec<MessageParam> = Vec::new();
        for m in messages {
            match m.role {
                LlmRole::System => systems.push(m.text.clone()),
                LlmRole::User => turn_messages.push(MessageParam::user(m.text.clone())),
                LlmRole::Assistant => turn_messages.push(MessageParam::assistant(m.text.clone())),
            }
        }
        if use_tools {
            systems.push(TOOL_SYSTEM_NOTE.to_string());
        }

        let mut params = MessageCreateParams::new(
            self.model.as_str(),
            turn_messages,
            self.max_tokens,
        );
        if !systems.is_empty() {
            params = params.system(systems.join("\n\n"));
        }
        if use_tools {
            params = params.tools(tools_schema());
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
}

#[must_use]
fn state_to_messages(state: &State) -> Vec<LlmMessage> {
    let mut ms: Vec<LlmMessage> = vec![LlmMessage::system(state.system.clone())];

    let (regular, dashboard): (Vec<_>, Vec<_>) = state.segments.iter().partition(|s| !s.dashboard);

    for segment in regular {
        let agent_text = crate::response::serialize_blocks(std::slice::from_ref(segment));
        if !agent_text.trim().is_empty() {
            ms.push(LlmMessage::assistant(agent_text));
        }
        ms.push(build_user_window_message(segment, state));
    }

    for segment in dashboard {
        let agent_text = crate::response::serialize_blocks(std::slice::from_ref(segment));
        if !agent_text.trim().is_empty() {
            ms.push(LlmMessage::assistant(agent_text));
        }
        ms.push(build_user_window_message(segment, state));
    }

    let mut body = String::new();
    if !state.task.is_empty() {
        body.push_str("## Task\n");
        body.push_str(&state.task);
        body.push_str("\n\n");
    }
    body.push_str(&render_window_summary(state));
    body.push_str("\n\n");
    body.push_str(&state.instructions);

    ms.push(LlmMessage::user(body));
    ms
}

fn build_user_window_message(segment: &ParsedBlock, state: &State) -> LlmMessage {
    let mut text = String::new();
    writeln!(text, "## [{}]", segment.window).ok();
    if let Some(output) = state.outputs.get(&segment.window) {
        if !output.stdout.is_empty() {
            write!(text, "{}", output.stdout).ok();
            if !output.stdout.ends_with('\n') {
                writeln!(text).ok();
            }
        }
        write!(text, "exit {}\n\n", output.exit_code).ok();
    } else {
        writeln!(text, "UNKNOWN OUTPUT\n").ok();
    }
    LlmMessage::user(text)
}

fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

fn render_window_summary(state: &State) -> String {
    let mut body = String::from("== Windows ==\n");
    let mut total_tokens: usize = estimate_tokens(&state.system);
    total_tokens += estimate_tokens(&state.instructions);
    if !state.task.is_empty() {
        total_tokens += estimate_tokens(&state.task);
    }

    for segment in &state.segments {
        if let Some(output) = state.outputs.get(&segment.window) {
            let tokens = estimate_tokens(&output.stdout);
            total_tokens += tokens;
            let is_dashboard = segment.dashboard;
            let tag = if is_dashboard { "dashboard" } else { "active" };
            Write::write_fmt(
                &mut body,
                format_args!("{}: ~{} tok ({})\n", segment.window, tokens, tag),
            )
            .ok();
        }
    }

    Write::write_fmt(
        &mut body,
        format_args!(
            "\n== Context: ~{total_tokens} tokens | Tick #{} ==",
            state.tick_n
        ),
    )
    .ok();
    body
}

#[must_use]
fn build_task_messages(state: &State, resp: &AgentResponse) -> Vec<LlmMessage> {
    let mut context = String::new();

    if !state.outputs.is_empty() {
        let _ = writeln!(context, "## Known results from previous ticks");
        for (key, out) in &state.outputs {
            let status = if out.exit_code == 0 { "OK" } else { "FAIL" };
            let preview: String = out.stdout.chars().take(80).collect();
            let _ = writeln!(
                context,
                "- {}: exit {} ({}, {} chars) — {}",
                key,
                out.exit_code,
                status,
                out.stdout.len(),
                preview
            );
        }
        let _ = writeln!(context);
    }

    if !state.task.is_empty() {
        let _ = writeln!(
            context,
            "## Previous task (for context only)\n{}\n",
            state.task
        );
    }

    if !resp.reasoning.is_empty() {
        let _ = writeln!(
            context,
            "## Agent reasoning this tick\n{}\n",
            resp.reasoning
        );
    }

    if !resp.segments.is_empty() {
        let _ = writeln!(
            context,
            "## Agent's full raw response (prose + commands)\n``````markdown\n{}\n``````\n",
            crate::response::serialize_blocks(&resp.segments)
        );
    }

    let prompt = r#"You are the navigator in a pair programming session with an AI agent (the driver). The driver has zero memory between ticks and relies entirely on your task note.

The driver operates in ticks:
1. Wakes up with ZERO memory. Sees only your task note + current system state.
2. Reasons and decides what to do.
3. Sends commands.
4. Commands execute. Results appear on the NEXT tick.
5. You see the driver's full response (prose + commands) and known results.

Your job: write the task/status note that the driver will see at step 1 of the next tick.

Format (use ALL sections):
Goal: [original goal from Previous task — preserve exactly]
Plan:
[x] completed subtask
[ ] pending subtask
[ ] pending subtask
Log: [last 3-5 actions across ticks; collapse older ones into summaries like "Ticks 2-4: explored codebase"]
Done: [what was accomplished this tick]
Known: [confirmed facts and state]
Next: [concrete next step]

Rules:
- Plan is your todo list / roadmap. Update it every tick. Mark completed items [x], add new items as they emerge, remove irrelevant ones.
- Log is a rolling window of recent driver actions. Keep 3-5 most recent entries. When older entries become irrelevant, collapse them into a single summary line.
- Detect circular trajectories using Log. If the driver repeats an action already logged, call it out explicitly and propose a different angle.
- Question flawed assumptions. If the driver's reasoning is wrong, say so and explain why.
- Commands the driver JUST sent have NOT executed yet. Their results are unknown.
- Be specific. Write enough to capture the essential context, but keep it concise.
- If the original goal has been fully achieved, say so explicitly and set the next step to "Finish — use task:complete"."#;

    let mut messages: Vec<LlmMessage> = vec![
        LlmMessage::system("You are the navigator in a pair programming session with an AI agent (the driver). The driver has zero memory between ticks and relies entirely on your task note. You see the driver's reasoning, prose, and commands, plus brief previews of command outputs (not full files or large outputs). Your job is to track the overall strategy, detect circular reasoning, question flawed assumptions, and set a clear task for the next tick. You are NOT the driver. Do not write code or commands."),
        LlmMessage::user(context),
    ];

    if !resp.segments.is_empty() {
        let raw = crate::response::serialize_blocks(&resp.segments);
        messages.push(LlmMessage::assistant(raw));
    }

    messages.push(LlmMessage::user(prompt));
    messages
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
}
