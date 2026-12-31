//! Regression tests for Astra HOLD 1 and HOLD 2 on review preview safety:
//! - HOLD 1: editing outgoing text and then toggling comments (including stale and immediate
//!   previews) must preserve edits, block submission on selection/text divergence, and require
//!   regeneration (`Ctrl+R`) or explicit resolution (`Alt+R` / re-toggle) before submit.
//! - HOLD 2: cached previews restored after `Esc` must validate exact full comment versions,
//!   snapshot/identity, and action, invalidating stale caches so old bodies are never sent and
//!   edited/new comments are never silently removed.

mod review_support;
#[path = "thread_review_phase4/support.rs"]
mod support;

use penguins::review::ReviewActionKind;
use penguins::tui::review::{DiffRowKind, ReviewAction, ReviewFocus, ReviewWorkspace};
use penguins::tui::standalone::StandaloneHubClient;
use ratatui::crossterm::event::{KeyCode, KeyModifiers};
use review_support::key;
use std::fs;
use support::*;

fn add_comment_on_row_containing(
    ws: &mut ReviewWorkspace,
    client: &mut StandaloneHubClient,
    needle: &str,
    body: &str,
) {
    let sess = ws.active_session_mut().unwrap();
    sess.focus = ReviewFocus::Diff;
    let target = sess
        .rows
        .iter()
        .position(|r| r.text.contains(needle))
        .unwrap_or_else(|| panic!("expected diff row containing {needle:?}"));
    sess.diff_cursor = target;
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), client);
    assert!(ws.comment_editor.is_some());
    type_text(ws, client, body);
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), client);
    assert!(ws.comment_editor.is_none());
}

fn focus_inline_comment(ws: &mut ReviewWorkspace, comment_id: &str) {
    let sess = ws.active_session_mut().unwrap();
    sess.focus = ReviewFocus::Diff;
    let row = sess
        .rows
        .iter()
        .position(
            |r| matches!(&r.kind, DiffRowKind::InlineComment { comment_id: id } if id == comment_id),
        )
        .expect("expected inline comment row");
    sess.diff_cursor = row;
}

fn replace_comment_editor_text(
    ws: &mut ReviewWorkspace,
    client: &mut StandaloneHubClient,
    new_text: &str,
) {
    let existing_len = ws
        .comment_editor
        .as_ref()
        .expect("comment editor open")
        .input
        .lines()
        .iter()
        .map(|l| l.chars().count())
        .sum::<usize>()
        + ws.comment_editor
            .as_ref()
            .unwrap()
            .input
            .lines()
            .len()
            .saturating_sub(1);
    for _ in 0..existing_len {
        let _ = ws.handle_key(key(KeyCode::Backspace, KeyModifiers::NONE), client);
    }
    type_text(ws, client, new_text);
}

