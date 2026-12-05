//! omp's Tern Surface Protocol ends here. A PTY generation owns its decoder,
//! surface stack and subscriber cut, even when no client is connected.

mod codec;
mod document;
mod ops;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use anyhow::{Result, anyhow, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::Terminal;
use crate::agent::AgentState;
use crate::protocol::TreeChange;
use crate::surface::{TreeInput, TreePatch, UiTree};
use codec::{Decoder, Framing, Part};
use document::Document;

// No blob cache, viewport scrolling, adoption or other optional Tern services.
const KINDS: &[&str] = &[
    "col", "row", "card", "section", "rule", "spacer", "text", "md", "code", "diff", "ansi",
    "math", "badge", "kbd", "icon", "spinner", "shimmer", "elapsed", "progress", "list", "item",
    "editor", "input", "status", "seg", "overlay", "toast", "rows", "picker", "effort", "kv",
    "table", "rate", "tabs", "button", "buttons", "tool", "meter",
];
const MAX_SURFACES: usize = 8;
const CAPACITY: usize = 256;

pub(crate) type Update = (u64, Arc<TreeChange>);
pub(crate) type Cut = (u64, Option<UiTree>, broadcast::Receiver<Update>);

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) enum Activity {
    #[default]
    Rows,
    Tree(Option<AgentState>),
}
pub(crate) type ActivityCut = (Activity, broadcast::Receiver<Activity>);

struct Surface {
    name: String,
    id: u64,
    document: Document,
    sequence: Option<u64>,
}

#[derive(Default)]
struct Peer {
    framing: Option<Framing>,
    features: Vec<String>,
    surfaces: Vec<Surface>,
    // Plain VT painting can resume without an x (e.g. a shell after a crash).
    // Keep the materialization: the next valid patch may resume the same UI.
    painting_rows: bool,
}

impl Peer {
    fn visible(&self) -> Option<&Surface> {
        if self.painting_rows {
            return None;
        }
        self.surfaces
            .iter()
            .rev()
            .find(|s| s.sequence.is_some())
            .filter(|s| !s.document.suspended())
    }
}

#[derive(Default)]
struct Feed {
    shown: Option<u64>,
    revision: u64,
    changes: Option<broadcast::Sender<Update>>,
    activity: Activity,
    observations: Option<broadcast::Sender<Activity>>,
}

impl Feed {
    fn publish(&mut self, change: impl FnOnce() -> TreeChange) {
        self.revision += 1;
        if let Some(tx) = &self.changes
            && tx.receiver_count() != 0
        {
            let _ = tx.send((self.revision, Arc::new(change())));
        }
    }

    fn update(&mut self, visible: Option<&Surface>, patch: Option<(u64, TreePatch)>) {
        let id = visible.map(|s| s.id);
        if id != self.shown {
            self.shown = id;
            self.publish(|| match visible {
                Some(s) => TreeChange::Show {
                    tree: s.document.snapshot(),
                },
                None => TreeChange::Rows,
            });
        } else if let Some((id, patch)) = patch
            && self.shown == Some(id)
        {
            self.publish(|| TreeChange::Patch { patch });
        } else {
            return;
        }
        let activity = visible.map_or(Activity::Rows, |s| Activity::Tree(s.document.activity()));
        if activity != self.activity {
            self.activity = activity;
            if let Some(tx) = &self.observations {
                let _ = tx.send(activity);
            }
        }
    }
}

#[derive(Default)]
struct Ingress {
    decoder: Decoder,
    peer: Peer,
    stopped: bool,
}

/// Absent ingress means ordinary VT, not a different type of pane. A read-only
/// tree subscription is legal there too and never turns on negotiation.
#[derive(Default)]
pub(crate) struct Lane {
    ingress: Option<Box<Ingress>>,
    feed: Feed,
}

