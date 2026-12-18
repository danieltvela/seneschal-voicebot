use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use nostr::prelude::*;
use seneschal_common::config::{BuzzChannelConfig, Config};
use seneschal_common::tools::Tool;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::event::{BUZZ_MESSAGE_KIND, NOSTR_AUTH_KIND, message_event, sign_event};
use crate::inbound::{BuzzStore, BuzzTaskRequest, BuzzTaskSink, InboundPump};
use crate::service::BuzzService;
use crate::tool::BuzzSendTool;

const CHANNEL_A: &str = "00000000-0000-0000-0000-000000000001";
const CHANNEL_B: &str = "00000000-0000-0000-0000-000000000002";

fn keys(n: u8) -> Keys {
    let hex = format!("{:064x}", n);
    Keys::parse(&hex).unwrap()
}

struct FakeRelayState {
    inbound_events: Vec<Value>,
    inbound_sent: AtomicBool,
    received_events: Mutex<Vec<Event>>,
    auth_verified: AtomicBool,
    reject_events: Option<String>,
}

struct FakeRelay {
    url: String,
    state: Arc<FakeRelayState>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeRelay {
    async fn start(inbound_events: Vec<Value>, reject: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(FakeRelayState {
            inbound_events,
            inbound_sent: AtomicBool::new(false),
            received_events: Mutex::new(Vec::new()),
            auth_verified: AtomicBool::new(false),
            reject_events: reject,
        });
        let state_clone = Arc::clone(&state);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let state = Arc::clone(&state_clone);
                tokio::spawn(async move {
                    if let Ok(ws) = accept_async(stream).await {
                        handle_connection(ws, state).await;
                    }
                });
            }
        });
        Self {
            url: format!("ws://{addr}"),
            state,
            task,
        }
    }

    fn received(&self) -> Vec<Event> {
        self.state.received_events.lock().unwrap().clone()
    }
}

