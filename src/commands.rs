//! Slash-command registry, parser, and fuzzy completion ranker.
//!
//! Leading `//` escapes a literal `/` prompt (`Intent::Prompt`), single leading `/`
//! resolves against `DEFINITIONS` (`Intent::Command`), and commands are gated by
//! whether a project is currently open.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Help,
    Threads,
    Thread,
    Tree,
    Sidebar,
    Side,
    New,
    Project,
    AddProject,
    Projects,
    Workflows,
    Git,
    Browser,
    Settings,
    Theme,
    Usage,
    Status,
    Skills,
    Model,
    Activity,
    Review,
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
        command: Command::Tree,
        name: "/tree",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Open full-screen searchable thread, Side chat, and subagent tree",
    },
    Definition {
        command: Command::Sidebar,
        name: "/sidebar",
        aliases: &[],
        argument: ArgSpec::Optional("[show|hide|toggle]"),
        help: "Toggle or recover this window's left Sidebar",
    },
    Definition {
        command: Command::Side,
        name: "/side",
        aliases: &[],
        argument: ArgSpec::Optional("[new|show|hide|width <n>]"),
        help: "Toggle, create, or resize the right Side chat sidebar",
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
        argument: ArgSpec::Optional("[path]"),
        help: "Register a directory (current directory when omitted)",
    },
    Definition {
        command: Command::Projects,
        name: "/projects",
        aliases: &[],
        argument: ArgSpec::Optional("[list|rename|remove]"),
        help: "List, rename, or remove local projects",
    },
    Definition {
        command: Command::Workflows,
        name: "/workflows",
        aliases: &[],
        argument: ArgSpec::Optional("[list|show|questions|start|resume|cancel|signal|withdraw]"),
        help: "Inspect and control local workflows",
    },
    Definition {
        command: Command::Git,
        name: "/git",
        aliases: &[],
        argument: ArgSpec::Optional("[branches|status|diff]"),
        help: "Inspect project git branches, status, and diff (read-only)",
    },
    Definition {
        command: Command::Browser,
        name: "/browser",
        aliases: &[],
        argument: ArgSpec::Required("open <url>"),
        help: "Open an http(s) URL in the local browser",
    },
    Definition {
        command: Command::Settings,
        name: "/settings",
        aliases: &[],
        argument: ArgSpec::None,
        help: "Show local T3 service and access status (read-only)",
    },
    Definition {
        command: Command::Theme,
        name: "/theme",
        aliases: &[],
        argument: ArgSpec::Optional("[show|set <id|file>|clear]"),
        help: "Show, set, or clear the local environment theme",
    },
    Definition {
        command: Command::Usage,
        name: "/usage",
        aliases: &[],
        argument: ArgSpec::Optional(
            "[limits|tokens|cost] [--since YYYY-MM-DD] [--until YYYY-MM-DD]",
        ),
        help: "Show local subscription limits, token totals, and estimated cost",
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
        argument: ArgSpec::Optional("[filters]"),
        help: "Open activity split, or filter cross-project activity in /tree",
    },
    Definition {
        command: Command::Review,
        name: "/review",
        aliases: &[],
        argument: ArgSpec::Optional("[auto|branch <ref>|uncommitted|since-review]"),
        help: "Inspect code changes for the focused thread",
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
        help: "Reload the focused thread transcript",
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
                    | Self::Projects
                    | Self::Workflows
                    | Self::Browser
                    | Self::Settings
                    | Self::Theme
                    | Self::Usage
                    | Self::Sidebar
                    | Self::Side
                    | Self::Tree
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
            Self::Command(definition, argument) => {
                definition.command.available(project_open)
                    || (definition.command == Command::Activity && !argument.is_empty())
            }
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
        "Enter sends · Shift/Alt+Enter newline · Ctrl+S sidebar · Ctrl+G side · Alt+N new side · Ctrl+F threads · Ctrl+T tree · Ctrl+R review · Alt+←/→ chat areas · Ctrl+D exit",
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
