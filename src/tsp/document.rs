//! A program's retained document. Frames either produce one complete normalized
//! delta or fail; the connection discards this document after a failed frame.
mod event;
mod normalize;
mod picker;
#[cfg(test)]
mod tests;

use super::ops::{Operation, TextChange, byte_at};
use crate::{agent::AgentState, surface::*};
use anyhow::{Context, Result, bail, ensure};
use picker::Catalogue;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

type Props = Map<String, Value>;
const ROOT: u64 = 1;
const MAX_NODES: usize = 32_768;
const MAX_DEPTH: usize = 64;
const MAX_OPS: usize = 32_768;
const MAX_ID: usize = 4096;
const MAX_CONTENT: usize = 16 * 1024 * 1024;
const MAX_ITEMS: usize = 32_768;

// Charge strings in UTF-8 and also charge containers and scalars so millions
// of empty values cannot bypass a byte-only budget. Applied before projection.
fn weight(v: &Value, depth: usize) -> Result<usize> {
    ensure!(depth <= MAX_DEPTH, "property nesting exceeds limit");
    let mut n = 32;
    match v {
        Value::String(s) => n += s.len(),
        Value::Array(a) => {
            for v in a {
                n += weight(v, depth + 1)?;
            }
        }
        Value::Object(o) => {
            for (k, v) in o {
                n += k.len() + weight(v, depth + 1)?;
            }
        }
        _ => (),
    }
    ensure!(n <= MAX_CONTENT, "property exceeds content limit");
    Ok(n)
}

fn object(v: Value) -> Result<Props> {
    match v {
        Value::Object(o) => Ok(o),
        _ => bail!("expected object"),
    }
}
fn array(v: Value) -> Result<Vec<Value>> {
    match v {
        Value::Array(a) => Ok(a),
        _ => bail!("expected array"),
    }
}
fn args<const N: usize>(v: Vec<Value>) -> Result<[Value; N]> {
    v.try_into()
        .map_err(|_| anyhow::anyhow!("wrong operation arity"))
}
fn string(v: &Value) -> Result<&str> {
    v.as_str().context("expected string")
}
fn offset(v: &Value) -> Result<usize> {
    Ok(v.as_u64().context("expected offset")?.try_into()?)
}
fn wire_name(v: &Value) -> Result<&str> {
    let s = string(v)?;
    ensure!(!s.is_empty() && s.len() <= MAX_ID, "invalid identifier");
    Ok(s)
}

#[derive(Debug)]
struct Record {
    wire: Arc<str>,
    parent: Option<u64>,
    props: Props,
    catalogue: Option<Box<Catalogue>>,
    view: Arc<UiNode>,
    charge: usize,
}
impl Record {
    fn new(id: u64, wire: Arc<str>, parent: Option<u64>, kind: UiKind) -> Self {
        Self {
            charge: wire.len(),
            wire,
            parent,
            props: Props::new(),
            catalogue: None,
            view: Arc::new(UiNode {
                id,
                kind,
                children: vec![],
                settled: false,
                content: Presentation::default(),
            }),
        }
    }
}

#[derive(Debug)]
pub(crate) struct Document {
    id: u64,
    root_name: Arc<str>,
    mode: String,
    title: Option<String>,
    role: Option<String>,
    next: u64,
    focus: Option<u64>,
    suspended: bool,
    used: usize,
    by_wire: HashMap<Arc<str>, u64>,
    records: BTreeMap<u64, Record>,
}

#[derive(Default)]
struct Changes {
    touched: BTreeSet<u64>,
    removed: Vec<u64>,
    hints: Vec<ViewportHint>,
}

impl Document {
    pub(crate) fn new(
        id: u64,
        wire_id: String,
        mode: String,
        title: Option<String>,
        role: Option<String>,
    ) -> Self {
        let root_name: Arc<str> = wire_id.into();
        let root = Record::new(ROOT, root_name.clone(), None, UiKind::Document);
        Self {
            id,
            used: root.charge,
            next: ROOT + 1,
            focus: None,
            suspended: false,
            records: BTreeMap::from([(ROOT, root)]),
            by_wire: HashMap::from([(root_name.clone(), ROOT)]),
            root_name,
            mode,
            title,
            role,
        }
    }
    pub(crate) fn snapshot(&self) -> UiTree {
        UiTree {
            id: self.id,
            root: ROOT,
            title: self.title.clone(),
            role: self.role.clone(),
            mode: self.mode.clone(),
            suspended: self.suspended,
            focus: self.focus,
            nodes: self
                .records
                .iter()
                .map(|(&id, r)| (id, r.view.clone()))
                .collect(),
        }
    }
    pub(crate) fn suspended(&self) -> bool {
        self.suspended
    }

