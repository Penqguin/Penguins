use penguins::files::FileIndex;
use penguins::skills::{Skill, SkillIndex, merge_skills, parse_skill_markdown, scan_skill_dir};

#[test]
fn indexes_workspace_files_and_ranks_fuzzy_matches() {
    let dir = std::env::temp_dir().join(format!("penguins-files-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join("target/debug")).unwrap();
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("src/main.rs"), "").unwrap();
    std::fs::write(dir.join("src/ui.rs"), "").unwrap();
    std::fs::write(dir.join("README.md"), "").unwrap();
    std::fs::write(dir.join("target/debug/penguins"), "").unwrap();
    std::fs::write(dir.join(".git/HEAD"), "").unwrap();

    let mut index = FileIndex::new(dir.to_string_lossy().into_owned());
    let all = index.matches("", 10);
    assert_eq!(all, vec!["README.md", "src/main.rs", "src/ui.rs"]);
    assert_eq!(index.matches("ui", 10), vec!["src/ui.rs"]);
    assert_eq!(index.matches("smr", 10), vec!["src/main.rs"]);

    let _ = std::fs::remove_dir_all(&dir);
}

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

    let mut idx = SkillIndex::from_skills(merged);
    let hits = idx.matches("pl");
    assert_eq!(hits[0].name, "plan");
    let desc_hits = idx.matches("workflow");
    assert_eq!(desc_hits[0].name, "plan");
}

#[cfg(unix)]
#[test]
fn discovers_symlinked_skill_directories_in_workspace() {
    use std::os::unix::fs::symlink;

    let base = std::env::temp_dir().join(format!("penguins-skills-test-{}", std::process::id()));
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
