use super::*;

impl ReviewWorkspace {
    pub fn refresh_active(&mut self, client: &mut dyn HubClient) {
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let key = (origin.env_id.clone(), origin.thread_id.clone());
        if self
            .sessions
            .get(&key)
            .is_some_and(|s| s.pending_delivery.is_some())
        {
            self.set_toast(
                "Snapshot locked while delivery is pending — checking reconciliation (Ctrl+R).",
            );
            let _ = self.reconcile_active_pending(client);
            return;
        }
        let resolved_checkout =
            match resolve_review_checkout(client, &origin.env_id, &origin.thread_id) {
                Ok(checkout) => checkout,
                Err(err) => {
                    if !self.sessions.contains_key(&key) || self.errors.contains_key(&key) {
                        self.errors.insert(key, err.clone());
                    }
                    self.set_toast(format!("Refresh failed: {err}"));
                    return;
                }
            };
        let destination_record = if self.is_store_enabled()
            && let Some(store_dir) = self.store_dir.as_deref()
        {
            load_thread_review_at(
                store_dir,
                &resolved_checkout.env_id,
                &resolved_checkout.project_id,
                &resolved_checkout.thread_id,
                &resolved_checkout.worktree,
            )
            .ok()
            .flatten()
            .map(|loaded| loaded.record)
        } else {
            None
        };
        let identity_changed = self.sessions.get(&key).is_some_and(|sess| {
            sess.snapshot.checkout.env_id != resolved_checkout.env_id
                || sess.snapshot.checkout.project_id != resolved_checkout.project_id
                || sess.snapshot.checkout.thread_id != resolved_checkout.thread_id
                || sess.snapshot.checkout.worktree != resolved_checkout.worktree
        });
        if identity_changed && let Err(err) = self.flush_persistence() {
            self.set_toast(format!("Refresh stopped: {err}"));
            return;
        }
        let (scope, remembered_base, previous_reviewed, fallback_turn_id) = self
            .sessions
            .get(&key)
            .map(|s| {
                (
                    s.scope.clone(),
                    if identity_changed {
                        destination_record
                            .as_ref()
                            .and_then(|record| record.worktree_prefs.as_ref())
                            .and_then(|prefs| prefs.remembered_base.clone())
                    } else {
                        s.remembered_base.clone()
                    },
                    if identity_changed {
                        destination_record
                            .as_ref()
                            .and_then(|record| record.reviewed_baseline.clone())
                    } else {
                        self.load_latest_baseline_for_session(s)
                    },
                    s.fallback_turn_id.clone(),
                )
            })
            .or_else(|| {
                self.pending_requests.get(&key).map(|p| {
                    (
                        p.scope.clone(),
                        p.remembered_base.clone(),
                        None,
                        p.fallback_turn_id.clone(),
                    )
                })
            })
            .unwrap_or_default();
        let request = ReviewSnapshotRequest {
            scope: scope.clone(),
            remembered_base: remembered_base.clone(),
            previous_reviewed,
            ..ReviewSnapshotRequest::default()
        };
        match client.request(HubRequest::CaptureReviewSnapshot {
            env_id: origin.env_id,
            thread_id: origin.thread_id,
            request,
        }) {
            Ok(HubResponse::ReviewSnapshot(snapshot)) => {
                if !checkout_matches_snapshot(&resolved_checkout, &snapshot) {
                    self.set_toast(
                        "Refresh stopped because the Thread checkout changed during capture.",
                    );
                    return;
                }
                self.errors.remove(&key);
                let pending = self.pending_requests.remove(&key);
                let identity_changed = self.sessions.get(&key).is_some_and(|sess| {
                    let old = &sess.snapshot.checkout;
                    let new = &snapshot.checkout;
                    old.env_id != new.env_id
                        || old.project_id != new.project_id
                        || old.thread_id != new.thread_id
                        || old.worktree != new.worktree
                });
                if identity_changed {
                    let mut navigator_open = self.layout_prefs.navigator_open;
                    let (loaded, persistence_warning) = if self.is_store_enabled()
                        && let Some(store_dir) = self.store_dir.as_deref()
                    {
                        match load_thread_review_at(
                            store_dir,
                            &snapshot.checkout.env_id,
                            &snapshot.checkout.project_id,
                            &snapshot.checkout.thread_id,
                            &snapshot.checkout.worktree,
                        ) {
                            Ok(loaded) => (loaded, None),
                            Err(err) => (
                                None,
                                Some(format!(
                                    "Could not load saved review state ({err}); starting fresh snapshot."
                                )),
                            ),
                        }
                    } else {
                        (None, None)
                    };
                    let replacement = if let Some(loaded) = loaded {
                        ThreadReviewSession::from_persisted(
                            *snapshot,
                            loaded.record,
                            loaded.snapshot_recovery_warning.or(persistence_warning),
                            &mut navigator_open,
                        )
                    } else if self.is_store_enabled() {
                        let empty_record = PersistedThreadReview {
                            env_id: snapshot.checkout.env_id.clone(),
                            project_id: snapshot.checkout.project_id.clone(),
                            thread_id: snapshot.checkout.thread_id.clone(),
                            worktree: snapshot.checkout.worktree.clone(),
                            ..PersistedThreadReview::default()
                        };
                        ThreadReviewSession::from_persisted(
                            *snapshot,
                            empty_record,
                            persistence_warning,
                            &mut navigator_open,
                        )
                    } else {
                        let fallback = pending.unwrap_or(PendingReviewRequest {
                            scope: scope.clone(),
                            remembered_base: remembered_base.clone(),
                            fallback_turn_id: fallback_turn_id.clone(),
                        });
                        ThreadReviewSession::from_snapshot(
                            *snapshot,
                            fallback.scope,
                            fallback.remembered_base,
                            fallback.fallback_turn_id,
                        )
                    };
                    self.layout_prefs.navigator_open = navigator_open;
                    self.sessions.insert(key.clone(), replacement);
                } else if let Some(sess) = self.sessions.get_mut(&key) {
                    sess.apply_refreshed_snapshot(*snapshot);
                } else {
                    let pending = pending.unwrap_or(PendingReviewRequest {
                        scope: ReviewScope::Auto,
                        remembered_base: None,
                        fallback_turn_id: None,
                    });
                    let mut sess = ThreadReviewSession::from_snapshot(
                        *snapshot,
                        pending.scope,
                        pending.remembered_base,
                        pending.fallback_turn_id.clone(),
                    );
                    if self.layout_prefs.navigator_open && sess.snapshot.files.is_empty() {
                        sess.focus = ReviewFocus::Diff;
                    }
                    self.sessions.insert(key, sess);
                    if let Some(turn_id) = pending.fallback_turn_id {
                        if self.persist_active_snapshot() {
                            self.set_toast(format!(
                                "Turn {turn_id} scope unavailable (attribution unavailable); showing Thread scope."
                            ));
                        }
                        return;
                    }
                }
                if self.persist_active_snapshot() {
                    self.set_toast("Refreshed review snapshot");
                }
            }
            Ok(HubResponse::Error(err)) => {
                self.errors.insert(key, err.clone());
                self.set_toast(err);
            }
            Ok(_) => {
                let err = "Unexpected Hub response during review refresh.".to_owned();
                if !self.sessions.contains_key(&key) || self.errors.contains_key(&key) {
                    self.errors.insert(key, err.clone());
                }
                self.set_toast(err);
            }
            Err(err) => {
                let msg = format!("Refresh failed: {err}");
                if !self.sessions.contains_key(&key) || self.errors.contains_key(&key) {
                    self.errors.insert(key, msg.clone());
                }
                self.set_toast(msg);
            }
        }
    }
}
