//! Persisted secret-free workspace state for chat navigation.
//!
//! Stores per-Project New chat defaults, per-Thread Side chat preferences (open state,
//! preferred width, selected Side chat, scroll positions), per-window left Sidebar
//! visibility/width, unsent Drafts, and the last workspace view used exclusively by
//! explicit `--resume`.
//!
//! Set `PENGUINS_STATE_PATH` to isolate tests or alternate profiles.
//!
//! Concurrent panes and the Hub persist safely via an exclusive advisory lock file
//! (`.lock`) with read/merge/write of only modified keys and private `0600` temp files.

use crate::protocol::{InteractionMode, ModelSelection, RuntimeMode, WorkspaceTarget};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Remembered defaults for starting a New chat in a given Project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectDefaults {
    pub model: Option<ModelSelection>,
    pub branch: Option<String>,
    pub workspace: WorkspaceTarget,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
}

/// Remembered UI layout and selection preferences for a saved parent Thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThreadViewPrefs {
    pub side_open: bool,
    pub side_width: u16,
    pub selected_side_chat_id: Option<String>,
    pub side_new_mode: bool,
    pub scroll_from_bottom: usize,
    pub side_scroll_by_id: BTreeMap<String, usize>,
}

impl Default for ThreadViewPrefs {
    fn default() -> Self {
        Self {
            side_open: false,
            side_width: 48,
            selected_side_chat_id: None,
            side_new_mode: false,
            scroll_from_bottom: 0,
            side_scroll_by_id: BTreeMap::new(),
        }
    }
}

/// Last viewed workspace state restored only when launching with explicit `--resume`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LastWorkspaceView {
    pub env_id: String,
    pub project_id: Option<String>,
    pub thread_id: Option<String>,
    pub side_open: bool,
    pub selected_side_chat_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ThreadPrefsDelta {
    side_open: bool,
    side_width: bool,
    selected_side_chat_id: bool,
    side_new_mode: bool,
    scroll_from_bottom: bool,
    side_scroll_keys: BTreeSet<String>,
}

impl ThreadPrefsDelta {
    fn is_empty(&self) -> bool {
        !self.side_open
            && !self.side_width
            && !self.selected_side_chat_id
            && !self.side_new_mode
            && !self.scroll_from_bottom
            && self.side_scroll_keys.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
struct DirtyKeys {
    project_defaults: BTreeSet<String>,
    thread_prefs: BTreeMap<String, ThreadPrefsDelta>,
    window_sidebar_visible: BTreeSet<String>,
    window_sidebar_width: BTreeSet<String>,
    drafts: BTreeSet<String>,
    pending_side_chat_targets: BTreeSet<String>,
    last_workspace_scopes: BTreeSet<String>,
}

impl DirtyKeys {
    fn is_empty(&self) -> bool {
        self.project_defaults.is_empty()
            && self.thread_prefs.is_empty()
            && self.window_sidebar_visible.is_empty()
            && self.window_sidebar_width.is_empty()
            && self.drafts.is_empty()
            && self.pending_side_chat_targets.is_empty()
            && self.last_workspace_scopes.is_empty()
    }

    fn clear(&mut self) {
        self.project_defaults.clear();
        self.thread_prefs.clear();
        self.window_sidebar_visible.clear();
        self.window_sidebar_width.clear();
        self.drafts.clear();
        self.pending_side_chat_targets.clear();
        self.last_workspace_scopes.clear();
    }
}

/// Compare-and-swap expectation for `pending_side_chat_targets` executed atomically under the
/// workspace state file lock.
#[derive(Clone, Copy, Debug)]
pub struct SideTargetCas<'a> {
    pub env_id: &'a str,
    pub parent_thread_id: &'a str,
    pub expected: Option<&'a str>,
    pub next: Option<&'a str>,
}

/// Atomic compare-and-swap operation on a delivery key, optional Side chat target, and drafts.
#[derive(Clone, Copy, Debug)]
pub struct DeliveryCas<'a> {
    pub key: &'a str,
    pub expected: Option<&'a str>,
    pub next: Option<&'a str>,
    /// Clears `key` only when the on-disk draft matches either `submitted` or `baseline`.
    pub clear_draft_if_matches: Option<(&'a str, &'a str, &'a str)>,
    pub expected_draft: Option<(&'a str, &'a str)>,
    pub restore_draft_if_empty: Option<(&'a str, &'a str)>,
    pub side_target: Option<SideTargetCas<'a>>,
}

/// Root persisted workspace state structure.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceState {
    pub project_defaults: BTreeMap<String, ProjectDefaults>,
    pub thread_prefs: BTreeMap<String, ThreadViewPrefs>,
    pub window_sidebar_visible: BTreeMap<String, bool>,
    pub window_sidebar_width: BTreeMap<String, u16>,
    pub drafts: BTreeMap<String, String>,
    pub pending_side_chat_targets: BTreeMap<String, String>,
    pub last_workspace_by_scope: BTreeMap<String, LastWorkspaceView>,

