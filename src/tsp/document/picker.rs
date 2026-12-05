use super::normalize::{disabled, plain, rich, strings, text};
use super::*;

#[derive(Default, Debug)]
pub(super) struct Catalogue {
    items: Arc<BTreeMap<String, Arc<Choice>>>,
    order: Arc<Vec<PickerEntry>>,
    weights: HashMap<String, usize>,
    pub(super) charge: usize,
}

pub(super) fn choice(v: &Value, label_key: &str) -> Result<Choice> {
    let p = v.as_object().context("expected choice object")?;
    let id = wire_name(p.get("id").context("missing choice identity")?)?.to_owned();
    let (label, spans) = match p.get(label_key) {
        Some(v) => rich(v)?,
        None if label_key == "head" => (id.clone(), None),
        None => bail!("missing choice label"),
    };
    let facts = p
        .get("facts")
        .map(|v| -> Result<_> {
            v.as_object()
                .context("invalid item facts")?
                .iter()
                .map(|(k, v)| {
                    let s = if v.is_number() {
                        v.to_string()
                    } else {
                        rich(v)?.0
                    };
                    Ok((k.clone(), s))
                })
                .collect()
        })
        .transpose()?;
    let mut badges = Vec::new();
    for key in ["badges", "chips"] {
        if let Some(values) = p.get(key) {
            for v in values.as_array().context("expected choice badges")? {
                badges.push(string(v.get("text").context("missing badge text")?)?.into());
            }
        }
    }
    Ok(Choice {
        id,
        label,
        info: ChoiceInfo {
            spans,
            detail: text(p, "detail")?,
            disabled: disabled(p.get("disabled"))?,
            reason: plain(p, "disabled"),
            icon: plain(p, "icon")
                .or_else(|| p.get("mark")?.get("icon")?.as_str().map(str::to_owned)),
            tone: plain(p, "tone").or_else(|| plain(p, "dot")),
            role: plain(p, "role"),
            title: plain(p, "title"),
            count: p.get("count").and_then(Value::as_u64),
            group: plain(p, "group"),
            keys: strings(p, "keys")?,
            on: p.get("on").and_then(Value::as_bool),
            facts,
            badges: (!badges.is_empty()).then_some(badges),
        },
    })
}
pub(super) fn choices(p: &Props, key: &str, label: &str) -> Result<Option<Vec<Choice>>> {
    p.get(key)
        .map(|v| {
            v.as_array()
                .context("expected choices")?
                .iter()
                .map(|v| choice(v, label))
                .collect()
        })
        .transpose()
}

impl Catalogue {
    pub(super) fn update(&mut self, delta: &mut Props, budget: usize) -> Result<()> {
        // A fresh `items` starts a new catalogue. An itemsAdd/itemsDel-only set
        // modifies it, never the current filtered order. Delta fields cleared
        // by the reconciler (null) aren't commands to repeat the last patch.
        for key in ["items", "itemsAdd"] {
            let Some(v) = delta.remove(key) else { continue };
            if key == "items" {
                *self = Self::default();
            }
            if v.is_null() {
                continue;
            }
            let rows = array(v)?;
            ensure!(rows.len() <= MAX_ITEMS, "picker item limit exceeded");
            for v in rows {
                let w = weight(&v, 0)?;
                let ch = choice(&v, "label")?;
                let old = self.weights.insert(ch.id.clone(), w);
                self.charge = self.charge - old.unwrap_or(0) + w;
                ensure!(
                    self.charge <= budget && self.weights.len() <= MAX_ITEMS,
                    "picker catalogue limit exceeded"
                );
                if old.is_none() {
                    Arc::make_mut(&mut self.order).push(PickerEntry::Item(ch.id.clone()));
                } else {
                    ensure!(key != "items", "duplicate picker item");
                }
                Arc::make_mut(&mut self.items).insert(ch.id.clone(), Arc::new(ch));
            }
        }
        if let Some(v) = delta.remove("itemsDel").filter(|v| !v.is_null()) {
            let mut removed = false;
            for v in array(v)? {
                let id = wire_name(&v)?;
                // ModelPicker's patches are relative to its last baseline, so
                // the same deletion can legally occur in consecutive patches.
                if let Some(w) = self.weights.remove(id) {
                    Arc::make_mut(&mut self.items).remove(id);
                    self.charge -= w;
                    removed = true;
                }
            }
            if removed {
                let order = Arc::make_mut(&mut self.order);
                order.retain(|e| matches!(e,PickerEntry::Item(id) if self.items.contains_key(id)));
                if order.capacity() > 64 && order.len() < order.capacity() / 4 {
                    order.shrink_to_fit();
                }
                if self.weights.capacity() > 64 && self.weights.len() < self.weights.capacity() / 4
                {
                    self.weights.shrink_to_fit();
                }
            }
        }
        Ok(())
    }

