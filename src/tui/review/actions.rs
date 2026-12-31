use super::*;

impl ReviewWorkspace {
    pub fn toggle_navigator(&mut self) {
        self.layout_prefs.navigator_open = !self.layout_prefs.navigator_open;
        if !self.layout_prefs.navigator_open
            && let Some(sess) = self.active_session_mut()
            && sess.focus == ReviewFocus::Navigator
        {
            sess.focus = ReviewFocus::Diff;
        }
        self.mark_active_ui_dirty();
        self.save_layout();
    }

    pub fn save_layout(&mut self) {
        if !self.persist_layout {
            return;
        }
        let res = if let Some(ref path) = self.prefs_path {
            save_review_layout_prefs_at(path, &self.layout_prefs)
        } else {
            save_review_layout_prefs(&self.layout_prefs)
        };
        if let Err(err) = res {
            self.set_toast(format!("Could not save review layout: {err}"));
        }
    }

    pub fn open_baseline_selector(&mut self, client: &mut dyn HubClient) {
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let key = (origin.env_id.clone(), origin.thread_id.clone());
        let Some((comparison, remembered, project_id, available_turns)) =
            self.sessions.get(&key).map(|s| {
                (
                    s.snapshot.comparison.clone(),
                    s.remembered_base.clone(),
                    s.snapshot.checkout.project_id.clone(),
                    s.snapshot.available_turns.clone(),
                )
            })
        else {
            return;
        };
        let branches = match client.request(HubRequest::ListBranches {
            env_id: origin.env_id.clone(),
            project_id,
        }) {
            Ok(HubResponse::Branches(b)) => {
                self.branches_cache.insert(key, b.clone());
                b
            }
            _ => self.branches_cache.get(&key).cloned().unwrap_or_default(),
        };
        self.baseline_menu = Some(BaselineSelectorState::new(
            comparison,
            branches,
            remembered.as_deref(),
            available_turns,
        ));
    }

    pub fn toggle_viewed_current(&mut self) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        if sess.focus == ReviewFocus::Diff {
            sess.sync_selected_file_from_cursor();
        }
        let Some(file) = sess.snapshot.files.get(sess.selected_file_idx).cloned() else {
            return;
        };
        let path_display = crate::one_line(&file.path);
        if sess.viewed_files.remove(&file.path).is_some() {
            sess.persisted_viewed_files.remove(&file.path);
            if self.persist_active_progress() {
                self.set_toast(format!("Unmarked viewed: {path_display}"));
            }
        } else {
            let digest = viewed_version_digest(&file);
            if let Some(ref d) = digest {
                sess.persisted_viewed_files
                    .insert(file.path.clone(), d.clone());
            }
            sess.viewed_files.insert(file.path.clone(), digest);
            if self.persist_active_progress() {
                self.set_toast(format!("Marked viewed: {path_display}"));
            }
        }
    }

    pub fn mark_viewed_and_advance(&mut self) {
        let Some(sess) = self.active_session_mut() else {
            return;
        };
        if sess.focus == ReviewFocus::Diff {
            sess.sync_selected_file_from_cursor();
        }
        let len = sess.snapshot.files.len();
        if len == 0 {
            return;
        }
        let cur = sess.selected_file_idx.min(len - 1);
        let file = sess.snapshot.files[cur].clone();
        let digest = viewed_version_digest(&file);
        if let Some(ref d) = digest {
            sess.persisted_viewed_files
                .insert(file.path.clone(), d.clone());
        }
        sess.viewed_files.insert(file.path.clone(), digest);

        let next_unviewed = ((cur + 1)..len).chain(0..cur).find(|&idx| {
            !sess
                .viewed_files
                .contains_key(&sess.snapshot.files[idx].path)
        });

        let toast_msg = if let Some(next_idx) = next_unviewed {
            sess.selected_file_idx = next_idx;
            if let Some(row_idx) = sess.file_header_row(next_idx) {
                sess.diff_cursor = row_idx;
                sess.diff_scroll = row_idx;
            }
            let next_path = crate::one_line(&sess.snapshot.files[next_idx].path);
            format!("Viewed -> next unviewed: {next_path}")
        } else {
            format!("All {len} files marked viewed")
        };
        if self.persist_active_progress() {
            self.set_toast(toast_msg);
        }
    }

    pub fn save_or_update_comment(&mut self, draft: ReviewCommentDraft) -> bool {
        let ReviewCommentDraft {
            existing_id,
            original_comment,
            path,
            anchor,
            target_digest,
            excerpt,
            body,
        } = draft;
        let Some(sess) = self.active_session_mut() else {
            return false;
        };
        let previous_comments = sess.comments.clone();
        let was_dirty = sess.ui_dirty;
        if let Some(id) = existing_id {
            let Some(index) = sess.comments.iter().position(|c| c.id == id) else {
                sess.persistence_warning = Some(
                    "The comment was deleted in another pane; your editor draft is still open."
                        .into(),
                );
                return false;
            };
            if original_comment.as_ref() != sess.comments.get(index) {
                sess.persistence_warning = Some(
                    "The comment changed in another pane; your editor draft is still open.".into(),
                );
                return false;
            }
            let comment = &mut sess.comments[index];
            comment.body = body;
            comment.excerpt = excerpt;
            comment.anchor = anchor;
            comment.target_digest = target_digest;
        } else {
            let seq = NEXT_COMMENT_SEQ.fetch_add(1, Ordering::Relaxed);
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            sess.comments.push(ReviewComment {
                id: format!("rc-{now_ms}-{seq}"),
                path,
                anchor,
                target_digest,
                excerpt,
                body,
                stale: false,
                stale_reason: None,
                created_at_ms: now_ms,
            });
        }
        sess.visual_anchor = None;
        sess.rebuild_rows();
        if self.persist_active_progress() {
            self.set_toast("Saved local review comment");
            true
        } else {
            if let Some(sess) = self.active_session_mut() {
                sess.comments = previous_comments;
                sess.rebuild_rows();
                sess.ui_dirty = was_dirty;
                sess.pending_save_at = None;
            }
            false
        }
    }

    pub fn delete_comment(
        &mut self,
        comment_id: &str,
        original_comment: Option<&ReviewComment>,
    ) -> bool {
        let Some(sess) = self.active_session_mut() else {
            return false;
        };
        let Some(index) = sess.comments.iter().position(|c| c.id == comment_id) else {
            sess.persistence_warning =
                Some("The comment was already deleted in another pane.".into());
            return false;
        };
        if original_comment != sess.comments.get(index) {
            sess.persistence_warning =
                Some("The comment changed in another pane; delete was cancelled.".into());
            return false;
        }
        let previous_comments = sess.comments.clone();
        let was_dirty = sess.ui_dirty;
        sess.comments.retain(|c| c.id != comment_id);
        sess.rebuild_rows();
        if self.persist_active_progress() {
            self.set_toast("Removed local review comment");
            true
        } else {
            if let Some(sess) = self.active_session_mut() {
                sess.comments = previous_comments;
                sess.rebuild_rows();
                sess.ui_dirty = was_dirty;
                sess.pending_save_at = None;
            }
            false
        }
    }
}