    #[serde(skip)]
    path: Option<PathBuf>,
    #[serde(skip)]
    dirty: DirtyKeys,
}

impl PartialEq for WorkspaceState {
    fn eq(&self, other: &Self) -> bool {
        self.project_defaults == other.project_defaults
            && self.thread_prefs == other.thread_prefs
            && self.window_sidebar_visible == other.window_sidebar_visible
            && self.window_sidebar_width == other.window_sidebar_width
            && self.drafts == other.drafts
            && self.pending_side_chat_targets == other.pending_side_chat_targets
            && self.last_workspace_by_scope == other.last_workspace_by_scope
    }
}

impl Eq for WorkspaceState {}

impl WorkspaceState {
    /// Returns the resolved state file path, honoring `PENGUINS_STATE_PATH` first.
    pub fn default_path() -> Option<PathBuf> {
        if let Ok(explicit) = std::env::var("PENGUINS_STATE_PATH")
            && !explicit.is_empty()
        {
            return Some(PathBuf::from(explicit));
        }
        if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
            && !xdg.is_empty()
        {
            return Some(PathBuf::from(xdg).join("penguins/state.json"));
        }
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join(".local/state/penguins/state.json"))
    }

    /// Creates an in-memory-only state that never reads or writes the filesystem.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Loads state from the resolved default path (attaching that path for future saves).
    pub fn load_default() -> Self {
        match Self::default_path() {
            Some(path) => Self::for_path(path),
            None => Self::default(),
        }
    }

    /// Loads state from `path` (or initializes empty if missing), attaching `path` for saves.
    pub fn for_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let mut state = Self::load_from_path(&path).unwrap_or_default();
        state.path = Some(path);
        state.dirty.clear();
        state
    }

    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path).map_err(|e| format!("read state: {e}"))?;
        let mut state: Self =
            serde_json::from_str(&raw).map_err(|e| format!("parse state: {e}"))?;
        state.path = Some(path.to_path_buf());
        state.dirty.clear();
        Ok(state)
    }

    /// Returns the backing file path, if persistence is enabled for this instance.
    pub fn backing_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Refreshes untouched keys from disk while preserving any unsaved local dirty edits.
    /// No-op for in-memory instances.
    pub fn reload_preserving_dirty(&mut self) -> Result<(), String> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        let mut disk = with_state_lock(&path, read_existing_or_default)?;
        apply_delta(&mut disk, self, &self.dirty);
        self.sync_from_merged(disk);
        Ok(())
    }

    /// Returns `true` when unsaved in-memory edits are waiting to be flushed to disk.
    pub fn has_dirty(&self) -> bool {
        !self.dirty.is_empty()
    }

    pub fn draft_is_dirty(&self, key: &str) -> bool {
        self.dirty.drafts.contains(key)
    }

    /// Atomically compares and updates or clears a delivery key (and optional Side chat target)
    /// under the state file lock.
    pub fn cas_delivery_key(&mut self, op: DeliveryCas<'_>) -> Result<bool, String> {
        let side_key = op
            .side_target
            .map(|st| Self::thread_key(st.env_id, st.parent_thread_id));
        let Some(path) = self.path.clone() else {
            let current = self
                .drafts
                .get(op.key)
                .map(String::as_str)
                .filter(|s| !s.is_empty());
            if !self.dirty.drafts.contains(op.key) && current != op.expected {
                return Ok(false);
            }
            if let Some(st) = op.side_target
                && self.get_pending_side_chat_target(st.env_id, st.parent_thread_id) != st.expected
            {
                return Ok(false);
            }
            if let Some((dk, expected_val)) = op.expected_draft
                && !self.dirty.drafts.contains(dk)
                && self.get_draft(dk) != expected_val
            {
                return Ok(false);
            }
            match op.next {
                Some(v) => self.set_draft(op.key.to_owned(), v),
                None => self.clear_draft(op.key.to_owned()),
            }
            if let Some(st) = op.side_target {
                self.set_pending_side_chat_target(st.env_id, st.parent_thread_id, st.next);
            }
            if let Some((dk, submitted, baseline)) = op.clear_draft_if_matches {
                let cur = self.get_draft(dk);
                if cur == submitted || cur == baseline {
                    self.clear_draft(dk.to_owned());
                }
            }
            if let Some((draft_key, draft_val)) = op.restore_draft_if_empty {
                let checked = op.expected_draft.is_some_and(|(ek, _)| ek == draft_key);
                if checked || self.get_draft(draft_key).is_empty() {
                    self.set_draft(draft_key.to_owned(), draft_val);
                }
            }
            self.dirty = Default::default();
            return Ok(true);
        };
        let mut delta = std::mem::take(&mut self.dirty);
        delta.drafts.remove(op.key);
        if let Some((dk, _, _)) = op.clear_draft_if_matches {
            delta.drafts.remove(dk);
        }
        if let Some((draft_key, _)) = op.restore_draft_if_empty {
            delta.drafts.remove(draft_key);
        }
        if let Some(ref sk) = side_key {
            delta.pending_side_chat_targets.remove(sk);
        }
        let result = with_state_lock(&path, |locked_path| {
            let mut merged = read_existing_or_default(locked_path)?;
            let disk_val = merged
                .drafts
                .get(op.key)
                .map(String::as_str)
                .filter(|s| !s.is_empty());
            if disk_val != op.expected {
                return Ok((false, merged));
            }
            if let Some(st) = op.side_target
                && merged.get_pending_side_chat_target(st.env_id, st.parent_thread_id)
                    != st.expected
            {
                return Ok((false, merged));
            }
            if let Some((dk, expected_val)) = op.expected_draft
                && merged.get_draft(dk) != expected_val
            {
                return Ok((false, merged));
            }
            apply_delta(&mut merged, self, &delta);
            match op.next {
                Some(v) => {
                    merged.drafts.insert(op.key.to_owned(), v.to_owned());
                }
                None => {
                    merged.drafts.remove(op.key);
                }
            }
            if let Some(st) = op.side_target {
                let sk = Self::thread_key(st.env_id, st.parent_thread_id);
                match st.next.filter(|s| !s.trim().is_empty()) {
                    Some(v) => {
                        merged.pending_side_chat_targets.insert(sk, v.to_owned());
                    }
                    None => {
                        merged.pending_side_chat_targets.remove(&sk);
                    }
                }
            }
            if let Some((dk, submitted, baseline)) = op.clear_draft_if_matches {
                let cur = merged.get_draft(dk);
                if cur == submitted || cur == baseline {
                    merged.drafts.remove(dk);
                }
            }
            if let Some((draft_key, draft_val)) = op.restore_draft_if_empty {
                let checked = op.expected_draft.is_some_and(|(ek, _)| ek == draft_key);
                if checked || merged.get_draft(draft_key).is_empty() {
                    merged
                        .drafts
                        .insert(draft_key.to_owned(), draft_val.to_owned());
                }
            }
            write_private_atomic(locked_path, &merged)?;
            Ok((true, merged))
        });
        match result {
            Ok((true, merged)) => {
                self.sync_from_merged(merged);
                Ok(true)
            }
            Ok((false, disk)) => {
                merge_dirty(&mut self.dirty, delta);
                for key in std::iter::once(op.key).chain(
                    op.expected_draft
                        .map(|(dk, _)| dk)
                        .filter(|dk| !self.dirty.drafts.contains(*dk)),
                ) {
                    if let Some(v) = disk.drafts.get(key) {
                        self.drafts.insert(key.to_owned(), v.clone());
                    } else {
                        self.drafts.remove(key);
                    }
                }
                self.refresh_side_targets_from(&disk);
                Ok(false)
            }
            Err(err) => {
                merge_dirty(&mut self.dirty, delta);
                Err(err)
            }
        }
    }

    /// Atomically compares and updates a single `pending_side_chat_targets` entry under the lock.
    pub fn cas_side_target(&mut self, st: SideTargetCas<'_>) -> Result<bool, String> {
        let sk = Self::thread_key(st.env_id, st.parent_thread_id);
        let Some(path) = self.path.clone() else {
            if self.get_pending_side_chat_target(st.env_id, st.parent_thread_id) != st.expected {
                return Ok(false);
            }
            self.set_pending_side_chat_target(st.env_id, st.parent_thread_id, st.next);
            return Ok(true);
        };
        let mut delta = std::mem::take(&mut self.dirty);
        delta.pending_side_chat_targets.remove(&sk);
        let result = with_state_lock(&path, |locked_path| {
            let mut merged = read_existing_or_default(locked_path)?;
            if merged.get_pending_side_chat_target(st.env_id, st.parent_thread_id) != st.expected {
                return Ok((false, merged));
            }
            apply_delta(&mut merged, self, &delta);
            match st.next.filter(|s| !s.trim().is_empty()) {
                Some(v) => {
                    merged
                        .pending_side_chat_targets
                        .insert(sk.clone(), v.to_owned());
                }
                None => {
                    merged.pending_side_chat_targets.remove(&sk);
                }
            }
            write_private_atomic(locked_path, &merged)?;
            Ok((true, merged))
        });
        match result {
            Ok((true, merged)) => {
                self.sync_from_merged(merged);
                Ok(true)
            }
            Ok((false, disk)) => {
                merge_dirty(&mut self.dirty, delta);
                self.refresh_side_targets_from(&disk);
                Ok(false)
            }
            Err(err) => {
                merge_dirty(&mut self.dirty, delta);
                Err(err)
            }
        }
    }

    fn sync_from_merged(&mut self, merged: Self) {
        self.project_defaults = merged.project_defaults;
        self.thread_prefs = merged.thread_prefs;
        self.window_sidebar_visible = merged.window_sidebar_visible;
        self.window_sidebar_width = merged.window_sidebar_width;
        self.drafts = merged.drafts;
        self.pending_side_chat_targets = merged.pending_side_chat_targets;
        self.last_workspace_by_scope = merged.last_workspace_by_scope;
    }

    fn refresh_side_targets_from(&mut self, disk: &Self) {
        self.pending_side_chat_targets.retain(|k, _| {
            self.dirty.pending_side_chat_targets.contains(k)
                || disk.pending_side_chat_targets.contains_key(k)
        });
        for (k, v) in &disk.pending_side_chat_targets {
            if !self.dirty.pending_side_chat_targets.contains(k) {
                self.pending_side_chat_targets.insert(k.clone(), v.clone());
            }
        }
    }

    /// Merges dirty keys into the default state file under an exclusive advisory lock.
    pub fn save_default(&mut self) -> Result<(), String> {
        let Some(path) = self.path.clone() else {
            self.dirty = Default::default();
            return Ok(());
        };
        self.save_to_path(&path)
    }

    /// Performs a locked read/merge/write of only the keys modified since load or last save.
    /// Uses a unique `0600` sibling temp file + atomic rename so concurrent writers never race.
    pub fn save_to_path(&mut self, path: &Path) -> Result<(), String> {
        if self.dirty.is_empty() && path.exists() {
            return Ok(());
        }
        let delta = std::mem::take(&mut self.dirty);
        let result = with_state_lock(path, |locked_path| {
            let mut merged = read_existing_or_default(locked_path)?;
            apply_delta(&mut merged, self, &delta);
            write_private_atomic(locked_path, &merged)?;
            Ok(merged)
        });
        match result {
            Ok(merged) => {
                // Keep untouched keys fresh from disk while preserving our path binding.
                self.sync_from_merged(merged);
                self.path = Some(path.to_path_buf());
                Ok(())
            }
            Err(err) => {
                // Restore dirty markers so a subsequent save can retry.
                merge_dirty(&mut self.dirty, delta);
                Err(err)
            }
        }
    }

    /// Atomically reads, mutates, and writes `path` under an exclusive advisory lock.
    pub fn update_file(
        path: &Path,
        mutate: impl FnOnce(&mut WorkspaceState),
    ) -> Result<WorkspaceState, String> {
        with_state_lock(path, |locked_path| {
            let mut state = read_existing_or_default(locked_path)?;
            state.path = Some(locked_path.to_path_buf());
            mutate(&mut state);
            state.dirty.clear();
            write_private_atomic(locked_path, &state)?;
            Ok(state)
        })
    }

    pub fn project_key(env_id: &str, project_id: &str) -> String {
        format!("{env_id}::{project_id}")
    }

    pub fn thread_key(env_id: &str, thread_id: &str) -> String {
        format!("{env_id}::{thread_id}")
    }

    /// Builds a scoped window persistence key incorporating tmux server socket and session
    /// so ephemeral `@N` window IDs never collide across different servers or sessions.
    pub fn scoped_window_key(tmux_socket: Option<&str>, session: &str, window_id: &str) -> String {
        format!(
            "{}::{session}::{window_id}",
            tmux_socket.unwrap_or("default")
        )
    }

    pub fn draft_thread_key(env_id: &str, thread_id: &str) -> String {
        format!("thread::{env_id}::{thread_id}")
    }

    pub fn draft_new_key(env_id: &str, project_id: Option<&str>) -> String {
        format!("new::{env_id}::{}", project_id.unwrap_or("_"))
    }

    pub fn draft_new_side_key(env_id: &str, parent_thread_id: &str) -> String {
        format!("side-new::{env_id}::{parent_thread_id}")
    }

    /// Explicitly clears `key` and ALWAYS marks it dirty so cross-pane clears propagate
    /// even if this pane's local map did not yet contain the key written by another pane.
    pub fn clear_draft(&mut self, key: String) {
        self.drafts.remove(&key);
        self.dirty.drafts.insert(key);
    }

    pub fn set_draft(&mut self, key: String, draft: &str) {
        if draft.is_empty() {
            self.clear_draft(key);
        } else if self.drafts.get(&key).map(String::as_str) != Some(draft) {
            self.drafts.insert(key.clone(), draft.to_owned());
            self.dirty.drafts.insert(key);
        }
    }

    pub fn get_draft(&self, key: &str) -> &str {
        self.drafts.get(key).map(String::as_str).unwrap_or("")
    }

    pub fn get_pending_side_chat_target(
        &self,
        env_id: &str,
        parent_thread_id: &str,
    ) -> Option<&str> {
        self.pending_side_chat_targets
            .get(&Self::thread_key(env_id, parent_thread_id))
            .map(String::as_str)
    }

    pub fn set_pending_side_chat_target(
        &mut self,
        env_id: &str,
        parent_thread_id: &str,
        target_thread_id: Option<&str>,
    ) {
        let key = Self::thread_key(env_id, parent_thread_id);
        match target_thread_id.filter(|s| !s.is_empty()) {
            Some(target) => {
                if self.pending_side_chat_targets.get(&key).map(String::as_str) != Some(target) {
                    self.pending_side_chat_targets
                        .insert(key.clone(), target.to_owned());
                    self.dirty.pending_side_chat_targets.insert(key);
                }
            }
            None => {
                if self.pending_side_chat_targets.remove(&key).is_some() || self.path.is_some() {
                    self.dirty.pending_side_chat_targets.insert(key);
                }
            }
        }
    }

    pub fn get_project_defaults(&self, env_id: &str, project_id: &str) -> Option<&ProjectDefaults> {
        self.project_defaults
            .get(&Self::project_key(env_id, project_id))
    }

    pub fn set_project_defaults(
        &mut self,
        env_id: &str,
        project_id: &str,
        defaults: ProjectDefaults,
    ) {
        let key = Self::project_key(env_id, project_id);
        if self.project_defaults.get(&key) != Some(&defaults) {
            self.project_defaults.insert(key.clone(), defaults);
            self.dirty.project_defaults.insert(key);
        }
    }

    pub fn get_thread_prefs(&self, env_id: &str, thread_id: &str) -> Option<&ThreadViewPrefs> {
        self.thread_prefs.get(&Self::thread_key(env_id, thread_id))
    }

    pub fn thread_prefs_mut(&mut self, env_id: &str, thread_id: &str) -> &mut ThreadViewPrefs {
        let key = Self::thread_key(env_id, thread_id);
        let delta = self.dirty.thread_prefs.entry(key.clone()).or_default();
        delta.side_open = true;
        delta.side_width = true;
        delta.selected_side_chat_id = true;
        delta.side_new_mode = true;
        delta.scroll_from_bottom = true;
        self.thread_prefs.entry(key).or_default()
    }

    pub fn set_thread_scroll(&mut self, env_id: &str, thread_id: &str, scroll_from_bottom: usize) {
        let key = Self::thread_key(env_id, thread_id);
        let entry = self.thread_prefs.entry(key.clone()).or_default();
        if entry.scroll_from_bottom != scroll_from_bottom {
            entry.scroll_from_bottom = scroll_from_bottom;
            self.dirty
                .thread_prefs
                .entry(key)
                .or_default()
                .scroll_from_bottom = true;
        }
    }

    pub fn set_side_scroll(
        &mut self,
        env_id: &str,
        parent_thread_id: &str,
        side_chat_id: &str,
        scroll_from_bottom: usize,
    ) {
        let key = Self::thread_key(env_id, parent_thread_id);
        let entry = self.thread_prefs.entry(key.clone()).or_default();
        if entry.side_scroll_by_id.get(side_chat_id).copied() != Some(scroll_from_bottom) {
            entry
                .side_scroll_by_id
                .insert(side_chat_id.to_owned(), scroll_from_bottom);
            self.dirty
                .thread_prefs
                .entry(key)
                .or_default()
                .side_scroll_keys
                .insert(side_chat_id.to_owned());
        }
    }

    pub fn set_thread_side_prefs(
        &mut self,
        env_id: &str,
        parent_thread_id: &str,
        side_open: bool,
        side_width: u16,
        selected_side_chat_id: Option<String>,
        side_new_mode: bool,
    ) {
        let key = Self::thread_key(env_id, parent_thread_id);
        let entry = self.thread_prefs.entry(key.clone()).or_default();
        let delta = self.dirty.thread_prefs.entry(key.clone()).or_default();
        if entry.side_open != side_open {
            entry.side_open = side_open;
            delta.side_open = true;
        }
        if entry.side_width != side_width {
            entry.side_width = side_width;
            delta.side_width = true;
        }
        if entry.selected_side_chat_id != selected_side_chat_id {
            entry.selected_side_chat_id = selected_side_chat_id;
            delta.selected_side_chat_id = true;
        }
        if entry.side_new_mode != side_new_mode {
            entry.side_new_mode = side_new_mode;
            delta.side_new_mode = true;
        }
        if delta.is_empty() {
            self.dirty.thread_prefs.remove(&key);
        }
    }

    pub fn tmux_scope_key(tmux_socket: Option<&str>, session: &str) -> String {
        format!("tmux::{}::{session}", tmux_socket.unwrap_or("default"))
    }

    pub fn standalone_scope_key() -> &'static str {
        "standalone"
    }

    pub fn last_workspace_for_scope(&self, scope: &str) -> Option<&LastWorkspaceView> {
        self.last_workspace_by_scope.get(scope)
    }

    pub fn set_last_workspace_for_scope(&mut self, scope: &str, last: Option<LastWorkspaceView>) {
        match last {
            Some(view) => {
                if self.last_workspace_by_scope.get(scope) != Some(&view) {
                    self.last_workspace_by_scope.insert(scope.to_owned(), view);
                    self.dirty.last_workspace_scopes.insert(scope.to_owned());
                }
            }
            None => {
                if self.last_workspace_by_scope.remove(scope).is_some() || self.path.is_some() {
                    self.dirty.last_workspace_scopes.insert(scope.to_owned());
                }
            }
        }
    }

    pub fn window_sidebar_is_visible(&self, window_key: &str) -> bool {
        self.window_sidebar_visible
            .get(window_key)
            .copied()
            .unwrap_or(true)
    }

    pub fn set_window_sidebar_visible(&mut self, window_key: &str, visible: bool) {
        if self.window_sidebar_visible.get(window_key).copied() != Some(visible) {
            self.window_sidebar_visible
                .insert(window_key.to_owned(), visible);
            self.dirty
                .window_sidebar_visible
                .insert(window_key.to_owned());
        }
    }

    pub fn window_sidebar_width_or(&self, window_key: &str, fallback: u16) -> u16 {
        self.window_sidebar_width
            .get(window_key)
            .copied()
            .unwrap_or(fallback)
    }

    pub fn set_window_sidebar_width(&mut self, window_key: &str, width: u16) {
        let clamped = width.max(12);
        if self.window_sidebar_width.get(window_key).copied() != Some(clamped) {
            self.window_sidebar_width
                .insert(window_key.to_owned(), clamped);
            self.dirty
                .window_sidebar_width
                .insert(window_key.to_owned());
        }
    }
}

