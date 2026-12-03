#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Threads,
    Thread,
    New,
    Project,
    AddProject,
    Status,
    Skills,
    Model,
    Activity,
    Refresh,
    Requests,
    Stop,
    Clear,
    Quit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ArgSpec {
    None,
    Optional(&'static str),
    Required(&'static str),
}

pub struct Definition {
    pub command: Command,
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub argument: ArgSpec,
    pub help: &'static str,
}

const DEFINITIONS: &[Definition] = &[
    Definition {
        command: Command::New,
        name: "/new",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Start a fresh thread with your next message",
    },
    Definition {
        command: Command::Threads,
        name: "/threads",
        aliases: &["/resume"],
        argument: ArgSpec::None,
        help: "Browse and switch threads in the current project",
    },
    Definition {
        command: Command::Thread,
        name: "/thread",
        aliases: &[],
        argument: ArgSpec::Required("<number>"),
        help: "Open a thread by number from /threads",
    },
    Definition {
        command: Command::Project,
        name: "/project",
        aliases: &[],
        argument: ArgSpec::Optional("[path]"),
        help: "Switch project (opens picker when path is omitted)",
    },
    Definition {
        command: Command::AddProject,
        name: "/add-project",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Register and open the current directory",
    },
    Definition {
        command: Command::Status,
        name: "/status",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Show active project, model, thread, and turn state",
    },
    Definition {
        command: Command::Model,
        name: "/model",
        aliases: &[],
        argument: ArgSpec::Optional("[provider/model]"),
        help: "Browse or select a model",
    },
    Definition {
        command: Command::Skills,
        name: "/skills",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Browse available skills and insert $skill",
    },
    Definition {
        command: Command::Activity,
        name: "/activity",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Open the full tool & command activity inspector",
    },
    Definition {
        command: Command::Requests,
        name: "/requests",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Respond to a pending approval or question",
    },
    Definition {
        command: Command::Refresh,
        name: "/refresh",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Reload the active thread transcript",
    },
    Definition {
        command: Command::Stop,
        name: "/stop",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Interrupt the active turn and hold follow-ups",
    },
    Definition {
        command: Command::Clear,
        name: "/clear",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Clear the terminal display and redraw the header",
    },
    Definition {
        command: Command::Help,
        name: "/help",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Show commands and keyboard shortcuts",
    },
    Definition {
        command: Command::Quit,
        name: "/quit",
        aliases: &["/exit"],
        argument: ArgSpec::None,
        help: "Exit Penguins",
    },
];

pub enum Intent<'a> {
    Prompt(&'a str),
    Command(&'static Definition, &'a str),
    Unknown,
}

impl Command {
    fn available(self, project_open: bool) -> bool {
        project_open
            || matches!(
                self,
                Self::Project
                    | Self::AddProject
                    | Self::Status
                    | Self::Clear
                    | Self::Help
                    | Self::Quit
            )
    }
}

impl Intent<'_> {
    pub fn available(&self, project_open: bool) -> bool {
        match self {
            Self::Prompt(text) => project_open || text.trim().is_empty(),
            Self::Command(definition, _) => definition.command.available(project_open),
            Self::Unknown => project_open,
        }
    }
}

impl Definition {
    pub fn usage(&self) -> String {
        match self.argument {
            ArgSpec::None => self.name.to_owned(),
            ArgSpec::Optional(arg) | ArgSpec::Required(arg) => format!("{} {arg}", self.name),
        }
    }

    pub fn accepts(&self, argument: &str) -> bool {
        match self.argument {
            ArgSpec::None => argument.is_empty(),
            ArgSpec::Optional(_) => true,
            ArgSpec::Required(_) => !argument.is_empty(),
        }
    }

    pub fn has_argument(&self) -> bool {
        !matches!(self.argument, ArgSpec::None)
    }

    pub fn runs_immediately(&self) -> bool {
        !matches!(self.argument, ArgSpec::Required(_))
    }

    fn match_rank(&self, query: &str) -> Option<u8> {
        if self.name == query || self.aliases.contains(&query) {
            return Some(0);
        }
        if self.name.starts_with(query) || self.aliases.iter().any(|alias| alias.starts_with(query))
        {
            return Some(1);
        }
        let needle = query.trim_start_matches('/');
        if !needle.is_empty()
            && (self.name.contains(needle)
                || self.aliases.iter().any(|alias| alias.contains(needle)))
        {
            return Some(2);
        }
        None
    }
}

pub fn parse(line: &str) -> Intent<'_> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") {
        return Intent::Prompt(&trimmed[1..]);
    }
    if !trimmed.starts_with('/') {
        return Intent::Prompt(line);
    }
    let (name, argument) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    DEFINITIONS
        .iter()
        .find(|entry| entry.name == name || entry.aliases.contains(&name))
        .map_or(Intent::Unknown, |entry| {
            Intent::Command(entry, argument.trim())
        })
}

pub fn help_entries() -> Vec<(String, &'static str)> {
    DEFINITIONS
        .iter()
        .map(|entry| (entry.usage(), entry.help))
        .collect()
}

pub fn help() -> String {
    let mut help = String::from(
        "Enter sends · Shift/Alt+Enter newline · / commands · $ skills · @ files · Ctrl+T threads · Ctrl+O activity · Ctrl+D exit",
    );
    for entry in DEFINITIONS {
        help.push_str(&format!("\n{:<18} {}", entry.usage(), entry.help));
    }
    help
}

pub fn matching(line: &str, project_open: bool) -> Vec<&'static Definition> {
    let query = line.trim_start();
    if !query.starts_with('/') || query.starts_with("//") || query.contains(char::is_whitespace) {
        return Vec::new();
    }
    let mut entries: Vec<(u8, &'static Definition)> = DEFINITIONS
        .iter()
        .filter(|entry| entry.command.available(project_open))
        .filter_map(|entry| entry.match_rank(query).map(|rank| (rank, entry)))
        .collect();
    entries.sort_by_key(|(rank, entry)| (*rank, entry.name));
    entries.into_iter().map(|(_, entry)| entry).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
