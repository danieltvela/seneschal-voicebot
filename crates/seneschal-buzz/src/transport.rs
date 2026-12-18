use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use nostr::prelude::*;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::error::BuzzError;
use crate::event::{BUZZ_MESSAGE_KIND, auth_event};

const AUTH_WAIT: Duration = Duration::from_millis(1500);
const AUTH_OK_TIMEOUT: Duration = Duration::from_secs(5);
const PUBLISH_OK_TIMEOUT: Duration = Duration::from_secs(10);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A Nostr relay connection that owns NIP-42 authentication.
struct RelaySocket {
    ws: Socket,
    relay_url: String,
    keys: Keys,
    auth_done: bool,
}

impl RelaySocket {
    async fn connect(relay_url: &str, keys: Keys) -> Result<Self, BuzzError> {
        let (ws, _response) = connect_async(relay_url)
            .await
            .map_err(|e| BuzzError::Network(format!("{relay_url}: {e}")))?;
        Ok(Self {
            ws,
            relay_url: relay_url.to_string(),
            keys,
            auth_done: false,
        })
    }

    async fn send(&mut self, value: Value) -> Result<(), BuzzError> {
        let text = serde_json::to_string(&value)
            .map_err(|e| BuzzError::Protocol(format!("could not encode relay frame: {e}")))?;
        self.ws
            .send(Message::Text(text.into()))
            .await
            .map_err(|e| BuzzError::Network(format!("send failed: {e}")))
    }

    /// Next JSON frame from the relay. Ping frames are answered and skipped;
    /// other non-JSON frames are ignored.
    async fn send_ping(&mut self) -> Result<(), BuzzError> {
        self.ws
            .send(Message::Ping(Vec::new().into()))
            .await
            .map_err(|e| BuzzError::Network(format!("ping failed: {e}")))
    }

    async fn next_frame(&mut self) -> Result<Option<Vec<Value>>, BuzzError> {
        loop {
            let message = self
                .ws
                .next()
                .await
                .ok_or_else(|| BuzzError::Network("relay closed the connection".into()))?
                .map_err(|e| BuzzError::Network(format!("receive failed: {e}")))?;
            match message {
                Message::Text(text) => {
                    let value: Value = serde_json::from_str(text.as_str()).map_err(|e| {
                        BuzzError::Protocol(format!("invalid JSON from relay: {e}"))
                    })?;
                    let Some(frame) = value.as_array() else {
                        return Err(BuzzError::Protocol("relay frame is not an array".into()));
                    };
                    return Ok(Some(frame.clone()));
                }
                Message::Ping(payload) => {
                    self.ws
                        .send(Message::Pong(payload))
                        .await
                        .map_err(|e| BuzzError::Network(format!("pong failed: {e}")))?;
                }
                Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => {}
                Message::Close(_) => return Ok(None),
            }
        }
    }

    async fn next_frame_timeout(
        &mut self,
        wait: Duration,
    ) -> Result<Option<Vec<Value>>, BuzzError> {
        match timeout(wait, self.next_frame()).await {
            Ok(result) => result,
            Err(_) => Err(BuzzError::Timeout),
        }
    }

