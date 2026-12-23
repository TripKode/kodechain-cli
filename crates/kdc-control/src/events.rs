use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use uuid::Uuid;

pub const EVENT_SCHEMA_VERSION: u16 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    CheckingDocker,
    CheckingResources,
    FetchingSeedManifest,
    VerifyingImage,
    Configuring,
    PullingImage,
    StartingContainer,
    ContainerStarted,
    ProcessHealthy,
    ConnectingPeer,
    PeerAuthenticated,
    CatchingUp,
    Synced,
    Stopped,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationEvent {
    pub schema_version: u16,
    pub operation_id: Uuid,
    pub timestamp_unix_ms: u128,
    pub phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    pub retryable: bool,
}

impl OperationEvent {
    pub fn new(operation_id: Uuid, phase: Phase, message: impl Into<String>) -> Self {
        Self {
            schema_version: EVENT_SCHEMA_VERSION,
            operation_id,
            timestamp_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            phase,
            completed: None,
            total: None,
            message: redact_sensitive(&message.into()),
            resource_url: None,
            error_code: None,
            retryable: false,
        }
    }

    pub fn with_resource_url(mut self, resource_url: impl Into<String>) -> Self {
        self.resource_url = Some(resource_url.into());
        self
    }
}

pub type EventSender = mpsc::UnboundedSender<OperationEvent>;
pub type EventReceiver = mpsc::UnboundedReceiver<OperationEvent>;

pub fn event_channel() -> (EventSender, EventReceiver) {
    mpsc::unbounded_channel()
}

/// Defense in depth for human-readable diagnostics. Secret values must never
/// be placed into event messages; this catches common key/value log formats.
pub fn redact_sensitive(input: &str) -> String {
    let mut output = Vec::new();
    for line in input.lines() {
        let lower = line.to_ascii_lowercase();
        let sensitive = [
            "private_key",
            "private-key",
            "seed_phrase",
            "mnemonic",
            "access_token",
            "service_token",
            "faucet_private_key",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
        if sensitive {
            if let Some((key, _)) = line.split_once(['=', ':']) {
                output.push(format!("{key}=<redacted>"));
            } else {
                output.push("<redacted sensitive diagnostic>".to_string());
            }
        } else {
            output.push(line.to_string());
        }
    }
    output.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_key_material_from_event_text() {
        let text = "phase=ready\nFAUCET_PRIVATE_KEY=abc123\nseed_phrase: one two three";
        let redacted = redact_sensitive(text);
        assert!(redacted.contains("phase=ready"));
        assert!(!redacted.contains("abc123"));
        assert!(!redacted.contains("one two three"));
    }

    #[test]
    fn event_is_versioned_and_has_no_secret_fields() {
        let event = OperationEvent::new(Uuid::nil(), Phase::CheckingDocker, "checking docker");
        let value = serde_json::to_value(event).unwrap();
        assert_eq!(value["schema_version"], EVENT_SCHEMA_VERSION);
        assert!(value.get("private_key").is_none());
    }
}
