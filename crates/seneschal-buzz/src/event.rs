use std::collections::HashSet;

use nostr::prelude::*;

use crate::error::BuzzError;

/// Buzz chat message (NIP-29 group message).
pub const BUZZ_MESSAGE_KIND: u16 = 9;
/// NIP-42 client authentication event.
pub const NOSTR_AUTH_KIND: u16 = 22242;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectedReason {
    /// The message carries a `p` tag naming the assistant's pubkey.
    Mention,
    /// The message replies (`e` tag) to a message recently sent by the assistant.
    Reply,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundMessage {
    pub event_id: String,
    pub channel_id: String,
    pub author_pubkey: String,
    pub content: String,
    pub created_at: u64,
    pub directed: DirectedReason,
}

/// Sign a Nostr event with the assistant identity.
pub fn sign_event(
    keys: &Keys,
    kind: u16,
    content: &str,
    tags: Vec<Tag>,
) -> Result<Event, BuzzError> {
    EventBuilder::new(Kind::from_u16(kind), content)
        .tags(tags)
        .finalize(keys)
        .map_err(|e| BuzzError::Identity(format!("could not sign event: {e}")))
}

/// NIP-42 authentication event (`kind:22242`).
pub fn auth_event(keys: &Keys, relay_url: &str, challenge: &str) -> Result<Event, BuzzError> {
    let tags = vec![
        Tag::custom("relay", [relay_url]),
        Tag::custom("challenge", [challenge]),
    ];
    sign_event(keys, NOSTR_AUTH_KIND, "", tags)
}

/// Outgoing Buzz channel message (kind 9, `h` tag).
pub fn message_event(keys: &Keys, channel_id: &str, content: &str) -> Result<Event, BuzzError> {
    let tags = vec![Tag::custom("h", [channel_id])];
    sign_event(keys, BUZZ_MESSAGE_KIND, content, tags)
}

/// Parse and authenticate an inbound kind-9 event.
///
/// Returns `None` for anything that is not a well-formed, correctly signed
/// Buzz message in one of the subscribed channels, sent by someone other than
/// this identity.
pub fn parse_inbound_event(
    event_json: &serde_json::Value,
    subscribed_channels: &HashSet<String>,
    own_pubkey_hex: &str,
    recently_sent_ids: &HashSet<String>,
) -> Option<InboundMessage> {
    let event: Event = serde_json::from_value(event_json.clone()).ok()?;
    if event.kind.as_u16() != BUZZ_MESSAGE_KIND {
        return None;
    }
    if event.verify().is_err() {
        return None;
    }
    let author = event.pubkey.to_hex();
    if author.eq_ignore_ascii_case(own_pubkey_hex) {
        return None;
    }

    let channel_id = event
        .tags
        .iter()
        .find(|tag| tag.kind() == "h")
        .and_then(|tag| tag.content())
        .map(str::to_owned)?;
    if !subscribed_channels.contains(&channel_id) {
        return None;
    }

    let mut directed = None;
    for tag in event.tags.iter() {
        match tag.kind() {
            "p" => {
                if tag
                    .content()
                    .is_some_and(|p| p.eq_ignore_ascii_case(own_pubkey_hex))
                {
                    directed = Some(DirectedReason::Mention);
                    break;
                }
            }
            "e" => {
                if tag
                    .content()
                    .is_some_and(|id| recently_sent_ids.contains(id))
                {
                    directed = Some(DirectedReason::Reply);
                    break;
                }
            }
            _ => {}
        }
    }
    let directed = directed?;

    Some(InboundMessage {
        event_id: event.id.to_hex(),
        channel_id,
        author_pubkey: author,
        content: event.content,
        created_at: event.created_at.as_secs(),
        directed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> Keys {
        Keys::parse("0000000000000000000000000000000000000000000000000000000000000001").unwrap()
    }

    fn signed(kind: u16, content: &str, tags: Vec<Tag>, key: &Keys) -> serde_json::Value {
        serde_json::to_value(sign_event(key, kind, content, tags).unwrap()).unwrap()
    }

    #[test]
    fn mention_from_allowed_author_is_directed() {
        let bot = keys();
        let other = Keys::parse("0000000000000000000000000000000000000000000000000000000000000002")
            .unwrap();
        let event = signed(
            BUZZ_MESSAGE_KIND,
            "hola",
            vec![
                Tag::custom("h", ["00000000-0000-0000-0000-000000000001"]),
                Tag::custom("p", [bot.public_key().to_hex()]),
            ],
            &other,
        );
        let channels = HashSet::from(["00000000-0000-0000-0000-000000000001".to_string()]);
        let parsed = parse_inbound_event(
            &event,
            &channels,
            &bot.public_key().to_hex(),
            &HashSet::new(),
        )
        .expect("message must parse");
        assert_eq!(parsed.directed, DirectedReason::Mention);
        assert_eq!(parsed.content, "hola");
    }

    #[test]
    fn plain_text_mention_without_p_tag_does_not_direct() {
        let bot = keys();
        let other = Keys::parse("0000000000000000000000000000000000000000000000000000000000000002")
            .unwrap();
        let event = signed(
            BUZZ_MESSAGE_KIND,
            "@voicebot hola",
            vec![Tag::custom("h", ["00000000-0000-0000-0000-000000000001"])],
            &other,
        );
        let channels = HashSet::from(["00000000-0000-0000-0000-000000000001".to_string()]);
        assert!(
            parse_inbound_event(
                &event,
                &channels,
                &bot.public_key().to_hex(),
                &HashSet::new()
            )
            .is_none()
        );
    }

    #[test]
    fn own_message_never_directs() {
        let bot = keys();
        let event = signed(
            BUZZ_MESSAGE_KIND,
            "eco",
            vec![
                Tag::custom("h", ["00000000-0000-0000-0000-000000000001"]),
                Tag::custom("p", [bot.public_key().to_hex()]),
            ],
            &bot,
        );
        let channels = HashSet::from(["00000000-0000-0000-0000-000000000001".to_string()]);
        assert!(
            parse_inbound_event(
                &event,
                &channels,
                &bot.public_key().to_hex(),
                &HashSet::new()
            )
            .is_none()
        );
    }

    #[test]
    fn reply_to_recent_bot_message_is_directed() {
        let bot = keys();
        let other = Keys::parse("0000000000000000000000000000000000000000000000000000000000000002")
            .unwrap();
        let original =
            message_event(&bot, "00000000-0000-0000-0000-000000000001", "resultado").unwrap();
        let event = signed(
            BUZZ_MESSAGE_KIND,
            "sigue",
            vec![
                Tag::custom("h", ["00000000-0000-0000-0000-000000000001"]),
                Tag::custom("e", [original.id.to_hex()]),
            ],
            &other,
        );
        let channels = HashSet::from(["00000000-0000-0000-0000-000000000001".to_string()]);
        let sent = HashSet::from([original.id.to_hex()]);
        let parsed = parse_inbound_event(&event, &channels, &bot.public_key().to_hex(), &sent)
            .expect("reply must parse");
        assert_eq!(parsed.directed, DirectedReason::Reply);
    }

    #[test]
    fn tampered_event_is_rejected() {
        let bot = keys();
        let other = Keys::parse("0000000000000000000000000000000000000000000000000000000000000002")
            .unwrap();
        let mut event = signed(
            BUZZ_MESSAGE_KIND,
            "hola",
            vec![
                Tag::custom("h", ["00000000-0000-0000-0000-000000000001"]),
                Tag::custom("p", [bot.public_key().to_hex()]),
            ],
            &other,
        );
        event["content"] = serde_json::json!("otro texto");
        let channels = HashSet::from(["00000000-0000-0000-0000-000000000001".to_string()]);
        assert!(
            parse_inbound_event(
                &event,
                &channels,
                &bot.public_key().to_hex(),
                &HashSet::new()
            )
            .is_none()
        );
    }
}
