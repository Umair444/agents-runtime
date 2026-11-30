//! The live view of a turn, in AG-UI's event vocabulary (docs.ag-ui.com): what a UI needs to draw an agent's answer as
//! it is written. The record (rt.turn, rt.step) stays the truth; this is the doorbell with the words in it. Events
//! travel as NOTIFY on `rt_agui` (any runtime's turn reaches any hub) and leave the hub as SSE on GET /agui. Nothing
//! here is stored: a subscriber that falls behind is told `lagged` and reads the record instead.

use serde_json::{json, Map, Value};

pub const CHANNEL: &str = "rt_agui";
/// NOTIFY carries at most 8000 bytes; a tool's arguments or result past this is cut (the record holds it whole)
const MAX_FIELD: usize = 4000;

/// Who a turn's events belong to. `client` scopes them: a hub streams an event only to the client that owns the agent.
#[derive(Clone, Debug)]
pub struct Run {
    pub tenant: String,
    pub client: String,
    pub agent: String,
    pub thread: String,
    pub turn: i64,
}

impl Run {
    pub fn event(&self, ty: &str, fields: Value) -> Value {
        let mut e = Map::new();
        e.insert("type".into(), ty.into());
        e.insert("threadId".into(), self.thread.clone().into());
        e.insert("runId".into(), self.turn.to_string().into());
        e.insert("agent".into(), self.agent.clone().into());
        if let Value::Object(f) = fields {
            e.extend(f);
        }
        Value::Object(e)
    }
    /// the NOTIFY payload: the event plus its scope (stripped again by the hub before it leaves)
    pub fn wire(&self, ev: &Value) -> String {
        json!({"tenant": self.tenant, "client": self.client, "event": ev}).to_string()
    }
}

