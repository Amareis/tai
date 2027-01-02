use crate::agent::{Agent, AgentResponse};
use crate::backend::Backend;
use crate::response::edit_command;
use crate::session::SessionDir;
use crate::state::State;
use crate::types::{BlockMode, ParsedBlock};
use std::collections::HashMap;
use std::fmt::Write as _;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::{debug, info, warn};

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("agent error: {0}")]
    Agent(#[from] crate::agent::AgentError),

    #[error("edit error: {0}")]
    Edit(#[from] edit_command::EditError),

    #[error("Ctrl-C received")]
    Interrupted,
}

pub struct Server {
    session: SessionDir,
    back: Box<dyn Backend>,
    pub agent: Box<dyn Agent>,
    pub debug: bool,
    pub max_ticks: Option<u64>,
    pub tui: bool,
    pub no_delegate: bool,
}

impl Server {
    #[must_use]
    pub fn new(session: SessionDir, back: Box<dyn Backend>, agent: Box<dyn Agent>) -> Self {
        Self {
            session,
            back,
            agent,
            debug: false,
            max_ticks: None,
            tui: false,
            no_delegate: false,
        }
    }

    pub async fn run(&mut self) -> Result<(), CoreError> {
        info!("run: starting server");

        let (mut state, mut response) = {
            let segments = self.session.read_index().await;
            let outputs = self.session.read_all_outputs(&segments).await;
            let system = self.session.read_system_prompt().await;
            let instructions = self.session.read_instructions().await;
            let tick = self.session.read_tick(0).await;
            let response = self
                .session
                .read_tick_response(tick)
                .await
                .unwrap_or_default();

            let mut state = State::build(system, instructions, segments, outputs, tick);
            state.task.clone_from(&response.task);
            state.workspace = self.session.workspace().to_path_buf();
            (state, response)
        };

        info!(
            "run: {} initial segments, entering tick loop",
            state.segments.len()
        );

        loop {
            state.system = self.session.read_system_prompt().await;
            state.instructions = self.session.read_instructions().await;

            let prev_state = state.clone();
            let result = {
                let tick_fut = self.tick_tack(&mut state, Some(response));

                tokio::select! {
                    res = tick_fut => res,
                    _ = tokio::signal::ctrl_c() => {
                        info!("run: ctrl+c received, exiting");
                        Err(CoreError::Interrupted)
                    }
                }
            };

            // Persist output changes and current state
            self.sync_outputs(&prev_state.outputs, &state.outputs).await;
            self.commit_state(&state).await;
            self.write_step(&state).await;

            match result {
                Err(e) => {
                    // Persist state since apply_response already applied side effects
                    if !matches!(e, CoreError::Interrupted) {
                        warn!("tick error: {}", e);
                    }
                    if !state.task.is_empty() {
                        println!("\n{}", state.task);
                    }
                    if self.tui {
                        self.session.print_banner();
                    }
                    return Err(e);
                }
                Ok(None) => {
                    // Session completed
                    if !state.task.is_empty() {
                        println!("\n{}", state.task);
                    }
                    break;
                }
                Ok(Some(new_response)) => {
                    response = new_response;
                    self.session
                        .write_tick_response(state.tick_n, &response)
                        .await;
                }
            }

            if let Some(max) = self.max_ticks
                && state.tick_n >= max
            {
                break;
            }

            if self.debug {
                if self.tui {
                    self.session.print_banner();
                }
                break;
            }
        }

        Ok(())
    }

    pub async fn tick_tack(
        &mut self,
        state: &mut State,
        resp: Option<AgentResponse>,
    ) -> Result<Option<AgentResponse>, CoreError> {
        let completed = if let Some(resp) = resp {
            self.apply_response(state, resp).await
        } else {
            state.is_completed
        };

        let tick_n = state.tick_n;
        if completed {
            info!("tick #{tick_n}: state completed");
            return Ok(None);
        }

        info!(
            "tick #{tick_n}: state updated (now {} segments), calling agent",
            state.segments.len()
        );

        let response = self.agent.step(state).await?;
        info!(
            "tick #{tick_n}: agent responded ({} segments, task {} bytes)",
            response.segments.len(),
            response.task.len()
        );

        info!("tick #{tick_n}: done");
        Ok(Some(response))
    }

    #[allow(clippy::too_many_lines)]
    async fn apply_response(&self, state: &mut State, response: AgentResponse) -> bool {
        if state.is_complete() {
            return true;
        }

        state.tick_n += 1;
        state.task.clone_from(&response.task);

        let State {
            outputs,
            segments,
            tick_n,
            ..
        } = state;

        info!("tick #{tick_n}: start");

        let mut close_blocks: Vec<&ParsedBlock> = Vec::new();
        let mut ask_blocks: Vec<&ParsedBlock> = Vec::new();
        let mut exec_blocks: Vec<&ParsedBlock> = Vec::new();
        let mut watch_blocks: Vec<&ParsedBlock> = Vec::new();
        let mut file_blocks: Vec<&ParsedBlock> = Vec::new();
        let mut write_blocks: Vec<&ParsedBlock> = Vec::new();
        let mut edit_blocks: Vec<&ParsedBlock> = Vec::new();
        let mut delegate_blocks: Vec<&ParsedBlock> = Vec::new();

        for block in &response.segments {
            match block.mode {
                BlockMode::Close => close_blocks.push(block),
                BlockMode::Ask => ask_blocks.push(block),
                BlockMode::Exec => exec_blocks.push(block),
                BlockMode::Watch => watch_blocks.push(block),
                BlockMode::File => file_blocks.push(block),
                BlockMode::Write => write_blocks.push(block),
                BlockMode::Edit(_) => edit_blocks.push(block),
                BlockMode::Delegate => delegate_blocks.push(block),
                BlockMode::Task => {}
            }
        }

        for block in &close_blocks {
            outputs.remove(&block.window);
            segments.retain(|s| s.window != block.window);
        }

        for block in &ask_blocks {
            let answer = ask_user(&block.content).await;
            info!("answer: '{}'", answer);
            let output = crate::backend::CmdOutput {
                exit_code: 0,
                stdout: answer,
            };
            outputs.insert(block.window.clone(), output);
            upsert_segment(segments, (*block).clone());
        }

        for block in &write_blocks {
            debug!("execute: '{}' write", block.window);
            let cmd = format!(
                "cat > {} << 'TAIWRITE'\n{}\nTAIWRITE",
                block.window, block.content
            );
            let _output = self.back.run(&block.window, &cmd).await;

            let file_view = self.back.file(&block.window).await;
            outputs.insert(block.window.clone(), file_view);

            move_to_end(segments, &block.window);
            upsert_segment(segments, (*block).clone());
        }

        let mut edit_groups: HashMap<String, Vec<&ParsedBlock>> = HashMap::new();
        for block in &edit_blocks {
            edit_groups
                .entry(block.window.clone())
                .or_default()
                .push(block);
        }

        for (path, blocks) in &edit_groups {
            let mut all_commands = Vec::new();
            let mut edit_err: Option<edit_command::EditError> = None;

            for block in blocks {
                if let BlockMode::Edit(ref cmd_opt) = block.mode {
                    match cmd_opt.as_ref() {
                        None => {
                            edit_err = Some(edit_command::EditError::Parse {
                                line: 0,
                                message: "edit command not parsed".to_string(),
                            });
                            break;
                        }
                        Some(cmd) => {
                            all_commands.push(cmd.clone());
                        }
                    }
                }
            }

            if let Some(e) = edit_err {
                warn!("edit error for {path}: {e}");
                let output = crate::backend::CmdOutput {
                    exit_code: 1,
                    stdout: format!("edit error: {e}"),
                };
                outputs.insert(path.clone(), output);
                continue;
            }

            if all_commands.is_empty() {
                continue;
            }

            // Свежий диск, а не кэш окна `outputs`: правки через `exec`/предыдущие команды не должны затираться старым снимком.
            let abs_path = self.session.workspace().join(path);
            let file_content = match tokio::fs::read_to_string(&abs_path).await {
                Ok(content) => content,
                Err(e) => {
                    warn!("edit error for {path}: failed to read fresh file: {e}");
                    let output = crate::backend::CmdOutput {
                        exit_code: 1,
                        stdout: format!("edit error: failed to read {path} from disk: {e}"),
                    };
                    outputs.insert(path.clone(), output);
                    continue;
                }
            };

            let mut edit_data = Vec::new();
            let mut ranges = Vec::new();
            for cmd in &all_commands {
                match edit_command::validate_search_unique(cmd, &file_content) {
                    Ok(pos) => {
                        ranges.push((pos, pos + cmd.search.len()));
                        edit_data.push((pos, cmd.search.as_str(), cmd.replace.as_str()));
                    }
                    Err(e) => {
                        edit_err = Some(e);
                        break;
                    }
                }
            }

            if let Some(e) = edit_err {
                warn!("edit error for {path}: {e}");
                let output = crate::backend::CmdOutput {
                    exit_code: 1,
                    stdout: format!("edit error: {e}"),
                };
                outputs.insert(path.clone(), output);
                continue;
            }

            if let Err(e) = edit_command::validate_no_overlaps(&ranges) {
                warn!("edit error for {path}: {e}");
                let output = crate::backend::CmdOutput {
                    exit_code: 1,
                    stdout: format!("edit error: {e}"),
                };
                outputs.insert(path.clone(), output);
                continue;
            }

            let new_content = edit_command::apply_edits(&file_content, &edit_data);
            if let Err(e) = tokio::fs::write(&abs_path, &new_content).await {
                warn!("edit error for {path}: failed to write file: {e}");
                let output = crate::backend::CmdOutput {
                    exit_code: 1,
                    stdout: format!("edit error: failed to write file: {e}"),
                };
                outputs.insert(path.clone(), output);
                continue;
            }

            let report = edit_command::format_edit_diff_report(path, &file_content, &new_content);
            let output = crate::backend::CmdOutput {
                exit_code: 0,
                stdout: report,
            };
            outputs.insert(path.clone(), output);

            move_to_end(segments, path);
            if let Some(first) = blocks.first() {
                upsert_segment(segments, (*first).clone());
            }
        }

        for block in &exec_blocks {
            debug!("execute: '{}' exec", block.window);
            let output = self.back.run(&block.window, &block.content).await;
            outputs.insert(block.window.clone(), output);
            upsert_segment(segments, (*block).clone());
        }

        for block in &delegate_blocks {
            if outputs.contains_key(&block.window) {
                debug!("delegate: '{}' cached", block.window);
                continue;
            }
            if self.no_delegate {
                outputs.insert(
                    block.window.clone(),
                    crate::backend::CmdOutput {
                        exit_code: 1,
                        stdout: "delegate disabled".to_string(),
                    },
                );
                upsert_segment(segments, (*block).clone());
                continue;
            }
            debug!("delegate: '{}' starting", block.window);
            let exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("tai"));
            let child_path = self
                .session
                .session_path()
                .join("delegates")
                .join(&block.window);
            let mut cmd = format!(
                "{} {}",
                shell_escape(&exe.to_string_lossy()),
                shell_escape(&child_path.to_string_lossy()),
            );
            if let Some(max) = self.max_ticks {
                let _ = write!(cmd, " --max-ticks {max}");
            }
            let _ = write!(cmd, " --no-delegate");
            let _ = write!(cmd, " <<'TAIEOF'\n{}\nTAIEOF", block.content);
            let output = self.back.run(&block.window, &cmd).await;
            outputs.insert(block.window.clone(), output);
            upsert_segment(segments, (*block).clone());
        }

        for block in file_blocks {
            upsert_segment(segments, block.clone());
        }

        for block in watch_blocks {
            upsert_segment(segments, (*block).clone());
        }

        for block in segments {
            if block.mode == BlockMode::Watch || block.mode == BlockMode::File {
                debug!("execute: '{}' watch", block.window);
                let output = if block.mode == BlockMode::File {
                    self.back.file(&block.window).await
                } else {
                    self.back.run(&block.window, &block.content).await
                };
                outputs.insert(block.window.clone(), output);
            }
        }

        state.is_completed = response.complete;
        state.is_completed
    }

    async fn sync_outputs(
        &self,
        old: &HashMap<String, crate::backend::CmdOutput>,
        new: &HashMap<String, crate::backend::CmdOutput>,
    ) {
        for key in old.keys() {
            if !new.contains_key(key) {
                self.session.remove_out(key).await;
            }
        }
        for (key, val) in new {
            if old.get(key) != Some(val) {
                self.session.write_out(key, val).await;
            }
        }
    }

    async fn commit_state(&self, state: &State) {
        self.session.write_index(&state.segments).await;
        self.session.write_tick(state.tick_n).await;
    }

    async fn write_step(&self, state: &State) {
        let steps_dir = self.session.internal_path().join("steps");
        if let Err(e) = tokio::fs::create_dir_all(&steps_dir).await {
            warn!("failed to create steps dir: {e}");
            return;
        }
        let path = steps_dir.join(format!("{}.md", state.tick_n));

        let mut text = format!("# Tick {}\n\n", state.tick_n);
        let _ = write!(text, "## Task\n\n{}\n\n", state.task);
        let _ = write!(text, "## Completed\n\n{}\n\n", state.is_completed);
        text.push_str("## Segments\n\n");
        for seg in &state.segments {
            let _ = writeln!(text, "- `{}` (mode: `{}`)", seg.window, seg.mode);
        }
        text.push_str("\n## Outputs\n\n");
        for (key, out) in &state.outputs {
            let preview: String = out.stdout.chars().take(200).collect();
            let _ = write!(
                text,
                "- `{key}`: exit {} ({} chars)\n```\n{preview}\n```\n",
                out.exit_code,
                out.stdout.len(),
            );
        }

        if let Err(e) = tokio::fs::write(&path, text).await {
            warn!("failed to write step file: {e}");
        }
    }
}

