//! Shared thread classification, sorting, descendant summaries, and fuzzy/status search
//! used by both [`super::sidebar::Sidebar`] and [`super::tree::TreeModal`].

use crate::protocol::{AttentionState, SidebarProjectNode, SidebarThreadNode, WorkflowSummary};
use std::collections::BTreeSet;

/// Disjoint top-level Sidebar section for each root thread per Environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SidebarSection {
    Running,
    Unsettled,
    Settled,
}

impl SidebarSection {
    pub const ALL: [Self; 3] = [Self::Running, Self::Unsettled, Self::Settled];

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Unsettled => "Unsettled",
            Self::Settled => "Settled",
        }
    }
}

/// Compact summary of activity/attention across a set of nodes (used for collapsed rows).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DescendantSummary {
    pub blocked: bool,
    pub failed: bool,
    pub working: bool,
    pub unread: bool,
    pub deferred: bool,
    pub queued: usize,
}

impl DescendantSummary {
    pub fn merge(&mut self, other: Self) {
        self.blocked |= other.blocked;
        self.failed |= other.failed;
        self.working |= other.working;
        self.unread |= other.unread;
        self.deferred |= other.deferred;
        self.queued += other.queued;
    }

    pub fn include_node(&mut self, node: &SidebarThreadNode) {
        match node.attention.state {
            AttentionState::Blocked => self.blocked = true,
            AttentionState::Failed => self.failed = true,
            AttentionState::Working => self.working = true,
            AttentionState::DoneUnread => self.unread = true,
            AttentionState::Idle => {}
        }
        self.blocked |= node.attention.bubbled_blocked;
        self.deferred |= node.attention.has_deferred;
        self.queued += node.attention.queued_count;
    }

    /// Summarizes all strict descendants of `node` (excluding `node` itself, except its
    /// `bubbled_blocked` flag which comes from descendants).
    pub fn of_descendants(node: &SidebarThreadNode) -> Self {
        let mut summary = Self {
            blocked: node.attention.bubbled_blocked,
            ..Self::default()
        };
        for child in &node.children {
            summary.include_subtree(child);
        }
        summary
    }

    /// Summarizes `node` and all of its descendants recursively.
    pub fn of_subtree(node: &SidebarThreadNode) -> Self {
        let mut summary = Self::default();
        summary.include_subtree(node);
        summary
    }

    pub fn include_subtree(&mut self, node: &SidebarThreadNode) {
        self.include_node(node);
        for child in &node.children {
            self.include_subtree(child);
        }
    }
}

/// Returns `true` when `node` itself has an active run or `Working` state (including blocked active).
pub fn is_node_actively_running(node: &SidebarThreadNode) -> bool {
    node.meta.active_run_id.is_some() || node.attention.state == AttentionState::Working
}

/// Returns `true` when `node` or any descendant has an active run or `Working` state.
pub fn is_subtree_running(node: &SidebarThreadNode) -> bool {
    is_node_actively_running(node) || node.children.iter().any(is_subtree_running)
}

/// Returns `true` when `node` or any descendant has unresolved attention:
/// `Blocked`, `Failed`, `DoneUnread`, `has_deferred`, `queued_count > 0`, or `bubbled_blocked`.
pub fn has_unresolved_attention(node: &SidebarThreadNode) -> bool {
    matches!(
        node.attention.state,
        AttentionState::Blocked | AttentionState::Failed | AttentionState::DoneUnread
    ) || node.attention.has_deferred
        || node.attention.queued_count > 0
        || node.attention.bubbled_blocked
        || node.children.iter().any(has_unresolved_attention)
}

/// Classifies a root thread into exactly one of `Running`, `Unsettled`, or `Settled`.
pub fn classify_root(node: &SidebarThreadNode) -> SidebarSection {
    if is_subtree_running(node) {
        SidebarSection::Running
    } else if !node.meta.settled || has_unresolved_attention(node) {
        SidebarSection::Unsettled
    } else {
        SidebarSection::Settled
    }
}

