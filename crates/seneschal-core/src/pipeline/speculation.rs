//! Streaming-partial stability, private speculation, and pre-synthesis cache.
//!
//! Phase 1/2 of the streaming cascade keeps the authoritative final as the
//! only source of durable text. Live partials may (a) provide a stable word
//! prefix used to prepare downstream work privately and (b) confirm an
//! already-closed final, but they never become a turn by themselves.
//!
//! The types here are deliberately pure/side-effect free apart from the two
//! bounded caches (`SpeculationStore` and `PreSynthCache`), so the controller
//! and the LLM/TTS actors can share them through `PipelineEvents` without
//! coupling their task lifetimes.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Split text into lexical word tokens (Unicode alphanumerics, lowercased).
///
/// Case, punctuation and whitespace revisions are ignored when comparing a
/// speculative prefix with the authoritative final; any lexical change
/// invalidates the speculation. Accents remain lexical because they can change
/// the meaning of a Spanish word.
pub fn lexical_tokens(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            current.extend(ch.to_lowercase());
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Canonical lexical key used for speculation matching.
pub fn lexical_key(text: &str) -> String {
    lexical_tokens(text).join(" ")
}

/// A stable partial prefix, expressed as original-case words joined by one
/// space. It is safe to use as a prompt for private work only after the
/// controller has checked the generation/segment identity.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StablePrefix {
    pub text: String,
    pub word_count: usize,
}

/// Tracks incremental STT hypotheses for one acoustic segment and computes
/// the longest prefix of complete words that survived every revision.
#[derive(Debug, Default)]
pub struct StablePrefixTracker {
    segment_seq: u64,
    last_revision: u64,
    previous_tokens: Vec<String>,
    latest_text: String,
    stable_text: String,
    stable_count: usize,
}

impl StablePrefixTracker {
    pub fn new(segment_seq: u64) -> Self {
        Self {
            segment_seq,
            ..Self::default()
        }
    }

    pub fn segment_seq(&self) -> u64 {
        self.segment_seq
    }

    pub fn last_revision(&self) -> u64 {
        self.last_revision
    }

    pub fn stable(&self) -> StablePrefix {
        StablePrefix {
            text: self.stable_text.clone(),
            word_count: self.stable_count,
        }
    }

    pub fn stable_text(&self) -> &str {
        &self.stable_text
    }

    /// Complete latest hypothesis (including the still-unstable tail). Private
    /// speculation uses this as its prompt so an exact final match is possible;
    /// the stable prefix still gates when speculation is allowed to start.
    pub fn latest_text(&self) -> &str {
        &self.latest_text
    }

    pub fn update(&mut self, revision: u64, text: &str) -> Option<StablePrefix> {
        if revision <= self.last_revision {
            return None;
        }
        self.last_revision = revision;
        self.latest_text = text.trim().to_string();
        let tokens = lexical_tokens(text);
        let words: Vec<String> = text
            .split_whitespace()
            .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_'))
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect();

        if self.previous_tokens.is_empty() {
            // The first hypothesis leaves its final word unstable: it can be
            // rewritten by the next partial.
            self.stable_count = tokens.len().saturating_sub(1);
        } else {
            let common = common_prefix_len(&self.previous_tokens, &tokens);
            let extended = common == self.previous_tokens.len() && tokens.len() > common;
            if extended {
                // The previous last word was confirmed by additional words.
                self.stable_count = tokens.len().saturating_sub(1);
            } else {
                // Duplicate or rewrite: keep only the part common to both and
                // never promote words just because a duplicate arrived.
                self.stable_count = self.stable_count.min(common);
            }
        }
        self.previous_tokens = tokens;

        // Recover original-case words for the stable prefix. Prefer the
        // current hypothesis because it is the latest spelling; fall back to
        // the previous stable text when a duplicate/rewrite shortened tokens.
        if self.stable_count <= words.len() {
            self.stable_text = words[..self.stable_count].join(" ");
        } else {
            self.stable_count = 0;
            self.stable_text.clear();
        }
        Some(self.stable())
    }

    /// True when the authoritative final's lexical words exactly equal the
    /// latest streaming hypothesis and at least one word was already stable.
    /// Punctuation/case/whitespace differences are allowed; any lexical
    /// difference (including an extra trailing word) returns false.
    pub fn confirms_final(&self, final_text: &str) -> bool {
        let final_tokens = lexical_tokens(final_text);
        self.stable_count > 0 && self.previous_tokens == final_tokens
    }
}