fn apply_delta(merged: &mut WorkspaceState, source: &WorkspaceState, delta: &DirtyKeys) {
    for key in &delta.project_defaults {
        match source.project_defaults.get(key) {
            Some(val) => {
                merged.project_defaults.insert(key.clone(), val.clone());
            }
            None => {
                merged.project_defaults.remove(key);
            }
        }
    }
    for (key, pref_delta) in &delta.thread_prefs {
        let Some(src_pref) = source.thread_prefs.get(key) else {
            merged.thread_prefs.remove(key);
            continue;
        };
        let dst = merged.thread_prefs.entry(key.clone()).or_default();
        if pref_delta.side_open {
            dst.side_open = src_pref.side_open;
        }
        if pref_delta.side_width {
            dst.side_width = src_pref.side_width;
        }
        if pref_delta.selected_side_chat_id {
            dst.selected_side_chat_id = src_pref.selected_side_chat_id.clone();
        }
        if pref_delta.side_new_mode {
            dst.side_new_mode = src_pref.side_new_mode;
        }
        if pref_delta.scroll_from_bottom {
            dst.scroll_from_bottom = src_pref.scroll_from_bottom;
        }
        for side_id in &pref_delta.side_scroll_keys {
            match src_pref.side_scroll_by_id.get(side_id) {
                Some(&scroll) => {
                    dst.side_scroll_by_id.insert(side_id.clone(), scroll);
                }
                None => {
                    dst.side_scroll_by_id.remove(side_id);
                }
            }
        }
    }
    for key in &delta.window_sidebar_visible {
        match source.window_sidebar_visible.get(key) {
            Some(&val) => {
                merged.window_sidebar_visible.insert(key.clone(), val);
            }
            None => {
                merged.window_sidebar_visible.remove(key);
            }
        }
    }
    for key in &delta.window_sidebar_width {
        match source.window_sidebar_width.get(key) {
            Some(&val) => {
                merged.window_sidebar_width.insert(key.clone(), val);
            }
            None => {
                merged.window_sidebar_width.remove(key);
            }
        }
    }
    for key in &delta.drafts {
        match source.drafts.get(key) {
            Some(val) => {
                merged.drafts.insert(key.clone(), val.clone());
            }
            None => {
                merged.drafts.remove(key);
            }
        }
    }
    for key in &delta.pending_side_chat_targets {
        match source.pending_side_chat_targets.get(key) {
            Some(val) => {
                merged
                    .pending_side_chat_targets
                    .insert(key.clone(), val.clone());
            }
            None => {
                merged.pending_side_chat_targets.remove(key);
            }
        }
    }
    for scope in &delta.last_workspace_scopes {
        match source.last_workspace_by_scope.get(scope) {
            Some(view) => {
                merged
                    .last_workspace_by_scope
                    .insert(scope.clone(), view.clone());
            }
            None => {
                merged.last_workspace_by_scope.remove(scope);
            }
        }
    }
}

