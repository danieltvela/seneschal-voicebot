use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nostr::prelude::*;
use seneschal_common::config::{BuzzChannelConfig, Config};

use crate::error::BuzzError;
use crate::event::message_event;
use crate::transport::publish_once;

pub const MAX_OUTBOUND_CHARS: usize = 4000;
const MAX_OUTBOUND_PER_MINUTE: usize = 10;
const RECENT_SENT_CAP: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentMessage {
    pub event_id: String,
    pub channel_alias: String,
}

/// Shared Buzz configuration, signing identity and outbound path.
///
/// One instance backs both the voice/concierge send tool and the inbound
/// subscription pump, so validation, rate limits and recent-message tracking
/// have a single owner.
pub struct BuzzService {
    relay_url: String,
    keys: Keys,
    own_pubkey_hex: String,
    channels: Vec<BuzzChannelConfig>,
    channel_by_alias: HashMap<String, usize>,
    allowed_senders: HashSet<String>,
    catch_up: Duration,
    max_inbound_concurrency: usize,
    rate_limit_per_minute: usize,
    recently_sent: Mutex<VecDeque<String>>,
    outbound_window: Mutex<VecDeque<Instant>>,
}

impl BuzzService {
    pub fn from_config(config: &Config) -> Result<Self, BuzzError> {
        if !config.buzz_enabled {
            return Err(BuzzError::Config("BUZZ_ENABLED is false".into()));
        }
        config
            .validate_buzz_config()
            .map_err(|e| BuzzError::Config(e.to_string()))?;
        let relay_url = config.buzz_relay_url.trim().to_string();
        if relay_url.is_empty() {
            return Err(BuzzError::Config("BUZZ_RELAY_URL is empty".into()));
        }

        let configured_env = config.buzz_private_key_env.trim();
        let secret = if configured_env.is_empty() {
            None
        } else {
            env::var(configured_env)
                .ok()
                .filter(|value| !value.trim().is_empty())
        }
        .or_else(|| {
            env::var("BUZZ_PRIVATE_KEY")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .ok_or_else(|| {
            BuzzError::Config(format!(
                "no Buzz private key in {configured_env} or BUZZ_PRIVATE_KEY"
            ))
        })?;
        let keys = Keys::parse(secret.trim()).map_err(|e| BuzzError::Identity(e.to_string()))?;

        let channels = config.buzz_channels.clone();
        if channels.is_empty() {
            return Err(BuzzError::Config("no Buzz channels configured".into()));
        }
        let mut channel_by_alias = HashMap::new();
        for (index, channel) in channels.iter().enumerate() {
            channel_by_alias.insert(channel.alias.to_ascii_lowercase(), index);
        }

        let mut allowed_senders = HashSet::new();
        for raw in &config.buzz_allowed_senders {
            let pubkey = PublicKey::parse(raw.trim()).map_err(|e| {
                BuzzError::Config(format!("invalid Buzz allowed sender '{raw}': {e}"))
            })?;
            allowed_senders.insert(pubkey.to_hex());
        }

        Ok(Self {
            relay_url,
            own_pubkey_hex: keys.public_key().to_hex(),
            keys,
            channels,
            channel_by_alias,
            allowed_senders,
            catch_up: Duration::from_secs(config.buzz_catch_up_max_age_secs),
            max_inbound_concurrency: config.buzz_max_inbound_concurrency,
            rate_limit_per_minute: config.buzz_rate_limit_per_minute,
            recently_sent: Mutex::new(VecDeque::new()),
            outbound_window: Mutex::new(VecDeque::new()),
        })
    }

    #[cfg(test)]
    pub(crate) fn from_test_parts(
        relay_url: &str,
        keys: Keys,
        channels: Vec<BuzzChannelConfig>,
        allowed_senders: Vec<String>,
        catch_up: Duration,
        rate_limit_per_minute: usize,
    ) -> Self {
        let mut channel_by_alias = HashMap::new();
        for (index, channel) in channels.iter().enumerate() {
            channel_by_alias.insert(channel.alias.to_ascii_lowercase(), index);
        }
        let allowed_senders = allowed_senders
            .into_iter()
            .map(|raw| PublicKey::parse(raw.trim()).unwrap().to_hex())
            .collect();
        Self {
            relay_url: relay_url.to_string(),
            own_pubkey_hex: keys.public_key().to_hex(),
            keys,
            channels,
            channel_by_alias,
            allowed_senders,
            catch_up,
            max_inbound_concurrency: 1,
            rate_limit_per_minute,
            recently_sent: Mutex::new(VecDeque::new()),
            outbound_window: Mutex::new(VecDeque::new()),
        }
    }

    pub fn relay_url(&self) -> &str {
        &self.relay_url
    }

    pub fn own_pubkey_hex(&self) -> &str {
        &self.own_pubkey_hex
    }

    pub(crate) fn keys(&self) -> &Keys {
        &self.keys
    }

    pub fn channels(&self) -> &[BuzzChannelConfig] {
        &self.channels
    }

    pub fn send_channels(&self) -> Vec<&BuzzChannelConfig> {
        self.channels
            .iter()
            .filter(|channel| channel.send)
            .collect()
    }

    pub fn subscribed_channels(&self) -> Vec<&BuzzChannelConfig> {
        self.channels
            .iter()
            .filter(|channel| channel.subscribe)
            .collect()
    }

    pub fn has_send_channels(&self) -> bool {
        self.channels.iter().any(|channel| channel.send)
    }

    pub fn has_subscriptions(&self) -> bool {
        self.channels
            .iter()
            .any(|channel| channel.subscribe && !self.allowed_senders.is_empty())
    }

    pub fn subscribed_channel_ids(&self) -> HashSet<String> {
        self.channels
            .iter()
            .filter(|channel| channel.subscribe)
            .map(|channel| channel.id.clone())
            .collect()
    }

    pub fn channel_alias(&self, channel_id: &str) -> Option<&str> {
        self.channels
            .iter()
            .find(|channel| channel.id == channel_id)
            .map(|channel| channel.alias.as_str())
    }

    pub fn is_allowed_sender(&self, pubkey_hex: &str) -> bool {
        self.allowed_senders
            .contains(&pubkey_hex.to_ascii_lowercase())
    }

    pub fn catch_up(&self) -> Duration {
        self.catch_up
    }

    pub fn max_inbound_concurrency(&self) -> usize {
        self.max_inbound_concurrency
    }

    pub fn rate_limit_per_minute(&self) -> usize {
        self.rate_limit_per_minute
    }

    pub(crate) fn recent_sent_ids(&self) -> HashSet<String> {
        self.recently_sent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    fn remember_sent(&self, event_id: &str) {
        let mut sent = self
            .recently_sent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if sent.len() >= RECENT_SENT_CAP {
            sent.pop_front();
        }
        sent.push_back(event_id.to_string());
    }

    fn check_outbound_limit(&self) -> Result<(), BuzzError> {
        let now = Instant::now();
        let mut window = self
            .outbound_window
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while window
            .front()
            .is_some_and(|at| now.duration_since(*at) > Duration::from_secs(60))
        {
            window.pop_front();
        }
        if window.len() >= MAX_OUTBOUND_PER_MINUTE {
            return Err(BuzzError::RateLimited);
        }
        window.push_back(now);
        Ok(())
    }

    /// Publish a plain-text message to a send-enabled configured channel.
    pub async fn send_message(
        &self,
        channel_alias: &str,
        content: &str,
    ) -> Result<SentMessage, BuzzError> {
        let normalized = channel_alias
            .trim()
            .trim_start_matches('#')
            .to_ascii_lowercase();
        let index = self
            .channel_by_alias
            .get(normalized.as_str())
            .copied()
            .ok_or_else(|| BuzzError::ChannelNotFound(channel_alias.to_string()))?;
        let channel = &self.channels[index];
        if !channel.send {
            return Err(BuzzError::ReadOnlyChannel(channel.alias.clone()));
        }
        let content = content.trim();
        if content.is_empty() {
            return Err(BuzzError::Invalid("message is empty".into()));
        }
        let chars = content.chars().count();
        if chars > MAX_OUTBOUND_CHARS {
            return Err(BuzzError::MessageTooLong {
                chars,
                max: MAX_OUTBOUND_CHARS,
            });
        }

        self.check_outbound_limit()?;
        let event = message_event(&self.keys, &channel.id, content)?;
        let event_id = event.id.to_hex();
        publish_once(&self.relay_url, &self.keys, &event).await?;
        self.remember_sent(&event_id);
        Ok(SentMessage {
            event_id,
            channel_alias: channel.alias.clone(),
        })
    }
}
