//! Agent drivers: how each agent's action output is parsed and how its
//! session is carried from one call to the next.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};

/// The output format (and session handling) of an agent action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    /// Copilot CLI with `--output-format json` (JSON Lines). The orchestrator
    /// picks the session UUID and passes `--session-id=<uuid>` every call.
    Copilot,
    /// OpenCode `run --format json`. The session id is read from the first
    /// output and passed back as `--session <id>`.
    Opencode,
    /// Plain text output, no sessions (useful for scripted agents).
    Text,
}

/// What an agent said in one call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentOutput {
    /// Top-level assistant messages of this turn, in order.
    pub messages: Vec<String>,
    /// Session id reported by the agent, if any.
    pub session: Option<String>,
    /// Error reported in the output stream, if any.
    pub error: Option<String>,
}

impl AgentOutput {
    /// The final answer: the last message (or chunk group) with content.
    pub fn final_text(&self) -> &str {
        self.messages
            .iter()
            .rev()
            .find(|m| !m.trim().is_empty())
            .map_or("", String::as_str)
    }
}

impl AgentKind {
    /// Arguments that select the session for this call.
    pub fn session_args(self, session: Option<&str>) -> Vec<String> {
        match (self, session) {
            (Self::Copilot, Some(id)) => vec![format!("--session-id={id}")],
            (Self::Opencode, Some(id)) => vec!["--session".to_owned(), id.to_owned()],
            _ => Vec::new(),
        }
    }

    /// Parses an action's stdout.
    pub fn parse(self, stdout: &str) -> Result<AgentOutput> {
        let out = match self {
            Self::Copilot => parse_copilot(stdout),
            Self::Opencode => parse_opencode(stdout),
            Self::Text => None,
        };
        let out = out.unwrap_or_else(|| AgentOutput {
            messages: vec![stdout.trim().to_owned()],
            ..AgentOutput::default()
        });
        if out.final_text().is_empty() {
            return Err(Error::Agent(match &out.error {
                Some(e) => e.clone(),
                None => "the agent produced no answer".to_owned(),
            }));
        }
        Ok(out)
    }
}

/// JSON objects of a JSON Lines stream; `None` if nothing parses.
fn json_lines(stdout: &str) -> Option<Vec<Value>> {
    let values: Vec<Value> = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .filter(Value::is_object)
        .collect();
    (!values.is_empty()).then_some(values)
}

fn str_at<'v>(v: &'v Value, pointer: &str) -> Option<&'v str> {
    v.pointer(pointer).and_then(Value::as_str)
}

/// Copilot CLI JSONL: keeps root-agent `assistant.message` events after the
/// last root `user.message`; chunks of one API call are concatenated.
fn parse_copilot(stdout: &str) -> Option<AgentOutput> {
    let events = json_lines(stdout)?;
    if !events.iter().any(|e| str_at(e, "/type").is_some()) {
        return None;
    }
    let mut out = AgentOutput::default();
    // (api call id, text) per message, so chunks can be merged.
    let mut parts: Vec<(Option<String>, String)> = Vec::new();
    for e in &events {
        let is_root = e.get("agentId").is_none_or(Value::is_null);
        let replay = e.get("checkpoint").and_then(Value::as_bool) == Some(true);
        match str_at(e, "/type") {
            Some("session.start") | Some("session.resume") => {
                if let Some(id) = str_at(e, "/data/sessionId") {
                    out.session = Some(id.to_owned());
                }
            }
            Some("user.message") if is_root && !replay => parts.clear(),
            Some("assistant.message") if is_root && !replay => {
                let text = str_at(e, "/data/content").unwrap_or_default();
                if text.trim().is_empty() {
                    continue;
                }
                let call = str_at(e, "/data/apiCallId").map(str::to_owned);
                match parts.last_mut() {
                    Some((Some(prev), acc)) if call.as_deref() == Some(prev.as_str()) => {
                        acc.push_str("\n\n");
                        acc.push_str(text);
                    }
                    _ => parts.push((call, text.to_owned())),
                }
            }
            Some(t) if t.ends_with(".error") || t == "error" => {
                let msg = str_at(e, "/data/message")
                    .or_else(|| str_at(e, "/data/error"))
                    .unwrap_or(t);
                out.error = Some(msg.to_owned());
            }
            _ => {}
        }
    }
    out.messages = parts.into_iter().map(|(_, text)| text).collect();
    Some(out)
}