/// Urgency rank for sorting threads/projects: lower sorts earlier.
///
/// Order: `Blocked` (0) > `Failed` (1) > `Working` (2) > `DoneUnread` (3)
/// > `deferred`/`queued` (4) > `Idle` (5).
pub fn node_attention_rank(node: &SidebarThreadNode) -> u8 {
    if node.attention.state != AttentionState::Idle {
        node.attention.state.priority_rank()
    } else if node.attention.bubbled_blocked {
        AttentionState::Blocked.priority_rank()
    } else if node.attention.has_deferred || node.attention.queued_count > 0 {
        4
    } else {
        5
    }
}

/// Lowest (most urgent) attention rank across `node` and all of its descendants.
pub fn subtree_attention_rank(node: &SidebarThreadNode) -> u8 {
    node.children
        .iter()
        .fold(node_attention_rank(node), |best, child| {
            best.min(subtree_attention_rank(child))
        })
}

/// Most recent `updated_at` timestamp string across `node` and all of its descendants.
pub fn subtree_latest_activity(node: &SidebarThreadNode) -> Option<&str> {
    let mut best = node.meta.updated_at.as_deref();
    for child in &node.children {
        if let Some(child_ts) = subtree_latest_activity(child)
            && best.is_none_or(|b| child_ts > b)
        {
            best = Some(child_ts);
        }
    }
    best
}

/// Initial selection rank for `/tree`: attention strictly before running, then idle.
///
/// Order: `Blocked` (0) > `Failed` (1) > `DoneUnread` (2) > `deferred`/`queued` (3)
/// > `Running` (`active_run_id` or `Working`) (4) > `Idle` (5).
pub fn tree_initial_select_rank(node: &SidebarThreadNode) -> u8 {
    match node.attention.state {
        AttentionState::Blocked => 0,
        AttentionState::Failed => 1,
        AttentionState::DoneUnread => 2,
        AttentionState::Working => 4,
        AttentionState::Idle => {
            if node.attention.has_deferred || node.attention.queued_count > 0 {
                3
            } else if node.meta.active_run_id.is_some() {
                4
            } else {
                5
            }
        }
    }
}

/// Parsed search query supporting combined fuzzy text and `is:*` status filters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchQuery {
    terms: Vec<SearchTerm>,
}

/// Triage-derived monitoring counts computed from the same snapshot and filter as Sidebar/Tree (ADR-0014).
///
/// Counts each running job once by `(env_id, thread_id)`. A parent highlighted by a blocked
/// descendant (`bubbled_blocked`) raises attention without becoming an extra running job.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MonitoringSummary {
    pub running_jobs: usize,
    pub blocked: usize,
    pub failed: usize,
    pub unread: usize,
    pub deferred: usize,
    pub queued: usize,
    pub unsettled_roots: usize,
    pub settled_roots: usize,
    pub visible_threads: usize,
}

