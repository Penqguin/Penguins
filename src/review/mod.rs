//! Local Thread code review snapshots, baseline resolution, and attribution (Phase 1, ADR-0017).
//!
//! # Guarantees
//! - **Read-only Git:** Never writes Git objects, refs, or the index. Uncommitted and untracked
//!   file versions are captured outside Git for later baseline reconstruction.
//! - **Trusted Thread checkout:** Resolves the originating Thread's actual checkout through the
//!   Hub/Environment without silently substituting the Project root, and fails closed for remote
//!   Environments.
//! - **Stable snapshots:** Keeps the captured view fixed while agents edit, and detects
//!   concurrent changes during capture so incomplete comparisons are explicitly flagged.
//! - **Honest attribution:** Flags shared worktrees with participating Threads and limits, and
//!   offers Turn scope only with verified file-change evidence on an exclusive checkout.

pub mod baseline;
pub mod checkout;
pub mod diff;
mod fs_util;
pub mod git_ro;
pub mod hash;
pub mod reattach;
pub mod snapshot;
pub mod store;
pub mod types;
pub mod watch;

pub use baseline::prefs::{
    ReviewLayoutPrefs, load_review_layout_prefs, load_review_layout_prefs_at,
    save_review_layout_prefs, save_review_layout_prefs_at,
};
pub use checkout::{evaluate_turn_attributions, resolve_thread_checkout};
pub use reattach::{
    file_matches_viewed_digest, reattach_comments, sync_viewed_files_with_snapshot,
    viewed_version_digest,
};
pub use snapshot::{capture_review_snapshot, capture_review_snapshot_with_hook};
pub use store::{
    MAX_NARROW_COMPLETIONS, MAX_REVIEW_HISTORY, REVIEW_STORE_DIR_ENV, begin_pending_delivery_at,
    begin_pending_delivery_versioned_at, cancel_pending_delivery_at, cleanup_all_review_history_at,
    cleanup_thread_review_at, confirm_pending_delivery_at, confirm_pending_delivery_versioned_at,
    default_review_store_dir, load_thread_review_at, record_review_action_at,
    record_review_action_versioned_at, save_review_progress_at, save_review_progress_versioned_at,
    save_unfinished_snapshot_at, save_unfinished_snapshot_versioned_at, thread_review_storage_key,
};
pub use types::*;
pub use watch::{
    NewerChangesNotice, ReviewWatchTarget, WatchOverrideEntry, detect_newer_changes,
    detect_newer_changes_for_target,
};