    pub(super) fn project(&self, p: &Props) -> Result<PickerState> {
        let order = match p.get("order") {
            None => self.order.clone(),
            Some(v) => {
                let values = v.as_array().context("expected picker order")?;
                ensure!(values.len() <= MAX_ITEMS * 2, "picker order exceeds limit");
                Arc::new(
                    values
                        .iter()
                        .map(|v| -> Result<_> {
                            if let Some(id) = v.as_str() {
                                ensure!(
                                    self.items.contains_key(id),
                                    "picker order references missing item"
                                );
                                Ok(PickerEntry::Item(id.into()))
                            } else {
                                Ok(PickerEntry::Group {
                                    group: string(v.get("group").context("missing group id")?)?
                                        .into(),
                                    label: rich(v.get("label").context("missing group label")?)?.0,
                                    count: v.get("count").and_then(Value::as_u64),
                                })
                            }
                        })
                        .collect::<Result<_>>()?,
                )
            }
        };
        let level = p
            .get("level")
            .map(|v| -> Result<_> {
                let v = v.as_object().context("expected level control")?;
                Ok(PickerLevel {
                    label: text(v, "label")?.context("missing level label")?,
                    value: plain(v, "value").context("missing level value")?,
                    steps: choices(v, "steps", "label")?.context("missing level steps")?,
                    detail: text(v, "detail")?,
                    disabled: disabled(v.get("disabled"))?.unwrap_or(false),
                })
            })
            .transpose()?;
        let hits = p
            .get("hits")
            .map(|v| serde::Deserialize::deserialize(v))
            .transpose()?;
        let window = p
            .get("window")
            .map(|v| serde::Deserialize::deserialize(v))
            .transpose()?;
        Ok(PickerState {
            items: self.items.clone(),
            order,
            current: strings(p, "current")?.unwrap_or_default(),
            selected: plain(p, "selected"),
            chrome: PickerChrome {
                query: plain(p, "query"),
                cursor: p.get("cursor").map(offset).transpose()?,
                placeholder: plain(p, "placeholder"),
                total: p.get("total").and_then(Value::as_u64),
                noun: plain(p, "noun"),
                subtitle: text(p, "subtitle")?,
                empty: text(p, "empty")?,
                state: plain(p, "state"),
                message: text(p, "message")?,
                layout: plain(p, "layout"),
                search: plain(p, "search"),
                preview: plain(p, "preview"),
                anchor: plain(p, "anchor"),
                density: plain(p, "density"),
                flow: plain(p, "flow"),
                scope_style: plain(p, "scopeStyle"),
                completion: plain(p, "completion"),
                scope: plain(p, "scope"),
                scopes: choices(p, "scopes", "label")?,
                tab: plain(p, "tab"),
                tabs: choices(p, "tabs", "label")?,
                actions: choices(p, "actions", "label")?,
                columns: choices(p, "columns", "head")?,
                level,
                hits,
                window,
                focus: plain(p, "focus"),
            },
        })
    }
}
