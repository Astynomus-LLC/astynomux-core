use super::*;
use crate::Size;
use serde_json::json;

struct Host(Lane, Terminal);
impl Host {
    fn new(enabled: bool) -> Self {
        Self(Lane::new(enabled), Terminal::new(Size::default()))
    }
    fn bytes(&mut self, bytes: &[u8]) {
        self.0.feed(bytes, &mut self.1);
    }
    fn send(&mut self, verb: u8, msg: Value) {
        self.bytes(&Framing::Osc.encode(verb, &msg));
    }
    fn hello(&mut self, app: &str, version: u64) {
        self.send(b'q', json!({"q":"hello","v":[version],"app":app}));
    }
    fn open(&mut self) {
        self.send(b'o', json!({"id":"doc","mode":"inline"}));
    }
    fn frame(&mut self, s: u64, ops: Value) {
        self.send(b'f', json!({"sf":"doc","s":s,"ops":ops}));
    }
    fn scene(&mut self, s: u64) {
        self.open();
        self.frame(s,json!([["add","label","doc",null,{"k":"text","id":"label","p":{"text":"materialized"}}]]));
    }
    fn reply(&mut self) -> Vec<u8> {
        self.1.take_replies()
    }
}

#[test]
fn only_a_visible_committed_model_chip_supplies_metadata() {
    let mut h = Host::new(true);
    h.hello("omp", 1);
    h.open();
    h.frame(1, json!([["add","chip","doc",null,{"id":"chip","k":"row","p":{"role":"omp.composer.model"},"c":[
        {"id":"effort","k":"effort","p":{"level":"high","role":"omp.composer.model.effort"}},
        {"id":"name","k":"text","p":{"text":"Surveyor"}}]}]]));
    assert_eq!(h.0.model(), Some("Surveyor"));
    h.frame(2, json!([["text", "name", "replace", "Atlas"]]));
    assert_eq!(h.0.model(), Some("Atlas"));
    h.frame(3, json!([["set","chip",{"hidden":true}]]));
    assert_eq!(h.0.model(), None);
    h.frame(4, json!([["set","chip",{"hidden":false}]]));
    h.bytes(b"Model: a raw PTY guess");
    assert_eq!(h.0.model(), None);
}

#[test]
fn no_supported_hello_leaves_the_vt_path_intact() {
    for (enabled, app, version) in [(false, "omp", 1), (true, "other", 1), (true, "omp", 2)] {
        let mut h = Host::new(enabled);
        h.bytes(b"before-");
        h.hello(app, version);
        h.scene(1);
        h.bytes(b"\x1b[31mafter");
        assert!(
            h.reply().is_empty(),
            "unexpected input for {app} v{version}"
        );
        assert!(h.1.row_text(0).unwrap().starts_with("before-after"));
        let (rev, tree, _) = h.0.cut();
        assert!(tree.is_none());
        assert_eq!(rev, 0);
    }
}

#[test]
fn gap_duplicate_and_torn_surface_resynchronize_without_publishing_a_partial_patch() {
    let mut h = Host::new(true);
    h.hello("omp", 1);
    let _ = h.reply();
    h.scene(1);
    let _ = h.reply();
    let (rev, tree, mut rx) = h.0.cut();
    let first = tree.unwrap();
    let label = first
        .nodes
        .values()
        .find(|n| n.content.text.is_some())
        .unwrap()
        .id;
    h.frame(1, json!([["text", "label", "append", "DUPLICATED"]]));
    assert_eq!(
        h.reply(),
        Framing::Osc.encode(b'e', &json!({"ev":"ack","sf":"doc","s":1}))
    );
    assert_eq!(h.0.cut().0, rev);
    h.frame(3, json!([["text", "label", "append", "GAP"]]));
    assert_eq!(
        h.reply(),
        Framing::Osc.encode(
            b'e',
            &json!({"ev":"error","sf":"doc","s":3,"msg":"unknown surface doc"})
        )
    );
    assert!(matches!(&*rx.try_recv().unwrap().1, TreeChange::Rows));
    assert!(h.0.cut().1.is_none());
    h.scene(4);
    let _ = h.reply();
    assert!(matches!(&*rx.try_recv().unwrap().1,TreeChange::Show{tree} if tree.id != first.id));
    h.frame(
        5,
        json!([["text", "label", "append", "INCOMPLETE"], ["del", "absent"]]),
    );
    assert!(matches!(&*rx.try_recv().unwrap().1, TreeChange::Rows));
    assert!(rx.try_recv().is_err());
    assert_eq!(
        first.nodes[&label].content.text.as_deref(),
        Some("materialized")
    );
    h.scene(6);
    let _ = h.reply();
    assert!(matches!(
        &*rx.try_recv().unwrap().1,
        TreeChange::Show { .. }
    ));
    h.bytes(b"\x1b_tsp;f;torn\x18");
    assert!(matches!(&*rx.try_recv().unwrap().1, TreeChange::Rows));
    assert_eq!(
        h.reply(),
        Framing::Osc.encode(b'e', &json!({"ev":"gone","ids":["doc"]}))
    );
}

