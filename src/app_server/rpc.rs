use super::interrupt::TraceClock;
use crate::{
    executor::{Diagnostics, ExecutionError},
    process::Process,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(untagged)]
enum ServerId {
    Signed(i64),
    Unsigned(u64),
    String(String),
}

impl ServerId {
    fn value(self) -> Value {
        match self {
            Self::Signed(value) => json!(value),
            Self::Unsigned(value) => json!(value),
            Self::String(value) => json!(value),
        }
    }
}

pub(super) enum Incoming {
    Reply(u64, Result<Value, ExecutionError>),
    Notification(String, Value),
}

pub(super) struct Rpc {
    pub process: Process,
    pub clock: TraceClock,
    next_id: u64,
    writing: bool,
    pub diagnostics: Diagnostics,
}

impl Rpc {
    pub(super) fn new(process: Process) -> Self {
        Self {
            process,
            clock: TraceClock::new(),
            next_id: 0,
            writing: false,
            diagnostics: Diagnostics::default(),
        }
    }

    pub(super) async fn request<T: DeserializeOwned>(
        &mut self,
        method: &'static str,
        params: Value,
        mut notification: impl FnMut(&str, Value) -> Result<bool, ExecutionError> + Send,
    ) -> Result<T, ExecutionError> {
        let id = self.reserve_id();
        self.send_request(id, method, params).await?;
        self.await_reply(id, &mut notification).await
    }

    pub(super) fn reserve_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub(super) async fn send_request(
        &mut self,
        id: u64,
        method: &'static str,
        params: Value,
    ) -> Result<(), ExecutionError> {
        let mut request = json!({"method": method, "id": id});
        if !params.is_null() {
            request["params"] = params;
        }
        self.send(request).await
    }

    pub(super) async fn await_reply<T: DeserializeOwned>(
        &mut self,
        id: u64,
        mut notification: impl FnMut(&str, Value) -> Result<bool, ExecutionError> + Send,
    ) -> Result<T, ExecutionError> {
        loop {
            match self.next().await? {
                Incoming::Reply(received, reply) if received == id => return decode(reply?),
                Incoming::Reply(..) => return Err(ExecutionError::UnexpectedResponse),
                Incoming::Notification(method, params) => {
                    if !notification(&method, params)? {
                        self.diagnostics.ignored_notifications += 1;
                    }
                }
            }
        }
    }

    pub(super) async fn notify(&mut self, method: &'static str) -> Result<(), ExecutionError> {
        self.send(json!({"method": method})).await
    }

    async fn send(&mut self, message: Value) -> Result<(), ExecutionError> {
        let mut frame = serde_json::to_vec(&message).map_err(|_| ExecutionError::InvalidFrame)?;
        frame.push(b'\n');
        self.writing = true;
        let result = self.process.send(&frame).await;
        self.writing = false;
        result
    }

    pub(super) fn write_pending(&self) -> bool {
        self.writing
    }

    pub(super) async fn next(&mut self) -> Result<Incoming, ExecutionError> {
        loop {
            let bytes = self.process.receive().await?;
            let Envelope {
                jsonrpc,
                id,
                method,
                result,
                error,
                params,
            } = serde_json::from_slice(&bytes).map_err(|_| ExecutionError::InvalidFrame)?;
            if jsonrpc.is_some_and(|version| version.as_str() != Some("2.0")) {
                return Err(ExecutionError::InvalidFrame);
            }
            if let Some(method) = method {
                let method = method
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or(ExecutionError::InvalidFrame)?;
                if result.is_some() || error.is_some() {
                    return Err(ExecutionError::InvalidFrame);
                }
                if let Some(id) = id {
                    let id: ServerId = decode(id)?;
                    self.diagnostics.rejected_requests += 1;
                    self.send(json!({"id": id.value(), "error": {
                        "code": -32601, "message": "Server request unsupported by bridge"
                    }}))
                    .await?;
                    continue;
                }
                self.diagnostics.notifications += 1;
                return Ok(Incoming::Notification(
                    method.to_owned(),
                    params.unwrap_or(Value::Null),
                ));
            }
            let id = id
                .and_then(|id| id.as_u64())
                .ok_or(ExecutionError::InvalidFrame)?;
            return match (result, error) {
                (Some(result), None) => Ok(Incoming::Reply(id, Ok(result))),
                (None, Some(error)) if error["message"].is_string() => {
                    let code = error["code"].as_i64().ok_or(ExecutionError::InvalidFrame)?;
                    Ok(Incoming::Reply(id, Err(ExecutionError::RemoteError(code))))
                }
                _ => Ok(Incoming::Reply(id, Err(ExecutionError::InvalidFrame))),
            };
        }
    }
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(default, deserialize_with = "present")]
    jsonrpc: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    id: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    method: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    result: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    error: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    params: Option<Value>,
}

fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

pub(super) fn decode<T: DeserializeOwned>(value: Value) -> Result<T, ExecutionError> {
    serde_json::from_value(value).map_err(|_| ExecutionError::InvalidFrame)
}
