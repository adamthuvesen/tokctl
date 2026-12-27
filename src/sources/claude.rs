use crate::types::{Source, UsageEvent};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::borrow::Cow;

pub struct ClaudeParsed {
    pub event: UsageEvent,
    pub message_id: Option<String>,
}

pub enum ClaudeParseResult {
    Event(ClaudeParsed),
    Skipped,
    Malformed,
}

// Typed views onto a Claude JSONL line. `#[serde(default)]` on every optional
// field means missing keys decode to `None`/default; unknown keys in the JSON
// are ignored by serde. This keeps the same forward-compat behaviour as the
// old `Value`-walking parser while cutting ~40% of the allocation cost.
#[derive(Debug, Deserialize)]
struct ClaudeLine<'a> {
    #[serde(rename = "type", default)]
    kind: &'a str,
    #[serde(rename = "sessionId", default, borrow)]
    session_id: Option<Cow<'a, str>>,
    #[serde(default)]
    timestamp: Option<&'a str>,
    #[serde(default, borrow)]
    message: Option<ClaudeMessage<'a>>,
}

#[derive(Debug, Deserialize)]
struct ClaudeMessage<'a> {
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    model: Option<Cow<'a, str>>,
    #[serde(default)]
    usage: Option<ClaudeUsage>,
}

#[derive(Debug, Deserialize, Default)]
struct ClaudeUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    /// Split of `cache_creation_input_tokens` by cache lifetime. Older logs omit it.
    #[serde(default)]
    cache_creation: Option<ClaudeCacheCreation>,
}

#[derive(Debug, Deserialize, Default)]
struct ClaudeCacheCreation {
    #[serde(default)]
    ephemeral_1h_input_tokens: u64,
}

/// Parse a Claude JSONL line, returning the UsageEvent and optional message ID.
pub fn parse_claude_line_classified(line: &str, project_path: Option<&str>) -> ClaudeParseResult {
    let Ok(parsed) = serde_json::from_str::<ClaudeLine>(line) else {
        return ClaudeParseResult::Malformed;
    };
    if parsed.kind != "assistant" {
        return ClaudeParseResult::Skipped;
    }
    let Some(message) = parsed.message else {
        return ClaudeParseResult::Skipped;
    };
    let Some(usage) = message.usage else {
        return ClaudeParseResult::Skipped;
    };
    let Some(total) = usage
        .input_tokens
        .checked_add(usage.output_tokens)
        .and_then(|n| n.checked_add(usage.cache_read_input_tokens))
        .and_then(|n| n.checked_add(usage.cache_creation_input_tokens))
    else {
        return ClaudeParseResult::Malformed;
    };
    if total > i64::MAX as u64 {
        return ClaudeParseResult::Malformed;
    }
    if total == 0 {
        return ClaudeParseResult::Skipped;
    }
    let Some(session_id) = parsed.session_id else {
        return ClaudeParseResult::Malformed;
    };
    if session_id.is_empty() {
        return ClaudeParseResult::Malformed;
    }
    let Some(timestamp_str) = parsed.timestamp else {
        return ClaudeParseResult::Malformed;
    };
    let Ok(timestamp) = timestamp_str.parse::<DateTime<Utc>>() else {
        return ClaudeParseResult::Malformed;
    };

    ClaudeParseResult::Event(ClaudeParsed {
        event: UsageEvent {
            source: Source::Claude,
            timestamp,
            session_id: session_id.into_owned(),
            project_path: project_path.map(str::to_owned),
            model: message.model.unwrap_or("unknown".into()).into_owned(),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_input_tokens,
            cache_write_tokens: usage.cache_creation_input_tokens,
            cache_write_1h_tokens: usage
                .cache_creation
                .map_or(0, |split| split.ephemeral_1h_input_tokens)
                .min(usage.cache_creation_input_tokens),
            request_prompt_tokens: None,
            explicit_cost_usd: None,
        },
        message_id: message.id.map(Cow::into_owned),
    })
}