/// OpenCode `--format json`: text parts grouped by step; the session id is
/// on every event.
fn parse_opencode(stdout: &str) -> Option<AgentOutput> {
    let events = json_lines(stdout)?;
    if !events.iter().any(|e| str_at(e, "/type").is_some()) {
        return None;
    }
    let mut out = AgentOutput::default();
    let mut steps: Vec<String> = vec![String::new()];
    for e in &events {
        if let Some(id) = str_at(e, "/sessionID") {
            out.session = Some(id.to_owned());
        }
        match str_at(e, "/type") {
            Some("step_start") => {
                if steps.last().is_some_and(|s| !s.is_empty()) {
                    steps.push(String::new());
                }
            }
            Some("text") => {
                let text = str_at(e, "/part/text").unwrap_or_default();
                if let Some(cur) = steps.last_mut() {
                    if !cur.is_empty() {
                        cur.push_str("\n\n");
                    }
                    cur.push_str(text);
                }
            }
            Some("error") => {
                let msg = str_at(e, "/error/data/message")
                    .or_else(|| str_at(e, "/error/message"))
                    .or_else(|| str_at(e, "/error/name"))
                    .unwrap_or("unknown error");
                out.error = Some(msg.to_owned());
            }
            _ => {}
        }
    }
    out.messages = steps.into_iter().filter(|s| !s.trim().is_empty()).collect();
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copilot_final_message_skips_subagents_and_merges_chunks() {
        let stdout = r#"{"type":"session.start","data":{"sessionId":"s-1"}}
{"type":"user.message","data":{"content":"old prompt"}}
{"type":"assistant.message","data":{"content":"old answer","messageId":"m0"}}
{"type":"user.message","data":{"content":"prompt"}}
{"type":"assistant.message","data":{"content":"","messageId":"m1","toolRequests":[{}]}}
{"type":"assistant.message","agentId":"sub","data":{"content":"sub agent text","messageId":"m2"}}
{"type":"assistant.message","data":{"content":"Part one.","messageId":"m3","apiCallId":"a1","chunkIndex":0,"chunkCount":2}}
{"type":"assistant.message","data":{"content":"Part two.","messageId":"m4","apiCallId":"a1","chunkIndex":1,"chunkCount":2}}
not json
"#;
        let out = AgentKind::Copilot.parse(stdout).expect("parses");
        assert_eq!(out.session.as_deref(), Some("s-1"));
        assert_eq!(out.messages, ["Part one.\n\nPart two."]);
        assert_eq!(out.final_text(), "Part one.\n\nPart two.");
    }

    #[test]
    fn opencode_text_parts_and_session() {
        let stdout = r#"{"type":"step_start","sessionID":"ses_1","part":{}}
{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"Looking."}}
{"type":"tool_use","sessionID":"ses_1","part":{}}
{"type":"step_finish","sessionID":"ses_1","part":{}}
{"type":"step_start","sessionID":"ses_1","part":{}}
{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"{\"verdict\":\"approve\"}"}}
{"type":"step_finish","sessionID":"ses_1","part":{}}
"#;
        let out = AgentKind::Opencode.parse(stdout).expect("parses");
        assert_eq!(out.session.as_deref(), Some("ses_1"));
        assert_eq!(out.messages, ["Looking.", "{\"verdict\":\"approve\"}"]);
    }

    #[test]
    fn errors_without_answer_fail() {
        let stdout = r#"{"type":"error","sessionID":"s","error":{"name":"AuthError","data":{"message":"bad key"}}}"#;
        let err = AgentKind::Opencode.parse(stdout).unwrap_err();
        assert!(matches!(err, Error::Agent(ref m) if m == "bad key"));
        assert!(AgentKind::Text.parse("  \n").is_err());
    }

    #[test]
    fn plain_text_fallback() {
        let out = AgentKind::Copilot.parse("Just text\n").expect("fallback");
        assert_eq!(out.final_text(), "Just text");
        assert_eq!(out.session, None);
    }

    #[test]
    fn session_arguments() {
        assert_eq!(
            AgentKind::Copilot.session_args(Some("u")),
            ["--session-id=u"]
        );
        assert_eq!(
            AgentKind::Opencode.session_args(Some("s")),
            ["--session", "s"]
        );
        assert!(AgentKind::Opencode.session_args(None).is_empty());
        assert!(AgentKind::Text.session_args(Some("x")).is_empty());
    }
}