fn common_prefix_len(a: &[String], b: &[String]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

/// A cue from the controller to prepare a private speculative answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeculationCue {
    pub segment_seq: u64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeculationState {
    InFlight { generation_id: u64 },
    Ready { text: String },
}

#[derive(Debug)]
struct SpeculationEntry {
    key: String,
    created_at: Instant,
    state: SpeculationState,
}

/// Bounded, shared store bridging the private speculation worker and the LLM
/// actor. A consumed/mismatched entry is removed so a later completion cannot
/// leak a response into another turn.
#[derive(Debug)]
pub struct SpeculationStore {
    inner: Mutex<VecDeque<SpeculationEntry>>,
    ttl: Duration,
    max_entries: usize,
}

impl Default for SpeculationStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeculationStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(VecDeque::new()),
            ttl: Duration::from_secs(5),
            max_entries: 8,
        }
    }

    pub fn begin(&self, key: &str, generation_id: u64) {
        if key.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        prune_expired(&mut inner, now, self.ttl);
        inner.retain(|entry| entry.key != key);
        inner.push_back(SpeculationEntry {
            key: key.to_string(),
            created_at: now,
            state: SpeculationState::InFlight { generation_id },
        });
        while inner.len() > self.max_entries {
            inner.pop_front();
        }
    }

    pub fn complete(&self, key: &str, generation_id: u64, text: String) -> bool {
        if text.trim().is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        prune_expired(&mut inner, now, self.ttl);
        if let Some(entry) = inner
            .iter_mut()
            .rev()
            .find(|entry| entry.key == key && matches!(entry.state, SpeculationState::InFlight { generation_id: g } if g == generation_id))
        {
            entry.state = SpeculationState::Ready { text };
            true
        } else {
            false
        }
    }

    pub fn fail(&self, key: &str, generation_id: u64) {
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        prune_expired(&mut inner, now, self.ttl);
        inner.retain(|entry| {
            !(entry.key == key
                && matches!(entry.state, SpeculationState::InFlight { generation_id: g } if g == generation_id))
        });
    }

    /// Consume a ready speculative answer whose prompt key exactly matches the
    /// authoritative final's lexical key. Every entry — matching or not — is
    /// invalidated: a final starts a new turn, so work prepared against an
    /// older conversation snapshot must never be promoted by that turn or a
    /// later one.
    pub fn take_ready_for_final(&self, final_text: &str) -> Option<String> {
        let key = lexical_key(final_text);
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        prune_expired(&mut inner, now, self.ttl);
        let mut ready = None;
        for entry in inner.drain(..) {
            if entry.key == key
                && let SpeculationState::Ready { text } = entry.state
            {
                ready = Some(text);
            }
        }
        ready
    }

    /// True when a fresh ready answer exists for exactly this final text.
    /// Read-only observability helper; unlike `take_ready_for_final` it does not
    /// consume or invalidate anything.
    pub fn is_ready_for_final(&self, final_text: &str) -> bool {
        let key = lexical_key(final_text);
        if key.is_empty() {
            return false;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        prune_expired(&mut inner, now, self.ttl);
        inner
            .iter()
            .any(|entry| entry.key == key && matches!(entry.state, SpeculationState::Ready { .. }))
    }

    pub fn discard_all(&self) {
        self.inner.lock().unwrap().clear();
    }

    /// Test-only helper to publish a ready answer without running the worker.
    #[cfg(test)]
    pub fn publish_ready_for_test(&self, prompt: &str, text: &str) {
        let key = lexical_key(prompt);
        self.begin(&key, 1);
        assert!(self.complete(&key, 1, text.to_string()));
    }
}

fn prune_expired(entries: &mut VecDeque<SpeculationEntry>, now: Instant, ttl: Duration) {
    entries.retain(|entry| now.saturating_duration_since(entry.created_at) <= ttl);
}

/// PCM synthesized privately for a clause that may be played once the
/// corresponding answer is promoted.
#[derive(Debug, Clone)]
pub struct CachedAudio {
    pub samples: Arc<Vec<f32>>,
    pub sample_rate: u32,
}

#[derive(Debug)]
struct CachedEntry {
    key: String,
    created_at: Instant,
    audio: CachedAudio,
}

/// Bounded cache for the pre-synthesized first clause of a speculative answer.
/// Keyed by the clause's lexical key; unmatched entries expire and can never
/// be played by a different turn.
#[derive(Debug)]
pub struct PreSynthCache {
    inner: Mutex<VecDeque<CachedEntry>>,
    ttl: Duration,
    max_entries: usize,
}

