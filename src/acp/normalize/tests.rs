use super::*;
use crate::conversation::Transcript;
use serde_json::json;

#[derive(Default)]
struct Session {
    adapter: Normalizer,
    transcript: Transcript,
}

impl Session {
    fn apply(&mut self, changes: &[ConversationUpdate]) {
        for change in changes {
            self.transcript.apply(change).unwrap();
        }
    }

    fn start(&mut self, prompt: &str) {
        let changes = self.adapter.start_turn(prompt.into());
        self.apply(&changes);
    }

    fn update(&mut self, update: Value) -> Vec<ConversationUpdate> {
        let changes = self.adapter.update(update).unwrap();
        self.apply(&changes);
        changes
    }

    fn chunk(&mut self, kind: &str, id: Option<&str>, text: &str) -> Vec<ConversationUpdate> {
        self.update(json!({
            "sessionUpdate": kind, "messageId": id, "content": {"type":"text", "text":text}
        }))
    }
}

#[test]
fn interleaved_chunks_have_stable_ids_without_retransmitting_history() {
    let mut s = Session::default();
    s.start("first turn");
    s.chunk("agent_thought_chunk", Some("m"), "thinking");
    s.chunk("agent_message_chunk", Some("m"), "Hello");
    s.chunk("agent_message_chunk", Some("n"), "Another message");
    let delta = s.chunk("agent_message_chunk", Some("m"), ", world");
    assert!(
        matches!(delta.as_slice(), [ConversationUpdate::AppendText { text, .. }] if text == ", world")
    );
    s.chunk("user_message_chunk", Some("m"), "user chunk");
    s.start("second turn");
    s.chunk("agent_message_chunk", Some("m"), "new turn");
    s.chunk("agent_message_chunk", None, "anonymous");
    s.chunk("agent_message_chunk", None, " reply");
    s.update(json!({"sessionUpdate":"tool_call", "toolCallId":"t", "title":"Execute"}));
    s.chunk("agent_message_chunk", None, "after tool");
    let snapshot = s.transcript.snapshot();
    let messages: Vec<_> = snapshot
        .iter()
        .filter_map(|i| match i.as_ref() {
            ConversationItem::Message { role, text, .. } => Some((*role, text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        messages,
        [
            (Role::User, "first turn"),
            (Role::Thought, "thinking"),
            (Role::Agent, "Hello, world"),
            (Role::Agent, "Another message"),
            (Role::User, "user chunk"),
            (Role::User, "second turn"),
            (Role::Agent, "new turn"),
            (Role::Agent, "anonymous reply"),
            (Role::Agent, "after tool"),
        ]
    );
}

#[test]
fn sparse_updates_merge_stdout_and_keep_structured_metadata() {
    let mut s = Session::default();
    let args = json!({"command":"pwd"});
    let output = json!({"content":[{"type":"text","text":"/tmp"}], "details":{"exitCode":0}});
    s.update(json!({
        "sessionUpdate":"tool_call", "toolCallId":"shell-1", "name":"bash", "title":"$ pwd",
        "kind":"execute", "rawInput":args, "locations":[{"path":"/tmp/script","line":4}]
    }));
    let progress = json!({
        "sessionUpdate":"tool_call_update", "toolCallId":"shell-1", "status":"in_progress",
        "name":null, "rawInput":null, "content":[
            {"type":"content", "content":{"type":"text", "text":"working"}},
            {"type":"content", "content":{"type":"text", "text":"still working"}}
        ]
    });
    s.update(progress.clone());
    let before = s.transcript.snapshot();
    let [item] = before.as_slice() else {
        panic!("one tool row expected")
    };
    let ConversationItem::Tool { id, call } = item.as_ref() else {
        panic!("missing tool")
    };
    assert_eq!(
        call.result.as_deref(),
        Some(&json!("working\nstill working"))
    );
    assert_eq!(call.status, Some(ToolStatus::InProgress));
    assert!(s.update(progress).is_empty());
    let cleared = s.update(json!({
        "sessionUpdate":"tool_call_update", "toolCallId":"shell-1", "content":[]
    }));
    assert!(matches!(
        cleared.as_slice(), [ConversationUpdate::Put { item }]
        if matches!(item.as_ref(), ConversationItem::Tool { call, .. } if call.result.is_none())
    ));
    s.update(json!({
        "sessionUpdate":"tool_call_update", "toolCallId":"shell-1", "rawOutput":output,
        "content":[{"type":"content", "content":{"type":"text", "text":"/tmp"}}]
    }));
    s.update(json!({
        "sessionUpdate":"tool_call_update", "toolCallId":"shell-1", "status":"completed", "rawOutput":null
    }));
    let after = s.transcript.snapshot();
    let [item] = after.as_slice() else {
        panic!("tool update must replace the original")
    };
    let ConversationItem::Tool { id: updated, call } = item.as_ref() else {
        panic!("missing tool")
    };
    assert_eq!(id, updated);
    assert_eq!(call.result.as_deref(), Some(&output));
    assert_eq!(call.arguments.as_deref(), Some(&args));
    assert_eq!(call.kind.as_deref(), Some("execute"));
    assert_eq!(call.title.as_deref(), Some("$ pwd"));
    assert_eq!(call.name.as_deref(), Some("bash"));
    assert_eq!(call.status, Some(ToolStatus::Completed));
    assert_eq!(call.locations[0].line, Some(4));
}

fn diff(tool: &str, path: &str) -> Value {
    json!({
        "sessionUpdate":"tool_call_update", "toolCallId":tool,
        "content":[{"type":"diff", "path":path, "oldText":"old", "newText":"new"}]
    })
}

#[test]
fn host_write_and_repeated_tool_diff_converge_in_either_order() {
    let root = std::env::temp_dir();
    let path = root.join("test.txt").to_str().unwrap().to_owned();
    for write_first in [true, false] {
        let mut s = Session {
            adapter: Normalizer::new(root.clone()),
            ..Session::default()
        };
        let write = |s: &mut Session| {
            let changes = s
                .adapter
                .wrote_file(path.clone(), Some("old".into()), "new".into());
            s.apply(&changes);
        };
        if write_first {
            write(&mut s);
        }
        s.update(diff("edit-1", "test.txt"));
        assert!(s.update(diff("edit-1", "test.txt")).is_empty());
        if !write_first {
            assert!(
                s.transcript
                    .snapshot()
                    .iter()
                    .any(|i| matches!(i.as_ref(), ConversationItem::Diff { written: false, .. }))
            );
            write(&mut s);
        }
        // Later proposals with the exact same bytes, but a different tool,
        // cannot reuse a write already associated with the first invocation.
        s.update(diff("edit-2", "test.txt"));
        let snapshot = s.transcript.snapshot();
        let diffs: Vec<_> = snapshot
            .iter()
            .filter_map(|i| match i.as_ref() {
                ConversationItem::Diff {
                    tool_id,
                    path: p,
                    before,
                    after,
                    written,
                    ..
                } => {
                    assert_eq!(p, &path);
                    assert_eq!(before.as_deref(), Some("old"));
                    assert_eq!(after.as_ref(), "new");
                    Some((tool_id.as_deref(), *written))
                }
                _ => None,
            })
            .collect();
        assert_eq!(diffs, [(Some("edit-1"), true), (Some("edit-2"), false)]);
    }
}

#[test]
fn an_unlabelled_write_does_not_approve_one_of_two_identical_proposals() {
    let mut s = Session::default();
    s.update(diff("a", "same"));
    s.update(diff("b", "same"));
    let changes = s
        .adapter
        .wrote_file("same".into(), Some("old".into()), "new".into());
    s.apply(&changes);
    let snapshot = s.transcript.snapshot();
    let edits: Vec<_> = snapshot
        .iter()
        .filter_map(|i| match i.as_ref() {
            ConversationItem::Diff {
                tool_id, written, ..
            } => Some((tool_id.as_deref(), *written)),
            _ => None,
        })
        .collect();
    assert_eq!(
        edits,
        [(Some("a"), false), (Some("b"), false), (None, true)]
    );
}

#[test]
fn permission_can_introduce_a_tool_and_never_marks_its_proposal_written() {
    let mut s = Session::default();
    let (mut changes, row) = s
        .adapter
        .permission(
            27,
            json!({
                "sessionId":"private-session", "toolCall":{
                    "toolCallId":"t", "title":"Edit config", "rawInput":{"path":"config"},
                    "content":[{"type":"diff","path":"config","oldText":null,"newText":"one"}]
                }, "options":[
                    {"optionId":"a-7", "name":"Allow just this edit", "kind":"allow_once"},
                    {"optionId":"r-2", "name":"Reject", "kind":"reject_once"}
                ]
            }),
        )
        .unwrap();
    changes.push(put(row));
    s.apply(&changes);
    let snapshot = s.transcript.snapshot();
    let [tool, diff, permission] = snapshot.as_slice() else {
        panic!("missing permission context")
    };
    let ConversationItem::Tool { call, .. } = tool.as_ref() else {
        panic!("missing tool")
    };
    assert_eq!(call.title.as_deref(), Some("Edit config"));
    assert_eq!(call.arguments.as_deref(), Some(&json!({"path":"config"})));
    assert!(matches!(
        diff.as_ref(),
        ConversationItem::Diff {
            written: false,
            before: None,
            ..
        }
    ));
    let ConversationItem::Permission {
        request_key,
        tool_id,
        options,
        ..
    } = permission.as_ref()
    else {
        panic!("missing request")
    };
    assert_eq!(*request_key, 27);
    assert_eq!(tool_id, &call.tool_id);
    assert_eq!(
        options
            .iter()
            .map(|o| (o.id.as_str(), o.label.as_str(), o.intent))
            .collect::<Vec<_>>(),
        [
            ("a-7", "Allow just this edit", PermissionIntent::AllowOnce),
            ("r-2", "Reject", PermissionIntent::RejectOnce),
        ]
    );
}

#[test]
fn plan_replacement_can_reorder_remove_and_clear_steps() {
    let mut s = Session::default();
    let publish = |s: &mut Session, entries: Value| {
        s.update(json!({"sessionUpdate":"plan", "entries":entries}))
    };
    publish(
        &mut s,
        json!([
            {"content":"inspect", "priority":"high", "status":"pending"},
            {"content":"fix", "priority":"medium", "status":"pending"}
        ]),
    );
    s.chunk("agent_message_chunk", None, "note");
    publish(
        &mut s,
        json!([{"content":"fix", "priority":"high", "status":"in_progress"}]),
    );
    let snapshot = s.transcript.snapshot();
    let [plan, _message] = snapshot.as_slice() else {
        panic!("plan must replace in place")
    };
    let ConversationItem::Plan { entries, .. } = plan.as_ref() else {
        panic!("missing plan")
    };
    assert_eq!(
        entries.as_slice(),
        &[PlanEntry {
            text: "fix".into(),
            priority: PlanPriority::High,
            status: PlanStatus::InProgress,
        }]
    );
    publish(&mut s, json!([]));
    let cleared = s.transcript.snapshot();
    assert_eq!(cleared[0].id(), plan.id());
    assert!(
        matches!(cleared[0].as_ref(), ConversationItem::Plan { entries, .. } if entries.is_empty())
    );
}