fn cut(s: String) -> String {
    if s.len() <= MAX_FIELD {
        return s;
    }
    let mut end = MAX_FIELD;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// The text of an ACP tool result: its content blocks' text, joined.
fn tool_text(u: &Value) -> String {
    let blocks = u.get("content").and_then(Value::as_array).cloned().unwrap_or_default();
    blocks
        .iter()
        .filter_map(|b| b.pointer("/content/text").or_else(|| b.get("text")).and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The open text segment, if any: AG-UI frames a message START … CONTENT* … END.
#[derive(Default)]
pub struct Translator {
    open: Option<String>,
    seq: u32,
}

impl Translator {
    /// One ACP session/update → the AG-UI events it means, in order.
    pub fn update(&mut self, run: &Run, u: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        match u.get("sessionUpdate").and_then(Value::as_str) {
            Some("agent_message_chunk") => {
                let Some(t) = u.pointer("/content/text").and_then(Value::as_str) else { return out };
                if self.open.is_none() {
                    self.seq += 1;
                    let id = format!("{}-{}", run.turn, self.seq);
                    out.push(run.event("TEXT_MESSAGE_START", json!({"messageId": id, "role": "assistant"})));
                    self.open = Some(id);
                }
                out.push(run.event("TEXT_MESSAGE_CONTENT", json!({"messageId": self.open, "delta": t})));
            }
            Some("tool_call") => {
                out.extend(self.close(run));
                let Some(id) = u.get("toolCallId").and_then(Value::as_str) else { return out };
                let name = u.get("title").or_else(|| u.get("name")).and_then(Value::as_str).unwrap_or("tool");
                out.push(run.event("TOOL_CALL_START", json!({"toolCallId": id, "toolCallName": name})));
                if let Some(input) = u.get("rawInput").filter(|v| !v.is_null()) {
                    out.push(run.event("TOOL_CALL_ARGS", json!({"toolCallId": id, "delta": cut(input.to_string())})));
                }
            }
            Some("tool_call_update") => {
                let Some(id) = u.get("toolCallId").and_then(Value::as_str) else { return out };
                if matches!(u.get("status").and_then(Value::as_str), Some("completed" | "failed")) {
                    out.push(run.event("TOOL_CALL_END", json!({"toolCallId": id})));
                    self.seq += 1;
                    out.push(run.event(
                        "TOOL_CALL_RESULT",
                        json!({"messageId": format!("{}-{}", run.turn, self.seq), "toolCallId": id, "role": "tool", "content": cut(tool_text(u))}),
                    ));
                }
            }
            _ => {}
        }
        out
    }
    pub fn close(&mut self, run: &Run) -> Vec<Value> {
        self.open.take().map(|id| run.event("TEXT_MESSAGE_END", json!({"messageId": id}))).into_iter().collect()
    }
}

/// Text deltas leave at most every `EVERY` (and at once before any other event), so a long answer is a few NOTIFYs a
/// second, not one per token, on the connection that also writes the record (review pass 20, Q).
pub const EVERY: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Default)]
pub struct Coalesce {
    buf: Option<(Value, std::time::Instant)>,
}

impl Coalesce {
    pub fn push(&mut self, ev: Value) -> Vec<Value> {
        if ev["type"] == "TEXT_MESSAGE_CONTENT" {
            match &mut self.buf {
                Some((b, at)) if b["messageId"] == ev["messageId"] => {
                    let joined = format!("{}{}", b["delta"].as_str().unwrap_or(""), ev["delta"].as_str().unwrap_or(""));
                    b["delta"] = Value::String(joined);
                    if at.elapsed() >= EVERY || b["delta"].as_str().map_or(0, str::len) >= MAX_FIELD {
                        return self.flush();
                    }
                    return Vec::new();
                }
                _ => {
                    let out = self.flush();
                    self.buf = Some((ev, std::time::Instant::now()));
                    return out;
                }
            }
        }
        let mut out = self.flush();
        out.push(ev);
        out
    }
    pub fn flush(&mut self) -> Vec<Value> {
        self.buf.take().map(|(b, _)| b).into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run() -> Run {
        Run { tenant: "t".into(), client: "c".into(), agent: "a".into(), thread: "th".into(), turn: 7 }
    }

    #[test]
    fn text_is_framed_and_a_tool_closes_it() {
        let (r, mut t) = (run(), Translator::default());
        let chunk = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}});
        let a = t.update(&r, &chunk);
        assert_eq!(a.iter().map(|e| e["type"].as_str().unwrap()).collect::<Vec<_>>(), ["TEXT_MESSAGE_START", "TEXT_MESSAGE_CONTENT"]);
        assert_eq!(a[1]["delta"], "hi");
        assert_eq!(a[1]["messageId"], "7-1");
        assert_eq!(t.update(&r, &chunk).len(), 1, "an open segment takes content only");
        let call = json!({"sessionUpdate": "tool_call", "toolCallId": "x", "title": "Read", "rawInput": {"path": "/a"}});
        let b = t.update(&r, &call);
        assert_eq!(b.iter().map(|e| e["type"].as_str().unwrap()).collect::<Vec<_>>(), ["TEXT_MESSAGE_END", "TOOL_CALL_START", "TOOL_CALL_ARGS"]);
        let done = json!({"sessionUpdate": "tool_call_update", "toolCallId": "x", "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "body"}}]});
        let c = t.update(&r, &done);
        assert_eq!(c[1]["type"], "TOOL_CALL_RESULT");
        assert_eq!(c[1]["content"], "body");
        assert!(t.update(&r, &json!({"sessionUpdate": "tool_call_update", "toolCallId": "x", "status": "in_progress"})).is_empty());
        assert!(t.close(&r).is_empty(), "nothing open after a tool");
    }

    #[test]
    fn deltas_are_joined_until_another_event() {
        let r = run();
        let mut c = Coalesce::default();
        let d = |t: &str| r.event("TEXT_MESSAGE_CONTENT", json!({"messageId": "7-1", "delta": t}));
        assert!(c.push(d("a")).is_empty());
        assert!(c.push(d("b")).is_empty());
        let out = c.push(r.event("TEXT_MESSAGE_END", json!({"messageId": "7-1"})));
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["delta"], "ab");
        assert_eq!(out[1]["type"], "TEXT_MESSAGE_END");
        assert!(c.flush().is_empty());
    }

    #[test]
    fn a_long_field_fits_a_notify() {
        let r = run();
        let ev = r.event("TOOL_CALL_RESULT", json!({"content": cut("é".repeat(5000))}));
        assert!(r.wire(&ev).len() < 8000);
    }
}