    fn resolve(&self, v: &Value) -> Result<u64> {
        self.by_wire
            .get(wire_name(v)?)
            .copied()
            .context("unknown node")
    }
    fn before(&self, parent: u64, v: &Value) -> Result<Option<u64>> {
        if v.is_null() {
            return Ok(None);
        }
        let id = self.resolve(v)?;
        ensure!(
            self.records[&id].parent == Some(parent),
            "before is not a sibling"
        );
        Ok(Some(id))
    }
    fn insert_child(&mut self, parent: u64, id: u64, before: Option<u64>) {
        let kids = &mut Arc::make_mut(&mut self.records.get_mut(&parent).unwrap().view).children;
        if let Some(anchor) = before {
            let i = kids.iter().position(|s| *s == anchor).unwrap();
            kids.insert(i, id);
        } else {
            kids.push(id);
        }
    }
    fn detach(&mut self, id: u64) -> Result<u64> {
        let parent = self.records[&id]
            .parent
            .context("cannot move or remove the root")?;
        let kids = &mut Arc::make_mut(&mut self.records.get_mut(&parent).unwrap().view).children;
        kids.remove(kids.iter().position(|kid| *kid == id).unwrap());
        if kids.capacity() > 64 && kids.len() < kids.capacity() / 4 {
            kids.shrink_to_fit();
        }
        Ok(parent)
    }
    fn depth(&self, mut id: u64, exclude: Option<u64>) -> Result<usize> {
        let mut depth = 0;
        loop {
            ensure!(Some(id) != exclude, "move creates cycle");
            let Some(parent) = self.records[&id].parent else {
                return Ok(depth);
            };
            id = parent;
            depth += 1;
        }
    }
    fn check_depth(&self, id: u64, depth: usize) -> Result<()> {
        ensure!(depth <= MAX_DEPTH, "node nesting exceeds limit");
        for child in &self.records[&id].view.children {
            self.check_depth(*child, depth + 1)?;
        }
        Ok(())
    }
    fn add(
        &mut self,
        parent: u64,
        before: Option<u64>,
        desc: Value,
        depth: usize,
        c: &mut Changes,
    ) -> Result<()> {
        ensure!(
            depth <= MAX_DEPTH && self.records.len() < MAX_NODES,
            "node limit exceeded"
        );
        let mut desc = object(desc)?;
        let name = desc.remove("id").context("missing node id")?;
        let name: Arc<str> = wire_name(&name)?.into();
        ensure!(!self.by_wire.contains_key(&name), "duplicate node id");
        let kind = normalize::kind(string(desc.get("k").context("missing node kind")?)?)?;
        let id = self.next;
        self.next = id.checked_add(1).context("node handles exhausted")?;
        let record = Record::new(id, name.clone(), Some(parent), kind);
        self.used += record.charge;
        ensure!(self.used <= MAX_CONTENT, "document content limit exceeded");
        self.by_wire.insert(name, id);
        self.records.insert(id, record);
        self.insert_child(parent, id, before);
        c.touched.extend([parent, id]);
        if let Some(p) = desc.remove("p") {
            self.set(id, object(p)?)?;
        }
        if let Some(kids) = desc.remove("c") {
            for child in array(kids)? {
                self.add(id, None, child, depth + 1, c)?;
            }
        }
        Ok(())
    }
    fn remove(&mut self, id: u64, c: &mut Changes) {
        let record = self.records.remove(&id).unwrap();
        self.used -= record.charge;
        self.by_wire.remove(&record.wire);
        if self.focus == Some(id) {
            self.focus = None;
        }
        c.touched.remove(&id);
        c.removed.push(id);
        for child in &record.view.children {
            self.remove(*child, c);
        }
    }
    fn set(&mut self, id: u64, mut delta: Props) -> Result<()> {
        let r = self.records.get_mut(&id).unwrap();
        self.used -= r.charge;
        if r.view.kind == UiKind::Picker {
            let cat = r.catalogue.get_or_insert_with(Default::default);
            r.charge -= cat.charge;
            cat.update(&mut delta, MAX_CONTENT - self.used - r.charge)?;
            r.charge += cat.charge;
        }
        for (key, v) in delta {
            if let Some(old) = r.props.remove(&key) {
                r.charge -= key.len() + weight(&old, 0)?;
            }
            if !v.is_null() {
                r.charge += key.len() + weight(&v, 0)?;
                ensure!(
                    r.charge + self.used <= MAX_CONTENT,
                    "document content limit exceeded"
                );
                r.props.insert(key, v);
            }
        }
        self.used += r.charge;
        Ok(())
    }
    fn text(&mut self, id: u64, change: TextChange) -> Result<()> {
        let r = self.records.get_mut(&id).unwrap();
        use UiKind::*;
        ensure!(
            matches!(
                r.view.kind,
                Text | Markdown
                    | Code
                    | TerminalText
                    | Math
                    | Editor
                    | Input
                    | Shimmer
                    | EditableDocument
            ),
            "node has no primary text"
        );
        if !r.props.contains_key("text") {
            r.charge += 36;
            self.used += 36; // property name + scalar weight
            r.props.insert("text".into(), Value::String(String::new()));
        }
        let Value::String(text) = r.props.get_mut("text").unwrap() else {
            bail!("invalid primary text")
        };
        let (a, b, insert) = change.range(text)?;
        self.used = self.used - (b - a) + insert.len();
        ensure!(self.used <= MAX_CONTENT, "document content limit exceeded");
        r.charge = r.charge - (b - a) + insert.len();
        if a == 0 && b == text.len() {
            *text = insert;
        } else {
            text.replace_range(a..b, &insert);
        }
        // The content budget tracks live bytes. Don't leave a giant backing
        // allocation on every node after a sequence of shrinking splices.
        if text.capacity() > 1024 && text.len() < text.capacity() / 4 {
            text.shrink_to_fit();
        }
        Ok(())
    }
    pub(super) fn apply_frame(&mut self, ops: Vec<Operation>) -> Result<TreePatch> {
        ensure!(ops.len() <= MAX_OPS, "too many frame operations");
        let mut c = Changes::default();
        let start = self.next;
        for (i, op) in ops.into_iter().enumerate() {
            self.operation(op, &mut c)
                .with_context(|| format!("surface operation {i}"))?;
        }
        let mut upsert = BTreeMap::new();
        for id in c.touched {
            let content = normalize::project(self, id)?;
            let view = &mut self.records.get_mut(&id).unwrap().view;
            if let Some(view) = Arc::get_mut(view) {
                view.content = content;
            } else {
                // A snapshot/queued patch still owns the previous node. Do
                // not clone its potentially large payload only to overwrite it.
                *view = Arc::new(UiNode {
                    id,
                    kind: view.kind,
                    settled: view.settled,
                    children: view.children.clone(),
                    content,
                });
            }
            upsert.insert(id, view.clone());
        }
        // A node born and lost within a frame never existed for a subscriber.
        c.removed.retain(|id| *id < start);
        c.hints.retain(|h| match h {
            ViewportHint::Reveal { node, .. } | ViewportHint::Scroll { node, .. } => {
                self.records.contains_key(node)
            }
        });
        Ok(TreePatch {
            id: self.id,
            upsert,
            remove: c.removed,
            hints: c.hints,
            focus: self.focus,
            suspended: self.suspended,
        })
    }
    fn operation(&mut self, op: Operation, c: &mut Changes) -> Result<()> {
        let op = match op {
            Operation::Structural(args) => args,
            Operation::Text(node, change) => {
                let id = self.resolve(&node)?;
                self.text(id, change)?;
                c.touched.insert(id);
                return Ok(());
            }
        };
        match op
            .first()
            .and_then(Value::as_str)
            .context("missing operation name")?
        {
            "add" => {
                let [_, name, p, b, node] = args(op)?;
                ensure!(node.get("id") == Some(&name), "add id mismatch");
                let parent = self.resolve(&p)?;
                self.add(
                    parent,
                    self.before(parent, &b)?,
                    node,
                    self.depth(parent, None)? + 1,
                    c,
                )?;
            }
            "move" => {
                let [_, n, p, b] = args(op)?;
                let (id, parent) = (self.resolve(&n)?, self.resolve(&p)?);
                let before = self.before(parent, &b)?;
                ensure!(before != Some(id), "cannot move before self");
                let depth = self.depth(parent, Some(id))? + 1;
                self.check_depth(id, depth)?;
                let old = self.detach(id)?;
                self.insert_child(parent, id, before);
                self.records.get_mut(&id).unwrap().parent = Some(parent);
                c.touched.extend([old, parent, id]);
            }
            "del" => {
                let [_, n] = args(op)?;
                let id = self.resolve(&n)?;
                c.touched.insert(self.detach(id)?);
                self.remove(id, c);
            }
            "set" => {
                let [_, n, p] = args(op)?;
                let id = self.resolve(&n)?;
                self.set(id, object(p)?)?;
                c.touched.insert(id);
            }
            "settle" => {
                let [_, n] = args(op)?;
                let id = self.resolve(&n)?;
                Arc::make_mut(&mut self.records.get_mut(&id).unwrap().view).settled = true;
                c.touched.insert(id);
            }
            "focus" => {
                let [_, n] = args(op)?;
                self.focus = if n.is_null() {
                    None
                } else {
                    Some(self.resolve(&n)?)
                };
            }
            "reveal" | "scroll" => {
                let [verb, n, how] = args(op)?;
                let node = self.resolve(&n)?;
                let how = string(&how)?;
                c.hints.push(if verb == "reveal" {
                    ensure!(
                        matches!(how, "nearest" | "start" | "end"),
                        "unknown reveal position"
                    );
                    ViewportHint::Reveal {
                        node,
                        position: how.into(),
                    }
                } else {
                    ensure!(
                        matches!(
                            how,
                            "line-up" | "line-down" | "page-up" | "page-down" | "start" | "end"
                        ),
                        "unknown scroll direction"
                    );
                    ViewportHint::Scroll {
                        node,
                        direction: how.into(),
                    }
                });
            }
            "suspend" | "resume" => {
                let [verb] = args(op)?;
                self.suspended = verb == "suspend";
            }
            _ => bail!("unsupported surface operation"),
        }
        Ok(())
    }

