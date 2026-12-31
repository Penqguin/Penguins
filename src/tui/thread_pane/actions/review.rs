use super::super::ThreadPane;
use crate::protocol::{HubClient, HubRequest, HubResponse};
use crate::review::{
    ReviewCleanupOptions, ReviewScope, cleanup_thread_review_at, default_review_store_dir,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui::thread_pane) enum ReviewCommandAction {
    Open(Option<ReviewScope>),
    Cleanup,
}

pub(in crate::tui::thread_pane) fn parse_review_command_arg(
    raw: &str,
) -> Result<ReviewCommandAction, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(ReviewCommandAction::Open(None));
    }
    let mut parts = trimmed.split_whitespace();
    let head = parts.next().unwrap_or_default().to_ascii_lowercase();
    let rest: Vec<&str> = parts.collect();
    match head.as_str() {
        "auto" if rest.is_empty() => Ok(ReviewCommandAction::Open(Some(ReviewScope::Auto))),
        "uncommitted" if rest.is_empty() => {
            Ok(ReviewCommandAction::Open(Some(ReviewScope::Uncommitted)))
        }
        "since-review" | "since_review" if rest.is_empty() => {
            Ok(ReviewCommandAction::Open(Some(ReviewScope::SinceReview)))
        }
        "branch" if rest.is_empty() => Ok(ReviewCommandAction::Open(Some(ReviewScope::Branch {
            base_ref: None,
        }))),
        "branch" if rest.len() == 1 => Ok(ReviewCommandAction::Open(Some(ReviewScope::Branch {
            base_ref: Some(rest[0].to_owned()),
        }))),
        "cleanup" if rest.is_empty() => Ok(ReviewCommandAction::Cleanup),
        _ => Err("Usage: /review [auto|branch <ref>|uncommitted|since-review|cleanup]".into()),
    }
}

impl ThreadPane {
    pub(in crate::tui::thread_pane) fn handle_review_command(
        &mut self,
        argument: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        match parse_review_command_arg(argument) {
            Ok(ReviewCommandAction::Open(scope)) => {
                self.open_review_entrypoint(scope, None, client)
            }
            Ok(ReviewCommandAction::Cleanup) => {
                self.cleanup_review_history(client);
                Ok(())
            }
            Err(err) => {
                self.set_toast(err);
                Ok(())
            }
        }
    }

    pub(in crate::tui::thread_pane) fn cleanup_review_history(
        &mut self,
        client: &mut dyn HubClient,
    ) {
        let Some(tid) = self.thread_id.clone() else {
            self.set_toast("Select a Thread before cleaning up review history.");
            return;
        };
        let Some(store_dir) = self
            .review
            .store_dir
            .clone()
            .or_else(default_review_store_dir)
        else {
            self.set_toast("No review storage directory is configured.");
            return;
        };
        match client.request(HubRequest::ResolveThreadCheckout {
            env_id: self.env_id.clone(),
            thread_id: tid.clone(),
        }) {
            Ok(HubResponse::ThreadCheckout(checkout)) => {
                match cleanup_thread_review_at(
                    &store_dir,
                    &self.env_id,
                    &checkout.project_id,
                    &tid,
                    &checkout.worktree,
                    ReviewCleanupOptions::default(),
                ) {
                    Ok(report) => self.set_toast(format!(
                        "Cleaned {} history, {} narrow, {} orphan snapshots (preserved {} unfinished, {} comments, {} baseline)",
                        report.removed_history_entries,
                        report.removed_narrow_completions,
                        report.removed_orphan_snapshots,
                        report.preserved_unfinished_snapshots,
                        report.preserved_unresolved_comments,
                        report.preserved_reviewed_baselines,
                    )),
                    Err(err) => self.set_toast(format!("Review cleanup failed: {err}")),
                }
            }
            Ok(HubResponse::Error(err)) | Err(err) => self.set_toast(err),
            Ok(_) => self.set_toast("Unexpected Hub response resolving Thread checkout."),
        }
    }

    pub fn open_review_entrypoint(
        &mut self,
        scope: Option<ReviewScope>,
        fallback_turn_id: Option<String>,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let Some(tid) = self.thread_id.clone() else {
            if (!self.in_tmux || self.standalone_mode)
                && self.review.reopen_pinned_if_active(client)
            {
                return Ok(());
            }
            self.set_toast("Start or select a Thread before opening /review.");
            return Ok(());
        };
        self.open_review_for_thread(self.env_id.clone(), tid, scope, fallback_turn_id, client)
    }

    pub(in crate::tui::thread_pane) fn open_review_for_thread(
        &mut self,
        env_id: String,
        thread_id: String,
        scope: Option<ReviewScope>,
        fallback_turn_id: Option<String>,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        if self.in_tmux && !self.standalone_mode {
            match client.request(HubRequest::OpenReview {
                window_id: self.tmux_pane_id.clone(),
                env_id,
                thread_id,
                scope,
                fallback_turn_id,
            }) {
                Ok(HubResponse::Ok) => {}
                Ok(HubResponse::Error(err)) => self.set_toast(err),
                Ok(_) => self.set_toast("Unexpected Hub response opening review."),
                Err(err) => self.set_toast(err),
            }
            return Ok(());
        }

        match self
            .review
            .open_respecting_pin(&env_id, &thread_id, scope, fallback_turn_id, client)
        {
            Ok(_) => {}
            Err(err) => self.set_toast(err),
        }
        Ok(())
    }

    pub(in crate::tui::thread_pane) fn open_review_for_completed_turn(
        &mut self,
        run_id: String,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        self.open_review_entrypoint(Some(ReviewScope::Auto), Some(run_id), client)
    }
}