    /// Read frames until the relay sends an AUTH challenge or the wait expires.
    async fn wait_for_auth_challenge(
        &mut self,
        wait: Duration,
    ) -> Result<Option<String>, BuzzError> {
        let deadline = tokio::time::Instant::now() + wait;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match self.next_frame_timeout(remaining).await {
                Ok(Some(frame)) => {
                    if let Some(challenge) = auth_challenge(&frame) {
                        return Ok(Some(challenge.to_string()));
                    }
                }
                Ok(None) => {
                    return Err(BuzzError::Network(
                        "relay closed the connection during authentication".into(),
                    ));
                }
                Err(BuzzError::Timeout) => break,
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    async fn authenticate_proactively(&mut self) -> Result<(), BuzzError> {
        if let Some(challenge) = self.wait_for_auth_challenge(AUTH_WAIT).await? {
            self.authenticate(&challenge).await?;
        }
        Ok(())
    }

    async fn authenticate(&mut self, challenge: &str) -> Result<(), BuzzError> {
        let event = auth_event(&self.keys, &self.relay_url, challenge)?;
        let event_id = event.id.to_hex();
        self.send(json!(["AUTH", event])).await?;

        let deadline = tokio::time::Instant::now() + AUTH_OK_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match self.next_frame_timeout(remaining).await {
                Ok(Some(frame)) => {
                    if let Some((accepted, message)) = ok_for(&frame, &event_id) {
                        if accepted {
                            self.auth_done = true;
                            debug!(target: "buzz", "relay authentication accepted");
                            return Ok(());
                        }
                        return Err(BuzzError::Auth(message));
                    }
                }
                Ok(None) => {
                    return Err(BuzzError::Auth(
                        "relay closed the connection during authentication".into(),
                    ));
                }
                Err(BuzzError::Timeout) => break,
                Err(error) => return Err(error),
            }
        }
        Err(BuzzError::Auth(
            "relay did not confirm NIP-42 authentication".into(),
        ))
    }

    /// Publish an already signed event and wait for its OK.
    async fn publish(&mut self, event: &Event) -> Result<(), BuzzError> {
        let event_id = event.id.to_hex();
        self.send(json!(["EVENT", event])).await?;

        let mut resent_after_auth = false;
        let mut auth_retry_attempted = false;
        let deadline = tokio::time::Instant::now() + PUBLISH_OK_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match self.next_frame_timeout(remaining).await {
                Ok(Some(frame)) => {
                    if let Some(challenge) = auth_challenge(&frame) {
                        self.authenticate(challenge).await?;
                        if !resent_after_auth {
                            self.send(json!(["EVENT", event])).await?;
                            resent_after_auth = true;
                        }
                        continue;
                    }
                    if let Some((accepted, message)) = ok_for(&frame, &event_id) {
                        if accepted {
                            return Ok(());
                        }
                        let lower = message.to_ascii_lowercase();
                        if lower.starts_with("auth-required")
                            && !self.auth_done
                            && !auth_retry_attempted
                        {
                            auth_retry_attempted = true;
                            if let Some(challenge) =
                                self.wait_for_auth_challenge(Duration::from_secs(2)).await?
                            {
                                self.authenticate(&challenge).await?;
                                self.send(json!(["EVENT", event])).await?;
                                resent_after_auth = true;
                                continue;
                            }
                        }
                        return Err(BuzzError::Rejected(message));
                    }
                }
                Ok(None) => {
                    return Err(BuzzError::Network(
                        "relay closed the connection before confirming the event".into(),
                    ));
                }
                Err(BuzzError::Timeout) => break,
                Err(error) => return Err(error),
            }
        }
        Err(BuzzError::ConfirmationTimeout)
    }
}

fn auth_challenge(frame: &[Value]) -> Option<&str> {
    if frame.first()?.as_str()? == "AUTH" {
        frame.get(1)?.as_str()
    } else {
        None
    }
}

fn ok_for(frame: &[Value], event_id: &str) -> Option<(bool, String)> {
    if frame.first()?.as_str()? != "OK" {
        return None;
    }
    if frame.get(1)?.as_str()? != event_id {
        return None;
    }
    let accepted = frame.get(2)?.as_bool()?;
    let message = frame
        .get(3)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Some((accepted, message))
}

