//! Herdr-backed agent sessions.
//!
//! [`HerdrSessionManager`] maps a configured agent name to a live Herdr
//! agent/pane. It uses the `herdr` CLI as the transport:
//!
//! - `pane split` + `agent start` to create the session;
//! - `agent prompt --wait` to submit a turn and wait for a settled state;
//! - `agent read` to collect recent output;
//! - `agent get` / `agent send-keys` for status and cancellation.
//!
//! The integration is only available inside a Herdr-managed pane
//! (`HERDR_ENV=1`). Tests use [`HerdrSessionManager::with_runner`] with a mock.

use std::fmt;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use dashmap::DashMap;
use serde_json::Value;
use tracing::info;

/// Result of a single `herdr` CLI invocation.
pub type HerdrResult<T> = std::result::Result<T, HerdrError>;

/// Error returned by the `herdr` CLI (or by launching it).
#[derive(Debug, Clone)]
pub struct HerdrError {
    pub code: String,
    pub message: String,
    pub raw: String,
}

impl HerdrError {
    fn haystack(&self) -> String {
        format!("{} {}", self.code, self.message).to_ascii_lowercase()
    }

    pub fn is_not_found(&self) -> bool {
        let haystack = self.haystack();
        haystack.contains("not found")
            || haystack.contains("not_found")
            || haystack.contains("unknown agent")
            || haystack.contains("no such agent")
            || haystack.contains("agent_not_running")
    }

    pub fn is_blocked(&self) -> bool {
        self.haystack().contains("blocked")
    }

    pub fn is_timeout(&self) -> bool {
        let haystack = self.haystack();
        haystack.contains("timeout") || haystack.contains("timed out")
    }

    pub fn is_stalled(&self) -> bool {
        self.haystack().contains("stalled")
    }
}

impl fmt::Display for HerdrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.code.is_empty() || self.code == "unknown" {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{}: {}", self.code, self.message)
        }
    }
}

impl std::error::Error for HerdrError {}

/// Abstraction over the `herdr` binary so tests can inject a mock.
pub trait HerdrRunner: Send + Sync {
    fn run(&self, args: &[String]) -> HerdrResult<Value>;
}

/// Runs the real `herdr` binary.
#[derive(Debug, Clone)]
pub struct ProcessHerdrRunner {
    bin: String,
}

impl ProcessHerdrRunner {
    /// Build a runner for the current Herdr session.
    ///
    /// Fails outside Herdr: the CLI must only control the session that owns the
    /// calling pane.
    pub fn from_env() -> Result<Self> {
        if std::env::var("HERDR_ENV").ok().as_deref() != Some("1") {
            bail!("HERDR_ENV=1 is required; run Seneschal inside a Herdr-managed pane");
        }
        let bin = std::env::var("HERDR_BIN").unwrap_or_else(|_| "herdr".to_string());
        Ok(Self { bin })
    }

    pub fn new(bin: impl Into<String>) -> Self {
        Self { bin: bin.into() }
    }
}

impl HerdrRunner for ProcessHerdrRunner {
    fn run(&self, args: &[String]) -> HerdrResult<Value> {
        let output = Command::new(&self.bin)
            .args(args)
            .output()
            .map_err(|e| HerdrError {
                code: "spawn_failed".to_string(),
                message: format!("failed to run '{}': {e}", self.bin),
                raw: e.to_string(),
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(parse_herdr_error(stderr.trim(), output.status.code()));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(stdout.trim()).map_err(|e| HerdrError {
            code: "invalid_json".to_string(),
            message: format!("invalid herdr JSON: {e}"),
            raw: stdout.to_string(),
        })
    }
}

/// Herdr lifecycle state for an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HerdrStatus {
    Idle,
    Working,
    Blocked,
    Done,
    Unknown,
    NotFound,
}

impl HerdrStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Unknown => "unknown",
            Self::NotFound => "not found",
        }
    }
}