impl Lane {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            ingress: enabled.then(Box::default),
            ..Self::default()
        }
    }

    /// True when VT consumed bytes; a pure tree frame need not publish a grid
    /// redraw or checkpoint an unchanged screen. Replies share the VT FIFO.
    pub(crate) fn feed(&mut self, bytes: &[u8], term: &mut Terminal) -> bool {
        let Some(ingress) = self.ingress.as_deref_mut() else {
            term.feed(bytes);
            return true;
        };
        let Ingress {
            decoder,
            peer,
            stopped,
        } = ingress;
        let mut vt = false;
        decoder.feed(bytes, |part| match part {
            Part::Bytes(data) => {
                vt = true;
                term.feed(data);
                if term.take_printed() && self.feed.shown.is_some() {
                    peer.painting_rows = true;
                    self.feed.update(None, None);
                }
            }
            Part::Message {
                framing,
                verb,
                body,
            } if !*stopped => {
                peer.message(framing, verb, &body, term, &mut self.feed);
            }
            Part::Lost if !*stopped => peer.lost(term, &mut self.feed),
            _ => (),
        });
        vt
    }

    pub(crate) fn cut(&mut self) -> Cut {
        let rx = self
            .feed
            .changes
            .get_or_insert_with(|| broadcast::channel(CAPACITY).0)
            .subscribe();
        let tree = self
            .ingress
            .as_ref()
            .and_then(|i| i.peer.visible())
            .map(|s| s.document.snapshot());
        (self.feed.revision, tree, rx)
    }

    pub(crate) fn model(&self) -> Option<&str> {
        self.ingress.as_ref()?.peer.visible()?.document.model()
    }

    pub(crate) fn activity_cut(&mut self) -> Option<ActivityCut> {
        self.ingress.as_ref()?;
        let rx = self
            .feed
            .observations
            .get_or_insert_with(|| broadcast::channel(CAPACITY).0)
            .subscribe();
        Some((self.feed.activity, rx))
    }

    pub(crate) fn rows(&self) -> bool {
        self.feed.shown.is_none()
    }

    pub(crate) fn input(&self, tree: u64, node: u64, input: &TreeInput) -> Result<Vec<u8>> {
        let peer = &self
            .ingress
            .as_ref()
            .ok_or_else(|| anyhow!("not a native UI pane"))?
            .peer;
        let s = peer
            .visible()
            .filter(|s| s.id == tree && peer.surfaces.last().is_some_and(|top| top.id == tree))
            .ok_or_else(|| anyhow!("tree is not the active surface"))?;
        let event = s.document.event(node, input, &peer.features)?;
        Ok(peer
            .framing
            .expect("negotiated surface")
            .encode(b'e', &event))
    }

    pub(crate) fn resize(&self, cols: u16) -> Option<Vec<u8>> {
        let peer = &self.ingress.as_ref()?.peer;
        if peer.surfaces.is_empty() {
            return None;
        }
        Some(
            peer.framing?
                .encode(b'e', &json!({"ev":"resize", "cols":cols})),
        )
    }

    pub(crate) fn stop(&mut self) {
        if let Some(ingress) = self.ingress.as_deref_mut() {
            ingress.stopped = true;
            ingress.peer = Peer::default();
            ingress.decoder = Decoder::default();
            self.feed.update(None, None);
        }
    }
}

#[derive(Deserialize)]
struct Hello {
    q: String,
    v: Vec<u64>,
    app: String,
    #[serde(default)]
    features: Vec<String>,
}

#[derive(Deserialize)]
struct Open {
    id: String,
    mode: String,
    title: Option<String>,
    role: Option<String>,
}

#[derive(Deserialize)]
struct Frame {
    sf: String,
    s: u64,
    ops: Vec<ops::Operation>,
}

#[derive(Deserialize)]
struct Close {
    id: String,
}

fn reply(term: &Terminal, framing: Framing, verb: u8, json: &Value) {
    term.queue_reply(&framing.encode(verb, json));
}