#[test]
fn edited_text_then_toggle_stale_comment_blocks_submit_preserves_edits_and_protects_unsent() {
    let repo = TempDirGuard::new("hold1-batch");
    let store = TempDirGuard::new("hold1-batch-store");
    init_repo(repo.path(), "a\nb\nc\n");
    fs::write(repo.path().join("app.rs"), "a\nunique_block\nc\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut ws = new_ws(store.path());
    ws.open_for("local", "t-a", None, None, &mut client)
        .unwrap();

    add_comment_on_row_containing(&mut ws, &mut client, "unique_block", "Keep block unique");
    let stale_id = ws.active_session().unwrap().comments[0].id.clone();

    // Duplicate the target block and refresh so the first comment becomes stale.
    fs::write(
        repo.path().join("app.rs"),
        "a\nunique_block\nunique_block\nc\n",
    )
    .unwrap();
    let _ = ws.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client);
    assert!(ws.active_session().unwrap().comments[0].stale);

    // Add a fresh file-level comment.
    ws.active_session_mut().unwrap().focus = ReviewFocus::Navigator;
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    type_text(&mut ws, &mut client, "Fresh file note");
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    let fresh_id = ws.active_session().unwrap().comments[1].id.clone();

    // Open batch preview: fresh included, stale excluded.
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(p.included_ids.contains(&fresh_id));
        assert!(!p.included_ids.contains(&stale_id));
        assert!(!p.selection_diverged());
    }

    // Edit outgoing text first.
    type_text(&mut ws, &mut client, "EDITED INTRO: ");
    assert!(ws.review_preview.as_ref().unwrap().message_edited);
    assert!(!ws.review_preview.as_ref().unwrap().selection_diverged());

    // Toggle stale comment ON while text is edited -> edits preserved, divergence detected.
    let _ = ws.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut client);
    let stale_idx = ws
        .review_preview
        .as_ref()
        .unwrap()
        .comments
        .iter()
        .position(|c| c.id == stale_id)
        .unwrap();
    ws.review_preview.as_mut().unwrap().selected_comment_idx = stale_idx;
    let _ = ws.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut client);

    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(p.selection_diverged());
        assert!(p.included_ids.contains(&stale_id));
        assert!(p.message_text().contains("EDITED INTRO: "));
        assert!(!p.message_text().contains("Keep block unique"));
    }

    let screen = render_ws(&mut ws, 110, 32);
    assert!(
        screen.contains("Comment selection changed after manual text edit"),
        "screen:\n{screen}"
    );
    assert!(screen.contains("out of sync"), "screen:\n{screen}");

    assert_eq!(ws.submit_review_preview(&mut client), ReviewAction::None);
    assert_eq!(env_state.lock().unwrap().sends.len(), 0);
    assert!(ws.review_preview.is_some());

    // Every submit shortcut must be blocked while selection and text diverge.
    for submit_key in [
        key(KeyCode::Char('s'), KeyModifiers::CONTROL),
        key(KeyCode::Char('s'), KeyModifiers::ALT),
        key(KeyCode::Enter, KeyModifiers::CONTROL),
        key(KeyCode::Enter, KeyModifiers::NONE), // Comments focus Enter
    ] {
        let act = ws.handle_key(submit_key, &mut client);
        assert_eq!(act, ReviewAction::None);
        assert!(ws.review_preview.is_some());
        assert_eq!(env_state.lock().unwrap().sends.len(), 0);
        let p = ws.review_preview.as_ref().unwrap();
        assert!(p.message_text().contains("EDITED INTRO: "));
        assert!(p.error.as_deref().unwrap_or("").contains("Cannot submit"));
    }
    let err_screen = render_ws(&mut ws, 110, 32);
    assert!(
        err_screen.contains("Cannot submit"),
        "screen:\n{err_screen}"
    );
    assert!(
        !err_screen.contains("Delivery rejected:"),
        "screen:\n{err_screen}"
    );

    // Esc + reopen with unchanged comments preserves both edits and divergence block.
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);
    assert!(ws.review_preview.is_none());
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(p.selection_diverged());
        assert!(p.message_text().contains("EDITED INTRO: "));
    }
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert!(ws.review_preview.is_some());
    assert_eq!(env_state.lock().unwrap().sends.len(), 0);

    // Resolve explicitly via Alt+R (revert selection, preserve edited text).
    let _ = ws.handle_key(key(KeyCode::Char('r'), KeyModifiers::ALT), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(!p.selection_diverged());
        assert!(!p.included_ids.contains(&stale_id));
        assert!(p.included_ids.contains(&fresh_id));
        assert!(p.message_text().contains("EDITED INTRO: "));
        assert!(p.error.is_none());
    }

    // Submit now sends preserved edits and removes ONLY fresh comment; stale comment survives.
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert!(ws.review_preview.is_none());
    let sends = env_state.lock().unwrap().sends.clone();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].text.contains("EDITED INTRO: "));
    let remaining = &ws.active_session().unwrap().comments;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, stale_id);
}