fn upsert_segment(segments: &mut Vec<ParsedBlock>, block: ParsedBlock) {
    if let Some(pos) = segments.iter().position(|s| s.window == block.window) {
        if let Some(seg) = segments.get_mut(pos) {
            *seg = block;
        }
    } else {
        segments.push(block);
    }
}

fn move_to_end(segments: &mut Vec<ParsedBlock>, window: &str) {
    if let Some(idx) = segments.iter().position(|s| s.window == window) {
        let seg = segments.remove(idx);
        segments.push(seg);
    }
}

async fn ask_user(question: &str) -> String {
    use std::io::Write;
    println!("\n? {question}");
    print!("> ");
    std::io::stdout().flush().ok();
    read_line().await.trim_end().to_string()
}

async fn read_line() -> String {
    let stdin = tokio::io::stdin();
    let reader = BufReader::new(stdin);
    let mut lines = reader.lines();
    lines
        .next_line()
        .await
        .unwrap_or_else(|e| Some(e.to_string()))
        .unwrap_or_else(|| "NONE".to_string())
}

fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ParsedBlock;
    use crate::types::BlockMode;

    fn make_block(window: &str, mode: BlockMode) -> ParsedBlock {
        ParsedBlock {
            window: window.to_string(),
            mode,
            content: String::new(),
            prose: None,
            dashboard: false,
        }
    }

    #[test]
    fn test_upsert_segment_new() {
        let mut segments = vec![];
        upsert_segment(&mut segments, make_block("win1", BlockMode::Watch));
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].window, "win1");
    }

    #[test]
    fn test_upsert_segment_replace() {
        let mut segments = vec![make_block("win1", BlockMode::Watch)];
        let replacement = ParsedBlock {
            window: "win1".to_string(),
            mode: BlockMode::Exec,
            content: "new content".to_string(),
            prose: Some("updated".to_string()),
            dashboard: true,
        };
        upsert_segment(&mut segments, replacement);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].content, "new content");
        assert_eq!(segments[0].mode, BlockMode::Exec);
    }

    #[test]
    fn test_upsert_segment_multiple() {
        let mut segments = vec![
            make_block("a", BlockMode::Watch),
            make_block("b", BlockMode::Exec),
        ];
        upsert_segment(&mut segments, make_block("c", BlockMode::File));
        assert_eq!(segments.len(), 3);
        upsert_segment(&mut segments, ParsedBlock {
            window: "b".to_string(),
            mode: BlockMode::Close,
            content: String::new(),
            prose: None,
            dashboard: false,
        });
        assert_eq!(segments.len(), 3);
        assert_eq!(segments[1].mode, BlockMode::Close);
    }

    #[test]
    fn test_move_to_end_existing() {
        let mut segments = vec![
            make_block("a", BlockMode::Watch),
            make_block("b", BlockMode::Exec),
            make_block("c", BlockMode::File),
        ];
        move_to_end(&mut segments, "b");
        assert_eq!(segments.len(), 3);
        assert_eq!(segments[0].window, "a");
        assert_eq!(segments[1].window, "c");
        assert_eq!(segments[2].window, "b");
    }

    #[test]
    fn test_move_to_end_not_found() {
        let mut segments = vec![
            make_block("a", BlockMode::Watch),
            make_block("b", BlockMode::Exec),
        ];
        move_to_end(&mut segments, "z");
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].window, "a");
        assert_eq!(segments[1].window, "b");
    }

    #[test]
    fn test_shell_escape_no_special() {
        assert_eq!(shell_escape("hello"), "'hello'");
    }

    #[test]
    fn test_shell_escape_with_single_quote() {
        assert_eq!(shell_escape("it's"), "'it'\"'\"'s'");
    }

    #[test]
    fn test_shell_escape_empty() {
        assert_eq!(shell_escape(""), "''");
    }

    #[test]
    fn test_shell_escape_path() {
        assert_eq!(shell_escape("/usr/bin/tai"), "'/usr/bin/tai'");
    }

    #[test]
    fn test_shell_escape_multiple_quotes() {
        assert_eq!(shell_escape("a'b'c"), "'a'\"'\"'b'\"'\"'c'");
    }
}
