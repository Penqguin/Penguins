use super::{ComposerFocus, ComposerState};
use crate::commands::{self, Definition};
use crate::files::FileIndex;
use crate::skills::{Skill, SkillIndex};

const MAX_POPUP_ROWS: usize = 6;

pub(super) enum CompletionPopup {
    None,
    Commands {
        entries: Vec<&'static Definition>,
        selected: usize,
    },
    Files {
        start_col: usize,
        end_col: usize,
        paths: Vec<String>,
        selected: usize,
    },
    Skills {
        start_col: usize,
        end_col: usize,
        skills: Vec<Skill>,
        selected: usize,
    },
}

impl CompletionPopup {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Commands { entries, .. } => entries.len(),
            Self::Files { paths, .. } => paths.len(),
            Self::Skills { skills, .. } => skills.len(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(super) fn row_count(&self) -> usize {
        self.len().min(MAX_POPUP_ROWS)
    }

    pub(super) fn selected_idx(&self) -> usize {
        match self {
            Self::None => 0,
            Self::Commands { selected, .. }
            | Self::Files { selected, .. }
            | Self::Skills { selected, .. } => *selected,
        }
    }
}

impl ComposerState {
    /// Returns `true` when a slash, `@file`, or `$skill` completion popup is currently visible.
    pub fn has_active_popup(
        &self,
        project_open: bool,
        files: &mut FileIndex,
        skills: &mut SkillIndex,
    ) -> bool {
        !self.build_popup(project_open, files, skills).is_empty()
    }

    pub(super) fn build_popup(
        &self,
        project_open: bool,
        files: &mut FileIndex,
        skills: &mut SkillIndex,
    ) -> CompletionPopup {
        if self.popup_dismissed || !matches!(self.focus, ComposerFocus::Input) {
            return CompletionPopup::None;
        }
        if let Some(query) = self.composer.command_query() {
            let entries = commands::matching(query, project_open);
            if !entries.is_empty() {
                let selected = self.popup_selection.min(entries.len().saturating_sub(1));
                return CompletionPopup::Commands { entries, selected };
            }
        }
        if project_open
            && let Some((start_col, end_col, query)) = self.composer.dollar_skill_query()
        {
            let matched = skills.matches(&query);
            if !matched.is_empty() {
                let selected = self.popup_selection.min(matched.len().saturating_sub(1));
                return CompletionPopup::Skills {
                    start_col,
                    end_col,
                    skills: matched,
                    selected,
                };
            }
        }
        if project_open && let Some((start_col, end_col, query)) = self.composer.at_mention_query()
        {
            let paths = files.matches(&query, 32);
            if !paths.is_empty() {
                let selected = self.popup_selection.min(paths.len().saturating_sub(1));
                return CompletionPopup::Files {
                    start_col,
                    end_col,
                    paths,
                    selected,
                };
            }
        }
        CompletionPopup::None
    }
}
