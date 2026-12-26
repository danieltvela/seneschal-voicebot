use regex::Regex;
use std::sync::OnceLock;

static SENTENCE_END: OnceLock<Regex> = OnceLock::new();
static CLAUSE_END: OnceLock<Regex> = OnceLock::new();

fn sentence_end_re() -> &'static Regex {
    SENTENCE_END.get_or_init(|| {
        // Sentence boundary: one or more end punctuation marks followed by
        // whitespace or end of string. Colons, semicolons and dashes are
        // intentionally not boundaries: splitting on them restarts TTS
        // prosody mid-clause and sounds choppy.
        Regex::new(r"[.!?]+(?:\s|\n)").unwrap()
    })
}

fn clause_end_re() -> &'static Regex {
    CLAUSE_END.get_or_init(|| {
        // Strong prosodic boundary used only after enough words have
        // accumulated. A comma without trailing whitespace (3,1415) is never a
        // boundary.
        Regex::new(r",(?:\s|\n)").unwrap()
    })
}

/// Buffers incoming text tokens and emits complete sentences.
///
/// Tokens are accumulated until sentence-ending punctuation followed by
/// whitespace (or `flush()` at stream end). No forced word/character cut is
/// applied: short first sentences come from the model prompt, not from
/// slicing clauses mid-thought.
pub struct SentenceSplitter {
    buffer: String,
}

impl SentenceSplitter {
    pub fn new() -> Self {
        Self {
            buffer: String::new(),
        }
    }

    /// Push a new token. Returns the next complete sentence, if one is ready.
    pub fn push(&mut self, token: &str) -> Option<String> {
        self.buffer.push_str(token);
        self.next_ready()
    }

    /// Push a token and drain every complete sentence it made available.
    ///
    /// A single SSE delta may contain more than one sentence; returning only
    /// the first would leave the rest buffered until the final flush and merge
    /// them into one TTS utterance (and one history unit).
    pub fn push_all(&mut self, token: &str) -> Vec<String> {
        self.buffer.push_str(token);
        let mut sentences = Vec::new();
        while let Some(sentence) = self.next_ready() {
            sentences.push(sentence);
        }
        sentences
    }

    fn next_ready(&mut self) -> Option<String> {
        let re = sentence_end_re();
        if let Some(m) = re.find(&self.buffer) {
            let end = m.end();
            let sentence = self.buffer[..end].trim().to_string();
            self.buffer = self.buffer[end..].to_string();
            if !sentence.is_empty() {
                return Some(sentence);
            }
        }
        None
    }

    /// Flush any remaining buffered text as a final sentence.
    pub fn flush(&mut self) -> Option<String> {
        let remaining = self.buffer.trim().to_string();
        self.buffer.clear();
        if remaining.is_empty() {
            None
        } else {
            Some(remaining)
        }
    }
}

impl Default for SentenceSplitter {
    fn default() -> Self {
        Self::new()
    }
}

/// First clause emitted once enough words are available. Short enough to make
/// the first TTS request cheap, long enough to avoid choppy one-word prosody.
const FIRST_CLAUSE_MIN_WORDS: usize = 3;

/// Streaming chunker used by the TTS path.
///
/// It emits a complete sentence as soon as the existing sentence boundary is
/// available, and allows one early comma-terminated clause for the first
/// chunk so the speaker starts before the first full sentence completes.
/// After that first chunk, only sentence boundaries are used so a long answer
/// does not reset TTS prosody on every comma. A token without punctuation is
/// never cut mid-word.
pub struct StreamingTextChunker {
    buffer: String,
    emitted_any: bool,
}

impl StreamingTextChunker {
    pub fn new() -> Self {
        Self {
            buffer: String::new(),
            emitted_any: false,
        }
    }

    pub fn push_all(&mut self, token: &str) -> Vec<String> {
        self.buffer.push_str(token);
        let mut chunks = Vec::new();
        while let Some(chunk) = self.next_ready() {
            chunks.push(chunk);
        }
        chunks
    }

    fn next_ready(&mut self) -> Option<String> {
        let sentence_end = sentence_end_re().find(&self.buffer).map(|m| m.end());
        if let Some(end) = sentence_end {
            let chunk = self.buffer[..end].trim().to_string();
            self.buffer = self.buffer[end..].to_string();
            if !chunk.is_empty() {
                self.emitted_any = true;
                return Some(chunk);
            }
            return self.next_ready();
        }

        if self.emitted_any {
            return None;
        }
        if let Some(mat) = clause_end_re().find(&self.buffer) {
            let end = mat.end();
            let prefix = self.buffer[..end].trim();
            if lexical_word_count(prefix) >= FIRST_CLAUSE_MIN_WORDS {
                let chunk = prefix.to_string();
                self.buffer = self.buffer[end..].to_string();
                self.emitted_any = true;
                return Some(chunk);
            }
        }
        None
    }

    pub fn flush(&mut self) -> Option<String> {
        let remaining = self.buffer.trim().to_string();
        self.buffer.clear();
        if remaining.is_empty() {
            None
        } else {
            self.emitted_any = true;
            Some(remaining)
        }
    }
}

impl Default for StreamingTextChunker {
    fn default() -> Self {
        Self::new()
    }
}

