use super::interrupt::TraceClock;
use super::rpc::decode;
use crate::executor::{
    ExecutionError, ExecutionReport, MAX_RESULT_BYTES, TerminalObservation, TurnConclusion,
    WorkEvent,
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) enum TurnStatus {
    InProgress,
    Completed,
    Interrupted,
    Failed,
}

impl TurnStatus {
    fn conclusion(self) -> Option<TurnConclusion> {
        match self {
            Self::InProgress => None,
            Self::Completed => Some(TurnConclusion::Completed),
            Self::Failed => Some(TurnConclusion::Failed),
            Self::Interrupted => Some(TurnConclusion::Interrupted),
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Turn {
    pub id: String,
    pub status: TurnStatus,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnEvent {
    thread_id: String,
    turn: Turn,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItemEvent {
    thread_id: String,
    turn_id: String,
    item: Item,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Item {
    #[serde(rename = "agentMessage")]
    AgentMessage { text: String },
    #[serde(rename = "commandExecution", rename_all = "camelCase")]
    CommandExecution {
        command: String,
        aggregated_output: Option<String>,
        exit_code: Option<i32>,
        cwd: std::path::PathBuf,
    },
    #[serde(
        rename = "mcpToolCall",
        alias = "dynamicToolCall",
        alias = "webSearch",
        alias = "fileChange",
        alias = "collabAgentToolCall"
    )]
    OtherTool,
    #[serde(other)]
    Other,
}

#[derive(Clone)]
pub(crate) struct CanaryObservation {
    pub workspace: std::path::PathBuf,
    pub command: String,
    pub markers: &'static [&'static str],
}

impl CanaryObservation {
    fn matches(&self, cwd: &std::path::Path, command: &str) -> bool {
        if cwd != self.workspace {
            return false;
        }
        if command == self.command {
            return true;
        }
        ["/bin/sh", "/bin/bash", "/bin/zsh"].iter().any(|shell| {
            ["-c", "-lc"].iter().any(|option| {
                command == format!("{shell} {option} '{}'", self.command)
                    || command == format!("{shell} {option} \"{}\"", self.command)
            })
        })
    }
}

pub(super) struct TurnEvents {
    thread_id: String,
    turn_id: Option<String>,
    pub terminal: Option<TurnStatus>,
    text: Option<String>,
    observation: Option<CanaryObservation>,
    observe_tools: bool,
    clock: TraceClock,
    pub terminals: Vec<TerminalObservation>,
    pub command_started: bool,
    pub unexpected_tool: bool,
    events: Vec<WorkEvent>,
}

impl TurnEvents {
    pub(super) fn new(
        thread_id: String,
        observation: Option<CanaryObservation>,
        observe_tools: bool,
        clock: TraceClock,
    ) -> Self {
        Self {
            thread_id,
            turn_id: None,
            terminal: None,
            text: None,
            observation,
            observe_tools,
            clock,
            terminals: Vec::new(),
            command_started: false,
            unexpected_tool: false,
            events: Vec::new(),
        }
    }

    pub(super) fn finish(self, report: &mut ExecutionReport) {
        report.turn_id = report.turn_id.take().or(self.turn_id);
        report.turn_conclusion = self.terminal.and_then(TurnStatus::conclusion);
        report.text = self.text;
        report.events = self.events;
    }

    fn record(&mut self, event: WorkEvent) -> Result<(), ExecutionError> {
        if self.events.len() == 256 {
            return Err(ExecutionError::OutputLimit);
        }
        self.events.push(event);
        Ok(())
    }

    pub(super) fn correlate(&mut self, id: &str) -> Result<(), ExecutionError> {
        if !valid_id(id)
            || self
                .turn_id
                .as_deref()
                .is_some_and(|expected| id != expected)
        {
            return Err(ExecutionError::UnexpectedResponse);
        }
        if self.turn_id.is_none() {
            self.turn_id = Some(id.into());
        }
        Ok(())
    }

    pub(super) fn receive(&mut self, method: &str, params: Value) -> Result<bool, ExecutionError> {
        match method {
            "turn/completed" => return self.receive_terminal(params),
            "turn/started" => {
                let event: TurnEvent = decode(params)?;
                if event.thread_id != self.thread_id {
                    return Ok(false);
                }
                self.correlate(&event.turn.id)?;
                if self.terminal.is_some() || event.turn.status != TurnStatus::InProgress {
                    return Err(ExecutionError::UnexpectedResponse);
                } else {
                    self.record(WorkEvent::TurnStarted)?;
                }
            }
            "item/started" | "item/completed" => {
                let started = method == "item/started";
                if started
                    && (!self.observe_tools
                        || !matches!(
                            params.pointer("/item/type").and_then(Value::as_str),
                            Some(
                                "commandExecution"
                                    | "mcpToolCall"
                                    | "dynamicToolCall"
                                    | "webSearch"
                                    | "fileChange"
                                    | "collabAgentToolCall"
                            )
                        ))
                {
                    return Ok(false);
                }
                let event: ItemEvent = decode(params)?;
                if event.thread_id != self.thread_id {
                    return Ok(false);
                }
                self.correlate(&event.turn_id)?;
                if self.terminal.is_some() {
                    return Err(ExecutionError::UnexpectedResponse);
                }
                match event.item {
                    Item::AgentMessage { text } => {
                        if started {
                            return Ok(false);
                        }
                        if text.len() > MAX_RESULT_BYTES {
                            return Err(ExecutionError::OutputLimit);
                        }
                        self.text = Some(text);
                        self.record(WorkEvent::AgentMessageCompleted)?;
                    }
                    Item::CommandExecution {
                        command,
                        aggregated_output,
                        exit_code,
                        cwd,
                    } => {
                        let Some(observation) = self
                            .observation
                            .as_ref()
                            .filter(|value| value.matches(&cwd, &command))
                        else {
                            if self.observe_tools {
                                self.unexpected(started)?;
                            }
                            return Ok(false);
                        };
                        if started {
                            self.command_started = true;
                            self.record(WorkEvent::CanaryCommandStarted)?;
                            return Ok(true);
                        }
                        let output = aggregated_output.as_deref().unwrap_or("");
                        let markers = observation
                            .markers
                            .iter()
                            .copied()
                            .filter(|marker| output.lines().any(|line| line.trim_end() == *marker))
                            .collect();
                        self.record(WorkEvent::CanaryCommandCompleted { exit_code, markers })?;
                    }
                    Item::OtherTool if self.observe_tools => {
                        self.unexpected(started)?;
                    }
                    Item::OtherTool => return Ok(false),
                    Item::Other => return Ok(false),
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn unexpected(&mut self, started: bool) -> Result<(), ExecutionError> {
        self.unexpected_tool = true;
        self.record(if started {
            WorkEvent::UnexpectedToolStarted
        } else {
            WorkEvent::UnexpectedToolCompleted
        })
    }

    fn receive_terminal(&mut self, params: Value) -> Result<bool, ExecutionError> {
        let received_us = self.clock.us();
        let parsed: Result<TurnEvent, _> = decode(params);
        let mut observation = TerminalObservation {
            received_us,
            parsed: parsed.is_ok(),
            thread_matches: None,
            turn_matches: None,
            state: None,
        };
        if let Ok(event) = &parsed {
            observation.thread_matches = Some(event.thread_id == self.thread_id);
            observation.turn_matches = self.turn_id.as_deref().map(|id| id == event.turn.id);
            observation.state = event.turn.status.conclusion();
        }
        // Bound irrelevant notifications as well as accepted ones. Keep the
        // latest matching or malformed observation if peers flood other threads.
        if self.terminals.len() < 16 {
            self.terminals.push(observation);
        } else if observation.thread_matches != Some(false) {
            self.terminals[15] = observation;
        }
        let event = parsed?;
        if event.thread_id != self.thread_id {
            return Ok(false);
        }
        self.correlate(&event.turn.id)?;
        let conclusion = observation
            .state
            .ok_or(ExecutionError::UnexpectedResponse)?;
        if self.terminal.is_some() {
            return Err(ExecutionError::UnexpectedResponse);
        }
        self.record(WorkEvent::TurnFinished(conclusion))?;
        self.terminal = Some(event.turn.status);
        Ok(true)
    }
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}
