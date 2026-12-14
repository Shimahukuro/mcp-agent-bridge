use super::{
    Rpc, TurnReply,
    rpc::Incoming,
    turn::{TurnEvents, TurnStatus},
    validate_start,
};
use crate::executor::{
    ExecutionError, InterruptDiagnostics, InterruptFailure, InterruptFallback, InterruptReply,
    InterruptRpc, InterruptStage, InterruptTrigger,
};
use serde_json::json;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::{Instant, timeout_at};

#[derive(Clone, Copy)]
pub(super) struct TraceClock {
    start: Instant,
    unix_ms: Option<u64>,
}

impl TraceClock {
    pub(super) fn new() -> Self {
        Self {
            start: Instant::now(),
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|duration| duration.as_millis().try_into().ok()),
        }
    }

    pub(super) fn us(self) -> u64 {
        self.start
            .elapsed()
            .as_micros()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    pub(super) fn trace(self, trigger: InterruptTrigger) -> InterruptDiagnostics {
        InterruptDiagnostics {
            clock_origin_unix_ms: self.unix_ms,
            requested_us: self.us(),
            trigger,
            waited_for_start_reply: false,
            start_reply_correlated: false,
            rpc: None,
            terminals: Vec::new(),
            fallback: None,
            process_stop_started_us: None,
            process_stop_finished_us: None,
        }
    }

    pub(super) fn fallback(
        self,
        stage: InterruptStage,
        reason: InterruptFailure,
    ) -> InterruptFallback {
        InterruptFallback {
            at_us: self.us(),
            stage,
            reason,
        }
    }
}

enum Failure {
    Deadline,
    Protocol(ExecutionError),
}

impl From<ExecutionError> for Failure {
    fn from(error: ExecutionError) -> Self {
        Self::Protocol(error)
    }
}

impl Failure {
    fn diagnostic(self) -> InterruptFailure {
        match self {
            Self::Deadline => InterruptFailure::TimedOut,
            Self::Protocol(ExecutionError::Disconnected) => InterruptFailure::Disconnected,
            Self::Protocol(error) => InterruptFailure::Error(error),
        }
    }
}

pub(super) enum Target {
    PendingStart(u64),
    Active(String),
}

/// Resolves an interrupted turn and records the RPC and terminal independently.
pub(super) async fn interrupt(
    rpc: &mut Rpc,
    events: &mut TurnEvents,
    thread_id: &str,
    target: Target,
    trigger: InterruptTrigger,
    grace: Duration,
) -> Option<TurnStatus> {
    let clock = rpc.clock;
    let mut trace = clock.trace(trigger);
    let deadline = Instant::now() + grace;
    let stage = match target {
        Target::PendingStart(_) => InterruptStage::StartReply,
        Target::Active(_) => {
            trace.start_reply_correlated = true;
            InterruptStage::Send
        }
    };
    let result = if rpc.write_pending() {
        Err(clock.fallback(stage, InterruptFailure::PartialWrite))
    } else {
        resolve(rpc, events, thread_id, target, deadline, &mut trace).await
    };
    if !trace.start_reply_correlated {
        events.terminal = None;
    }
    let status = match result {
        Ok(status) => Some(status),
        Err(fallback) => {
            // A matching normal terminal also resolves the cancellation race
            // if the server rejects interruption of an already completed turn.
            match events.terminal {
                Some(status @ (TurnStatus::Completed | TurnStatus::Failed)) => Some(status),
                _ => {
                    trace.fallback = Some(fallback);
                    None
                }
            }
        }
    };
    trace.terminals.clone_from(&events.terminals);
    rpc.diagnostics.interrupt_requested = trace.rpc.is_some();
    rpc.diagnostics.interrupt_confirmed = status == Some(TurnStatus::Interrupted)
        && trace
            .rpc
            .as_ref()
            .is_some_and(|call| call.reply == Some(InterruptReply::Accepted));
    rpc.diagnostics.interrupt = Some(trace);
    status
}