#[test]
fn cursor_controls_do_not_end_a_tree_and_suspension_hands_it_back() {
    let mut h = Host::new(true);
    h.hello("omp", 1);
    h.scene(1);
    let (rev, tree, _) = h.0.cut();
    let tree = tree.unwrap();
    h.bytes(b"\x1b[?25l\x1b[H\x1b]2;title\x07");
    assert_eq!(h.0.cut().0, rev);
    h.frame(2, json!([["suspend"]]));
    assert!(h.0.cut().1.is_none());
    h.bytes(b"still a PTY");
    h.frame(3, json!([["resume"]]));
    assert_eq!(h.0.cut().1.unwrap(), tree);
    h.0.stop();
    h.hello("omp", 1);
    h.scene(1);
    assert!(h.0.cut().1.is_none());
    assert!(h.1.row_text(0).unwrap().starts_with("still a PTY"));
}

#[test]
fn splice_can_reuse_either_half_of_a_supplementary_character() {
    let mut h = Host::new(true);
    h.hello("omp", 1);
    h.scene(1);
    let (_, tree, mut rx) = h.0.cut();
    let tree = tree.unwrap();
    let id = tree
        .nodes
        .values()
        .find(|n| n.content.text.is_some())
        .unwrap()
        .id;
    h.frame(2, json!([["text", "label", "replace", "A\u{1f600}Z"]]));
    let _ = rx.try_recv().unwrap();
    // These are the actual substring boundaries generated by JS charCodeAt.
    for (i, (at, del, insert, wanted)) in [
        (2, 1, r"\ude03", "A\u{1f603}Z"),
        (1, 1, r"\ud83e", "A\u{1fa03}Z"),
        (2, 0, r"\ude03x\ud83d", "A\u{1fa03}x\u{1f603}Z"),
        (2, 3, "", "A\u{1fa03}Z"),
    ]
    .into_iter()
    .enumerate()
    {
        h.bytes(format!("\x1b_tsp;f;{{\"sf\":\"doc\",\"s\":{},\"ops\":[[\"splice\",\"label\",{at},{del},\"{insert}\"]]}}\x1b\\",i+3).as_bytes());
        assert!(
            matches!(&*rx.try_recv().unwrap().1,TreeChange::Patch {patch} if patch.id == tree.id && patch.upsert[&id].content.text.as_deref() == Some(wanted))
        );
    }
    // No immutable snapshot ever contains an unpaired surrogate or a lossy U+FFFD.
    h.bytes(b"\x1b_tsp;f;{\"sf\":\"doc\",\"s\":7,\"ops\":[[\"splice\",\"label\",0,0,\"\\udead\"]]}\x1b\\");
    assert!(matches!(&*rx.try_recv().unwrap().1, TreeChange::Rows));
}

#[test]
fn a_focused_picker_can_require_input_even_while_work_is_visible() {
    use AgentState::{WaitingForInput, Working};
    let mut h = Host::new(true);
    h.hello("omp", 1);
    h.open();
    h.frame(
        1,
        json!([["add","work","doc",null,{"id":"work","k":"row","p":{"role":"omp.working"}}]]),
    );
    assert!(matches!(
        h.0.activity_cut().unwrap().0,
        Activity::Tree(Some(Working))
    ));
    h.frame(
        2,
        json!([["add","choose","doc",null,{"id":"choose","k":"picker"}],["focus","choose"]]),
    );
    assert!(matches!(
        h.0.activity_cut().unwrap().0,
        Activity::Tree(Some(WaitingForInput))
    ));
    h.frame(3, json!([["del", "choose"]]));
    assert!(matches!(
        h.0.activity_cut().unwrap().0,
        Activity::Tree(Some(Working))
    ));
}
