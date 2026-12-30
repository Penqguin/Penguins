use super::super::ThreadPane;
use crate::protocol::{HubClient, HubRequest, HubResponse};
use crate::review::ReviewScope;

pub(in crate::tui::thread_pane) fn parse_review_command_arg(
    raw: &str,
) -> Result<Option<ReviewScope>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut parts = trimmed.split_whitespace();
    let head = parts.next().unwrap_or_default().to_ascii_lowercase();
    let rest: Vec<&str> = parts.collect();
    match head.as_str() {
        "auto" if rest.is_empty() => Ok(Some(ReviewScope::Auto)),
        "uncommitted" if rest.is_empty() => Ok(Some(ReviewScope::Uncommitted)),
        "since-review" | "since_review" if rest.is_empty() => Ok(Some(ReviewScope::SinceReview)),
        "branch" if rest.is_empty() => Ok(Some(ReviewScope::Branch { base_ref: None })),
        "branch" if rest.len() == 1 => Ok(Some(ReviewScope::Branch {
            base_ref: Some(rest[0].to_owned()),
        })),
        _ => Err("Usage: /review [auto|branch <ref>|uncommitted|since-review]".into()),
    }
}

impl ThreadPane {
    pub(in crate::tui::thread_pane) fn handle_review_command(
        &mut self,
        argument: &str,
        client: &mut dyn HubClient,
    ) -> Result<(), String> {
        let scope = match parse_review_command_arg(argument) {
            Ok(s) => s,
            Err(err) => {
                self.set_toast(err);
                return Ok(());
            }
        };
        self.open_review_entrypoint(scope, None, client)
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
