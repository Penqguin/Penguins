//! Hub-side Thread review pane lifecycle, fullscreen zoom, and follow-selection routing (Phase 2).

use super::super::navigation::{binary_path_quoted, resolve_client_window};
use super::super::{Core, OutboundTarget, SubscriberRole};
use super::sync_env_summary;
use crate::protocol::{EnvironmentKind, HubEvent, HubResponse, ThreadSnapshotData};
use crate::review::ReviewScope;
use crate::tmux::layout::TmuxLayout;
use crate::tmux::shell::posix_quote;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn fetch_local_review_inputs(
    core: &Arc<Mutex<Core>>,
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
    let mut core = core
        .lock()
        .map_err(|_| "Hub state is unavailable".to_owned())?;
    let env = core
        .environments
        .get_mut(env_id)
        .ok_or_else(|| format!("Unknown environment `{env_id}`."))?;
    let kind = env.summary().kind;
    if kind != EnvironmentKind::Local || env_id != "local" {
        return Err(format!(
            "Local review is unavailable for Environment `{env_id}` (remote review is deferred; zero local fallback)."
        ));
    }
    let thread = env.fetch_thread(thread_id).map_err(|e| e.to_string())?;
    let shell = env.fetch_shell().map_err(|e| e.to_string())?;
    Ok((kind, thread, shell))
}

pub(super) fn handle_resolve_thread_checkout(
    core: &Arc<Mutex<Core>>,
    env_id: &str,
    thread_id: &str,
) -> HubResponse {
    let (kind, thread, shell) = match fetch_local_review_inputs(core, env_id, thread_id) {
        Ok(inputs) => inputs,
        Err(err) => return HubResponse::Error(err),
    };
    match crate::review::resolve_thread_checkout(
        env_id,
        kind,
        &thread,
        &shell,
        &crate::review::SnapshotLimits::default(),
    ) {
        Ok((resolved, _)) => HubResponse::ThreadCheckout(resolved),
        Err(err) => HubResponse::Error(err.to_string()),
    }
}

pub(super) fn handle_capture_review_snapshot(
    core: &Arc<Mutex<Core>>,
    env_id: &str,
    thread_id: &str,
    request: &crate::review::ReviewSnapshotRequest,
) -> HubResponse {
    let (kind, thread, shell) = match fetch_local_review_inputs(core, env_id, thread_id) {
        Ok(inputs) => inputs,
        Err(err) => return HubResponse::Error(err),
    };
    match crate::review::capture_review_snapshot(env_id, kind, &thread, &shell, request) {
        Ok(snapshot) => HubResponse::ReviewSnapshot(Box::new(snapshot)),
        Err(err) => HubResponse::Error(err.to_string()),
    }
}

pub(super) fn handle_subscribe_review(
    client_id: u64,
    core: &mut Core,
    pane_id: String,
    env_id: String,
    thread_id: Option<String>,
    tx: &std::sync::mpsc::SyncSender<crate::protocol::HubWireMessage>,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) -> HubResponse {
    let trimmed_pane_id = pane_id.trim();
    if trimmed_pane_id.is_empty() {
        return HubResponse::Error("Review subscription requires a pane ID.".into());
    }
    let pane_id = trimmed_pane_id.to_owned();

    let (window_id, tmux_pane_id) = if let Some(runner) = core.tmux.as_ref() {
        let Some(binding) = core.client_windows.get(&client_id) else {
            return HubResponse::Error(
                "Review subscription requires a bound tmux pane caller.".into(),
            );
        };
        let Some(bound_tp) = binding
            .tmux_pane_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return HubResponse::Error("Review subscription requires a bound tmux pane ID.".into());
        };
        let Some(bound_win) = binding
            .window_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return HubResponse::Error(
                "Review subscription requires a verified tmux window binding.".into(),
            );
        };
        let layout = TmuxLayout::new(runner, core.session.clone());
        let (verified_win, panes) =
            match layout.validate_review_pane_in_window(Some(bound_win), bound_tp) {
                Ok(validated) => validated,
                Err(err) => return HubResponse::Error(err),
            };
        let Some(live_pane) = panes.iter().find(|p| p.tmux_pane_id == bound_tp) else {
            return HubResponse::Error(format!(
                "Review pane `{bound_tp}` was not found in window `{verified_win}`."
            ));
        };
        if live_pane.logical_id.is_empty() || live_pane.logical_id != pane_id {
            return HubResponse::Error(format!(
                "Review pane logical ID mismatch for `{bound_tp}`: expected `{}`, got `{pane_id}`.",
                live_pane.logical_id
            ));
        }
        (Some(verified_win), Some(bound_tp.to_owned()))
    } else {
        let window_id = resolve_client_window(core, client_id, None);
        let tmux_pane_id = core
            .client_windows
            .get(&client_id)
            .and_then(|b| b.tmux_pane_id.clone());
        (window_id, tmux_pane_id)
    };

    super::super::ipc::register_subscriber(
        core,
        client_id,
        SubscriberRole::ReviewPane {
            pane_id: pane_id.clone(),
            window_id,
            tmux_pane_id,
            env_id: env_id.clone(),
            thread_id: thread_id.clone(),
        },
        tx,
    );
    if let Some((pending_env, pending_tid, turn_id)) =
        core.pending_review_launch_turn.remove(&pane_id)
        && pending_env == env_id
        && thread_id.as_deref() == Some(pending_tid.as_str())
    {
        outgoing.push((
            OutboundTarget::Client { client_id },
            HubEvent::OpenReviewTarget {
                env_id: pending_env,
                thread_id: pending_tid,
                scope: None,
                fallback_turn_id: Some(turn_id),
            },
        ));
    }
    HubResponse::Ok
}

