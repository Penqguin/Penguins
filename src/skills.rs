use crate::live::LiveConnection;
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

    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        let remote = LiveConnection::list_skills(&self.project_root, self.provider_id.as_deref())
            .unwrap_or_default();
        let local = scan_local_skills(&self.project_root);
        self.skills = merge_skills(remote.into_iter().chain(local));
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

fn scan_skill_dir(dir: &Path, scope: &str, out: &mut Vec<Skill>) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_and_respects_user_invocable() {
        let md = "---\nname: plan\ndescription: \"[OMX] Lightweight planning\"\nshort-description: Quick plan\n---\n\nBody";
        let parsed = parse_skill_markdown(md, "fallback", "user", "/tmp/SKILL.md").unwrap();
        assert_eq!(parsed.name, "plan");
        assert_eq!(parsed.description, "Quick plan");

        let hidden = "---\nname: internal\nuser-invocable: false\n---\n";
        assert!(parse_skill_markdown(hidden, "internal", "user", "/tmp/SKILL.md").is_none());
    }

    #[test]
    fn merges_by_scope_precedence_and_ranks_matches() {
        let merged = merge_skills(vec![
            Skill {
                name: "code-review".into(),
                description: "System review".into(),
                scope: "system".into(),
                path: "/sys".into(),
            },
            Skill {
                name: "code-review".into(),
                description: "User review".into(),
                scope: "user".into(),
                path: "/usr".into(),
            },
            Skill {
                name: "code-review".into(),
                description: "Repo review".into(),
                scope: "repo".into(),
                path: "/repo".into(),
            },
            Skill {
                name: "plan".into(),
                description: "Planning workflow".into(),
                scope: "user".into(),
                path: "/plan".into(),
            },
        ]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].name, "code-review");
        assert_eq!(merged[0].scope, "repo");
        assert_eq!(merged[0].description, "Repo review");

        let mut idx = SkillIndex {
            project_root: String::new(),
            provider_id: None,
            skills: merged,
            loaded: true,
        };
        let hits = idx.matches("pl");
        assert_eq!(hits[0].name, "plan");
        let desc_hits = idx.matches("workflow");
        assert_eq!(desc_hits[0].name, "plan");
    }

    #[cfg(unix)]
    #[test]
    fn discovers_symlinked_skill_directories_in_workspace() {
        use std::os::unix::fs::symlink;

        let base =
            std::env::temp_dir().join(format!("penguins-skills-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real_skill = base.join("shared/custom-skill");
        let repo_skills = base.join("repo/.agents/skills");
        std::fs::create_dir_all(&real_skill).unwrap();
        std::fs::create_dir_all(&repo_skills).unwrap();
        std::fs::write(
            real_skill.join("SKILL.md"),
            "---\nname: custom-skill\ndescription: Custom symlinked skill\n---\n",
        )
        .unwrap();
        symlink(&real_skill, repo_skills.join("custom-skill")).unwrap();

        let mut found = Vec::new();
        scan_skill_dir(&repo_skills, "repo", &mut found);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "custom-skill");
        assert_eq!(found[0].scope, "repo");

        let _ = std::fs::remove_dir_all(&base);
    }
}
