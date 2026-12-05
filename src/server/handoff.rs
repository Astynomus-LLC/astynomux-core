use super::{Fault, Outcome, Reply, Server, SessionId, SessionLaunch, Worktree};
use crate::{
    handoff::{HandoffInput, HandoffPayload},
    worktree::Snapshot,
};
use std::sync::Arc;

impl Server {
    pub(super) async fn handoff(
        self: &Arc<Self>,
        source: u64,
        name: String,
        harness: String,
        mut input: HandoffInput,
    ) -> Outcome<Reply> {
        input.validate().map_err(Fault::invalid)?;
        super::agents::validate(&harness).map_err(Fault::invalid)?;
        let _creating = self.creating.lock().await;
        self.check_name(&name).await?;
        let (tree, cwd, size) = {
            let registry = self.registry.lock().await;
            let session = registry.session(source)?;
            (
                registry.labels[&SessionId(source)].worktree.clone(),
                session.cwd()?.to_owned(),
                session.size(),
            )
        };
        let snapshot = if let Some(tree) = &tree {
            if tree.removed {
                return Err(Fault::invalid(anyhow::anyhow!(
                    "this session's worktree was cleaned up; its branch and history remain"
                )));
            }
            let snapshot =
                Snapshot::capture(&tree.path, &tree.branch, tree.base.as_deref()).await?;
            input
                .files_changed
                .extend(snapshot.files_changed().cloned());
            Some(snapshot)
        } else {
            None
        };
        input.files_changed.sort_unstable();
        input.files_changed.dedup();
        let (worktree, branch, base) = match tree {
            Some(t) => (Some(t.path), Some(t.branch), t.base),
            None => (None, None, None),
        };
        let payload = HandoffPayload {
            version: 1,
            task: input.task,
            context_summary: input.context_summary,
            worktree,
            branch,
            files_changed: input.files_changed,
            definition_of_done: input.definition_of_done,
        };
        let command = self.harness_command(&harness, payload.prompt()?)?;
        let (cwd, worktree) = match snapshot {
            Some(snapshot) => {
                let path = snapshot.materialize(&self.data_dir, &name).await?;
                (
                    path.clone(),
                    Some(Worktree {
                        path,
                        branch: name.clone(),
                        base,
                        removed: false,
                    }),
                )
            }
            None => (cwd, None),
        };
        let launch = SessionLaunch {
            name,
            command,
            adapter: Some(harness),
            tsp: false,
            size,
            coordinator: None,
        };
        let session = self.install_session(launch, cwd, worktree).await?;
        Ok(Reply::HandedOff { session, payload })
    }
}