#[test]
fn edited_text_then_toggle_included_stale_comment_requires_retoggle_or_regen() {
    let repo = TempDirGuard::new("hold1-included-stale");
    let store = TempDirGuard::new("hold1-included-stale-store");
    init_repo(repo.path(), "a\nb\nc\n");
    fs::write(repo.path().join("app.rs"), "a\nunique_block\nc\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut ws = new_ws(store.path());
    ws.open_for("local", "t-a", None, None, &mut client)
        .unwrap();

    add_comment_on_row_containing(&mut ws, &mut client, "unique_block", "Stale note body");
    let stale_id = ws.active_session().unwrap().comments[0].id.clone();

    fs::write(
        repo.path().join("app.rs"),
        "a\nunique_block\nunique_block\nc\n",
    )
    .unwrap();
    let _ = ws.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client);
    assert!(ws.active_session().unwrap().comments[0].stale);

    // Open preview and opt in to the stale comment BEFORE editing text -> regenerates cleanly.
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(p.included_ids.contains(&stale_id));
        assert!(p.message_text().contains("Stale note body"));
        assert!(!p.selection_diverged());
    }

    // Switch to Message focus and edit outgoing text.
    let _ = ws.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut client);
    type_text(&mut ws, &mut client, "CUSTOM NOTE: ");
    assert!(!ws.review_preview.as_ref().unwrap().selection_diverged());

    // Toggle the ALREADY-included stale comment OFF -> divergence blocks submit, edits kept.
    let _ = ws.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(p.selection_diverged());
        assert!(!p.included_ids.contains(&stale_id));
        assert!(p.message_text().contains("CUSTOM NOTE: "));
        assert!(p.message_text().contains("Stale note body"));
    }
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    assert!(ws.review_preview.is_some());
    assert_eq!(env_state.lock().unwrap().sends.len(), 0);

    // Re-toggle stale comment back ON restores exact match and keeps edits.
    let _ = ws.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(!p.selection_diverged());
        assert!(p.included_ids.contains(&stale_id));
        assert!(p.message_text().contains("CUSTOM NOTE: "));
        assert!(p.error.is_none());
    }

    // Toggle OFF again, then explicitly regenerate with Ctrl+R.
    let _ = ws.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut client);
    assert!(ws.review_preview.as_ref().unwrap().selection_diverged());
    let _ = ws.handle_key(key(KeyCode::Char('r'), KeyModifiers::CONTROL), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(!p.selection_diverged());
        assert!(!p.message_edited);
        assert!(!p.included_ids.contains(&stale_id));
        assert!(!p.message_text().contains("Stale note body"));
        assert!(!p.message_text().contains("CUSTOM NOTE: "));
    }

    // Submit sends regenerated text without stale comment, and unsent stale comment is preserved.
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    let sends = env_state.lock().unwrap().sends.clone();
    assert_eq!(sends.len(), 1);
    assert!(!sends[0].text.contains("Stale note body"));
    assert_eq!(ws.active_session().unwrap().comments.len(), 1);
    assert_eq!(ws.active_session().unwrap().comments[0].id, stale_id);
}

#[test]
fn immediate_preview_edited_text_then_toggle_stale_comment_blocks_submit_and_preserves_edits() {
    let repo = TempDirGuard::new("hold1-immediate");
    let store = TempDirGuard::new("hold1-immediate-store");
    init_repo(repo.path(), "a\nb\nc\n");
    fs::write(repo.path().join("app.rs"), "a\nunique_block\nc\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut ws = new_ws(store.path());
    ws.open_for("local", "t-a", None, None, &mut client)
        .unwrap();

    add_comment_on_row_containing(&mut ws, &mut client, "unique_block", "Original stale");
    let stale_id = ws.active_session().unwrap().comments[0].id.clone();

    fs::write(
        repo.path().join("app.rs"),
        "a\nunique_block\nunique_block\nc\n",
    )
    .unwrap();
    let _ = ws.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client);
    assert!(ws.active_session().unwrap().comments[0].stale);

    // Edit stale comment and open immediate preview via Alt+S.
    focus_inline_comment(&mut ws, &stale_id);
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    type_text(&mut ws, &mut client, " urgent");
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::ALT), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert_eq!(p.immediate_comment_id.as_deref(), Some(stale_id.as_str()));
        assert!(p.included_ids.contains(&stale_id));
        assert!(p.message_text().contains("Original stale urgent"));
        assert!(!p.selection_diverged());
    }

    // Edit outgoing text, then toggle stale comment OFF in Comments focus.
    type_text(&mut ws, &mut client, "CUSTOM IMM: ");
    let _ = ws.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(p.selection_diverged());
        assert!(p.message_text().contains("CUSTOM IMM: "));
    }

    // Submit blocked via both Ctrl+S and Enter.
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    assert!(ws.review_preview.is_some());
    assert_eq!(env_state.lock().unwrap().sends.len(), 0);
    assert_eq!(ws.active_session().unwrap().comments.len(), 1);

    // Resolve via Alt+R (preserve edits, keep stale comment included), then send.
    let _ = ws.handle_key(key(KeyCode::Char('r'), KeyModifiers::ALT), &mut client);
    assert!(!ws.review_preview.as_ref().unwrap().selection_diverged());
    assert!(
        ws.review_preview
            .as_ref()
            .unwrap()
            .message_text()
            .contains("CUSTOM IMM: ")
    );
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    let sends = env_state.lock().unwrap().sends.clone();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].text.contains("CUSTOM IMM: "));
    assert!(sends[0].text.contains("Original stale urgent"));
    assert!(ws.active_session().unwrap().comments.is_empty());
}

