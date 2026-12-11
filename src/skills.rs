//! Skill discovery, YAML frontmatter parsing, scope-precedence merging, and fuzzy matching.
//!
//! Skills are loaded from local workspace/user directories (`repo` > `user` > `system`) and can
//! be combined with server-reported skills supplied by an [`crate::env::Environment`].

use crate::one_line;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub scope: String,
    pub path: String,
}

pub struct SkillIndex {
    project_root: String,
    provider_id: Option<String>,
    skills: Vec<Skill>,
    loaded: bool,
}

impl SkillIndex {
    pub fn new(project_root: String, provider_id: Option<String>) -> Self {
        Self {
            project_root,
            provider_id,
            skills: Vec::new(),
            loaded: false,
        }
    }

    pub fn from_skills(skills: Vec<Skill>) -> Self {
        Self {
            project_root: String::new(),
            provider_id: None,
            skills,
            loaded: true,
        }
    }

    pub fn set_context(&mut self, project_root: String, provider_id: Option<String>) {
        if self.project_root != project_root || self.provider_id != provider_id {
            self.project_root = project_root;
            self.provider_id = provider_id;
            self.skills.clear();
            self.loaded = false;
        }
    }

    pub fn all(&mut self) -> &[Skill] {
        self.ensure_loaded();
        &self.skills
    }

    pub fn matches(&mut self, query: &str) -> Vec<Skill> {
        self.ensure_loaded();
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return self.skills.clone();
        }
        let mut scored: Vec<(u8, u8, String, &Skill)> = self
            .skills
            .iter()
            .filter_map(|skill| {
                score_skill(skill, &needle).map(|rank| {
                    (
                        rank,
                        scope_rank(&skill.scope),
                        skill.name.to_ascii_lowercase(),
                        skill,
                    )
                })
            })
            .collect();
        scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        scored.into_iter().map(|(_, _, _, s)| s.clone()).collect()
    }

    /// Replaces the cached skill catalog with pre-merged skills (for example,
    /// server skills merged with local skills via [`merge_skills`]).
    pub fn set_skills(&mut self, skills: Vec<Skill>) {
        self.skills = merge_skills(skills);
        self.loaded = true;
    }

    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        let local = scan_local_skills(&self.project_root);
        self.skills = merge_skills(local);
        self.loaded = true;
    }
}

pub fn merge_skills(iter: impl IntoIterator<Item = Skill>) -> Vec<Skill> {
    let mut by_name: BTreeMap<String, Skill> = BTreeMap::new();
    for skill in iter {
        let key = skill.name.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        match by_name.get(&key) {
            Some(existing) if !should_replace(existing, &skill) => {}
            _ => {
                by_name.insert(key, skill);
            }
        }
    }
    let mut skills: Vec<Skill> = by_name.into_values().collect();
    skills.sort_by_key(|s| s.name.to_ascii_lowercase());
    skills
}

fn should_replace(existing: &Skill, candidate: &Skill) -> bool {
    let existing_rank = scope_rank(&existing.scope);
    let candidate_rank = scope_rank(&candidate.scope);
    if candidate_rank != existing_rank {
        return candidate_rank < existing_rank;
    }
    existing.description.is_empty() && !candidate.description.is_empty()
}

pub fn scope_rank(scope: &str) -> u8 {
    match scope.to_ascii_lowercase().as_str() {
        "repo" | "project" | "workspace" => 0,
        "user" => 1,
        "system" => 2,
        _ => 3,
    }
}

pub fn scan_local_skills(project_root: &str) -> Vec<Skill> {
    let mut dirs: Vec<(std::path::PathBuf, &'static str)> = Vec::new();
    let root = Path::new(project_root);
    if !project_root.is_empty() && root.is_dir() {
        for rel in [".agents/skills", ".codex/skills", ".claude/skills"] {
            dirs.push((root.join(rel), "repo"));
        }
    }
    if let Some(home) = std::env::home_dir() {
        for rel in [".agents/skills", ".codex/skills", ".claude/skills"] {
            dirs.push((home.join(rel), "user"));
        }
        dirs.push((home.join(".codex/skills/.system"), "system"));
    }
    let mut out = Vec::new();
    for (dir, scope) in dirs {
        scan_skill_dir(&dir, scope, &mut out);
    }
    merge_skills(out)
}

pub fn scan_skill_dir(dir: &Path, scope: &str, out: &mut Vec<Skill>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    subdirs.sort();
    for subdir in subdirs {
        let Some(dir_name) = subdir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if dir_name.starts_with('.') || !subdir.is_dir() {
            continue;
        }
        let skill_md = subdir.join("SKILL.md");
        let Ok(content) = std::fs::read_to_string(&skill_md) else {
            continue;
        };
        if let Some(skill) =
            parse_skill_markdown(&content, dir_name, scope, &skill_md.to_string_lossy())
        {
            out.push(skill);
        }
    }
}

pub fn parse_skill_markdown(
    content: &str,
    fallback_name: &str,
    scope: &str,
    path: &str,
) -> Option<Skill> {
    let mut name: Option<String> = None;
    let mut short_desc: Option<String> = None;
    let mut desc: Option<String> = None;
    let mut user_invocable = true;

    let mut lines = content.lines();
    if lines.next().is_some_and(|l| l.trim() == "---") {
        for line in lines {
            let trimmed = line.trim();
            if trimmed == "---" || trimmed == "..." {
                break;
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((key, val)) = trimmed.split_once(':') else {
                continue;
            };
            let key = key.trim();
            let val = unquote_yaml(val.trim());
            match key {
                "name" if !val.is_empty() => name = Some(one_line(&val)),
                "short-description" | "short_description" | "shortDescription"
                    if !val.is_empty() =>
                {
                    short_desc = Some(one_line(&val));
                }
                "description" if !val.is_empty() => desc = Some(one_line(&val)),
                "user-invocable" | "user_invocable" | "userInvocable"
                    if val.eq_ignore_ascii_case("false") =>
                {
                    user_invocable = false;
                }
                _ => {}
            }
        }
    }

    if !user_invocable {
        return None;
    }

    let final_name = name.unwrap_or_else(|| one_line(fallback_name));
    if final_name.is_empty() {
        return None;
    }
    let description = short_desc.or(desc).unwrap_or_default();

    Some(Skill {
        name: final_name,
        description,
        scope: scope.to_owned(),
        path: path.to_owned(),
    })
}

fn unquote_yaml(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn score_skill(skill: &Skill, needle: &str) -> Option<u8> {
    let lower_name = skill.name.to_ascii_lowercase();
    if lower_name == needle {
        return Some(0);
    }
    if lower_name.starts_with(needle) {
        return Some(1);
    }
    if lower_name.contains(needle) {
        return Some(2);
    }
    if skill.description.to_ascii_lowercase().contains(needle) {
        return Some(3);
    }
    is_subsequence(&lower_name, needle).then_some(4)
}

fn is_subsequence(haystack: &str, needle: &str) -> bool {
    let mut chars = needle.chars();
    let Some(mut target) = chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == target {
            match chars.next() {
                Some(next) => target = next,
                None => return true,
            }
        }
    }
    false
}