pub fn parse_claude_line(line: &str, project_path: Option<&str>) -> Option<ClaudeParsed> {
    match parse_claude_line_classified(line, project_path) {
        ClaudeParseResult::Event(parsed) => Some(parsed),
        ClaudeParseResult::Skipped | ClaudeParseResult::Malformed => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASSISTANT_LINE: &str = r#"{"type":"assistant","timestamp":"2026-04-18T09:00:05.000Z","sessionId":"sess-a","message":{"id":"m1","model":"claude-sonnet-4-6","role":"assistant","usage":{"input_tokens":100,"output_tokens":40,"cache_read_input_tokens":500,"cache_creation_input_tokens":200}}}"#;
    const USER_LINE: &str = r#"{"type":"user","timestamp":"2026-04-18T09:00:00.000Z","sessionId":"sess-a","message":{"role":"user","content":"hello"}}"#;
    const ZERO_LINE: &str = r#"{"type":"assistant","timestamp":"2026-04-18T09:00:05.000Z","sessionId":"sess-a","message":{"id":"m9","model":"claude-sonnet-4-6","role":"assistant","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;

    #[test]
    fn json_escapes_in_strings_are_decoded() {
        let line = ASSISTANT_LINE.replace("claude-sonnet-4-6", r"vendor\/model");
        let parsed = parse_claude_line(&line, None).expect("should parse");
        assert_eq!(parsed.event.model, "vendor/model");
    }

    #[test]
    fn one_hour_cache_writes_are_a_part_of_all_cache_writes() {
        let with_split = |split: &str| {
            let line = ASSISTANT_LINE.replace(
                r#""cache_creation_input_tokens":200"#,
                &format!(r#""cache_creation_input_tokens":200,"cache_creation":{split}"#),
            );
            assert_ne!(line, ASSISTANT_LINE);
            let event = parse_claude_line(&line, None).expect("should parse").event;
            (event.cache_write_tokens, event.cache_write_1h_tokens)
        };
        assert_eq!(
            with_split(r#"{"ephemeral_5m_input_tokens":50,"ephemeral_1h_input_tokens":150}"#),
            (200, 150)
        );
        assert_eq!(with_split("null"), (200, 0));
        assert_eq!(
            with_split(r#"{"ephemeral_1h_input_tokens":999}"#),
            (200, 200)
        );
        let plain = parse_claude_line(ASSISTANT_LINE, None).unwrap().event;
        assert_eq!(plain.cache_write_1h_tokens, 0);
    }

    #[test]
    fn parses_assistant_line() {
        let p = parse_claude_line(ASSISTANT_LINE, Some("my-proj")).expect("should parse");
        assert_eq!(p.event.source, Source::Claude);
        assert_eq!(p.event.session_id, "sess-a");
        assert_eq!(p.event.model, "claude-sonnet-4-6");
        assert_eq!(p.event.input_tokens, 100);
        assert_eq!(p.event.output_tokens, 40);
        assert_eq!(p.event.cache_read_tokens, 500);
        assert_eq!(p.event.cache_write_tokens, 200);
        assert_eq!(p.event.project_path.as_deref(), Some("my-proj"));
        assert_eq!(p.message_id.as_deref(), Some("m1"));
    }

    #[test]
    fn zero_token_line_returns_none() {
        assert!(parse_claude_line(ZERO_LINE, None).is_none());
        assert!(matches!(
            parse_claude_line_classified(ZERO_LINE, None),
            ClaudeParseResult::Skipped
        ));
    }

    #[test]
    fn user_line_returns_none() {
        assert!(parse_claude_line(USER_LINE, None).is_none());
    }

    #[test]
    fn malformed_json_returns_none() {
        assert!(parse_claude_line("not valid json with usage and assistant", None).is_none());
        assert!(matches!(
            parse_claude_line_classified(
                r#"not valid json with "type":"assistant" and "usage""#,
                None
            ),
            ClaudeParseResult::Malformed
        ));
    }

    #[test]
    fn nested_assistant_progress_line_is_skipped() {
        let line = r#"{"type":"progress","data":{"message":{"type":"assistant","message":{"usage":{"input_tokens":1}}}}}"#;
        assert!(matches!(
            parse_claude_line_classified(line, None),
            ClaudeParseResult::Skipped
        ));
    }

    #[test]
    fn missing_session_returns_none() {
        let line = r#"{"type":"assistant","timestamp":"2026-04-18T09:00:05.000Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":1}}}"#;
        assert!(parse_claude_line(line, None).is_none());
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let line = r#"{"type":"assistant","timestamp":"2026-04-18T09:00:05.000Z","sessionId":"sess-a","brandNewFieldFromFuture":42,"message":{"id":"m1","model":"claude-sonnet-4-6","role":"assistant","somethingNew":"ok","usage":{"input_tokens":100,"output_tokens":40,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"new_token_type":99}}}"#;
        let p = parse_claude_line(line, None).expect("should parse");
        assert_eq!(p.event.input_tokens, 100);
    }
}
