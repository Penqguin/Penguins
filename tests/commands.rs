use penguins::commands::{Command, Intent, matching, parse};

#[test]
fn completion_uses_dispatch_names_and_project_availability() {
    assert_eq!(
        matching("/th", true)
            .iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>(),
        ["/thread", "/threads"]
    );
    assert!(matching("/thread", true)[0].command == Command::Thread);
    assert!(!matching("/thread", true)[0].runs_immediately());
    assert!(matching("/threads", true)[0].runs_immediately());
    assert_eq!(matching("/res", true)[0].command, Command::Threads);
    assert_eq!(matching("/ex", true)[0].command, Command::Quit);
    assert!(matching("/th", false).is_empty());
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
}