fn merge_dirty(target: &mut DirtyKeys, other: DirtyKeys) {
    target.project_defaults.extend(other.project_defaults);
    for (k, d) in other.thread_prefs {
        let entry = target.thread_prefs.entry(k).or_default();
        entry.side_open |= d.side_open;
        entry.side_width |= d.side_width;
        entry.selected_side_chat_id |= d.selected_side_chat_id;
        entry.side_new_mode |= d.side_new_mode;
        entry.scroll_from_bottom |= d.scroll_from_bottom;
        entry.side_scroll_keys.extend(d.side_scroll_keys);
    }
    target
        .window_sidebar_visible
        .extend(other.window_sidebar_visible);
    target
        .window_sidebar_width
        .extend(other.window_sidebar_width);
    target.drafts.extend(other.drafts);
    target
        .pending_side_chat_targets
        .extend(other.pending_side_chat_targets);
    target
        .last_workspace_scopes
        .extend(other.last_workspace_scopes);
}

fn read_existing_or_default(path: &Path) -> Result<WorkspaceState, String> {
    match fs::read_to_string(path) {
        Ok(raw) if raw.trim().is_empty() => Ok(WorkspaceState::default()),
        Ok(raw) => serde_json::from_str(&raw).map_err(|e| format!("parse state: {e}")),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(WorkspaceState::default()),
        Err(err) => Err(format!("read state: {err}")),
    }
}

fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if !parent.exists() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
                .create(parent)
                .map_err(|e| format!("create state dir: {e}"))?;
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(parent).map_err(|e| format!("create state dir: {e}"))?;
    }
    Ok(())
}

fn with_state_lock<T>(
    path: &Path,
    op: impl FnOnce(&Path) -> Result<T, String>,
) -> Result<T, String> {
    ensure_parent_dir(path)?;
    let lock_path = path.with_extension("lock");
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let lock_file = opts
        .open(&lock_path)
        .map_err(|e| format!("open state lock: {e}"))?;
    lock_file
        .lock()
        .map_err(|e| format!("lock state file: {e}"))?;
    let res = op(path);
    let _ = lock_file.unlock();
    res
}

fn write_private_atomic(path: &Path, state: &WorkspaceState) -> Result<(), String> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let encoded = serde_json::to_vec_pretty(state).map_err(|e| format!("serialize state: {e}"))?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut attempt = 0u64;
    let (tmp_path, mut tmp_file) = loop {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = path.with_extension(format!(
            "tmp-{}-{}-{seq}-{attempt}",
            std::process::id(),
            nanos
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == ErrorKind::AlreadyExists && attempt < 32 => {
                attempt += 1;
            }
            Err(err) => return Err(format!("create temp state: {err}")),
        }
    };
    use std::io::Write;
    let write_res = tmp_file
        .write_all(&encoded)
        .and_then(|()| tmp_file.sync_all());
    drop(tmp_file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("write temp state: {err}"));
    }
    fs::rename(&tmp_path, path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("commit state: {e}")
    })
}