pub(super) struct OpenReviewArgs<'a> {
    pub(super) window_id: Option<&'a str>,
    pub(super) env_id: String,
    pub(super) thread_id: String,
    pub(super) scope: Option<ReviewScope>,
    pub(super) fallback_turn_id: Option<String>,
}

pub(super) fn handle_open_review(
    client_id: u64,
    core: &mut Core,
    args: OpenReviewArgs<'_>,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) -> HubResponse {
    let OpenReviewArgs {
        window_id,
        env_id,
        thread_id,
        scope,
        fallback_turn_id,
    } = args;
    let kind = match core.environments.get(&env_id) {
        Some(env) => env.summary().kind,
        None => return HubResponse::Error(format!("Unknown environment `{env_id}`.")),
    };
    if kind != EnvironmentKind::Local || env_id != "local" {
        return HubResponse::Error(format!(
            "Local review is unavailable for Environment `{env_id}` (remote review is deferred; zero local fallback)."
        ));
    }

    let thread = match core
        .environments
        .get_mut(&env_id)
        .ok_or_else(|| format!("Unknown environment `{env_id}`."))
        .and_then(|env| env.fetch_thread(&thread_id).map_err(|e| e.to_string()))
    {
        Ok(thread) => thread,
        Err(err) => {
            sync_env_summary(core, &env_id, outgoing);
            return HubResponse::Error(err);
        }
    };

    let resolved_window = resolve_client_window(core, client_id, window_id);
    if core.tmux.is_none() {
        let has_review_sub = core.subscribers.iter().any(|s| {
            matches!(
                &s.role,
                SubscriberRole::ReviewPane { window_id: sub_win, .. }
                if resolved_window.is_none() || sub_win.as_ref() == resolved_window.as_ref() || sub_win.is_none()
            )
        });
        if has_review_sub {
            outgoing.push((
                OutboundTarget::ReviewPanesInWindow {
                    window_id: resolved_window,
                },
                HubEvent::OpenReviewTarget {
                    env_id,
                    thread_id,
                    scope,
                    fallback_turn_id,
                },
            ));
            return HubResponse::Ok;
        }
        return HubResponse::Error("No tmux runner is configured for this Hub.".into());
    }

    let runner = core.tmux.as_ref().expect("checked is_some");
    let layout = TmuxLayout::new(runner, core.session.clone());
    if window_id.is_some_and(|w| !w.trim().is_empty()) && resolved_window.is_none() {
        return HubResponse::Error("Requested tmux window or pane was not found.".into());
    }
    if let Some(ref win) = resolved_window
        && !layout.session_has_window(win)
    {
        return HubResponse::Error(format!(
            "Tmux window `{win}` is not in session `{}`.",
            core.session
        ));
    }
    let win_target = resolved_window.as_deref();

    // Record the caller's pane (or active non-review pane) as the return target before opening/focusing review.
    let existing_review = layout.review_pane_in_window(win_target);
    let review_tmux_id = existing_review.as_ref().map(|p| p.tmux_pane_id.as_str());
    let caller_pane = core
        .client_windows
        .get(&client_id)
        .and_then(|b| b.tmux_pane_id.clone())
        .filter(|tp| Some(tp.as_str()) != review_tmux_id)
        .or_else(|| {
            layout
                .active_pane_in_window(win_target)
                .filter(|p| p.role != "review")
                .map(|p| p.tmux_pane_id)
        });
    if let (Some(win), Some(ret_pane)) = (resolved_window.as_ref(), caller_pane) {
        core.review_return_pane_by_window
            .insert(win.clone(), ret_pane);
    }

    if let Some(existing) = existing_review {
        core.pending_review_launch_turn.remove(&existing.logical_id);
        if let Err(err) = runner
            .run(&["select-pane", "-t", &existing.tmux_pane_id])
            .and_then(|out| if out.success { Ok(()) } else { Err(out.stderr) })
        {
            return HubResponse::Error(err);
        }
        outgoing.push((
            OutboundTarget::ReviewPanesInWindow {
                window_id: resolved_window,
            },
            HubEvent::OpenReviewTarget {
                env_id,
                thread_id,
                scope,
                fallback_turn_id,
            },
        ));
        return HubResponse::Ok;
    }

    let raw_dir = PathBuf::from(
        thread
            .meta
            .worktree_path
            .as_deref()
            .unwrap_or(&thread.project_root),
    );
    let directory = if raw_dir.exists() {
        raw_dir
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    };

    core.pane_counter += 1;
    let logical_pane_id = format!("review-{}", core.pane_counter);
    let fallback_turn = fallback_turn_id
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    let cmd = core.review_command_override.clone().unwrap_or_else(|| {
        review_pane_command(
            core.review_binary_override.as_deref(),
            &core.socket_path,
            &logical_pane_id,
            &env_id,
            &thread_id,
            scope.as_ref(),
            fallback_turn.as_deref(),
        )
    });

    match layout.open_review_pane_in_window(win_target, &logical_pane_id, &directory, &cmd) {
        Ok(_) => {
            if let Some(turn_id) = fallback_turn {
                core.pending_review_launch_turn
                    .insert(logical_pane_id, (env_id, thread_id, turn_id));
            }
            HubResponse::Ok
        }
        Err(err) => HubResponse::Error(err),
    }
}