/// Outcome of a submitted prompt.
#[derive(Debug, Clone)]
pub enum HerdrPromptResult {
    Completed { text: String },
    Blocked { text: String },
    Busy { status: HerdrStatus, text: String },
    Unknown { text: String },
    Timeout { text: String, uncertain: bool },
    Error(String),
}

/// A live Herdr agent/pane pair.
#[derive(Debug, Clone)]
pub struct HerdrSession {
    pub agent_name: String,
    pub pane_id: String,
    pub cwd: String,
    pub kind: String,
    pub created_by_us: bool,
}

/// Owns the configured agent name -> Herdr agent/pane mapping.
pub struct HerdrSessionManager {
    runner: Arc<dyn HerdrRunner>,
    sessions: DashMap<String, HerdrSession>,
}

impl HerdrSessionManager {
    /// Build a manager for the current Herdr session.
    pub fn from_env() -> Result<Self> {
        let runner = ProcessHerdrRunner::from_env()?;
        Ok(Self::with_runner(Arc::new(runner)))
    }

    /// Build a manager with an injected runner (tests or custom binaries).
    pub fn with_runner(runner: Arc<dyn HerdrRunner>) -> Self {
        Self {
            runner,
            sessions: DashMap::new(),
        }
    }

    /// Ensure the agent exists in a Herdr pane, launching it when needed.
    ///
    /// `launch_command` is the command used with `agent start`; its first token
    /// is passed as `--kind`. When the agent already exists, it is reused and
    /// `launch_command` may be `None`.
    pub fn ensure(
        &self,
        agent_name: &str,
        launch_command: Option<&str>,
        cwd: &str,
    ) -> Result<HerdrSession> {
        let name = sanitize_agent_name(agent_name);

        if let Some((pane_id, _status)) = self.agent_info(&name)? {
            let previous = self.sessions.get(&name).map(|entry| entry.clone());
            let session = HerdrSession {
                agent_name: name.clone(),
                pane_id,
                cwd: cwd.to_string(),
                kind: previous
                    .as_ref()
                    .map(|session| session.kind.clone())
                    .unwrap_or_default(),
                created_by_us: previous
                    .as_ref()
                    .map(|session| session.created_by_us)
                    .unwrap_or(false),
            };
            self.sessions.insert(name, session.clone());
            return Ok(session);
        }
        let _ = self.sessions.remove(&name);

        let command = launch_command.ok_or_else(|| {
            anyhow!("Herdr agent '{name}' does not exist and no launch command is configured")
        })?;
        let kind = derive_kind(command)
            .ok_or_else(|| anyhow!("Herdr launch command is empty for agent '{name}'"))?;

        let split_args = vec![
            "pane".to_string(),
            "split".to_string(),
            "--current".to_string(),
            "--direction".to_string(),
            "right".to_string(),
            "--cwd".to_string(),
            cwd.to_string(),
            "--no-focus".to_string(),
        ];
        let pane = self.run_args(&split_args)?;
        let pane_id = extract_pane_id(&pane)
            .ok_or_else(|| anyhow!("herdr pane split response has no pane_id: {pane}"))?;

        let start_args = vec![
            "agent".to_string(),
            "start".to_string(),
            name.clone(),
            "--kind".to_string(),
            kind.clone(),
            "--pane".to_string(),
            pane_id.clone(),
        ];
        if let Err(e) = self.run_args(&start_args) {
            return Err(anyhow!(
                "herdr agent start failed for '{name}' in pane {pane_id}: {e}. \
                 Check that Herdr recognizes the agent kind '{kind}'."
            ));
        }

        let session = HerdrSession {
            agent_name: name.clone(),
            pane_id,
            cwd: cwd.to_string(),
            kind,
            created_by_us: true,
        };
        self.sessions.insert(name, session.clone());
        info!(
            target: "herdr",
            agent = %session.agent_name,
            pane = %session.pane_id,
            "Herdr agent session ready"
        );
        Ok(session)
    }