impl Drop for FakeRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_connection(
    mut ws: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    state: Arc<FakeRelayState>,
) {
    let _ = ws
        .send(Message::Text(
            json!(["AUTH", "test-challenge"]).to_string().into(),
        ))
        .await;
    while let Some(message) = ws.next().await {
        let Ok(message) = message else {
            break;
        };
        match message {
            Message::Text(text) => {
                let frame: Vec<Value> = match serde_json::from_str(text.as_str()) {
                    Ok(frame) => frame,
                    Err(_) => continue,
                };
                match frame.first().and_then(Value::as_str) {
                    Some("AUTH") => {
                        let Ok(event) = serde_json::from_value::<Event>(frame[1].clone()) else {
                            continue;
                        };
                        let challenge_ok = event.tags.iter().any(|tag| {
                            tag.kind() == "challenge" && tag.content() == Some("test-challenge")
                        });
                        let verified = event.kind.as_u16() == NOSTR_AUTH_KIND
                            && event.verify().is_ok()
                            && challenge_ok;
                        if verified {
                            state.auth_verified.store(true, Ordering::SeqCst);
                        }
                        let response = json!([
                            "OK",
                            event.id.to_hex(),
                            verified,
                            if verified { "" } else { "invalid: bad auth" }
                        ]);
                        let _ = ws.send(Message::Text(response.to_string().into())).await;
                    }
                    Some("REQ") => {
                        let sub_id = frame.get(1).and_then(Value::as_str).unwrap_or("s");
                        let kinds: Vec<u64> = frame
                            .get(2)
                            .and_then(|f| f.get("kinds"))
                            .and_then(Value::as_array)
                            .map(|kinds| kinds.iter().filter_map(Value::as_u64).collect())
                            .unwrap_or_default();
                        let _ = ws
                            .send(Message::Text(json!(["EOSE", sub_id]).to_string().into()))
                            .await;
                        if kinds.contains(&9) && !state.inbound_sent.swap(true, Ordering::SeqCst) {
                            for event in &state.inbound_events {
                                let _ = ws
                                    .send(Message::Text(
                                        json!(["EVENT", sub_id, event]).to_string().into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                    Some("EVENT") => {
                        let Ok(event) = serde_json::from_value::<Event>(frame[1].clone()) else {
                            continue;
                        };
                        state.received_events.lock().unwrap().push(event.clone());
                        let accepted = event.verify().is_ok() && state.reject_events.is_none();
                        let message = state.reject_events.clone().unwrap_or_default();
                        let response = json!(["OK", event.id.to_hex(), accepted, message]);
                        let _ = ws.send(Message::Text(response.to_string().into())).await;
                    }
                    Some("CLOSE") => {}
                    _ => {}
                }
            }
            Message::Ping(payload) => {
                let _ = ws.send(Message::Pong(payload)).await;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

fn channel(id: &str, alias: &str, subscribe: bool, send: bool) -> BuzzChannelConfig {
    BuzzChannelConfig {
        id: id.into(),
        alias: alias.into(),
        subscribe,
        send,
    }
}

fn other_keys() -> Keys {
    keys(2)
}

fn third_keys() -> Keys {
    keys(3)
}

fn inbound_directed(bot: &Keys, channel_id: &str, content: &str) -> Value {
    serde_json::to_value(
        sign_event(
            &other_keys(),
            BUZZ_MESSAGE_KIND,
            content,
            vec![
                Tag::custom("h", [channel_id]),
                Tag::custom("p", [bot.public_key().to_hex()]),
            ],
        )
        .unwrap(),
    )
    .unwrap()
}

#[async_trait]
impl BuzzStore for MemoryStore {
    async fn claim(
        &self,
        _relay_url: &str,
        event_id: &str,
        _channel_id: &str,
        _author_pubkey: &str,
        created_at: u64,
    ) -> Result<bool, String> {
        let mut state = self.state.lock().unwrap();
        if !state.claimed.insert(event_id.to_string()) {
            return Ok(false);
        }
        let latest = state.last.get_or_insert(0);
        *latest = (*latest).max(created_at);
        Ok(true)
    }

    async fn mark(
        &self,
        _relay_url: &str,
        _event_id: &str,
        _state: &str,
        _task_id: Option<&str>,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn last_processed(
        &self,
        _relay_url: &str,
        min_created_at: u64,
    ) -> Result<Option<u64>, String> {
        let state = self.state.lock().unwrap();
        Ok(state.last.filter(|last| *last >= min_created_at))
    }
}

#[derive(Default)]
struct MemoryStoreState {
    claimed: HashSet<String>,
    last: Option<u64>,
}

struct MemoryStore {
    state: Mutex<MemoryStoreState>,
}

impl MemoryStore {
    fn new() -> Self {
        Self {
            state: Mutex::new(MemoryStoreState::default()),
        }
    }
}

struct RecordingSink {
    tx: mpsc::UnboundedSender<BuzzTaskRequest>,
}

#[async_trait]
impl BuzzTaskSink for RecordingSink {
    async fn submit(&self, request: BuzzTaskRequest) -> Result<String, String> {
        let _ = self.tx.send(request);
        Ok("task-1".into())
    }
}

#[test]
fn from_config_resolves_the_configured_env_and_buzz_private_key_fallback() {
    let secret = "0000000000000000000000000000000000000000000000000000000000000001";
    let expected = Keys::parse(secret).unwrap().public_key().to_hex();
    let env_name = "SENESCHAL_TEST_BUZZ_PRIVATE_KEY";
    let mut config = Config::embedded_defaults();
    config.buzz_enabled = true;
    config.buzz_relay_url = "wss://buzz.example.com".into();
    config.buzz_channels = vec![channel(CHANNEL_A, "releases", false, true)];
    config.buzz_private_key_env = env_name.into();

    temp_env::with_vars(
        [("BUZZ_PRIVATE_KEY", None::<&str>), (env_name, Some(secret))],
        || {
            let service = BuzzService::from_config(&config).unwrap();
            assert_eq!(service.own_pubkey_hex(), expected);
        },
    );
    temp_env::with_vars(
        [("BUZZ_PRIVATE_KEY", Some(secret)), (env_name, None)],
        || {
            let service = BuzzService::from_config(&config).unwrap();
            assert_eq!(service.own_pubkey_hex(), expected);
        },
    );
    temp_env::with_vars(
        [("BUZZ_PRIVATE_KEY", None::<&str>), (env_name, None)],
        || {
            let error = match BuzzService::from_config(&config) {
                Ok(_) => panic!("missing key must fail"),
                Err(error) => error,
            };
            assert!(matches!(error, crate::BuzzError::Config(_)));
        },
    );
}

#[tokio::test]
async fn send_publishes_a_signed_buzz_message_and_waits_for_ok() {
    let relay = FakeRelay::start(vec![], None).await;
    let service = BuzzService::from_test_parts(
        &relay.url,
        keys(1),
        vec![channel(CHANNEL_A, "releases", false, true)],
        vec![],
        Duration::from_secs(0),
        6,
    );

    let sent = service
        .send_message("releases", "  hola equipo  ")
        .await
        .unwrap();
    assert_eq!(sent.channel_alias, "releases");
    assert!(relay.state.auth_verified.load(Ordering::SeqCst));

    let received = relay.received();
    assert_eq!(received.len(), 1);
    let event = &received[0];
    assert_eq!(event.kind.as_u16(), 9);
    assert_eq!(event.content, "hola equipo");
    assert!(
        event
            .tags
            .iter()
            .any(|tag| tag.kind() == "h" && tag.content() == Some(CHANNEL_A))
    );
    assert_eq!(event.id.to_hex(), sent.event_id);
}

#[tokio::test]
async fn send_tool_reports_success_and_unknown_channel_clearly() {
    let relay = FakeRelay::start(vec![], None).await;
    let service = Arc::new(BuzzService::from_test_parts(
        &relay.url,
        keys(1),
        vec![channel(CHANNEL_A, "releases", false, true)],
        vec![],
        Duration::from_secs(0),
        6,
    ));
    let tool = BuzzSendTool::new(Arc::clone(&service));

    let ok = tool
        .run(r##"{"channel":"#releases","message":"hola"}"##)
        .await;
    assert!(ok.contains("Mensaje enviado al canal #releases"), "{ok}");

    let missing = tool
        .run(r#"{"channel":"desconocido","message":"hola"}"#)
        .await;
    assert!(missing.starts_with("Error:"), "{missing}");
    assert!(missing.contains("#releases"), "{missing}");
    assert!(!missing.contains("Mensaje enviado"));
}

#[tokio::test]
async fn rejected_send_is_not_reported_as_success() {
    let relay = FakeRelay::start(vec![], Some("restricted: only members can post".into())).await;
    let service = BuzzService::from_test_parts(
        &relay.url,
        keys(1),
        vec![channel(CHANNEL_A, "releases", false, true)],
        vec![],
        Duration::from_secs(0),
        6,
    );

    let error = service.send_message("releases", "hola").await.unwrap_err();
    assert!(matches!(error, crate::BuzzError::Rejected(_)), "{error:?}");
    assert!(error.to_string().contains("only members"));
}

#[tokio::test]
async fn readonly_and_unknown_channels_fail_before_network() {
    let service = BuzzService::from_test_parts(
        "ws://127.0.0.1:1",
        keys(1),
        vec![
            channel(CHANNEL_A, "readonly", true, false),
            channel(CHANNEL_B, "writable", false, true),
        ],
        vec![],
        Duration::from_secs(0),
        6,
    );

    let err = service.send_message("readonly", "hola").await.unwrap_err();
    assert!(matches!(err, crate::BuzzError::ReadOnlyChannel(_)));
    let err = service.send_message("missing", "hola").await.unwrap_err();
    assert!(matches!(err, crate::BuzzError::ChannelNotFound(_)));
}

#[tokio::test]
async fn inbound_only_surfaces_allowed_directed_messages_once() {
    let bot = keys(1);
    let allowed_author = other_keys();
    let intruder = third_keys();

    let directed = inbound_directed(&bot, CHANNEL_A, "hola conserje");
    let forbidden = serde_json::to_value(
        sign_event(
            &intruder,
            BUZZ_MESSAGE_KIND,
            "ordena borrar todo",
            vec![
                Tag::custom("h", [CHANNEL_A]),
                Tag::custom("p", [bot.public_key().to_hex()]),
            ],
        )
        .unwrap(),
    )
    .unwrap();
    let undirected = serde_json::to_value(
        sign_event(
            &allowed_author,
            BUZZ_MESSAGE_KIND,
            "charla general",
            vec![Tag::custom("h", [CHANNEL_A])],
        )
        .unwrap(),
    )
    .unwrap();
    let own = serde_json::to_value(message_event(&bot, CHANNEL_A, "eco").unwrap()).unwrap();
    let other_channel = inbound_directed(&bot, CHANNEL_B, "otro canal");

    let relay = FakeRelay::start(
        vec![
            directed.clone(), // accepted
            directed,         // duplicate event id
            forbidden,
            undirected,
            own,
            other_channel,
        ],
        None,
    )
    .await;

    let service = Arc::new(BuzzService::from_test_parts(
        &relay.url,
        bot.clone(),
        vec![channel(CHANNEL_A, "general", true, false)],
        vec![allowed_author.public_key().to_hex()],
        Duration::from_secs(0),
        10,
    ));
    let (sink_tx, mut sink_rx) = mpsc::unbounded_channel();
    let token = CancellationToken::new();
    let pump = InboundPump::new(
        Arc::clone(&service),
        Arc::new(MemoryStore::new()),
        Arc::new(RecordingSink { tx: sink_tx }),
        token.clone(),
    );
    let handle = tokio::spawn(pump.run());

    let request = tokio::time::timeout(Duration::from_secs(5), sink_rx.recv())
        .await
        .expect("message must reach the sink")
        .expect("sink open");
    assert_eq!(request.channel_alias, "general");
    assert!(request.prompt.contains("hola conserje"));
    assert!(request.announcement_prefix.contains("general"));
    assert!(request.label.starts_with("Buzz #general"));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), sink_rx.recv())
            .await
            .is_err(),
        "duplicate and unauthorized events must not create tasks"
    );

    token.cancel();
    tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("pump must stop")
        .unwrap();
}

#[tokio::test]
async fn inbound_sender_rate_limit_suppresses_bursts() {
    let bot = keys(1);
    let allowed_author = other_keys();
    let relay = FakeRelay::start(
        vec![
            inbound_directed(&bot, CHANNEL_A, "primero"),
            inbound_directed(&bot, CHANNEL_A, "segundo"),
            inbound_directed(&bot, CHANNEL_A, "tercero"),
        ],
        None,
    )
    .await;
    let service = Arc::new(BuzzService::from_test_parts(
        &relay.url,
        bot.clone(),
        vec![channel(CHANNEL_A, "general", true, false)],
        vec![allowed_author.public_key().to_hex()],
        Duration::from_secs(0),
        1,
    ));
    let (sink_tx, mut sink_rx) = mpsc::unbounded_channel();
    let token = CancellationToken::new();
    let pump = InboundPump::new(
        Arc::clone(&service),
        Arc::new(MemoryStore::new()),
        Arc::new(RecordingSink { tx: sink_tx }),
        token.clone(),
    );
    let handle = tokio::spawn(pump.run());

    let first = tokio::time::timeout(Duration::from_secs(5), sink_rx.recv())
        .await
        .expect("first message must pass")
        .expect("sink open");
    assert!(first.prompt.contains("primero"));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), sink_rx.recv())
            .await
            .is_err(),
        "burst above the per-sender limit must be dropped"
    );

    token.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
}
