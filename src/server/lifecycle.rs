use sha2::{Digest, Sha256};

use super::{Registry, SessionRef};
use crate::managed::Activity;

impl Registry {
    pub(super) fn activity(&self) -> Activity {
        let mut digest = Sha256::new();
        // The topology generation catches exit + respawn into the same pane.
        digest.update(self.topology.to_le_bytes());
        let mut names = Vec::new();
        let mut active_sessions = 0;
        for (&id, label) in &self.labels {
            let mut active = false;
            let mut record = |pane: crate::PaneId, running: bool| {
                let foreground = self.foregrounds.get(&pane).map(|f| f.id());
                if running || foreground.is_some() {
                    digest.update(id.0.to_le_bytes());
                    digest.update(pane.0.to_le_bytes());
                    digest.update([u8::from(running)]);
                    digest.update(foreground.unwrap_or_default().to_le_bytes());
                    active = true;
                }
            };
            match self.session(id.0).expect("registered session") {
                SessionRef::Acp(s) => record(s.pane(), s.is_running()),
                SessionRef::Terminal(s) => {
                    for &(pane, _) in s.rectangles() {
                        record(pane, s.pane(pane).unwrap().is_running());
                    }
                }
            }
            if active {
                active_sessions += 1;
                if names.len() < 12 {
                    names.push(
                        label
                            .name
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(80)
                            .collect(),
                    );
                }
            }
        }
        Activity {
            fingerprint: digest.finalize().into(),
            active_sessions,
            names,
        }
    }
}