struct VerifiedReviewCaller {
    window_id: String,
    tmux_pane_id: String,
    logical_pane_id: String,
}

fn verify_bound_review_caller(
    client_id: u64,
    core: &Core,
    supplied_window_id: Option<&str>,
    supplied_tmux_pane_id: Option<&str>,
) -> Result<VerifiedReviewCaller, String> {
    let Some(runner) = core.tmux.as_ref() else {
        return Err("Tmux is unavailable.".into());
    };
    let Some((sub_pane_id, sub_window_id, sub_tmux_pane_id)) =
        core.subscribers.iter().find_map(|s| match &s.role {
            SubscriberRole::ReviewPane {
                pane_id,
                window_id,
                tmux_pane_id,
                ..
            } if s.id == client_id => {
                Some((pane_id.clone(), window_id.clone(), tmux_pane_id.clone()))
            }
            _ => None,
        })
    else {
        return Err("Review pane action requires a subscribed ReviewPane caller.".into());
    };
    let Some(binding) = core.client_windows.get(&client_id) else {
        return Err("Review pane action requires a bound tmux pane caller.".into());
    };
    let bound_tp = binding
        .tmux_pane_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Review caller is missing a bound tmux pane ID.".to_owned())?;
    let bound_win = binding
        .window_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Review caller is missing a bound tmux window ID.".to_owned())?;
    if sub_tmux_pane_id.as_deref() != Some(bound_tp) {
        return Err("Review caller tmux pane binding mismatched.".into());
    }
    if sub_window_id.as_deref() != Some(bound_win) {
        return Err("Review caller window binding mismatched.".into());
    }
    if let Some(win) = supplied_window_id.map(str::trim).filter(|s| !s.is_empty())
        && win != bound_win
    {
        return Err(format!(
            "Refusing review action for window `{win}` from caller bound to `{bound_win}`."
        ));
    }
    if let Some(tp) = supplied_tmux_pane_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && tp != bound_tp
    {
        return Err(format!(
            "Refusing review action for pane `{tp}` from caller bound to `{bound_tp}`."
        ));
    }
    let layout = TmuxLayout::new(runner, core.session.clone());
    let (verified_win, panes) = layout.validate_review_pane_in_window(Some(bound_win), bound_tp)?;
    let Some(live_pane) = panes.iter().find(|p| p.tmux_pane_id == bound_tp) else {
        return Err(format!(
            "Review pane `{bound_tp}` was not found in window `{verified_win}`."
        ));
    };
    if live_pane.role != "review" {
        return Err(format!(
            "Refusing review action on `{bound_tp}` with role `{}`.",
            live_pane.role
        ));
    }
    if live_pane.logical_id.is_empty() || live_pane.logical_id != sub_pane_id {
        return Err(format!(
            "Review pane logical ID mismatch for `{bound_tp}`: expected `{sub_pane_id}`, found `{}`.",
            live_pane.logical_id
        ));
    }
    Ok(VerifiedReviewCaller {
        window_id: verified_win,
        tmux_pane_id: bound_tp.to_owned(),
        logical_pane_id: sub_pane_id,
    })
}