    /// Never materialize the tree, read transcript/terminal text or mistake a
    /// highlighted picker choice for a committed model. The semantic chip's
    /// direct text child names the model; effort and icons are separate nodes.
    pub(super) fn model(&self) -> Option<&str> {
        fn find(doc: &Document, id: u64) -> Option<&str> {
            let n = &doc.records[&id].view;
            if n.settled || n.content.hidden == Some(true) || n.content.region == Some(Region::Main)
            {
                return None;
            }
            if n.content.purpose == Some(UiPurpose::ModelChip) {
                let mut labels = n
                    .children
                    .iter()
                    .map(|id| &doc.records[id].view)
                    .filter(|v| {
                        v.kind == UiKind::Text
                            && v.content.hidden != Some(true)
                            && v.content.purpose != Some(UiPurpose::EffortChip)
                    })
                    .filter_map(|v| v.content.text.as_deref().filter(|s| !s.is_empty()));
                let label = labels.next()?;
                return labels.next().is_none().then_some(label);
            }
            n.children.iter().find_map(|id| find(doc, *id))
        }
        find(self, ROOT)
    }

    pub(crate) fn activity(&self) -> Option<AgentState> {
        if self.suspended {
            return None;
        }
        let mut working = false;
        let mut ready = false;
        // An old ask/tool in the transcript isn't a request for operator input.
        let mut stack = vec![(ROOT, false)];
        while let Some((id, in_composer)) = stack.pop() {
            let n = &self.records[&id].view;
            let p = &n.content;
            if n.settled
                || p.hidden == Some(true)
                || p.region == Some(Region::Main) && self.mode == "inline"
            {
                continue;
            }
            if matches!(p.purpose, Some(UiPurpose::Question | UiPurpose::Approval)) {
                return Some(AgentState::WaitingForInput);
            }
            if n.kind == UiKind::Picker && p.disabled != Some(true) {
                if self.focus == Some(id)
                    || p.layout.as_ref().is_some_and(|l| l.modal == Some(true))
                {
                    return Some(AgentState::WaitingForInput);
                }
                ready = true;
            }
            let composer = p.purpose == Some(UiPurpose::Composer);
            working |= p.purpose == Some(UiPurpose::Working)
                || composer && p.tone.as_deref() == Some("pending");
            ready |= in_composer && p.editor.as_ref().is_some_and(|e| e.read_only != Some(true));
            stack.extend(n.children.iter().map(|id| (*id, in_composer || composer)));
        }
        if working {
            Some(AgentState::Working)
        } else if ready {
            Some(AgentState::WaitingForInput)
        } else {
            None
        }
    }
}
