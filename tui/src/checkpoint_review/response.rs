//! An Inbox preview belongs to the selected response, not the current table
//! index. Dropping the modal also drops the receiver for a late Git result.
use super::*;
use crate::decision_center::ReviewTarget;
use macc_core::{
    coordinator::decisions::ResumeImpact, session_store::checkpoints, MaccError, Result,
};
use std::{path::Path, sync::mpsc};

pub(super) type Preview = mpsc::Receiver<Result<(ResumeImpact, String)>>;

impl CheckpointReview {
    pub(crate) fn open_response(state: &mut AppState, target: ReviewTarget) {
        let Some(paths) = state.project_paths.as_ref() else {
            return;
        };
        let Some((id, sha)) = target.item.review_binding() else {
            return;
        };
        let (id, sha) = (id.to_owned(), sha.to_owned());
        let header = format!(
            "Task {} · plan {} · v{}\nResponse {}\nCheckpoint {id}\nSHA-256 {sha}",
            target.item.task_id, target.item.plan_id, target.item.graph_version, target.job
        );
        let mut review = Self::new(id.clone(), sha.clone(), header, Ok(String::new()));
        review.ready = false;
        review.response = Some(target.clone());
        let root = paths.root.clone();
        let (tx, rx) = mpsc::channel();
        review.pending = Some(rx);
        std::thread::spawn(move || {
            let result = target
                .item
                .review_impact(&root, &target.job)
                .and_then(|impact| {
                    checkpoints::review::diff(&root, &id, &sha).map(|diff| (impact, diff))
                });
            let _ = tx.send(result);
        });
        state.checkpoint_review = Some(review);
    }

    pub(crate) fn poll(&mut self) {
        let Some(rx) = &self.pending else { return };
        let result = match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(MaccError::Validation("Review interrupted".into()))
            }
            Ok(result) => result,
        };
        self.pending = None;
        self.scroll = 0;
        match result {
            Ok((impact, diff)) => {
                let scope = match impact {
                    ResumeImpact::Coordinator => "Coordinator start blocked",
                    ResumeImpact::Worker => "Worker only",
                };
                self.body = format!("{scope}\n{}{diff}", self.body);
                self.diff = diff;
                self.ready = true;
            }
            Err(error) => {
                self.diff = format!("Diff unavailable: {error}\nConfirmation disabled. Press Esc and reopen the current review in the Inbox.");
                self.body.push_str(&self.diff);
            }
        }
    }

    pub(crate) fn reconcile(&self, root: &Path) -> Result<()> {
        if let Some(target) = &self.response {
            if target.item.review_binding() != Some((self.id.as_str(), self.sha.as_str())) {
                return Err(MaccError::Validation("Review binding changed".into()));
            }
            target.item.review_impact(root, &target.job)?;
        }
        // Recompute the checkpoint under the native publication guards. Never
        // substitute a fresher digest for the one the operator saw.
        checkpoints::reconcile(root, &self.id, Some(&self.sha))?;
        Ok(())
    }
}