pub(super) fn handle_toggle_review_fullscreen(
    client_id: u64,
    core: &mut Core,
    window_id: Option<&str>,
    tmux_pane_id: Option<&str>,
) -> HubResponse {
    let verified = match verify_bound_review_caller(client_id, core, window_id, tmux_pane_id) {
        Ok(v) => v,
        Err(err) => return HubResponse::Error(err),
    };
    let runner = core
        .tmux
        .as_ref()
        .expect("checked in verify_bound_review_caller");
    let layout = TmuxLayout::new(runner, core.session.clone());
    match layout.toggle_review_fullscreen(Some(&verified.window_id), &verified.tmux_pane_id) {
        Ok(zoomed) => HubResponse::ReviewFullscreen { zoomed },
        Err(err) => HubResponse::Error(err),
    }
}

pub(super) fn handle_return_from_review(
    client_id: u64,
    core: &mut Core,
    window_id: Option<&str>,
    tmux_pane_id: Option<&str>,
    close_pane: bool,
) -> HubResponse {
    let verified = match verify_bound_review_caller(client_id, core, window_id, tmux_pane_id) {
        Ok(v) => v,
        Err(err) => return HubResponse::Error(err),
    };
    let runner = core
        .tmux
        .as_ref()
        .expect("checked in verify_bound_review_caller");
    let layout = TmuxLayout::new(runner, core.session.clone());
    let preferred_return = core
        .review_return_pane_by_window
        .get(&verified.window_id)
        .map(String::as_str);
    match layout.return_from_review(
        Some(&verified.window_id),
        &verified.tmux_pane_id,
        preferred_return,
        close_pane,
    ) {
        Ok(()) => {
            if close_pane {
                core.review_return_pane_by_window
                    .remove(&verified.window_id);
                core.pending_review_launch_turn
                    .remove(&verified.logical_pane_id);
            }
            HubResponse::Ok
        }
        Err(err) => HubResponse::Error(err),
    }
}

pub(super) fn notify_review_follow(
    core: &Core,
    window_id: Option<String>,
    env_id: String,
    thread_id: String,
    outgoing: &mut Vec<(OutboundTarget, HubEvent)>,
) {
    let has_review = core.subscribers.iter().any(|s| {
        matches!(
            &s.role,
            SubscriberRole::ReviewPane { window_id: sub_win, .. }
            if match (&window_id, sub_win) {
                (Some(target), Some(sub)) => target == sub,
                (None, _) => true,
                (Some(_), None) => false,
            }
        )
    });
    if has_review {
        outgoing.push((
            OutboundTarget::ReviewPanesInWindow { window_id },
            HubEvent::FollowReviewTarget { env_id, thread_id },
        ));
    }
}

fn review_pane_command(
    binary_override: Option<&std::path::Path>,
    socket_path: &std::path::Path,
    pane_id: &str,
    env_id: &str,
    thread_id: &str,
    scope: Option<&ReviewScope>,
    fallback_turn_id: Option<&str>,
) -> String {
    let scope_flag = match scope {
        Some(ReviewScope::Auto) => " --scope auto".to_owned(),
        Some(ReviewScope::Uncommitted) => " --scope uncommitted".to_owned(),
        Some(ReviewScope::SinceReview) => " --scope since-review".to_owned(),
        Some(ReviewScope::Branch {
            base_ref: Some(base),
        }) => format!(" --scope {}", posix_quote(&format!("branch:{base}"))),
        Some(ReviewScope::Branch { base_ref: None }) => " --scope branch".to_owned(),
        _ => String::new(),
    };
    let turn_flag = fallback_turn_id
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| format!(" --fallback-turn {}", posix_quote(t)))
        .unwrap_or_default();
    let binary = binary_override
        .map(|p| posix_quote(&p.to_string_lossy()))
        .unwrap_or_else(binary_path_quoted);
    format!(
        "{binary} __review --socket {} --pane-id {} --env {} --thread {}{scope_flag}{turn_flag}",
        posix_quote(&socket_path.to_string_lossy()),
        posix_quote(pane_id),
        posix_quote(env_id),
        posix_quote(thread_id),
    )
}
