use super::config::Profile;
use serde::Deserialize;
use serde_json::{Value, json};
use std::str::FromStr;
use time::UtcDateTime;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiError {
    InvalidArgument,
    WorkspaceUnknown,
    PolicyDenied,
    ModelSubmissionDisabled,
    AuthUnavailable,
    IsolationUnavailable,
    CapabilityUnavailable,
    QueueFull,
    SessionBusy,
    SessionUnavailable,
    RequestConflict,
    NotFound,
    InvalidState,
    StorageUnavailable,
    ShuttingDown,
    CursorInvalid,
    ReleaseDisabled,
    ContentUnavailable,
    Internal,
}

impl ApiError {
    pub fn body(self) -> Value {
        let (code, message) = match self {
            Self::InvalidArgument => ("INVALID_ARGUMENT", "Invalid tool arguments."),
            Self::WorkspaceUnknown => ("WORKSPACE_UNKNOWN", "Workspace is unavailable."),
            Self::PolicyDenied => (
                "POLICY_DENIED",
                "The configured policy denies this operation.",
            ),
            Self::ModelSubmissionDisabled => {
                ("MODEL_SUBMISSION_DISABLED", "Model submission is disabled.")
            }
            Self::AuthUnavailable => ("AUTH_UNAVAILABLE", "ChatGPT authentication is unavailable."),
            Self::IsolationUnavailable => (
                "ISOLATION_UNAVAILABLE",
                "Execution isolation is unavailable for this workspace.",
            ),
            Self::CapabilityUnavailable => (
                "CAPABILITY_UNAVAILABLE",
                "The required execution capability is unavailable.",
            ),
            Self::QueueFull => ("QUEUE_FULL", "The job queue is full."),
            Self::SessionBusy => ("SESSION_BUSY", "The session is reserved by another job."),
            Self::SessionUnavailable => ("SESSION_UNAVAILABLE", "The session cannot be resumed."),
            Self::RequestConflict => (
                "REQUEST_CONFLICT",
                "Request ID already refers to different inputs.",
            ),
            Self::NotFound => ("NOT_FOUND", "Job not found."),
            Self::InvalidState => ("INVALID_STATE", "The job is ineligible for this operation."),
            Self::StorageUnavailable => (
                "STORAGE_UNAVAILABLE",
                "Job storage is unavailable or at capacity.",
            ),
            Self::ShuttingDown => ("SHUTTING_DOWN", "The server is stopping."),
            Self::CursorInvalid => ("CURSOR_INVALID", "The cursor is invalid or expired."),
            Self::ReleaseDisabled => (
                "RELEASE_DISABLED",
                "The configured policy disables release.",
            ),
            Self::ContentUnavailable => ("CONTENT_UNAVAILABLE", "Artifact content is unavailable."),
            Self::Internal => ("INTERNAL_ERROR", "An internal error occurred."),
        };
        json!({"code": code, "message": message, "retryable": matches!(self, Self::QueueFull | Self::SessionBusy)})
    }
}

macro_rules! states {
    ($($variant:ident => $text:literal),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
        pub enum State { $(#[serde(rename = $text)] $variant,)* }

        impl State {
            pub fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $text),* }
            }
        }

        impl FromStr for State {
            type Err = ();
            fn from_str(value: &str) -> Result<Self, ()> {
                match value { $($text => Ok(Self::$variant),)* _ => Err(()) }
            }
        }
    }
}

states! {
    Queued => "queued",
    Running => "running",
    Cancelling => "cancelling",
    Completed => "completed",
    Failed => "failed",
    Cancelled => "cancelled",
    TimedOut => "timed_out",
    Interrupted => "interrupted",
}

impl State {
    pub fn terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Running | Self::Cancelling)
    }

    pub fn permits(self, next: Self) -> bool {
        match self {
            Self::Queued => matches!(
                next,
                Self::Running | Self::Cancelled | Self::TimedOut | Self::Interrupted | Self::Failed
            ),
            Self::Running => next == Self::Cancelling || next.terminal(),
            Self::Cancelling => next.terminal(),
            _ => false,
        }
    }
}

pub fn utc_now() -> UtcDateTime {
    UtcDateTime::now()
}

pub fn utc_string(time: UtcDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        time.year(),
        u8::from(time.month()),
        time.day(),
        time.hour(),
        time.minute(),
        time.second(),
        time.millisecond()
    )
}

pub(super) fn unix_millis(time: UtcDateTime) -> i64 {
    time.unix_timestamp() * 1_000 + i64::from(time.millisecond())
}

#[cfg(test)]
#[test]
fn utc_format_and_epoch_values_truncate_fractional_milliseconds() {
    use std::time::{Duration, UNIX_EPOCH};

    let just_before_epoch = UtcDateTime::from(UNIX_EPOCH - Duration::from_nanos(1));
    assert_eq!(utc_string(just_before_epoch), "1969-12-31T23:59:59.999Z");
    assert_eq!(just_before_epoch.unix_timestamp(), -1);
    assert_eq!(unix_millis(just_before_epoch), -1);

    let after_epoch = UtcDateTime::from(UNIX_EPOCH + Duration::from_nanos(123_999_999));
    assert_eq!(utc_string(after_epoch), "1970-01-01T00:00:00.123Z");
    assert_eq!(unix_millis(after_epoch), 123);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submit {
    pub workspace_id: String,
    #[serde(default)]
    pub execution_profile: Profile,
    pub prompt: String,
    #[serde(default, deserialize_with = "present")]
    pub timeout_seconds: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    pub request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resume {
    pub parent_job_id: String,
    pub prompt: String,
    #[serde(default, deserialize_with = "present")]
    pub timeout_seconds: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    pub request_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobPage {
    #[serde(default, deserialize_with = "present")]
    pub cursor: Option<String>,
    #[serde(default = "default_page_size")]
    pub limit: u32,
    #[serde(default, deserialize_with = "present")]
    pub workspace_id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub status: Option<State>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRef {
    pub session_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobRef {
    pub job_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    #[serde(default, deserialize_with = "present")]
    pub cursor: Option<String>,
    #[serde(default = "default_page_size")]
    pub limit: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactPage {
    pub job_id: String,
    #[serde(default, deserialize_with = "present")]
    pub cursor: Option<String>,
    #[serde(default = "default_page_size")]
    pub limit: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    pub job_id: String,
    pub artifact_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogPage {
    pub job_id: String,
    #[serde(default)]
    pub after_seq: u64,
    #[serde(default = "default_page_size")]
    pub limit: u32,
}

const fn default_page_size() -> u32 {
    20
}

fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

pub fn validate_uuid(value: &str) -> Result<(), ApiError> {
    if value.len() != 36
        || Uuid::parse_str(value)
            .map(|id| id.hyphenated().to_string())
            .ok()
            .as_deref()
            != Some(value)
    {
        return Err(ApiError::InvalidArgument);
    }
    Ok(())
}