impl MonitoringSummary {
    pub fn from_projects(projects: &[SidebarProjectNode], query: &SearchQuery) -> Self {
        let mut out = Self::default();
        let mut running_ids: BTreeSet<(String, String)> = BTreeSet::new();
        let mut seen_ids: BTreeSet<(String, String)> = BTreeSet::new();
        let mut roots = BTreeSet::new();
        for proj in projects {
            for root in &proj.threads {
                let root_section = classify_root(root);
                let ctx = SearchContext {
                    env_label: &proj.env_id,
                    project_title: &proj.title,
                    root_section,
                    ancestors: &[],
                };
                if !query.match_node(root, &ctx).visible
                    || !roots.insert((&proj.env_id, &root.meta.thread_id))
                {
                    continue;
                }
                match root_section {
                    SidebarSection::Unsettled => out.unsettled_roots += 1,
                    SidebarSection::Settled => out.settled_roots += 1,
                    SidebarSection::Running => {}
                }
                Self::visit(
                    &proj.env_id,
                    &proj.title,
                    root_section,
                    root,
                    &[],
                    query,
                    &mut running_ids,
                    &mut seen_ids,
                    &mut out,
                );
            }
        }
        out.running_jobs = running_ids.len();
        out.visible_threads = seen_ids.len();
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn visit(
        env_id: &str,
        project_title: &str,
        root_section: SidebarSection,
        node: &SidebarThreadNode,
        ancestors: &[&SidebarThreadNode],
        query: &SearchQuery,
        running_ids: &mut BTreeSet<(String, String)>,
        seen_ids: &mut BTreeSet<(String, String)>,
        out: &mut Self,
    ) {
        let ctx = SearchContext {
            env_label: env_id,
            project_title,
            root_section,
            ancestors,
        };
        if query.node_matches(node, &ctx) {
            let key = (env_id.to_owned(), node.meta.thread_id.clone());
            if seen_ids.insert(key.clone()) {
                if is_node_actively_running(node) {
                    running_ids.insert(key);
                }
                match node.attention.state {
                    AttentionState::Blocked => out.blocked += 1,
                    AttentionState::Failed => out.failed += 1,
                    AttentionState::DoneUnread => out.unread += 1,
                    AttentionState::Working | AttentionState::Idle => {}
                }
                if node.attention.has_deferred {
                    out.deferred += 1;
                }
                out.queued += node.attention.queued_count;
            }
        }
        let mut next_ancestors = Vec::with_capacity(ancestors.len() + 1);
        next_ancestors.extend_from_slice(ancestors);
        next_ancestors.push(node);
        for child in &node.children {
            Self::visit(
                env_id,
                project_title,
                root_section,
                child,
                &next_ancestors,
                query,
                running_ids,
                seen_ids,
                out,
            );
        }
    }

    pub fn format_compact(&self) -> String {
        let mut parts = Vec::new();
        if self.running_jobs > 0 {
            parts.push(format!("{} run", self.running_jobs));
        }
        if self.blocked > 0 {
            parts.push(format!("{} blk", self.blocked));
        }
        if self.failed > 0 {
            parts.push(format!("{} fail", self.failed));
        }
        if self.unread > 0 {
            parts.push(format!("{} unrd", self.unread));
        }
        if self.unsettled_roots > 0 {
            parts.push(format!("{} uns", self.unsettled_roots));
        }
        if self.settled_roots > 0 {
            parts.push(format!("{} set", self.settled_roots));
        }
        if parts.is_empty() {
            "0".into()
        } else {
            parts.join(" · ")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SearchTerm {
    IsRunning,
    IsUnread,
    IsBlocked,
    IsFailed,
    IsDeferred,
    IsSide,
    IsSubagent,
    IsUnsettled,
    IsSettled,
    Project(String),
    Branch(String),
    Text(String),
}

/// Contextual text/section info inherited from environment, project, root, and ancestors.
pub struct SearchContext<'a> {
    pub env_label: &'a str,
    pub project_title: &'a str,
    pub root_section: SidebarSection,
    pub ancestors: &'a [&'a SidebarThreadNode],
}

/// Result of matching a thread subtree against a [`SearchQuery`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubtreeMatch {
    /// Whether this node (or a descendant) should be shown.
    pub visible: bool,
    /// Whether a strict descendant matched specifically on its own attributes (so this node
    /// should auto-expand temporarily to reveal it during search).
    pub expand_for_descendant: bool,
}

impl SearchQuery {
    pub fn parse(raw: &str) -> Self {
        let lower = raw.trim().to_ascii_lowercase();
        let terms = lower
            .split_whitespace()
            .map(|token| match token {
                "is:running" | "is:active" => SearchTerm::IsRunning,
                "is:unread" => SearchTerm::IsUnread,
                "is:blocked" => SearchTerm::IsBlocked,
                "is:failed" => SearchTerm::IsFailed,
                "is:deferred" => SearchTerm::IsDeferred,
                "is:side" => SearchTerm::IsSide,
                "is:subagent" => SearchTerm::IsSubagent,
                "is:unsettled" => SearchTerm::IsUnsettled,
                "is:settled" => SearchTerm::IsSettled,
                other => {
                    if let Some(proj) = other.strip_prefix("project:") {
                        SearchTerm::Project(proj.to_owned())
                    } else if let Some(branch) = other.strip_prefix("branch:") {
                        SearchTerm::Branch(branch.to_owned())
                    } else {
                        SearchTerm::Text(other.to_owned())
                    }
                }
            })
            .collect();
        Self { terms }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn has_status_filter(&self) -> bool {
        self.terms.iter().any(|t| !matches!(t, SearchTerm::Text(_)))
    }

    pub fn env_label_matches(&self, env_label: &str) -> bool {
        !self.has_status_filter()
            && self.terms.iter().all(|t| match t {
                SearchTerm::Text(needle) => fuzzy_matches(env_label, needle),
                _ => false,
            })
    }

    pub fn workflow_matches(&self, wf: &WorkflowSummary, env_label: &str) -> bool {
        if self.is_empty() {
            return true;
        }
        self.terms.iter().all(|term| match term {
            SearchTerm::IsRunning => wf.attention == AttentionState::Working,
            SearchTerm::IsUnread => wf.attention == AttentionState::DoneUnread,
            SearchTerm::IsBlocked => wf.attention == AttentionState::Blocked,
            SearchTerm::IsFailed => wf.attention == AttentionState::Failed,
            SearchTerm::IsDeferred
            | SearchTerm::IsSide
            | SearchTerm::IsSubagent
            | SearchTerm::IsUnsettled
            | SearchTerm::IsSettled
            | SearchTerm::Project(_)
            | SearchTerm::Branch(_) => false,
            SearchTerm::Text(needle) => {
                fuzzy_matches(&wf.title, needle)
                    || fuzzy_matches(&wf.status, needle)
                    || (!env_label.is_empty() && fuzzy_matches(env_label, needle))
            }
        })
    }

    /// Evaluates whether `node` should be included when filtering, and whether it must expand
    /// to show a matching descendant.
    pub fn match_node(&self, node: &SidebarThreadNode, ctx: &SearchContext<'_>) -> SubtreeMatch {
        if self.is_empty() {
            return SubtreeMatch {
                visible: true,
                expand_for_descendant: false,
            };
        }
        let own_match = self.node_matches(node, ctx);

        let mut next_ancestors = Vec::with_capacity(ctx.ancestors.len() + 1);
        next_ancestors.extend_from_slice(ctx.ancestors);
        next_ancestors.push(node);
        let child_ctx = SearchContext {
            env_label: ctx.env_label,
            project_title: ctx.project_title,
            root_section: ctx.root_section,
            ancestors: &next_ancestors,
        };
        let mut any_child_specific = false;
        let mut any_child_visible = false;
        for child in &node.children {
            let cm = self.match_node(child, &child_ctx);
            if cm.visible {
                any_child_visible = true;
                if cm.expand_for_descendant
                    || (self.node_matches(child, &child_ctx) && self.node_has_specific_match(child))
                {
                    any_child_specific = true;
                }
            }
        }

        let visible = own_match || any_child_visible;
        let expand_for_descendant = any_child_specific || (!own_match && any_child_visible);
        SubtreeMatch {
            visible,
            expand_for_descendant,
        }
    }

    /// Returns whether `node` directly satisfies every term of the query, given `ctx`.
    /// Status terms always check `node` itself (with `is:unsettled` / `is:settled` reflecting
    /// the root's classification). Text terms may match `node`, `project_title`, `env_label`,
    /// or an ancestor's title/branch/kind.
    pub fn node_matches(&self, node: &SidebarThreadNode, ctx: &SearchContext<'_>) -> bool {
        self.terms.iter().all(|term| match term {
            SearchTerm::IsRunning => is_node_actively_running(node),
            SearchTerm::IsUnread => node.attention.state == AttentionState::DoneUnread,
            SearchTerm::IsBlocked => node.attention.state == AttentionState::Blocked,
            SearchTerm::IsFailed => node.attention.state == AttentionState::Failed,
            SearchTerm::IsDeferred => node.attention.has_deferred,
            SearchTerm::IsSide => node.meta.is_side_chat(),
            SearchTerm::IsSubagent => node.meta.is_subagent(),
            SearchTerm::IsUnsettled => ctx.root_section == SidebarSection::Unsettled,
            SearchTerm::IsSettled => ctx.root_section == SidebarSection::Settled,
            SearchTerm::Project(needle) => {
                fuzzy_matches(ctx.project_title, needle)
                    || fuzzy_matches(&node.meta.project_id, needle)
            }
            SearchTerm::Branch(needle) => node
                .meta
                .branch
                .as_deref()
                .is_some_and(|b| fuzzy_matches(b, needle)),
            SearchTerm::Text(needle) => {
                node_text_matches(node, needle)
                    || fuzzy_matches(ctx.project_title, needle)
                    || (!ctx.env_label.is_empty() && fuzzy_matches(ctx.env_label, needle))
                    || ctx.ancestors.iter().any(|a| node_text_matches(a, needle))
            }
        })
    }

    /// Returns `true` if at least one term matches `node`'s own attributes (not solely inherited
    /// from its project/env/ancestors or root section bucket).
    fn node_has_specific_match(&self, node: &SidebarThreadNode) -> bool {
        self.terms.iter().any(|term| match term {
            SearchTerm::IsRunning => is_node_actively_running(node),
            SearchTerm::IsUnread => node.attention.state == AttentionState::DoneUnread,
            SearchTerm::IsBlocked => node.attention.state == AttentionState::Blocked,
            SearchTerm::IsFailed => node.attention.state == AttentionState::Failed,
            SearchTerm::IsDeferred => node.attention.has_deferred,
            SearchTerm::IsSide => node.meta.is_side_chat(),
            SearchTerm::IsSubagent => node.meta.is_subagent(),
            SearchTerm::Branch(needle) => node
                .meta
                .branch
                .as_deref()
                .is_some_and(|b| fuzzy_matches(b, needle)),
            SearchTerm::IsUnsettled | SearchTerm::IsSettled | SearchTerm::Project(_) => false,
            SearchTerm::Text(needle) => node_text_matches(node, needle),
        })
    }

    /// Checks whether a root thread subtree has any visible match.
    pub fn root_matches(
        &self,
        root: &SidebarThreadNode,
        env_label: &str,
        project_title: &str,
        root_section: SidebarSection,
    ) -> bool {
        if self.is_empty() {
            return true;
        }
        let ctx = SearchContext {
            env_label,
            project_title,
            root_section,
            ancestors: &[],
        };
        self.match_node(root, &ctx).visible
    }
}

fn node_text_matches(node: &SidebarThreadNode, needle: &str) -> bool {
    fuzzy_matches(&node.meta.title, needle)
        || fuzzy_matches(node.meta.kind_label(), needle)
        || node
            .meta
            .branch
            .as_deref()
            .is_some_and(|b| fuzzy_matches(b, needle))
}

pub fn fuzzy_matches(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let lower = haystack.to_ascii_lowercase();
    if lower.contains(needle) {
        return true;
    }
    let mut chars = needle.chars();
    let Some(mut target) = chars.next() else {
        return true;
    };
    for ch in lower.chars() {
        if ch == target {
            match chars.next() {
                Some(next) => target = next,
                None => return true,
            }
        }
    }
    false
}