impl Default for PreSynthCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PreSynthCache {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(VecDeque::new()),
            ttl: Duration::from_secs(5),
            max_entries: 8,
        }
    }

    pub fn put(&self, text: &str, samples: Vec<f32>, sample_rate: u32) {
        let key = lexical_key(text);
        if key.is_empty() || samples.is_empty() || sample_rate == 0 {
            return;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        prune_cached_expired(&mut inner, now, self.ttl);
        inner.retain(|entry| entry.key != key);
        inner.push_back(CachedEntry {
            key,
            created_at: now,
            audio: CachedAudio {
                samples: Arc::new(samples),
                sample_rate,
            },
        });
        while inner.len() > self.max_entries {
            inner.pop_front();
        }
    }

    pub fn take(&self, text: &str) -> Option<CachedAudio> {
        let key = lexical_key(text);
        if key.is_empty() {
            return None;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        prune_cached_expired(&mut inner, now, self.ttl);
        let idx = inner.iter().rposition(|entry| entry.key == key)?;
        inner.remove(idx).map(|entry| entry.audio)
    }

    pub fn discard_all(&self) {
        self.inner.lock().unwrap().clear();
    }
}

fn prune_cached_expired(entries: &mut VecDeque<CachedEntry>, now: Instant, ttl: Duration) {
    entries.retain(|entry| now.saturating_duration_since(entry.created_at) <= ttl);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_key_ignores_case_punctuation_and_whitespace_but_keeps_accents() {
        assert_eq!(lexical_key("  ¡Hola, SEÑOR!  "), "hola señor");
        assert_eq!(lexical_key("Hola señor."), "hola señor");
        assert_ne!(lexical_key("esta"), lexical_key("está"));
        assert_eq!(lexical_key("3,5"), "3 5");
    }

    #[test]
    fn tracker_promotes_only_words_confirmed_by_a_later_hypothesis() {
        let mut tracker = StablePrefixTracker::new(1);
        let first = tracker.update(1, "quiero").unwrap();
        assert_eq!(first.word_count, 0);
        assert_eq!(first.text, "");

        let second = tracker.update(2, "quiero que").unwrap();
        assert_eq!(second.text, "quiero");
        assert_eq!(second.word_count, 1);

        let third = tracker.update(3, "quiero que venga").unwrap();
        assert_eq!(third.text, "quiero que");
        assert_eq!(third.word_count, 2);
    }

    #[test]
    fn tracker_shrinks_on_a_lexical_rewrite_and_ignores_duplicates() {
        let mut tracker = StablePrefixTracker::new(1);
        tracker.update(1, "quiero que venga");
        let rewritten = tracker.update(2, "quiere que venga").unwrap();
        assert_eq!(rewritten.text, "");
        assert_eq!(rewritten.word_count, 0);

        let mut tracker = StablePrefixTracker::new(2);
        tracker.update(1, "hola que tal");
        let duplicate = tracker.update(2, "hola que tal").unwrap();
        assert_eq!(duplicate.text, "hola que");
        // stale revision is ignored
        assert!(tracker.update(2, "otra cosa").is_none());
    }

    #[test]
    fn tracker_confirms_exact_final_ignoring_punctuation() {
        let mut tracker = StablePrefixTracker::new(1);
        tracker.update(1, "hola que");
        tracker.update(2, "hola que tal");
        assert_eq!(tracker.stable_text(), "hola que");
        assert!(tracker.confirms_final("Hola que tal"));
        assert!(!tracker.confirms_final("Hola, qué tal?"));
        assert!(!tracker.confirms_final("Hola, ¿qué tal bien?"));
        assert!(!tracker.confirms_final("Hola"));
    }

    #[test]
    fn speculation_store_promotes_matching_ready_answer_once() {
        let store = SpeculationStore::new();
        let key = lexical_key("hola que tal");
        store.begin(&key, 7);
        assert!(store.complete(&key, 7, "¡Hola!".to_string()));
        assert_eq!(
            store.take_ready_for_final("Hola que tal?"),
            Some("¡Hola!".to_string())
        );
        assert_eq!(store.take_ready_for_final("Hola que tal?"), None);
    }

    #[test]
    fn speculation_store_invalidates_inflight_for_same_final() {
        let store = SpeculationStore::new();
        let key = lexical_key("quiero algo");
        store.begin(&key, 1);
        assert_eq!(store.take_ready_for_final("Quiero algo."), None);
        // Late completion must not become reusable for a future identical turn.
        assert!(!store.complete(&key, 1, "Respuesta tardía".to_string()));
    }

    #[test]
    fn speculation_store_rejects_stale_generation_and_other_text() {
        let store = SpeculationStore::new();
        let key = lexical_key("hola");
        store.begin(&key, 2);
        assert!(!store.complete(&key, 1, "vieja".into()));
        assert!(store.complete(&key, 2, "nueva".into()));
        assert_eq!(store.take_ready_for_final("hola mundo"), None);
        // A mismatch consumes the stale entry too; it cannot leak to a later turn.
        assert_eq!(store.take_ready_for_final("hola"), None);
    }

    #[test]
    fn speculation_store_mismatch_drops_other_key_entries() {
        let store = SpeculationStore::new();
        store.publish_ready_for_test("buenos dias", "Buenos días.");
        assert_eq!(store.take_ready_for_final("buenas tardes"), None);
        assert_eq!(store.take_ready_for_final("buenos dias"), None);
    }

    #[test]
    fn pre_synth_cache_matches_lexically_and_consumes_once() {
        let cache = PreSynthCache::new();
        cache.put("Claro que sí,", vec![0.5, 0.5], 24_000);
        let audio = cache.take("Claro que sí").expect("cached clause");
        assert_eq!(audio.sample_rate, 24_000);
        assert_eq!(audio.samples.as_slice(), &[0.5, 0.5]);
        assert!(cache.take("Claro que sí").is_none());
    }
}
