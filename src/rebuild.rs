//! Rebuild an agent into a fresh session: one prompt, charter first (stable prefix for the provider's cache), then
//! the memory text if the agent row has one, then the wire's recent history, then the unread messages, ascending.
//! Deterministic: the same rows give the same prompt on any harness.

/// An unread wire message addressed to the agent.
pub struct WireMsg {
    pub id: i64,
    pub from: String,
    pub thread: String,
    pub reply_to: Option<i64>,
    pub body: String,
}

/// A past wire message with this agent, either direction: the history a fresh session is rebuilt from.
pub struct HistMsg {
    pub id: i64,
    pub from: String,
    pub to: String,
    pub thread: String,
    pub reply_to: Option<i64>,
    pub body: String,
}

fn head(id: i64, from: &str, to: Option<&str>, thread: &str, reply_to: Option<i64>) -> String {
    let mut h = format!("[#{id} from {from}");
    if let Some(t) = to {
        h.push_str(&format!(" to {t}"));
    }
    h.push_str(&format!(" thread {thread}"));
    if let Some(r) = reply_to {
        h.push_str(&format!(" reply_to #{r}"));
    }
    h.push(']');
    h
}

/// `raw` framing: the bodies alone, in order, for a client whose messages already carry their own envelope (a
/// resident's wakes are rendered <channel> tags; its charter is its home's CLAUDE.md). No runtime ids or senders beside them.
pub fn raw(msgs: &[WireMsg]) -> String {
    msgs.iter().map(|m| m.body.trim_end()).collect::<Vec<_>>().join("\n\n")
}

/// The rule a `confine` harness's agents are given with their charter: where they work, and that they stay there.
pub fn workspace_rule(workspace: &str) -> String {
    format!(
        "<workspace path=\"{workspace}\">\nThis directory is your whole world on this machine. Create, read and change files only inside it, and \
run commands only on what is inside it. Never read, list, search or change anything outside it: not the home \
directory, not other agents' folders, not system files, not other processes. Do not cd out of it or use paths \
that leave it (absolute paths elsewhere, ../, ~). If a task needs something outside it, say so instead of doing it.\n</workspace>\n"
    )
}

pub fn prompt(agent: &str, charter: &str, rule: Option<&str>, memory: Option<&str>, history: &[HistMsg], msgs: &[WireMsg], first_turn: bool) -> String {
    let mut s = String::with_capacity(charter.len() + 2048 + msgs.iter().map(|m| m.body.len() + 96).sum::<usize>());
    if first_turn {
        s.push_str("<charter>\n");
        s.push_str(charter.trim_end());
        s.push_str("\n</charter>\n");
        if let Some(r) = rule {
            s.push_str(r);
        }
        if let Some(m) = memory {
            s.push_str("<memory>\n");
            s.push_str(m.trim_end());
            s.push_str("\n</memory>\n");
        }
        if !history.is_empty() {
            s.push_str("<history note=\"earlier messages on the wire with you, oldest first; what you were told and what you said\">\n");
            for h in history {
                s.push_str(&head(h.id, &h.from, Some(&h.to), &h.thread, h.reply_to));
                s.push('\n');
                s.push_str(h.body.trim_end());
                s.push_str("\n\n");
            }
            s.push_str("</history>\n");
        }
        s.push_str(&format!(
            "You are {agent}. The charter above is who you are. Messages from the wire follow; act on them and reply \
             with the `send` tool (to = the sender, thread = the message's thread, reply_to = the message's #id). \
             Never reply in prose: only a send reaches anyone.\n"
        ));
    }
    s.push_str("<wire>\n");
    for m in msgs {
        s.push_str(&head(m.id, &m.from, None, &m.thread, m.reply_to));
        s.push('\n');
        s.push_str(m.body.trim_end());
        s.push_str("\n\n");
    }
    s.push_str("</wire>\n");
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_is_the_bodies_alone() {
        let m = |id, body: &str| WireMsg { id, from: "astryx-ear".into(), thread: "t".into(), reply_to: None, body: body.into() };
        let s = raw(&[m(11, "<channel source=\"astryx\" msg_id=\"5\">\nhi\n</channel>\n"), m(12, "<channel msg_id=\"6\">\nyo\n</channel>")]);
        assert_eq!(s, "<channel source=\"astryx\" msg_id=\"5\">\nhi\n</channel>\n\n<channel msg_id=\"6\">\nyo\n</channel>");
        assert!(!s.contains("#11") && !s.contains("astryx-ear"), "no runtime id or sender beside the client's envelope");
    }

    fn m(id: i64, body: &str) -> WireMsg {
        WireMsg { id, from: "owner".into(), thread: "t".into(), reply_to: None, body: body.into() }
    }

    #[test]
    fn charter_first_then_wire_ascending_and_deterministic() {
        let a = prompt("probe", "# probe\nBe brief.", None, Some("remembers x"), &[], &[m(1, "hi"), m(2, "again")], true);
        let b = prompt("probe", "# probe\nBe brief.", None, Some("remembers x"), &[], &[m(1, "hi"), m(2, "again")], true);
        assert_eq!(a, b);
        assert!(a.starts_with("<charter>\n# probe\nBe brief.\n</charter>\n<memory>\nremembers x\n</memory>\n"));
        assert!(a.find("[#1 ").unwrap() < a.find("[#2 ").unwrap());
        assert!(a.ends_with("</wire>\n"));
    }

    #[test]
    fn later_turns_carry_only_the_wire() {
        let a = prompt("probe", "charter", None, None, &[], &[m(3, "x")], false);
        assert!(a.starts_with("<wire>\n[#3 from owner thread t]\nx\n"));
        assert!(!a.contains("<charter>"));
    }

    #[test]
    fn history_and_reply_to_render() {
        let h = HistMsg { id: 4, from: "probe".into(), to: "owner".into(), thread: "t".into(), reply_to: Some(3), body: "yes".into() };
        let a = prompt("probe", "c", None, None, &[h], &[m(5, "x")], true);
        assert!(a.contains("[#4 from probe to owner thread t reply_to #3]\nyes\n"));
    }

    #[test]
    fn the_workspace_rule_follows_the_charter_on_a_first_turn_only() {
        let r = workspace_rule("/srv/ws/t1/a");
        let a = prompt("probe", "c", Some(&r), None, &[], &[m(1, "x")], true);
        assert!(a.starts_with("<charter>\nc\n</charter>\n<workspace path=\"/srv/ws/t1/a\">"));
        assert!(!prompt("probe", "c", Some(&r), None, &[], &[m(1, "x")], false).contains("<workspace"));
    }
}
