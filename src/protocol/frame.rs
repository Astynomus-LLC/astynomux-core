use std::{collections::BTreeSet, sync::Arc};

use super::{GraphicImage, Placement};
pub use crate::row::{Link, Marks, Paint, Row, Run, Style};
use crate::{TermMode, Terminal};
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Frame {
    pub session: u64,
    pub pane: u64,
    pub revision: u64,
    pub cols: u16,
    pub rows: u16,
    pub cursor: (u16, u16),
    pub cursor_visible: bool,
    pub bracketed_paste: bool,
    pub application_cursor: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub keyboard_flags: u8,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placements: Vec<Placement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Arc<GraphicImage>>,
    pub history_start: u64,
    pub history_from: u64,
    pub history: Vec<Row>,
    pub screen: Vec<Row>,
}

fn is_zero(n: &u8) -> bool {
    *n == 0
}

impl Frame {
    /// A complete graphics cut for in-process inspection; only history can
    /// be incremental. Socket attachments can additionally reuse image data.
    pub fn capture(
        t: &Terminal,
        session: u64,
        pane: u64,
        revision: u64,
        previous_end: Option<u64>,
    ) -> Self {
        FrameCursor {
            previous_end,
            images: Some(BTreeSet::new()),
        }
        .capture(t, session, pane, revision)
    }
}

/// Belongs to a single attachment, never to the pane or a shared renderer.
pub(crate) struct FrameCursor {
    previous_end: Option<u64>,
    images: Option<BTreeSet<u64>>,
}

impl FrameCursor {
    pub(crate) fn new(graphics: bool) -> Self {
        Self {
            previous_end: None,
            images: graphics.then(BTreeSet::new),
        }
    }

    pub(crate) fn capture(
        &mut self,
        t: &Terminal,
        session: u64,
        pane: u64,
        revision: u64,
    ) -> Frame {
        let cols = t.size().cols();
        let rows = t.size().rows();
        let history_start = t.history_start();
        let end = history_start + t.history_len() as u64;
        // An end outside this window cannot anchor a delta (eviction or reflow).
        let history_from = self
            .previous_end
            .filter(|e| (history_start..=end).contains(e))
            .unwrap_or(history_start);
        self.previous_end = Some(end);
        let history = ((history_from - history_start) as usize..t.history_len())
            .map(|i| t.history_row(i).unwrap())
            .collect();
        let screen = (0..rows).map(|y| t.screen_row(y).unwrap()).collect();
        let modes = t.modes();
        let mut images = Vec::new();
        let placements = if let Some(previous) = &mut self.images {
            let placements = t.placements();
            let mut next = BTreeSet::new();
            for p in &placements {
                if next.insert(p.image) && !previous.contains(&p.image) {
                    images.push(Arc::clone(t.graphic_image(p.image).expect("placed image")));
                }
            }
            *previous = next;
            placements
        } else {
            Vec::new()
        };
        Frame {
            session,
            pane,
            revision,
            cols,
            rows,
            cursor: t.cursor(),
            cursor_visible: modes.contains(TermMode::SHOW_CURSOR),
            bracketed_paste: modes.contains(TermMode::BRACKETED_PASTE),
            application_cursor: modes.contains(TermMode::APP_CURSOR),
            keyboard_flags: t.keyboard_flags(),
            placements,
            images,
            history_start,
            history_from,
            history,
            screen,
        }
    }
}
