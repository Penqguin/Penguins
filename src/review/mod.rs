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
pub mod git_ro;
pub mod hash;
pub mod snapshot;
pub mod types;

pub use baseline::prefs::{
    ReviewLayoutPrefs, load_review_layout_prefs, load_review_layout_prefs_at,
    save_review_layout_prefs, save_review_layout_prefs_at,
};
pub use checkout::{evaluate_turn_attributions, resolve_thread_checkout};
pub use snapshot::{capture_review_snapshot, capture_review_snapshot_with_hook};
pub use types::*;