#[test]
fn cached_preview_after_esc_then_edit_comment_invalidates_stale_cache_never_sends_old_body() {
    let repo = TempDirGuard::new("hold2-edit");
    let store = TempDirGuard::new("hold2-edit-store");
    init_repo(repo.path(), "fn a() {}\n");
    fs::write(repo.path().join("app.rs"), "fn a() {\n    let x = 1;\n}\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut ws = new_ws(store.path());
    ws.open_for("local", "t-a", None, None, &mut client)
        .unwrap();

    add_comment_on_first_added_line(&mut ws, &mut client, "Old body v1");
    let comment_id = ws.active_session().unwrap().comments[0].id.clone();

    // Case 1: unedited preview -> Esc -> replace comment body -> reopen must show ONLY new body.
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    assert!(
        ws.review_preview
            .as_ref()
            .unwrap()
            .message_text()
            .contains("Old body v1")
    );
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);

    focus_inline_comment(&mut ws, &comment_id);
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    replace_comment_editor_text(&mut ws, &mut client, "New body v2");
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    assert!(ws.comment_editor.is_none());

    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        let text = p.message_text();
        assert!(text.contains("New body v2"), "text:\n{text}");
        assert!(!text.contains("Old body v1"), "text:\n{text}");
        assert!(p.cache_invalidated_notice.is_some());
    }
    let screen = render_ws(&mut ws, 110, 32);
    assert!(screen.contains("invalidated"), "screen:\n{screen}");

    // Case 2: edited preview -> Esc -> edit comment body -> reopen invalidates stale edited draft.
    type_text(&mut ws, &mut client, "STALE EDITED PREFIX: ");
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);

    focus_inline_comment(&mut ws, &comment_id);
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    replace_comment_editor_text(&mut ws, &mut client, "Final body v3");
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);

    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        let text = p.message_text();
        assert!(text.contains("Final body v3"), "text:\n{text}");
        assert!(!text.contains("New body v2"), "text:\n{text}");
        assert!(!text.contains("STALE EDITED PREFIX"), "text:\n{text}");
        assert!(!p.message_edited);
        assert!(
            p.cache_invalidated_notice
                .as_deref()
                .unwrap_or("")
                .contains("edited preview draft invalidated")
        );
    }

    // Submit sends Final body v3, never old body.
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL), &mut client);
    let sends = env_state.lock().unwrap().sends.clone();
    assert_eq!(sends.len(), 1);
    assert!(sends[0].text.contains("Final body v3"));
    assert!(!sends[0].text.contains("Old body v1"));
    assert!(!sends[0].text.contains("New body v2"));
    assert!(!sends[0].text.contains("STALE EDITED PREFIX"));
    assert!(ws.active_session().unwrap().comments.is_empty());
}

