use super::*;

pub(super) fn kind(name: &str) -> Result<UiKind> {
    use UiKind::*;
    Ok(match name {
        "col" => Column,
        "row" => Row,
        "card" => Card,
        "section" => Section,
        "rule" => Divider,
        "spacer" => Spacer,
        "text" => Text,
        "md" => Markdown,
        "code" => Code,
        "diff" => Diff,
        "ansi" => TerminalText,
        "math" => Math,
        "image" => Image,
        "media" => Media,
        "web" => Web,
        "attachment" => Attachment,
        "kv" => Facts,
        "table" => Table,
        "tree" => Outline,
        "json" => Json,
        "badge" => Badge,
        "kbd" => Keys,
        "icon" => Icon,
        "spinner" => Spinner,
        "shimmer" => Shimmer,
        "elapsed" => Elapsed,
        "progress" => Progress,
        "rate" => Rate,
        "list" => List,
        "item" => Item,
        "tabs" => Tabs,
        "editor" => Editor,
        "input" => Input,
        "button" => Button,
        "buttons" => ButtonGroup,
        "menu" => Menu,
        "doc" => EditableDocument,
        "status" => Status,
        "seg" => Segment,
        "overlay" => Overlay,
        "toast" => Toast,
        "rows" => Rows,
        "picker" => Picker,
        "prefs" => Preferences,
        "tool" => Tool,
        "checklist" => Checklist,
        "agent" => Agent,
        "chart" => Chart,
        "meter" => Meter,
        "effort" => Effort,
        "shell" => Shell,
        _ => bail!("unknown node kind"),
    })
}
pub(super) fn plain(p: &Props, k: &str) -> Option<String> {
    p.get(k)?.as_str().map(str::to_owned)
}
pub(super) fn disabled(v: Option<&Value>) -> Result<Option<bool>> {
    v.map(|v| {
        if v.is_string() {
            Ok(true)
        } else {
            v.as_bool().context("invalid disabled state")
        }
    })
    .transpose()
}
pub(super) fn strings(p: &Props, k: &str) -> Result<Option<Vec<String>>> {
    p.get(k)
        .map(|v| {
            v.as_array()
                .context("expected string array")?
                .iter()
                .map(|v| Ok(string(v)?.to_owned()))
                .collect()
        })
        .transpose()
}
fn spans(v: &Value) -> Result<Vec<Span>> {
    v.as_array()
        .context("expected styled spans")?
        .iter()
        .map(|s| {
            let p = s.as_object().context("invalid styled span")?;
            Ok(Span {
                text: plain(p, "t").context("missing span text")?,
                format: SpanStyle {
                    style: plain(p, "s"),
                    color: plain(p, "fg"),
                    effect: plain(p, "fx"),
                    link: plain(p, "href"),
                    from: p.get("from").map(offset).transpose()?,
                    to: p.get("to").map(offset).transpose()?,
                },
            })
        })
        .collect()
}
fn concat(s: &[Span]) -> String {
    s.iter().map(|v| v.text.as_str()).collect()
}
pub(super) fn rich(v: &Value) -> Result<(String, Option<Vec<Span>>)> {
    if let Some(s) = v.as_str() {
        return Ok((s.to_owned(), None));
    }
    let s = spans(v)?;
    Ok((concat(&s), Some(s)))
}
pub(super) fn text(p: &Props, k: &str) -> Result<Option<String>> {
    p.get(k).map(|v| rich(v).map(|s| s.0)).transpose()
}
fn layout(p: &Props) -> Result<Option<Layout>> {
    fn extent(v: Option<&Value>) -> Option<Extent> {
        match v? {
            Value::String(s) => Some(Extent::Named(s.clone())),
            v => v.as_f64().map(Extent::Fraction),
        }
    }
    let dim = |k: &str, d: &str| extent(p.get(k)?.get(d));
    let l = Layout {
        gap: plain(p, "gap"),
        align: plain(p, "align"),
        justify: plain(p, "justify"),
        grow: p.get("grow").and_then(Value::as_f64),
        shrink: p.get("shrink").and_then(Value::as_f64),
        basis: extent(p.get("basis")),
        min_width: dim("min", "w"),
        min_height: dim("min", "h"),
        max_width: dim("max", "w"),
        max_height: dim("max", "h"),
        wrap: p
            .get("wrap")
            .map(|v| serde::Deserialize::deserialize(v))
            .transpose()?,
        truncate: plain(p, "truncate"),
        size: plain(p, "size"),
        lines: p.get("lines").and_then(Value::as_u64),
        folded: p.get("folded").and_then(Value::as_bool),
        modal: p.get("modal").and_then(Value::as_bool),
    };
    Ok((l != Layout::default()).then_some(l))
}
fn editor(p: &Props, source: &str) -> Result<EditorState> {
    let cursor = p.get("cursor").map(offset).transpose()?;
    let anchor = p.get("anchor").map(offset).transpose()?;
    for pos in [cursor, anchor].into_iter().flatten() {
        byte_at(source, pos)?;
    }
    let decorations = p
        .get("decor")
        .map(|v| -> Result<Vec<Decoration>> {
            v.as_array()
                .context("invalid editor decorations")?
                .iter()
                .map(|v| {
                    let d = v.as_object().context("invalid editor decoration")?;
                    Ok(Decoration {
                        from: offset(d.get("from").context("missing range start")?)?,
                        to: offset(d.get("to").context("missing range end")?)?,
                        style: plain(d, "s").context("missing decoration style")?,
                        atom: d.get("atom").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect()
        })
        .transpose()?;
    Ok(EditorState {
        cursor,
        anchor,
        decorations,
        placeholder: text(p, "placeholder")?,
        prompt: text(p, "prompt")?,
        ghost: plain(p, "ghost"),
        mode: plain(p, "mode"),
        language: plain(p, "lang"),
        read_only: flag(p, "readonly")?,
        sendable: flag(p, "sendable")?,
        typeahead: flag(p, "typeahead")?,
        max_lines: p.get("maxLines").and_then(Value::as_u64),
    })
}
fn flag(p: &Props, key: &str) -> Result<Option<bool>> {
    p.get(key)
        .map(|v| v.as_bool().context("expected boolean"))
        .transpose()
}

pub(super) fn project(doc: &Document, id: u64) -> Result<Presentation> {
    use UiKind::*;
    let r = &doc.records[&id];
    let p = &r.props;
    let k = r.view.kind;
    let child = |key: &str| {
        let id = *doc.by_wire.get(p.get(key)?.as_str()?)?;
        (doc.records[&id].parent == Some(r.view.id)).then_some(id)
    };
    let heading_child = matches!(k, Card | Section).then(|| child("head")).flatten();
    let label = p
        .get("label")
        .or_else(|| p.get("head").filter(|_| heading_child.is_none()))
        .or_else(|| {
            if matches!(k, Attachment | Agent) {
                p.get("name")
            } else {
                None
            }
        })
        .or_else(|| {
            if matches!(k, Image | Media) {
                p.get("alt")
            } else {
                None
            }
        });
    let (label, label_spans) = match label {
        Some(v) => {
            let (s, runs) = rich(v)?;
            (Some(s), runs)
        }
        None => (None, None),
    };
    let runs = p.get("spans").map(spans).transpose()?;
    // On a transition from plain to styled text the reconciler sends both
    // the new spans and a primary-text replacement with the empty string.
    let primary = p.get("text").map(string).transpose()?;
    let mut source = match primary {
        None | Some("") if runs.is_some() => runs.as_deref().map(concat),
        plain => plain.map(str::to_owned),
    };
    let mut rows = None;
    let mut table = None;
    let mut choices = None;
    let mut active = None;
    match k {
        Rows => {
            rows =
                strings(p, "lines")?.map(|rows| rows.into_iter().map(|line| vec![line]).collect());
        }
        Facts => {
            if let Some(v) = p.get("items") {
                rows = Some(
                    v.as_array()
                        .context("invalid facts")?
                        .iter()
                        .map(|v| -> Result<_> {
                            Ok(vec![
                                rich(v.get("k").context("missing fact label")?)?.0,
                                rich(v.get("v").context("missing fact value")?)?.0,
                            ])
                        })
                        .collect::<Result<_>>()?,
                );
            }
        }
        Table => {
            // Preserve sparse rows rather than multiplying the number of
            // columns by the number of rows to fill in empty strings.
            let columns = picker::choices(p, "cols", "head")?.unwrap_or_default();
            let rows = p
                .get("rows")
                .map(|v| -> Result<Vec<TableRow>> {
                    v.as_array()
                        .context("invalid table rows")?
                        .iter()
                        .map(|v| {
                            let id = wire_name(v.get("id").context("missing table row identity")?)?
                                .into();
                            let cells = v
                                .get("cells")
                                .and_then(Value::as_object)
                                .context("missing table cells")?;
                            let cells = cells
                                .iter()
                                .map(|(col, v)| Ok((col.clone(), rich(v)?.0)))
                                .collect::<Result<_>>()?;
                            Ok(TableRow { id, cells })
                        })
                        .collect()
                })
                .transpose()?
                .unwrap_or_default();
            table = Some(TableState { columns, rows });
        }
        Diff if source.is_none() => {
            if let Some(hunks) = p.get("hunks") {
                let mut out = String::new();
                for h in hunks.as_array().context("invalid diff hunks")? {
                    use std::fmt::Write;
                    writeln!(
                        out,
                        "@@ -{} +{} @@",
                        offset(h.get("oldStart").context("missing old start")?)?,
                        offset(h.get("newStart").context("missing new start")?)?
                    )?;
                    for line in h
                        .get("lines")
                        .and_then(Value::as_array)
                        .context("missing hunk lines")?
                    {
                        writeln!(out, "{}", string(line)?)?;
                    }
                }
                source = Some(out);
            }
        }
        Tabs => {
            choices = picker::choices(p, "items", "label")?;
            active = plain(p, "active");
        }
        Json => {
            if let Some(value) = p.get("value") {
                source = Some(value.to_string());
            }
        }
        Chart => {
            if let Some(points) = p.get("points") {
                choices = Some(
                    points
                        .as_array()
                        .context("invalid chart points")?
                        .iter()
                        .filter(|v| v.get("id").is_some())
                        .map(|v| {
                            picker::choice(
                                v,
                                if v.get("label").is_some() {
                                    "label"
                                } else {
                                    "head"
                                },
                            )
                        })
                        .collect::<Result<_>>()?,
                );
                active = plain(p, "selected");
            }
        }
        _ => (),
    }
    let field = if matches!(k, Editor | Input) {
        Some(editor(p, source.get_or_insert_with(String::new))?)
    } else {
        None
    };
    let picker = if k == Picker {
        Some(match r.catalogue.as_deref() {
            Some(cat) => cat.project(p)?,
            None => Catalogue::default().project(p)?,
        })
    } else {
        None
    };
    let click = p
        .get("actions")
        .and_then(|a| a.get("click"))
        .map(|v| string(v).map(str::to_owned))
        .transpose()?
        .or_else(|| (k == Button).then(|| "click".into()));
    let region = if r.parent == Some(ROOT) {
        match r.wire.as_ref() {
            "main" => Some(Region::Main),
            "dock" => Some(Region::Dock),
            "layer" => Some(Region::Layer),
            _ => None,
        }
    } else {
        None
    };
    let title = text(p, "title")?;
    let selected_child = if k == List && p.contains_key("selected") {
        Some(child("selected").context("list selection is not a child")?)
    } else {
        None
    };
    let purpose = match p.get("role").and_then(Value::as_str) {
        Some(
            "omp.editor" | "omp.editor.bash" | "omp.editor.python" | "omp.editor.btw"
            | "omp.editor.btw-ask",
        ) if k == Column => Some(UiPurpose::Composer),
        Some("omp.composer.model") => Some(UiPurpose::ModelChip),
        Some("omp.composer.effort" | "omp.composer.model.effort") => Some(UiPurpose::EffortChip),
        Some("omp.composer.send") => Some(UiPurpose::Submit),
        Some("omp.working.stop" | "omp.composer.stop") => Some(UiPurpose::Interrupt),
        Some("omp.working") if k == Row => Some(UiPurpose::Working),
        Some("omp.ask.card") => Some(UiPurpose::Question),
        Some("omp.editor.ask.approval") => Some(UiPurpose::Approval),
        _ => None,
    };
    Ok(Presentation {
        purpose,
        role: plain(p, "role"),
        title,
        label,
        label_spans,
        text: source,
        spans: runs,
        marks: if k == Markdown {
            p.get("marks").map(spans).transpose()?
        } else {
            None
        },
        tone: plain(p, "tone"),
        accessible_name: plain(p, "aria"),
        icon: plain(p, "icon").or_else(|| (k == Icon).then(|| plain(p, "name")).flatten()),
        keys: strings(p, "keys")?,
        status: plain(p, "status").or_else(|| plain(p, "state")),
        detail: text(p, "detail")?.or_else(|| plain(p, "sub")),
        note: text(p, "note")?,
        target: if k == Tool { text(p, "target")? } else { None },
        path: plain(p, "path"),
        language: plain(p, "lang"),
        link: plain(p, "href"),
        variant: plain(p, "variant").or_else(|| plain(p, "mode")),
        meter: p.get("value").and_then(Value::as_f64),
        age_ms: p.get("age").and_then(Value::as_u64),
        duration_ms: p.get("took").or(p.get("stopped")).and_then(Value::as_u64),
        unit: plain(p, "unit"),
        style: plain(p, "style").or_else(|| if k == Effort { plain(p, "level") } else { None }),
        collapsed: flag(p, "collapsed")?,
        collapsible: flag(p, "collapsible")?,
        streaming: flag(p, "stream")?,
        selected_child,
        heading_child,
        region,
        hidden: flag(p, "hidden")?,
        disabled: if p.get("busy") == Some(&Value::Bool(true)) {
            Some(true)
        } else {
            disabled(p.get("disabled"))?
        },
        click,
        rows,
        table,
        choices,
        active,
        layout: layout(p)?.map(Box::new),
        editor: field.map(Box::new),
        picker: picker.map(Box::new),
    })
}
