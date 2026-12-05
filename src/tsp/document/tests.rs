use super::*;
use serde_json::json;

impl Document {
    fn apply(&mut self, ops: Vec<Value>) -> Result<TreePatch> {
        self.apply_frame(serde_json::from_slice(&serde_json::to_vec(&ops)?)?)
    }
}

fn doc() -> Document {
    Document::new(71, "surface-a".into(), "inline".into(), None, None)
}
fn add(parent: &str, child: Value) -> Value {
    json!(["add", child["id"], parent, null, child])
}
fn id(d: &Document, name: &str) -> u64 {
    d.by_wire[name]
}

#[test]
fn node_deltas_keep_handles_order_and_previous_snapshots() {
    let mut d = doc();
    d.apply(vec![add("surface-a",json!({"id":"dock","k":"col","c":[
        {"id":"chip","k":"row","p":{"role":"omp.composer.model","actions":{"click":"status.model"}},"c":[
            {"id":"name","k":"text","p":{"spans":[{"t":"Llama","s":"accent"}]}}]},
        {"id":"keep","k":"text","p":{"text":"not touched"}}, {"id":"form","k":"col"}]}))]).unwrap();
    let (chip, name, keep, form) = (
        id(&d, "chip"),
        id(&d, "name"),
        id(&d, "keep"),
        id(&d, "form"),
    );
    let before = d.snapshot();
    let patch = d
        .apply(vec![
            json!(["move", "name", "dock", "keep"]),
            json!(["move", "chip", "form", null]),
            json!(["set","name",{"spans":null,"text":"new"}]),
            json!(["focus", "name"]),
            json!(["settle", "form"]),
            json!(["reveal", "name", "end"]),
            json!(["scroll", "name", "page-up"]),
        ])
        .unwrap();
    assert_eq!(patch.focus, Some(name));
    assert_eq!(patch.hints.len(), 2);
    assert!(!patch.upsert.contains_key(&keep));
    let now = d.snapshot();
    assert_eq!(now.nodes[&id(&d, "dock")].children, [name, keep, form]);
    assert_eq!(now.nodes[&form].children, [chip]);
    assert!(now.nodes[&form].settled);
    assert_eq!(before.nodes[&chip].children, [name]);
    assert_eq!(before.nodes[&name].content.text.as_deref(), Some("Llama"));
    assert!(now.nodes[&name].content.spans.is_none());
    assert!(Arc::ptr_eq(&before.nodes[&keep], &now.nodes[&keep]));
    assert_eq!(
        d.event(chip, &TreeInput::Click, &[]).unwrap(),
        json!({"ev":"action","id":"chip","sf":"surface-a","act":"status.model"})
    );
    let patch = d
        .apply(vec![
            json!(["set","name",{"spans":[{"t":"New model"}]}]),
            json!(["text", "name", "replace", ""]),
        ])
        .unwrap();
    assert_eq!(
        patch.upsert[&name].content.text.as_deref(),
        Some("New model")
    );
    let p = d
        .apply(vec![json!(["del", "form"]), json!(["del", "name"])])
        .unwrap();
    assert!(p.remove.contains(&chip) && p.remove.contains(&name) && p.focus.is_none());
    assert!(d.event(chip, &TreeInput::Click, &[]).is_err());
    d.apply(vec![add("dock", json!({"id":"chip","k":"row"}))])
        .unwrap();
    assert_ne!(id(&d, "chip"), chip);
}

#[test]
fn edit_offsets_are_utf16_and_do_not_split_a_scalar() {
    let mut d = doc();
    d.apply(vec![
        add(
            "surface-a",
            json!({"id":"field","k":"editor","p":{"text":"a🦀z","cursor":3,"sendable":true}}),
        ),
        json!(["text", "field", "append", "!"]),
        json!(["splice", "field", 1, 2, "日本"]),
    ])
    .unwrap();
    let field = id(&d, "field");
    assert_eq!(
        d.snapshot().nodes[&field].content.text.as_deref(),
        Some("a日本z!")
    );
    let edit = |len, cursor| TreeInput::Edit {
        from: 1,
        to: 3,
        text: "🍐".into(),
        cursor,
        len,
    };
    let f = vec!["edit".into()];
    assert_eq!(
        d.event(field, &edit(5, 3), &f).unwrap(),
        json!({"ev":"edit","id":"field","sf":"surface-a","from":1,"to":3,"text":"🍐","cursor":3,"len":5})
    );
    assert!(d.event(field, &edit(4, 3), &f).is_err());
    assert!(d.event(field, &edit(5, 2), &f).is_err());
    assert!(d.event(field, &edit(5, 3), &[]).is_err());
    assert!(
        d.event(
            field,
            &TreeInput::Send {
                text: "prompt".into()
            },
            &f
        )
        .is_err()
    );
    d.apply(vec![json!(["text", "field", "replace", "a🍐z"])])
        .unwrap();
    assert!(
        d.apply(vec![json!(["splice", "field", 2, 0, "x"])])
            .is_err()
    );
}