    /// Current lifecycle state for `agent_name`.
    pub fn status(&self, agent_name: &str) -> Result<HerdrStatus> {
        let name = sanitize_agent_name(agent_name);
        match self.agent_info(&name)? {
            Some((_pane_id, status)) => Ok(status),
            None => Ok(HerdrStatus::NotFound),
        }
    }

    /// Read the most recent unwrapped output from the agent pane.
    pub fn read(&self, agent_name: &str, lines: usize) -> Result<String> {
        let name = sanitize_agent_name(agent_name);
        let args = vec![
            "agent".to_string(),
            "read".to_string(),
            name,
            "--source".to_string(),
            "recent-unwrapped".to_string(),
            "--lines".to_string(),
            lines.max(1).to_string(),
        ];
        let value = self.run_args(&args)?;
        Ok(extract_text(&value).unwrap_or_default())
    }

    /// Submit `text` and wait for a settled state.
    ///
    /// Conservative by design: a prompt is only submitted from `idle` or
    /// `done`. `working`, `blocked` and `unknown` return without sending.
    pub fn prompt(&self, agent_name: &str, text: &str, timeout: Duration) -> HerdrPromptResult {
        let name = sanitize_agent_name(agent_name);
        let status = match self.status(&name) {
            Ok(status) => status,
            Err(e) => return HerdrPromptResult::Error(e.to_string()),
        };

        match status {
            HerdrStatus::Working => {
                return HerdrPromptResult::Busy {
                    status,
                    text: self.read(&name, 200).unwrap_or_default(),
                };
            }
            HerdrStatus::Blocked => {
                return HerdrPromptResult::Blocked {
                    text: self.read(&name, 200).unwrap_or_default(),
                };
            }
            HerdrStatus::Unknown => {
                return HerdrPromptResult::Unknown {
                    text: self.read(&name, 200).unwrap_or_default(),
                };
            }
            HerdrStatus::NotFound => {
                return HerdrPromptResult::Error(format!("Herdr agent '{name}' not found"));
            }
            HerdrStatus::Idle | HerdrStatus::Done => {}
        }

        let before = self.read(&name, 200).unwrap_or_default();
        let timeout_ms = timeout.as_millis().max(1_000).to_string();
        let args = vec![
            "agent".to_string(),
            "prompt".to_string(),
            name.clone(),
            text.to_string(),
            "--wait".to_string(),
            "--timeout".to_string(),
            timeout_ms,
        ];

        match self.runner.run(&args) {
            Ok(_) => {
                let text = response_delta(&before, &self.read(&name, 200).unwrap_or_default());
                match self.status(&name).unwrap_or(HerdrStatus::Unknown) {
                    HerdrStatus::Blocked => HerdrPromptResult::Blocked { text },
                    HerdrStatus::Working => HerdrPromptResult::Busy {
                        status: HerdrStatus::Working,
                        text,
                    },
                    _ => HerdrPromptResult::Completed { text },
                }
            }
            Err(e) => {
                let text = response_delta(&before, &self.read(&name, 200).unwrap_or_default());
                if e.is_blocked() {
                    HerdrPromptResult::Blocked { text }
                } else if e.is_stalled() {
                    HerdrPromptResult::Timeout {
                        text,
                        uncertain: true,
                    }
                } else if e.is_timeout() {
                    HerdrPromptResult::Timeout {
                        text,
                        uncertain: false,
                    }
                } else {
                    HerdrPromptResult::Error(e.to_string())
                }
            }
        }
    }

    /// Send `ctrl+c` to the agent.
    pub fn cancel(&self, agent_name: &str) -> Result<()> {
        let name = sanitize_agent_name(agent_name);
        let args = vec![
            "agent".to_string(),
            "send-keys".to_string(),
            name,
            "ctrl+c".to_string(),
        ];
        self.run_args(&args)?;
        Ok(())
    }