#[test]
fn cached_preview_invalidated_by_stale_edit_reattach_add_refresh_action_and_immediate() {
    let repo = TempDirGuard::new("hold2-matrix");
    let store = TempDirGuard::new("hold2-matrix-store");
    init_repo(repo.path(), "a\nb\nc\n");
    fs::write(repo.path().join("app.rs"), "a\nunique_block\nc\n").unwrap();

    let (env, env_state) = Phase4Env::new(repo.path(), None);
    let mut client = StandaloneHubClient::new(Box::new(env));
    let mut ws = new_ws(store.path());
    ws.open_for("local", "t-a", None, None, &mut client)
        .unwrap();

    add_comment_on_row_containing(&mut ws, &mut client, "unique_block", "Stale v1");
    let stale_id = ws.active_session().unwrap().comments[0].id.clone();

    // Make comment stale via refresh.
    fs::write(
        repo.path().join("app.rs"),
        "a\nunique_block\nunique_block\nc\n",
    )
    .unwrap();
    let _ = ws.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client);
    assert!(ws.active_session().unwrap().comments[0].stale);

    // 1. Opt in stale comment, Esc, edit stale comment body -> reopen must drop stale opt-in & old body.
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Tab, KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char(' '), KeyModifiers::NONE), &mut client);
    assert!(
        ws.review_preview
            .as_ref()
            .unwrap()
            .included_ids
            .contains(&stale_id)
    );
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);

    focus_inline_comment(&mut ws, &stale_id);
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    replace_comment_editor_text(&mut ws, &mut client, "Stale v2");
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);

    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(!p.included_ids.contains(&stale_id));
        assert!(!p.message_text().contains("Stale v1"));
        assert!(p.cache_invalidated_notice.is_some());
    }
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);

    // 2. Reattach stale comment (now non-stale with new anchor) -> reopen includes fresh comment.
    focus_inline_comment(&mut ws, &stale_id);
    let _ = ws.handle_key(key(KeyCode::Char('a'), KeyModifiers::NONE), &mut client);
    let file_hdr = ws.active_session().unwrap().file_header_row(0).unwrap();
    ws.active_session_mut().unwrap().diff_cursor = file_hdr;
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);
    assert!(!ws.active_session().unwrap().comments[0].stale);

    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(p.included_ids.contains(&stale_id));
        assert!(p.message_text().contains("Stale v2"));
        assert!(!p.message_text().contains("STALE — original context"));
    }

    // 3. Edit batch preview text, Esc, edit comment + immediate preview (Alt+S) ignores cache;
    // then Esc + reopen batch preview sees invalidated cache.
    type_text(&mut ws, &mut client, "OLD BATCH DRAFT ");
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);

    focus_inline_comment(&mut ws, &stale_id);
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    replace_comment_editor_text(&mut ws, &mut client, "Immediate v3");
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::ALT), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(p.immediate_comment_id.is_some());
        assert!(p.message_text().contains("Immediate v3"));
        assert!(!p.message_text().contains("OLD BATCH DRAFT"));
    }
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);

    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(p.message_text().contains("Immediate v3"));
        assert!(!p.message_text().contains("OLD BATCH DRAFT"));
        assert!(p.cache_invalidated_notice.is_some());
    }
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);

    // 4. Add a new comment -> reopen invalidates cache and includes new comment.
    ws.active_session_mut().unwrap().focus = ReviewFocus::Navigator;
    let _ = ws.handle_key(key(KeyCode::Char('c'), KeyModifiers::NONE), &mut client);
    type_text(&mut ws, &mut client, "Added comment v4");
    let _ = ws.handle_key(key(KeyCode::Enter, KeyModifiers::NONE), &mut client);

    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(p.message_text().contains("Immediate v3"));
        assert!(p.message_text().contains("Added comment v4"));
        assert!(p.cache_invalidated_notice.is_some());
    }

    // 5. Switch action (SendFeedback -> Esc -> RequestChanges) invalidates cached SendFeedback draft.
    type_text(&mut ws, &mut client, "FEEDBACK ONLY ");
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char('R'), KeyModifiers::SHIFT), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert_eq!(p.action, ReviewActionKind::RequestChanges);
        assert!(p.message_text().starts_with("Request changes — Thread:"));
        assert!(!p.message_text().contains("FEEDBACK ONLY"));
        assert!(p.cache_invalidated_notice.is_some());
    }
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);

    // 6. Refresh changing snapshot_id invalidates cached draft (even without touching comment editor).
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    type_text(&mut ws, &mut client, "OLD SNAPSHOT DRAFT ");
    let _ = ws.handle_key(key(KeyCode::Esc, KeyModifiers::NONE), &mut client);
    fs::write(
        repo.path().join("app.rs"),
        "a\nunique_block\nunique_block\nunique_block\nc\n",
    )
    .unwrap();
    let _ = ws.handle_key(key(KeyCode::Char('r'), KeyModifiers::NONE), &mut client);
    let _ = ws.handle_key(key(KeyCode::Char('s'), KeyModifiers::NONE), &mut client);
    {
        let p = ws.review_preview.as_ref().unwrap();
        assert!(!p.message_text().contains("OLD SNAPSHOT DRAFT"));
    }
    // Also verify ReviewPreviewState::new contract directly when a draft from another snapshot is passed.
    {
        let p = ws.review_preview.as_ref().unwrap();
        let snap = ws.active_session().unwrap().snapshot.clone();
        let comments = ws.active_session().unwrap().comments.clone();
        assert!(p.validate_for_submit(&snap, &comments).is_ok());

        let mut modified_comments = comments.clone();
        modified_comments[0].body = "External mutation".into();
        assert!(p.comments_changed(&modified_comments));
        assert!(p.validate_for_submit(&snap, &modified_comments).is_err());

        let mut modified_snap = snap.clone();
        modified_snap.snapshot_id = "other-snap".into();
        assert!(p.validate_for_submit(&modified_snap, &comments).is_err());

        let mut modified_thread = snap;
        modified_thread.checkout.thread_id = "t-other".into();
        assert!(p.validate_for_submit(&modified_thread, &comments).is_err());
    }

    assert_eq!(env_state.lock().unwrap().sends.len(), 0);
}
