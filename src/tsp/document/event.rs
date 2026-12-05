use super::*;
use serde_json::json;

impl Document {
    fn actionable(&self, mut node: u64) -> Result<()> {
        ensure!(!self.suspended, "surface is suspended");
        loop {
            let r = self.records.get(&node).context("unknown or expired node")?;
            ensure!(
                r.view.content.hidden != Some(true) && r.view.content.disabled != Some(true),
                "node is hidden or disabled"
            );
            let Some(parent) = r.parent else {
                return Ok(());
            };
            node = parent;
        }
    }

    pub(crate) fn event(&self, node: u64, input: &TreeInput, features: &[String]) -> Result<Value> {
        self.actionable(node)?;
        let r = &self.records[&node];
        let n = &r.view;
        let p = &n.content;
        let accepts = |f: &str| features.iter().any(|s| s == f);
        let field = || -> Result<&EditorState> {
            let e = p.editor.as_ref().context("target is not an editor")?;
            ensure!(
                e.read_only != Some(true) && e.typeahead != Some(true),
                "editor is not accepting changes"
            );
            Ok(e)
        };
        let mut v = match input {
            TreeInput::Click => {
                let act = p.click.as_deref().context("no click action advertised")?;
                ensure!(!act.is_empty(), "empty click action");
                // These are host-side gestures, not names to bubble to omp.
                ensure!(
                    !matches!(act, "open" | "copy" | "zoom" | "annotate"),
                    "action is local to the renderer"
                );
                if act == "toggle" && p.collapsible == Some(true) {
                    json!({"ev":"toggle", "collapsed":!p.collapsed.unwrap_or(false)})
                } else {
                    json!({"ev":"action", "act":act})
                }
            }
            TreeInput::Select { item } | TreeInput::Activate { item } => {
                let select = matches!(input, TreeInput::Select { .. });
                let choice = match n.kind {
                    UiKind::Picker => {
                        let picker = p.picker.as_ref().unwrap();
                        ensure!(
                            picker
                                .order
                                .iter()
                                .any(|e| matches!(e,PickerEntry::Item(id) if id == item)),
                            "item is not visible"
                        );
                        let it = picker.items.get(item).context("item no longer exists")?;
                        ensure!(it.info.disabled != Some(true), "item is disabled");
                        item.as_str()
                    }
                    UiKind::List => {
                        // For child-backed lists, clients name the normalized child
                        // handle (decimal), not omp's private reconciliation path.
                        let child = item.parse::<u64>().context("expected list child handle")?;
                        self.actionable(child)?;
                        let choice = &self.records[&child];
                        ensure!(
                            choice.parent == Some(node) && choice.view.kind == UiKind::Item,
                            "not a list item"
                        );
                        choice.wire.as_ref()
                    }
                    UiKind::Tabs | UiKind::Chart => {
                        ensure!(
                            n.kind != UiKind::Chart || select,
                            "chart supports selection only"
                        );
                        ensure!(
                            p.choices
                                .as_deref()
                                .unwrap_or_default()
                                .iter()
                                .any(|c| c.id == *item && c.info.disabled != Some(true)),
                            "unknown or disabled choice"
                        );
                        item.as_str()
                    }
                    _ => bail!("target does not accept selection"),
                };
                json!({"ev": if select {"select"} else {"activate"}, "item":choice})
            }
            TreeInput::Edit {
                from,
                to,
                text,
                cursor,
                len,
            } => {
                field()?;
                ensure!(accepts("edit"), "edit was not advertised");
                let old = p.text.as_deref().unwrap_or("");
                ensure!(
                    text.len() <= MAX_CONTENT && *len == old.encode_utf16().count() && from <= to,
                    "invalid or stale edit"
                );
                let a = byte_at(old, *from)?;
                let b = a + byte_at(&old[a..], to - from)?;
                let inserted = text.encode_utf16().count();
                if cursor < from {
                    byte_at(&old[..a], *cursor)?;
                } else if cursor - from <= inserted {
                    byte_at(text, cursor - from)?;
                } else {
                    byte_at(&old[b..], cursor - from - inserted)?;
                }
                json!({"ev":"edit","from":from,"to":to,"text":text,"cursor":cursor,"len":len})
            }
            TreeInput::Send { text } => {
                ensure!(
                    field()?.sendable == Some(true) && accepts("send"),
                    "editor does not accept send"
                );
                ensure!(
                    !text.trim().is_empty() && text.len() <= MAX_CONTENT,
                    "invalid prompt"
                );
                json!({"ev":"send","text":text})
            }
            TreeInput::Undo => {
                field()?;
                ensure!(accepts("undo"), "undo was not advertised");
                json!({"ev":"undo"})
            }
            TreeInput::Focus => {
                ensure!(
                    p.editor.is_some() || n.kind == UiKind::Preferences,
                    "target does not accept focus"
                );
                json!({"ev":"focus"})
            }
            TreeInput::PickerAction { action, value } => {
                let picker = &p.picker.as_ref().context("target is not a picker")?.chrome;
                let enabled = |choices: Option<&[Choice]>, id: &str| {
                    choices
                        .unwrap_or_default()
                        .iter()
                        .any(|c| c.id == id && c.info.disabled != Some(true))
                };
                let valid = match (action.as_str(), value.as_deref()) {
                    ("scope", Some(id)) => enabled(picker.scopes.as_deref(), id),
                    ("tab", Some(id)) => enabled(picker.tabs.as_deref(), id),
                    ("level", Some(id)) => picker
                        .level
                        .as_ref()
                        .is_some_and(|l| !l.disabled && enabled(Some(&l.steps), id)),
                    (id, None) => enabled(picker.actions.as_deref(), id),
                    _ => false,
                };
                ensure!(valid, "picker control is absent or disabled");
                let mut event = json!({"ev":"action","act":action});
                if let Some(value) = value {
                    event["value"] = json!(value);
                }
                event
            }
        };
        v["id"] = json!(r.wire);
        v["sf"] = json!(self.root_name);
        Ok(v)
    }
}