    /// Sessions cached by this manager.
    pub fn list_sessions(&self) -> Vec<HerdrSession> {
        self.sessions
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }

    fn agent_info(&self, name: &str) -> Result<Option<(String, HerdrStatus)>> {
        let args = vec!["agent".to_string(), "get".to_string(), name.to_string()];
        match self.runner.run(&args) {
            Ok(value) => Ok(Some((
                extract_pane_id(&value).unwrap_or_default(),
                extract_state(&value),
            ))),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(anyhow!("herdr agent get '{name}' failed: {e}")),
        }
    }

    fn run_args(&self, args: &[String]) -> Result<Value> {
        self.runner.run(args).map_err(anyhow::Error::new)
    }
}

/// Sanitize a configured agent name into Herdr's `[a-z][a-z0-9_-]{0,31}`.
pub fn sanitize_agent_name(raw: &str) -> String {
    let mut sanitized = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let ch = ch.to_ascii_lowercase();
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            sanitized.push(ch);
        } else if !sanitized.ends_with('-') {
            sanitized.push('-');
        }
    }

    let mut sanitized = sanitized.trim_matches('-').to_string();
    if sanitized.is_empty() {
        sanitized.push_str("seneschal-agent");
    }
    if !sanitized
        .chars()
        .next()
        .map(|ch| ch.is_ascii_alphabetic())
        .unwrap_or(false)
    {
        sanitized.insert(0, 'a');
    }
    sanitized.truncate(32);
    while sanitized.ends_with('-') {
        sanitized.pop();
    }
    if sanitized.is_empty() {
        "seneschal-agent".to_string()
    } else {
        sanitized
    }
}

fn derive_kind(command: &str) -> Option<String> {
    command
        .split_whitespace()
        .next()
        .filter(|kind| !kind.is_empty())
        .map(str::to_string)
}

fn result_root(value: &Value) -> &Value {
    value.get("result").unwrap_or(value)
}

fn extract_pane_id(value: &Value) -> Option<String> {
    let root = result_root(value);
    for pointer in ["/pane/pane_id", "/pane/id", "/paneId"] {
        if let Some(pane_id) = root.pointer(pointer).and_then(Value::as_str) {
            return Some(pane_id.to_string());
        }
    }
    find_string_by_keys(root, &["pane_id", "paneId"])
}

fn extract_state(value: &Value) -> HerdrStatus {
    let root = result_root(value);
    let state = [
        root.pointer("/agent/state"),
        root.pointer("/state"),
        root.pointer("/agent/status"),
        root.pointer("/status"),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_str)
    .map(str::to_ascii_lowercase)
    .or_else(|| {
        find_string_by_keys(root, &["state", "status"]).map(|state| state.to_ascii_lowercase())
    });

    match state.as_deref() {
        Some("idle") => HerdrStatus::Idle,
        Some("working") => HerdrStatus::Working,
        Some("blocked") => HerdrStatus::Blocked,
        Some("done") => HerdrStatus::Done,
        Some("unknown") => HerdrStatus::Unknown,
        _ => HerdrStatus::Unknown,
    }
}