impl Peer {
    fn message(
        &mut self,
        framing: Framing,
        verb: u8,
        body: &[u8],
        term: &Terminal,
        feed: &mut Feed,
    ) {
        if verb == b'q' {
            // No name detection by argv, TERM_PROGRAM spoofing or probing stdin.
            // Only a real v1 hello from the supported program earns a reply.
            if let Ok(h) = serde_json::from_slice::<Hello>(body)
                && h.q == "hello"
            {
                self.surfaces.clear();
                self.framing = None;
                feed.update(None, None);
                if h.app == "omp" && h.v.contains(&1) {
                    self.features = h
                        .features
                        .into_iter()
                        .filter(|s| matches!(s.as_str(), "edit" | "undo" | "send"))
                        .take(3)
                        .collect();
                    // pi-tui accepts this alternate input envelope through ConPTY.
                    let framing = if cfg!(windows) { Framing::Osc } else { framing };
                    self.framing = Some(framing);
                    reply(
                        term,
                        framing,
                        b'r',
                        &json!({"r":"hello","v":1,"term":"astynomux",
                        "kinds":KINDS,"features":[],"apc":16384,"credits":2,"cols":term.size().cols()}),
                    );
                }
            }
            return;
        }
        let Some(framing) = self.framing else {
            return;
        };
        match verb {
            b'o' => {
                let Ok(o) = serde_json::from_slice::<Open>(body) else {
                    self.lost(term, feed);
                    return;
                };
                if o.id.is_empty()
                    || o.id.len() > 1024
                    || !matches!(o.mode.as_str(), "inline" | "screen")
                {
                    return;
                }
                self.surfaces.retain(|s| s.name != o.id);
                if self.surfaces.len() >= MAX_SURFACES {
                    self.lost(term, feed);
                    return;
                }
                let Ok(id) = crate::action_key() else {
                    self.lost(term, feed);
                    return;
                };
                let document = Document::new(id, o.id.clone(), o.mode, o.title, o.role);
                self.surfaces.push(Surface {
                    name: o.id,
                    id,
                    document,
                    sequence: None,
                });
                feed.update(self.visible(), None);
            }
            b'f' => {
                let Ok(frame) = serde_json::from_slice::<Frame>(body) else {
                    self.lost(term, feed);
                    return;
                };
                let Some(i) = self.surfaces.iter().position(|s| s.name == frame.sf) else {
                    self.unknown(term, framing, &frame.sf, frame.s);
                    return;
                };
                let s = &mut self.surfaces[i];
                if s.sequence.is_none_or(|last| frame.s > last) {
                    let patch = (|| {
                        ensure!(
                            frame.s > 0 && s.sequence.is_none_or(|last| frame.s == last + 1),
                            "frame sequence gap"
                        );
                        s.document.apply_frame(frame.ops)
                    })();
                    match patch {
                        Ok(patch) => {
                            s.sequence = Some(frame.s);
                            let id = s.id;
                            if i + 1 == self.surfaces.len() {
                                self.painting_rows = false;
                            }
                            feed.update(self.visible(), Some((id, patch)));
                        }
                        Err(_) => {
                            // Never publish or acknowledge a partial edit. omp recognizes
                            // this exact error and reopens with a complete new description.
                            self.surfaces.remove(i);
                            feed.update(self.visible(), None);
                            self.unknown(term, framing, &frame.sf, frame.s);
                            return;
                        }
                    }
                }
                reply(
                    term,
                    framing,
                    b'e',
                    &json!({"ev":"ack","sf":frame.sf,"s":frame.s}),
                );
            }
            b'x' => {
                if let Ok(x) = serde_json::from_slice::<Close>(body) {
                    self.surfaces.retain(|s| s.name != x.id);
                    feed.update(self.visible(), None);
                } else {
                    self.lost(term, feed);
                }
            }
            _ => (),
        }
    }

    fn unknown(&self, term: &Terminal, framing: Framing, name: &str, sequence: u64) {
        if name.len() <= 1024 {
            reply(
                term,
                framing,
                b'e',
                &json!({"ev":"error", "sf":name, "s":sequence, "msg":format!("unknown surface {name}")}),
            );
        }
    }

    fn lost(&mut self, term: &Terminal, feed: &mut Feed) {
        if let Some(framing) = self.framing
            && !self.surfaces.is_empty()
        {
            let ids: Vec<_> = self.surfaces.drain(..).map(|s| s.name).collect();
            feed.update(None, None);
            reply(term, framing, b'e', &json!({"ev":"gone","ids":ids}));
        }
    }
}
