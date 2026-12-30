use super::StandaloneHubClient;
use crate::protocol::{EnvironmentKind, HubEvent, HubResponse, ThreadSnapshotData};
use crate::review::{ReviewScope, ReviewSnapshotRequest, SnapshotLimits};

impl StandaloneHubClient {
    fn fetch_local_review_inputs(
        &mut self,
        env_id: &str,
        thread_id: &str,
    ) -> Result<
        (
            EnvironmentKind,
            ThreadSnapshotData,
            crate::env::ShellSnapshot,
        ),
        String,
    > {
        let kind = self.env.summary().kind;
        if env_id != self.env.id() {
            return Err(format!("Unknown environment `{env_id}`."));
        }
        if kind != EnvironmentKind::Local || env_id != "local" {
            return Err(format!(
                "Local review is unavailable for Environment `{env_id}` (remote review is deferred; zero local fallback)."
            ));
        }
        let thread = self
            .env
            .fetch_thread(thread_id)
            .map_err(|e| e.to_string())?;
        let shell = self.env.fetch_shell().map_err(|e| e.to_string())?;
        Ok((kind, thread, shell))
    }

    pub(super) fn handle_resolve_thread_checkout(
        &mut self,
        env_id: &str,
        thread_id: &str,
    ) -> HubResponse {
        match self.fetch_local_review_inputs(env_id, thread_id) {
            Ok((kind, thread, shell)) => {
                match crate::review::resolve_thread_checkout(
                    env_id,
                    kind,
                    &thread,
                    &shell,
                    &SnapshotLimits::default(),
                ) {
                    Ok((resolved, _)) => HubResponse::ThreadCheckout(resolved),
                    Err(err) => HubResponse::Error(err.to_string()),
                }
            }
            Err(err) => HubResponse::Error(err),
        }
    }

    pub(super) fn handle_capture_review_snapshot(
        &mut self,
        env_id: &str,
        thread_id: &str,
        request: &ReviewSnapshotRequest,
    ) -> HubResponse {
        match self.fetch_local_review_inputs(env_id, thread_id) {
            Ok((kind, thread, shell)) => {
                match crate::review::capture_review_snapshot(env_id, kind, &thread, &shell, request)
                {
                    Ok(snapshot) => HubResponse::ReviewSnapshot(Box::new(snapshot)),
                    Err(err) => HubResponse::Error(err.to_string()),
                }
            }
            Err(err) => HubResponse::Error(err),
        }
    }

    pub(super) fn handle_open_review(
        &mut self,
        env_id: String,
        thread_id: String,
        scope: Option<ReviewScope>,
        fallback_turn_id: Option<String>,
    ) -> HubResponse {
        let kind = self.env.summary().kind;
        if env_id != self.env.id() {
            return HubResponse::Error(format!("Unknown environment `{env_id}`."));
        }
        if kind != EnvironmentKind::Local || env_id != "local" {
            return HubResponse::Error(format!(
                "Local review is unavailable for Environment `{env_id}` (remote review is deferred; zero local fallback)."
            ));
        }
        self.pending_events.push_back(HubEvent::OpenReviewTarget {
            env_id,
            thread_id,
            scope,
            fallback_turn_id,
        });
        HubResponse::Ok
    }
}