fn lexical_word_count(text: &str) -> usize {
    text.split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_period() {
        let mut s = SentenceSplitter::new();
        assert!(s.push("Hola").is_none());
        assert!(s.push(" mundo").is_none());
        let sentence = s.push(". ");
        assert_eq!(sentence.as_deref(), Some("Hola mundo."));
    }

    #[test]
    fn splits_on_question_mark() {
        let mut s = SentenceSplitter::new();
        assert!(s.push("¿Cómo estás").is_none());
        let sentence = s.push("? ");
        assert_eq!(sentence.as_deref(), Some("¿Cómo estás?"));
    }

    #[test]
    fn flush_returns_remaining() {
        let mut s = SentenceSplitter::new();
        s.push("Sin puntuación final");
        assert_eq!(s.flush().as_deref(), Some("Sin puntuación final"));
        assert!(s.flush().is_none());
    }

    #[test]
    fn empty_flush_returns_none() {
        let mut s = SentenceSplitter::new();
        assert!(s.flush().is_none());
    }

    #[test]
    fn no_false_positive_on_time_mid_stream() {
        let mut s = SentenceSplitter::new();
        assert!(s.push("Son las 10").is_none());
        assert!(s.push(":").is_none());
        assert!(s.push("30").is_none());
        assert!(s.push(" hoy").is_none());
        assert!(s.push(".").is_none());
        assert_eq!(s.flush().as_deref(), Some("Son las 10:30 hoy."));
    }

    #[test]
    fn no_false_positive_on_decimal_mid_stream() {
        let mut s = SentenceSplitter::new();
        assert!(s.push("El valor es 3").is_none());
        assert!(s.push(".").is_none());
        assert!(s.push("1415").is_none());
        assert_eq!(s.flush().as_deref(), Some("El valor es 3.1415"));
    }

    #[test]
    fn does_not_split_on_comma_dash_or_semicolon() {
        let mut s = SentenceSplitter::new();
        let text =
            "Bueno, la respuesta es bastante sencilla; además, sigue igual - y termina aquí ";
        assert!(s.push(text).is_none());
        assert_eq!(s.push("sin puntuación.").as_deref(), None);
        assert_eq!(
            s.push(" ").as_deref(),
            Some(
                "Bueno, la respuesta es bastante sencilla; además, sigue igual - y termina aquí sin puntuación."
            )
        );
    }

    #[test]
    fn keeps_colons_and_semicolons_inside_a_sentence() {
        let mut s = SentenceSplitter::new();
        assert!(
            s.push("Mira esto: primera parte; segunda parte. ")
                .is_some()
        );
        assert_eq!(s.push("Y ahora otra frase"), None);
        assert_eq!(s.flush().as_deref(), Some("Y ahora otra frase"));
    }

    #[test]
    fn no_forced_split_for_long_unpunctuated_text() {
        let mut s = SentenceSplitter::new();
        let long_text = "Esta es una respuesta muy larga que no tiene ninguna coma ni punto y sigue y sigue sin parar hasta que sea muy larga y aún no termina";
        assert!(s.push(long_text).is_none());
        assert_eq!(s.flush().as_deref(), Some(long_text));
    }

    #[test]
    fn push_all_drains_every_sentence_in_one_token() {
        let mut s = SentenceSplitter::new();
        assert_eq!(
            s.push_all("Primera. Segunda? Tercera"),
            vec!["Primera.", "Segunda?"]
        );
        assert!(s.push_all(" parte.").is_empty());
        assert_eq!(s.flush().as_deref(), Some("Tercera parte."));
    }
}

#[cfg(test)]
mod streaming_chunker_tests {
    use super::StreamingTextChunker;

    #[test]
    fn first_clause_starts_before_a_full_sentence() {
        let mut c = StreamingTextChunker::new();
        let first = c.push_all("Claro que sí, te ayudo");
        assert_eq!(first, vec!["Claro que sí,".to_string()]);
        let rest = c.flush().expect("remaining clause");
        assert_eq!(rest, "te ayudo");
    }

    #[test]
    fn later_clauses_stay_with_their_sentence() {
        let mut c = StreamingTextChunker::new();
        assert_eq!(
            c.push_all("Claro que sí, te ayudo "),
            vec!["Claro que sí,".to_string()]
        );
        assert_eq!(
            c.push_all("con eso, y luego seguimos. "),
            vec!["te ayudo con eso, y luego seguimos.".to_string()]
        );
    }

    #[test]
    fn short_comma_clause_does_not_split() {
        let mut c = StreamingTextChunker::new();
        assert!(c.push_all("Hola, ").is_empty());
        assert!(c.push_all("¿cómo estás").is_empty());
        assert_eq!(c.push_all("? "), vec!["Hola, ¿cómo estás?".to_string()]);
    }

    #[test]
    fn decimal_and_time_commas_without_space_are_untouched() {
        let mut c = StreamingTextChunker::new();
        let chunks = c.push_all("Son las 10:30 y el valor es 3,1415 hoy. ");
        assert_eq!(
            chunks,
            vec!["Son las 10:30 y el valor es 3,1415 hoy.".to_string()]
        );
    }

    #[test]
    fn sentences_are_still_emitted_at_sentence_boundaries() {
        let mut c = StreamingTextChunker::new();
        assert_eq!(
            c.push_all("Primera. Segunda? Tercera"),
            vec!["Primera.".to_string(), "Segunda?".to_string()]
        );
        assert_eq!(c.flush().as_deref(), Some("Tercera"));
    }
}