fn extract_text(value: &Value) -> Option<String> {
    let root = result_root(value);
    if let Some(text) = value_as_text(root) {
        let text = text.trim().to_string();
        if !text.is_empty() {
            return Some(text);
        }
    }

    for pointer in ["/text", "/output", "/content", "/stdout", "/lines"] {
        if let Some(text) = root.pointer(pointer).and_then(value_as_text) {
            let text = text.trim().to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }

    find_string_by_keys(root, &["text", "output", "content", "stdout", "lines"])
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn find_string_by_keys(value: &Value, keys: &[&str]) -> Option<String> {
    match value {
        Value::Object(map) => {
            for key in keys {
                if let Some(text) = map.get(*key).and_then(value_as_text) {
                    let text = text.trim();
                    if !text.is_empty() {
                        return Some(text.to_string());
                    }
                }
            }
            for value in map.values() {
                if let Some(text) = find_string_by_keys(value, keys) {
                    return Some(text);
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .find_map(|value| find_string_by_keys(value, keys)),
        _ => None,
    }
}

fn value_as_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(value_as_text).collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

fn response_delta(before: &str, after: &str) -> String {
    let before = before.trim();
    let after = after.trim();
    if before.is_empty() || after == before {
        return after.to_string();
    }
    if let Some(delta) = after.strip_prefix(before) {
        return delta.trim().to_string();
    }
    after.to_string()
}

fn parse_herdr_error(stderr: &str, status: Option<i32>) -> HerdrError {
    let raw = stderr.trim().to_string();
    if let Ok(value) = serde_json::from_str::<Value>(&raw) {
        let code = value
            .pointer("/error/code")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                value
                    .pointer("/code")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .or_else(|| find_string_by_keys(&value, &["code"]))
            .unwrap_or_else(|| "unknown".to_string());
        let message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                value
                    .pointer("/message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .or_else(|| find_string_by_keys(&value, &["message"]))
            .unwrap_or_else(|| fallback_error_message(&raw, status));
        return HerdrError { code, message, raw };
    }

    HerdrError {
        code: "unknown".to_string(),
        message: fallback_error_message(&raw, status),
        raw,
    }
}

fn fallback_error_message(raw: &str, status: Option<i32>) -> String {
    if !raw.is_empty() {
        return raw.to_string();
    }
    match status {
        Some(code) => format!("herdr exited with status {code}"),
        None => "herdr failed".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::time::Duration;

    struct MockRunner {
        calls: Mutex<Vec<Vec<String>>>,
        responses: Mutex<VecDeque<HerdrResult<Value>>>,
    }

    impl MockRunner {
        fn new(responses: Vec<HerdrResult<Value>>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl HerdrRunner for MockRunner {
        fn run(&self, args: &[String]) -> HerdrResult<Value> {
            self.calls.lock().unwrap().push(args.to_vec());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(Value::Null))
        }
    }

    fn manager(responses: Vec<HerdrResult<Value>>) -> (Arc<MockRunner>, HerdrSessionManager) {
        let runner = Arc::new(MockRunner::new(responses));
        let manager = HerdrSessionManager::with_runner(runner.clone());
        (runner, manager)
    }

    fn not_found() -> HerdrError {
        HerdrError {
            code: "agent_not_found".to_string(),
            message: "agent not found".to_string(),
            raw: String::new(),
        }
    }

    fn blocked() -> HerdrError {
        HerdrError {
            code: "agent_blocked".to_string(),
            message: "approval required".to_string(),
            raw: String::new(),
        }
    }

    fn stalled() -> HerdrError {
        HerdrError {
            code: "agent_prompt_stalled".to_string(),
            message: "no activity observed".to_string(),
            raw: String::new(),
        }
    }

    #[test]
    fn ensure_launches_new_agent() {
        let (runner, manager) = manager(vec![
            Err(not_found()),
            Ok(json!({"result": {"pane": {"pane_id": "w1:p2"}}})),
            Ok(json!({"result": {"agent": {"name": "pi", "state": "idle"}}})),
        ]);

        let session = manager.ensure("pi", Some("pi"), "/tmp").unwrap();

        assert_eq!(session.agent_name, "pi");
        assert_eq!(session.pane_id, "w1:p2");
        assert!(session.created_by_us);

        let calls = runner.calls();
        assert_eq!(calls[0], vec!["agent", "get", "pi"]);
        assert_eq!(calls[1][0], "pane");
        assert_eq!(calls[1][1], "split");
        assert_eq!(calls[2][0], "agent");
        assert_eq!(calls[2][1], "start");
    }

    #[test]
    fn ensure_reuses_existing_agent_without_command() {
        let (runner, manager) = manager(vec![Ok(json!({
            "result": {"agent": {"name": "pi", "state": "idle", "pane_id": "w1:p1"}}
        }))]);

        let session = manager.ensure("pi", None, "/repo").unwrap();

        assert_eq!(session.pane_id, "w1:p1");
        assert!(!session.created_by_us);
        assert_eq!(runner.calls().len(), 1);
    }

    #[test]
    fn prompt_completed_returns_delta() {
        let (runner, manager) = manager(vec![
            Ok(json!({"result": {"agent": {"state": "idle"}}})),
            Ok(json!({"result": {"text": "old"}})),
            Ok(json!({"result": {"agent": {"state": "idle"}}})),
            Ok(json!({"result": {"text": "old\ndone"}})),
            Ok(json!({"result": {"agent": {"state": "idle"}}})),
        ]);

        let result = manager.prompt("pi", "hello", Duration::from_secs(10));

        match result {
            HerdrPromptResult::Completed { text } => assert_eq!(text, "done"),
            other => panic!("expected completed, got {other:?}"),
        }

        let calls = runner.calls();
        assert_eq!(calls[2][0], "agent");
        assert_eq!(calls[2][1], "prompt");
        assert!(calls[2].iter().any(|arg| arg == "--wait"));
    }

    #[test]
    fn prompt_does_not_send_when_working() {
        let (runner, manager) = manager(vec![
            Ok(json!({"result": {"agent": {"state": "working"}}})),
            Ok(json!({"result": {"text": "still working"}})),
        ]);

        let result = manager.prompt("pi", "hello", Duration::from_secs(10));

        assert!(matches!(result, HerdrPromptResult::Busy { .. }));
        assert_eq!(runner.calls().len(), 2);
    }

    #[test]
    fn prompt_blocked_returns_output() {
        let (_runner, manager) = manager(vec![
            Ok(json!({"result": {"agent": {"state": "idle"}}})),
            Ok(json!({"result": {"text": "old"}})),
            Err(blocked()),
            Ok(json!({"result": {"text": "old\napprove?"}})),
        ]);

        let result = manager.prompt("pi", "hello", Duration::from_secs(10));

        match result {
            HerdrPromptResult::Blocked { text } => assert!(text.contains("approve?")),
            other => panic!("expected blocked, got {other:?}"),
        }
    }

    #[test]
    fn prompt_stalled_is_uncertain() {
        let (_runner, manager) = manager(vec![
            Ok(json!({"result": {"agent": {"state": "idle"}}})),
            Ok(json!({"result": {"text": "old"}})),
            Err(stalled()),
            Ok(json!({"result": {"text": "old\nstill here"}})),
        ]);

        let result = manager.prompt("pi", "hello", Duration::from_secs(10));

        match result {
            HerdrPromptResult::Timeout { uncertain, text } => {
                assert!(uncertain);
                assert!(text.contains("still here"));
            }
            other => panic!("expected timeout, got {other:?}"),
        }
    }

    #[test]
    fn sanitize_agent_name_matches_herdr_rules() {
        assert_eq!(sanitize_agent_name("Pi"), "pi");
        assert_eq!(sanitize_agent_name("Pi Agent!"), "pi-agent");
        assert_eq!(sanitize_agent_name("123"), "a123");
        assert_eq!(sanitize_agent_name(""), "seneschal-agent");
        assert!(sanitize_agent_name(&"a".repeat(40)).len() <= 32);
    }

    #[test]
    fn extracts_text_from_nested_content() {
        let value = json!({
            "result": {"content": [{"type": "text", "text": "hola"}]}
        });
        assert_eq!(extract_text(&value).as_deref(), Some("hola"));
    }

    #[test]
    fn parses_blocked_error() {
        let error = parse_herdr_error(
            r#"{"error":{"code":"agent_blocked","message":"approval required"}}"#,
            Some(1),
        );
        assert_eq!(error.code, "agent_blocked");
        assert!(error.is_blocked());
    }
}
