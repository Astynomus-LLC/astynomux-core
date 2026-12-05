//! Renderer-facing surface model. Node handles are opaque and scoped to one tree;
//! catalogue keys identify application choices, not protocol nodes.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiTree {
    pub id: u64,
    pub mode: String,
    pub title: Option<String>,
    pub role: Option<String>,
    pub root: u64,
    pub focus: Option<u64>,
    pub suspended: bool,
    #[serde(deserialize_with = "decode_nodes")]
    pub nodes: BTreeMap<u64, Arc<UiNode>>,
}

/// Install the changed nodes, erase the removed handles, and replace focus and
/// suspension. Viewport hints belong to the frame, not the retained snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TreePatch {
    pub id: u64,
    #[serde(deserialize_with = "decode_nodes")]
    pub upsert: BTreeMap<u64, Arc<UiNode>>,
    pub remove: Vec<u64>,
    pub focus: Option<u64>,
    pub suspended: bool,
    pub hints: Vec<ViewportHint>,
}

// In an internally tagged reply serde buffers the JSON object first. Its
// replay deserializer no longer performs serde_json's numeric-key coercion.
// Parse the decimal key at the boundary, directly into the final map.
fn decode_nodes<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<u64, Arc<UiNode>>, D::Error> {
    use serde::de::{DeserializeSeed, Error, MapAccess, Visitor};
    use std::fmt;

    struct Key;
    impl<'de> DeserializeSeed<'de> for Key {
        type Value = u64;
        fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<u64, D::Error> {
            d.deserialize_str(self)
        }
    }
    impl Visitor<'_> for Key {
        type Value = u64;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a decimal node handle")
        }
        fn visit_str<E: Error>(self, s: &str) -> Result<u64, E> {
            s.parse().map_err(E::custom)
        }
    }
    struct Nodes;
    impl<'de> Visitor<'de> for Nodes {
        type Value = BTreeMap<u64, Arc<UiNode>>;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("nodes keyed by decimal handle")
        }
        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut nodes = BTreeMap::new();
            while let Some(id) = map.next_key_seed(Key)? {
                let node: Arc<UiNode> = map.next_value()?;
                if node.id != id || nodes.insert(id, node).is_some() {
                    return Err(M::Error::custom("inconsistent node handle"));
                }
            }
            Ok(nodes)
        }
    }
    d.deserialize_map(Nodes)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ViewportHint {
    Reveal { node: u64, position: String },
    Scroll { node: u64, direction: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TreeInput {
    Click,
    Select {
        item: String,
    },
    Activate {
        item: String,
    },
    /// `[from,to)` in the old text; cursor in the resulting text. All four
    /// offsets/counts are UTF-16 code units. A length mismatch is a stale edit.
    Edit {
        from: usize,
        to: usize,
        text: String,
        cursor: usize,
        len: usize,
    },
    Focus,
    Send {
        text: String,
    },
    Undo,
    /// A named, enabled action on a picker, or one of its typed choice controls.
    PickerAction {
        action: String,
        value: Option<String>,
    },
}

// Keep optional presentation fields sparse on the socket (including booleans:
// an absent hint is not necessarily the same as one explicitly set to false).
macro_rules! optional_fields {
    ($(#[$attr:meta])* $name:ident { $($field:ident: $ty:ty),* $(,)? }) => {
        $(#[$attr])*
        #[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
        pub struct $name { $(#[serde(skip_serializing_if = "Option::is_none")] pub $field: Option<$ty>,)* }
    };
}

optional_fields!(Layout {
    gap: String,
    align: String,
    justify: String,
    grow: f64,
    shrink: f64,
    basis: Extent,
    min_width: Extent,
    min_height: Extent,
    max_width: Extent,
    max_height: Extent,
    wrap: Wrap,
    truncate: String,
    size: String,
    lines: u64,
    folded: bool,
    modal: bool,
});

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Extent {
    Named(String),
    Fraction(f64),
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Wrap {
    Mode(String),
    Enabled(bool),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Span {
    pub text: String,
    #[serde(flatten)]
    pub format: SpanStyle,
}
optional_fields!(SpanStyle {
    style: String,
    color: String,
    effect: String,
    link: String,
    from: usize,
    to: usize
});

optional_fields!(EditorState {
    cursor: usize, anchor: usize, placeholder: String, prompt: String, ghost: String,
    mode: String, language: String, read_only: bool, sendable: bool, typeahead: bool,
    max_lines: u64, decorations: Vec<Decoration>,
});
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Decoration {
    pub from: usize,
    pub to: usize,
    pub style: String,
    #[serde(default)]
    pub atom: bool,
}

optional_fields!(
/// Named presentation data shared by content, controls and visual indicators.
Presentation {
    purpose: UiPurpose, role: String, title: String, label: String, text: String, spans: Vec<Span>,
    label_spans: Vec<Span>, marks: Vec<Span>, tone: String, accessible_name: String,
    icon: String, keys: Vec<String>, status: String, detail: String, note: String,
    target: String, path: String, language: String, link: String, variant: String,
    meter: f64, age_ms: u64, duration_ms: u64, unit: String, style: String,
    collapsed: bool, collapsible: bool, streaming: bool, selected_child: u64, heading_child: u64,
    region: Region, hidden: bool, disabled: bool, click: String,
    rows: Vec<Vec<String>>, table: TableState, choices: Vec<Choice>, active: String,
    layout: Box<Layout>, editor: Box<EditorState>, picker: Box<PickerState>,
});

/// Portable roles for distinguishing important controls without matching a
/// producer's styling role or inferring behavior from displayed text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiPurpose {
    Composer,
    ModelChip,
    EffortChip,
    Submit,
    Interrupt,
    Working,
    Question,
    Approval,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableState {
    pub columns: Vec<Choice>,
    pub rows: Vec<TableRow>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableRow {
    pub id: String,
    pub cells: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Region {
    Main,
    Dock,
    Layer,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UiNode {
    pub id: u64,
    pub kind: UiKind,
    pub children: Vec<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settled: bool,
    #[serde(flatten)]
    pub content: Presentation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiKind {
    Document,
    Column,
    Row,
    Card,
    Section,
    Divider,
    Spacer,
    Text,
    Markdown,
    Code,
    Diff,
    TerminalText,
    Math,
    Image,
    Media,
    Web,
    Attachment,
    Facts,
    Table,
    Outline,
    Json,
    Badge,
    Keys,
    Icon,
    Spinner,
    Shimmer,
    Elapsed,
    Progress,
    Rate,
    List,
    Item,
    Tabs,
    Editor,
    Input,
    Button,
    ButtonGroup,
    Menu,
    EditableDocument,
    Status,
    Segment,
    Overlay,
    Toast,
    Rows,
    Picker,
    Preferences,
    Tool,
    Checklist,
    Agent,
    Chart,
    Meter,
    Effort,
    Shell,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
    #[serde(flatten)]
    pub info: ChoiceInfo,
}
optional_fields!(ChoiceInfo {
    spans: Vec<Span>, detail: String, disabled: bool, reason: String,
    icon: String, tone: String, role: String, title: String, count: u64, group: String,
    keys: Vec<String>, on: bool, facts: BTreeMap<String,String>, badges: Vec<String>,
});

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PickerEntry {
    Item(String),
    Group {
        group: String,
        label: String,
        count: Option<u64>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PickerState {
    pub items: Arc<BTreeMap<String, Arc<Choice>>>,
    /// Visible entries after filtering (including group headers), not the catalogue.
    pub order: Arc<Vec<PickerEntry>>,
    pub selected: Option<String>,
    pub current: Vec<String>,
    #[serde(flatten)]
    pub chrome: PickerChrome,
}
optional_fields!(PickerChrome {
    query: String, cursor: usize, placeholder: String, total: u64, noun: String,
    subtitle: String, empty: String, state: String, message: String, layout: String,
    search: String, preview: String, scope: String, scopes: Vec<Choice>, tab: String,
    anchor: String, density: String, flow: String, scope_style: String, completion: String,
    tabs: Vec<Choice>, actions: Vec<Choice>, level: PickerLevel, columns: Vec<Choice>,
    hits: BTreeMap<String, Vec<[usize; 2]>>, focus: String, window: PickerWindow,
});
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PickerWindow {
    pub at: usize,
    pub size: usize,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PickerLevel {
    pub label: String,
    pub value: String,
    pub steps: Vec<Choice>,
    pub detail: Option<String>,
    pub disabled: bool,
}