#[test]
fn picker_catalogue_updates_are_separate_from_filtered_choices() {
    let mut d = doc();
    d.apply(vec![add("surface-a",json!({"id":"picker","k":"picker","p":{
        "items":[{"id":"a","label":"First"},{"id":"b","label":[{"t":"Second","s":"strong"}]}],"selected":"a","current":["a"]}}))]).unwrap();
    let n = id(&d, "picker");
    d.apply(vec![json!(["set","picker",{"order":[{"group":"g","label":"Matches"},"b"],"selected":"b","query":"2"}])]).unwrap();
    let saved = d.snapshot();
    let picker = saved.nodes[&n].content.picker.as_ref().unwrap();
    assert_eq!(picker.items["b"].label, "Second");
    assert_eq!(picker.current, ["a"]);
    assert_eq!(picker.selected.as_deref(), Some("b"));
    assert!(
        d.event(n, &TreeInput::Activate { item: "a".into() }, &[])
            .is_err()
    );
    assert_eq!(
        d.event(n, &TreeInput::Select { item: "b".into() }, &[])
            .unwrap()["item"],
        "b"
    );
    d.apply(vec![json!(["set","picker",{"itemsAdd":[{"id":"b","label":"Updated"},{"id":"c","label":"Third","disabled":"busy"}],"itemsDel":["a"],"order":null}])]).unwrap();
    let after = d.snapshot();
    let next = after.nodes[&n].content.picker.as_ref().unwrap();
    assert_eq!(
        &*next.order,
        &[PickerEntry::Item("b".into()), PickerEntry::Item("c".into())]
    );
    assert_eq!(next.items["b"].label, "Updated");
    assert_eq!(picker.items["b"].label, "Second");
    assert!(!next.items.contains_key("a"));
    assert!(
        d.event(n, &TreeInput::Activate { item: "c".into() }, &[])
            .is_err()
    );
    d.apply(vec![json!(["set","picker",{"items":[{"id":"d","label":"New baseline"}],"itemsAdd":null,"itemsDel":null,"selected":null}])]).unwrap();
    assert!(
        d.event(n, &TreeInput::Activate { item: "b".into() }, &[])
            .is_err()
    );
    assert_eq!(
        d.event(n, &TreeInput::Activate { item: "d".into() }, &[])
            .unwrap()["ev"],
        "activate"
    );
}

#[test]
fn rejects_invalid_structure_instead_of_publishing_partial_frames() {
    for bad in [
        json!(["move", "a", "child", null]),
        json!(["move", "a", "surface-a", "child"]),
        json!(["del", "surface-a"]),
        json!(["del", "absent"]),
        json!(["set", "a", []]),
        json!(["focus", "missing"]),
        json!(["focus"]),
        json!(["move", "child", "missing", null]),
        json!(["add","a","surface-a",null,{"id":"a","k":"text"}]),
        json!(["add","new","surface-a",null,{"id":"different","k":"text"}]),
        json!(["text", "a", "append", "invalid kind"]),
        json!(["add","new","surface-a",null,{"id":"new","k":"row","c":[{"id":"child","k":"text"}]}]),
    ] {
        let mut d = doc();
        d.apply(vec![add(
            "surface-a",
            json!({"id":"a","k":"row","c":[{"id":"child","k":"text"}]}),
        )])
        .unwrap();
        assert!(
            d.apply(vec![json!(["set","child",{"text":"prefix"}]), bad.clone()])
                .is_err(),
            "{bad}"
        );
    }
}

#[test]
fn activity_and_gestures_follow_visible_controls_not_text() {
    let mut d = doc();
    d.apply(vec![add("surface-a",json!({"id":"dock","k":"col","c":[
        {"id":"editor","k":"col","p":{"role":"omp.editor"},"c":[{"id":"draft","k":"editor","p":{"text":"omp.working"}}]},
        {"id":"work","k":"row","p":{"role":"omp.working","hidden":true}}]}))]).unwrap();
    assert_eq!(d.activity(), Some(AgentState::WaitingForInput));
    d.apply(vec![json!(["set","work",{"hidden":null}])])
        .unwrap();
    assert_eq!(d.activity(), Some(AgentState::Working));
    d.apply(vec![add(
        "dock",
        json!({"id":"ask","k":"col","p":{"role":"omp.ask.card"}}),
    )])
    .unwrap();
    assert_eq!(d.activity(), Some(AgentState::WaitingForInput));
    d.apply(vec![json!(["set","dock",{"hidden":true}])])
        .unwrap();
    assert_eq!(d.activity(), None);
    let field = id(&d, "draft");
    assert!(d.event(field, &TreeInput::Focus, &[]).is_err());
    d.apply(vec![
        json!(["set","dock",{"hidden":null}]),
        json!(["suspend"]),
    ])
    .unwrap();
    assert!(d.suspended());
    assert!(d.event(field, &TreeInput::Focus, &[]).is_err());
    d.apply(vec![json!(["resume"])]).unwrap();
    assert_eq!(
        d.event(field, &TreeInput::Focus, &[]).unwrap()["id"],
        "draft"
    );
}

#[test]
fn moving_a_subtree_cannot_bypass_the_nesting_limit() {
    let mut d = doc();
    let mut ops = vec![add(
        "surface-a",
        json!({"id":"branch","k":"col","c":[{"id":"leaf","k":"text"}]}),
    )];
    let mut parent = "surface-a".to_owned();
    for n in 0..MAX_DEPTH - 1 {
        let next = format!("depth-{n}");
        ops.push(add(&parent, json!({"id":next,"k":"col"})));
        parent = next;
    }
    d.apply(ops).unwrap();
    assert!(
        d.apply(vec![json!(["move", "branch", parent, null])])
            .is_err()
    );
}