async fn resolve(
    rpc: &mut Rpc,
    events: &mut TurnEvents,
    thread_id: &str,
    target: Target,
    deadline: Instant,
    trace: &mut InterruptDiagnostics,
) -> Result<TurnStatus, InterruptFallback> {
    let clock = rpc.clock;
    let id = match target {
        Target::PendingStart(id) => {
            trace.waited_for_start_reply = true;
            let result = timeout_at(
                deadline,
                rpc.await_reply::<TurnReply>(id, |method, params| events.receive(method, params)),
            )
            .await;
            let reply = result
                .map_err(|_| Failure::Deadline)
                .and_then(|reply| reply.map_err(Into::into))
                .map_err(|error| clock.fallback(InterruptStage::StartReply, error.diagnostic()))?;
            validate_start(events, &reply).map_err(|error| {
                clock.fallback(
                    InterruptStage::StartReply,
                    Failure::from(error).diagnostic(),
                )
            })?;
            trace.start_reply_correlated = true;
            reply.turn.id
        }
        Target::Active(id) => id,
    };
    if let Some(status) = events.terminal {
        return Ok(status);
    }

    let mut stage = InterruptStage::Send;
    loop_until_terminal(rpc, events, thread_id, &id, deadline, trace, &mut stage)
        .await
        .map_err(|error| clock.fallback(stage, error.diagnostic()))
}

async fn loop_until_terminal(
    rpc: &mut Rpc,
    events: &mut TurnEvents,
    thread_id: &str,
    turn_id: &str,
    deadline: Instant,
    trace: &mut InterruptDiagnostics,
    stage: &mut InterruptStage,
) -> Result<TurnStatus, Failure> {
    let clock = rpc.clock;
    let id = rpc.reserve_id();
    let call = trace.rpc.insert(InterruptRpc {
        id,
        send_started_us: clock.us(),
        send_finished_us: None,
        send_error: None,
        reply_us: None,
        reply: None,
    });
    timeout_at(deadline, async {
        let sent = rpc
            .send_request(
                id,
                "turn/interrupt",
                json!({"threadId": thread_id, "turnId": turn_id}),
            )
            .await;
        call.send_finished_us = Some(clock.us());
        call.send_error = sent.err();
        sent?;
        *stage = InterruptStage::Reply;
        loop {
            match rpc.next().await? {
                Incoming::Reply(received, result) => {
                    let at = clock.us();
                    if call.reply.is_some() {
                        return Err(ExecutionError::UnexpectedResponse.into());
                    }
                    call.reply_us = Some(at);
                    let result = if received != id {
                        call.reply = Some(InterruptReply::UnexpectedId(received));
                        Err(ExecutionError::UnexpectedResponse)
                    } else {
                        let reply = match result {
                            Ok(value) if value.is_object() => InterruptReply::Accepted,
                            Err(ExecutionError::RemoteError(code)) => {
                                InterruptReply::Rejected(code)
                            }
                            _ => InterruptReply::Invalid,
                        };
                        call.reply = Some(reply);
                        match reply {
                            InterruptReply::Accepted | InterruptReply::Rejected(_) => Ok(()),
                            _ => Err(ExecutionError::InvalidFrame),
                        }
                    };
                    result?;
                    *stage = InterruptStage::Terminal;
                }
                Incoming::Notification(method, params) => match events.receive(&method, params) {
                    Ok(true) => {}
                    Ok(false) => rpc.diagnostics.ignored_notifications += 1,
                    Err(error) => {
                        if method == "turn/completed" {
                            *stage = InterruptStage::Terminal;
                        }
                        return Err(error.into());
                    }
                },
            }
            if let Some(status) = events.terminal {
                match call.reply {
                    Some(InterruptReply::Accepted) => return Ok(status),
                    Some(InterruptReply::Rejected(_)) if status != TurnStatus::Interrupted => {
                        return Ok(status);
                    }
                    Some(InterruptReply::Rejected(code)) => {
                        return Err(ExecutionError::RemoteError(code).into());
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .map_err(|_| Failure::Deadline)?
}
