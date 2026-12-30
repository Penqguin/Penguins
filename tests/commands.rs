use penguins::commands::{Command, Intent, help, matching, parse};

#[test]
fn completion_uses_dispatch_names_and_project_availability() {
    assert_eq!(
        matching("/th", true)
            .iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>(),
        ["/theme", "/thread", "/threads"]
    );
    assert!(matching("/thread", true)[0].command == Command::Thread);
    assert!(!matching("/thread", true)[0].runs_immediately());
    assert!(matching("/threads", true)[0].runs_immediately());
    assert_eq!(matching("/res", true)[0].command, Command::Threads);
    assert_eq!(matching("/ex", true)[0].command, Command::Quit);
    assert_eq!(
        matching("/th", false)
            .iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>(),
        ["/theme"]
    );
    assert!(matching("//th", true).is_empty());
    assert!(matching("/thread 2", true).is_empty());
    assert!(matches!(parse("  //thread"), Intent::Prompt("/thread")));
    assert!(
        matches!(parse("/thread 2"), Intent::Command(entry, "2") if entry.command == Command::Thread)
    );
    assert!(
        matches!(parse("/resume"), Intent::Command(entry, "") if entry.command == Command::Threads)
    );
    assert!(
        matches!(parse("/project"), Intent::Command(entry, "") if entry.command == Command::Project)
    );
    assert!(
        matches!(parse("/activity"), Intent::Command(entry, "") if entry.command == Command::Activity)
    );
    assert!(
        matches!(parse("/activity   "), Intent::Command(entry, "") if entry.command == Command::Activity)
    );
    assert!(
        matches!(parse("/activity project:beta is:blocked"), Intent::Command(entry, "project:beta is:blocked") if entry.command == Command::Activity)
    );
    let activity = matching("/activity", true);
    assert_eq!(activity.len(), 1);
    assert_eq!(activity[0].command, Command::Activity);
    assert!(activity[0].runs_immediately());
    assert!(activity[0].has_argument());
    assert!(activity[0].accepts(""));
    assert!(activity[0].accepts("project:beta is:blocked"));
    assert!(matching("/activity", false).is_empty());
    assert!(parse("/activity").available(true));
    assert!(!parse("/activity").available(false));
    assert!(!parse("/activity   ").available(false));
    assert!(parse("/activity is:blocked").available(false));

    let add_project = matching("/add-project", false);
    assert_eq!(add_project.len(), 1);
    assert_eq!(add_project[0].command, Command::AddProject);
    assert!(add_project[0].runs_immediately());
    assert!(add_project[0].has_argument());
    assert!(add_project[0].accepts(""));
    assert!(add_project[0].accepts("~/My Projects/app"));
    assert!(add_project[0].accepts("./sub dir"));
    assert!(
        matches!(parse("/add-project"), Intent::Command(entry, "") if entry.command == Command::AddProject)
    );
    assert!(
        matches!(parse("/add-project   "), Intent::Command(entry, "") if entry.command == Command::AddProject)
    );
    assert!(
        matches!(parse("/add-project ~/My Projects/app  "), Intent::Command(entry, "~/My Projects/app") if entry.command == Command::AddProject)
    );
    assert!(parse("/add-project").available(false));
    assert!(parse("/add-project ./sub").available(false));
    assert!(parse("/add-project").available(true));
    assert!(help().contains("/add-project [path]"));

    let usage = matching("/usage", false);
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].command, Command::Usage);
    assert!(usage[0].runs_immediately());
    assert!(usage[0].has_argument());
    assert!(usage[0].accepts(""));
    assert!(usage[0].accepts("limits"));
    assert!(usage[0].accepts("tokens --since 2026-12-01 --until 2026-12-22"));
    assert!(usage[0].accepts("cost"));
    assert!(
        matches!(parse("/usage"), Intent::Command(entry, "") if entry.command == Command::Usage)
    );
    assert!(
        matches!(parse("/usage cost --since 2026-12-01"), Intent::Command(entry, "cost --since 2026-12-01") if entry.command == Command::Usage)
    );
    assert!(parse("/usage").available(false));
    assert!(parse("/usage").available(true));
    assert!(help().contains("/usage "));
}