/// Long-lived subscription to kind-9 messages in the configured channels.
///
/// Returns only on shutdown or connection/protocol failure; the caller owns
/// reconnection with backoff. Valid message events are forwarded to `tx` and
/// advance `last_seen` so a reconnect resumes from the newest observed event.
pub(crate) async fn subscribe_loop(
    relay_url: &str,
    keys: Keys,
    channel_ids: Vec<String>,
    initial_since: u64,
    tx: mpsc::Sender<Value>,
    last_seen: Arc<AtomicU64>,
    shutdown: CancellationToken,
) -> Result<(), BuzzError> {
    let mut socket = RelaySocket::connect(relay_url, keys).await?;
    socket.authenticate_proactively().await?;

    let sub_id = format!("seneschal-buzz-{}", uuid::Uuid::new_v4().simple());
    let filter = json!({
        "kinds": [BUZZ_MESSAGE_KIND],
        "#h": channel_ids,
        "since": initial_since,
    });
    socket.send(json!(["REQ", sub_id, filter])).await?;
    debug!(target: "buzz", "subscription opened (since={initial_since})");

    let idle_after = Duration::from_secs(30);
    loop {
        if shutdown.is_cancelled() {
            let _ = socket.send(json!(["CLOSE", sub_id])).await;
            return Ok(());
        }
        let frame = tokio::select! {
            _ = shutdown.cancelled() => {
                let _ = socket.send(json!(["CLOSE", sub_id])).await;
                return Ok(());
            }
            result = socket.next_frame_timeout(idle_after) => result,
        };
        match frame {
            Ok(Some(frame)) => {
                let Some(kind) = frame.first().and_then(Value::as_str) else {
                    continue;
                };
                match kind {
                    "EVENT" => {
                        if frame.get(1).and_then(Value::as_str) != Some(sub_id.as_str()) {
                            continue;
                        }
                        let Some(event_json) = frame.get(2) else {
                            continue;
                        };
                        if let Ok(event) = serde_json::from_value::<Event>(event_json.clone())
                            && event.kind.as_u16() == BUZZ_MESSAGE_KIND
                            && event.verify().is_ok()
                        {
                            let created_at = event.created_at.as_secs();
                            last_seen.fetch_max(created_at, Ordering::SeqCst);
                            if tx.try_send(event_json.clone()).is_err() {
                                warn!(target: "buzz", "inbound queue full; dropping Buzz message");
                            }
                        }
                    }
                    "AUTH" => {
                        if let Some(challenge) = frame.get(1).and_then(Value::as_str) {
                            socket.authenticate(challenge).await?;
                        }
                    }
                    "CLOSED" => {
                        if frame.get(1).and_then(Value::as_str) == Some(sub_id.as_str()) {
                            let reason = frame
                                .get(2)
                                .and_then(Value::as_str)
                                .unwrap_or("subscription closed by relay");
                            return Err(BuzzError::Protocol(reason.to_string()));
                        }
                    }
                    "NOTICE" => {
                        if let Some(message) = frame.get(1).and_then(Value::as_str) {
                            warn!(target: "buzz", "relay notice: {message}");
                        }
                    }
                    _ => {}
                }
            }
            Ok(None) => {
                return Err(BuzzError::Network(
                    "relay closed the subscription connection".into(),
                ));
            }
            Err(BuzzError::Timeout) => {
                socket.send_ping().await?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Connect, authenticate if challenged, publish one signed event and close.
pub async fn publish_once(relay_url: &str, keys: &Keys, event: &Event) -> Result<(), BuzzError> {
    let mut socket = RelaySocket::connect(relay_url, keys.clone()).await?;
    socket.authenticate_proactively().await?;
    socket.publish(event).await
}

/// Fetch the display name from a kind-0 profile. Best-effort: failures return
/// `None` and the caller falls back to a short pubkey.
pub async fn fetch_display_name(
    relay_url: &str,
    keys: &Keys,
    pubkey_hex: &str,
) -> Result<Option<String>, BuzzError> {
    let mut socket = RelaySocket::connect(relay_url, keys.clone()).await?;
    socket.authenticate_proactively().await?;

    let sub_id = format!("seneschal-buzz-profile-{}", uuid::Uuid::new_v4().simple());
    let filter = json!({
        "kinds": [0],
        "authors": [pubkey_hex],
        "limit": 1,
    });
    socket.send(json!(["REQ", sub_id, filter])).await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match socket.next_frame_timeout(remaining).await {
            Ok(Some(frame)) => {
                if let Some(challenge) = auth_challenge(&frame) {
                    socket.authenticate(challenge).await?;
                    continue;
                }
                if frame.first().and_then(Value::as_str) == Some("EOSE")
                    && frame.get(1).and_then(Value::as_str) == Some(sub_id.as_str())
                {
                    break;
                }
                if frame.first().and_then(Value::as_str) == Some("EVENT")
                    && frame.get(1).and_then(Value::as_str) == Some(sub_id.as_str())
                {
                    if let Some(event_json) = frame.get(2) {
                        if let Some(name) = display_name_from_event(event_json, pubkey_hex) {
                            let _ = socket.send(json!(["CLOSE", sub_id])).await;
                            return Ok(Some(name));
                        }
                    }
                }
            }
            Ok(None) | Err(BuzzError::Timeout) => break,
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

fn display_name_from_event(event_json: &Value, expected_pubkey: &str) -> Option<String> {
    let event: Event = serde_json::from_value(event_json.clone()).ok()?;
    if event.kind.as_u16() != 0
        || event.verify().is_err()
        || !event.pubkey.to_hex().eq_ignore_ascii_case(expected_pubkey)
    {
        return None;
    }
    let metadata: serde_json::Value = serde_json::from_str(&event.content).ok()?;
    let raw = metadata
        .get("display_name")
        .and_then(Value::as_str)
        .or_else(|| metadata.get("name").and_then(Value::as_str))?;
    sanitize_label(raw)
}

/// Single-line bounded human label safe for prompts and spoken announcements.
pub fn sanitize_label(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(64)
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    (!cleaned.is_empty()).then_some(cleaned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_auth_and_ok_frames() {
        let auth = json!(["AUTH", "challenge-1"]);
        assert_eq!(
            auth_challenge(auth.as_array().unwrap()),
            Some("challenge-1")
        );
        let ok = json!(["OK", "abc", true, ""]);
        assert_eq!(
            ok_for(ok.as_array().unwrap(), "abc"),
            Some((true, String::new()))
        );
        let rejected = json!(["OK", "abc", false, "restricted: no"]);
        assert_eq!(
            ok_for(rejected.as_array().unwrap(), "abc"),
            Some((false, "restricted: no".into()))
        );
    }

    #[test]
    fn sanitizes_profile_names() {
        assert_eq!(
            sanitize_label("  Ana\nPérez  "),
            Some("Ana Pérez".to_string())
        );
        assert_eq!(sanitize_label(" \n "), None);
    }
}
