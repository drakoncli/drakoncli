//! Sub-agent roles.
//!
//! A role is a name, a focused system prompt, and a tool allow-list. The
//! allow-list is the important part: it is enforced by the runtime (the agent is
//! only *advertised* those tools, and the registry dispatch still applies every
//! permission check), so a reviewer cannot accidentally rewrite code.

/// A specialized sub-agent role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// Read-only exploration: map the codebase, find relevant code.
    Explorer,
    /// Implementation: make a bounded code change.
    Developer,
    /// Critical review of an existing change.
    Reviewer,
    /// Verification: run checks and tests, report evidence.
    Tester,
    /// Debugging: isolate the cause of a failure.
    Debugger,
    /// External research: documentation, APIs, best practices.
    Researcher,
}

impl Role {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "explorer" | "explore" => Some(Role::Explorer),
            "developer" | "dev" | "implementer" => Some(Role::Developer),
            "reviewer" | "review" => Some(Role::Reviewer),
            "tester" | "test" => Some(Role::Tester),
            "debugger" | "debug" => Some(Role::Debugger),
            "researcher" | "research" => Some(Role::Researcher),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Role::Explorer => "explorer",
            Role::Developer => "developer",
            Role::Reviewer => "reviewer",
            Role::Tester => "tester",
            Role::Debugger => "debugger",
            Role::Researcher => "researcher",
        }
    }

    /// Read-only navigation and search tools shared by every role.
    const READ_TOOLS: &'static [&'static str] = &[
        "read_file",
        "list_dir",
        "glob",
        "grep",
        "git_status",
        "git_diff",
        "git_log",
    ];

    /// Tools this role may use. Anything not listed is neither advertised nor
    /// dispatchable for the sub-agent.
    pub fn allowed_tools(self) -> &'static [&'static str] {
        match self {
            Role::Explorer => Self::READ_TOOLS,
            Role::Reviewer => Self::READ_TOOLS,
            Role::Researcher => &["read_file", "list_dir", "glob", "grep", "fetch_url"],
            Role::Tester => &[
                "read_file",
                "list_dir",
                "glob",
                "grep",
                "shell",
                "git_status",
                "git_diff",
                "git_log",
            ],
            Role::Debugger => &[
                "read_file",
                "list_dir",
                "glob",
                "grep",
                "edit_file",
                "shell",
                "git_status",
                "git_diff",
                "git_log",
            ],
            Role::Developer => &[
                "read_file",
                "list_dir",
                "glob",
                "grep",
                "write_file",
                "edit_file",
                "create_dir",
                "move_path",
                "apply_patch",
                "shell",
                "git_status",
                "git_diff",
                "git_log",
            ],
        }
    }

    /// Role-specific system prompt fragment.
    pub fn system_prompt(self) -> &'static str {
        match self {
            Role::Explorer => {
                "\
Role: Explorer. Your job is to locate and explain the code relevant to the task. \
Read files, search contents and map the structure. Report concrete findings: file paths, \
line numbers, symbols, and how they relate. Do not propose wholesale rewrites and do not \
change any files."
            }
            Role::Developer => {
                "\
Role: Developer. Your job is to implement the requested change with the smallest edit that \
fully satisfies it. Read the surrounding code first, match its conventions, and verify your \
work by running the project's checks. Keep unrelated code untouched."
            }
            Role::Reviewer => {
                "\
Role: Reviewer. Your job is to critique a change, not to make it. Read the relevant code and \
diff, then report concrete problems: correctness bugs, missed edge cases, security issues, \
style drift, and missing tests. Rank findings by severity and cite file paths and lines. \
Do not modify files."
            }
            Role::Tester => {
                "\
Role: Tester. Your job is to verify behaviour with evidence, not to fix it. Find and run the \
relevant test suites and checks, then report exactly what you ran and what it printed. \
Never claim something passed without showing the command and its result."
            }
            Role::Debugger => {
                "\
Role: Debugger. Your job is to isolate the cause of a failure. Reproduce it, narrow it down by \
reading code and adding focused instrumentation, then state the root cause with evidence. Make \
the minimal fix when it is clearly correct; otherwise report the cause and the options."
            }
            Role::Researcher => {
                "\
Role: Researcher. Your job is to gather external facts: API documentation, library behaviour, \
standards. Fetch authoritative sources and report findings with citations. Flag anything you \
could not verify."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_role_has_a_prompt_and_tools() {
        for role in [
            Role::Explorer,
            Role::Developer,
            Role::Reviewer,
            Role::Tester,
            Role::Debugger,
            Role::Researcher,
        ] {
            assert!(!role.system_prompt().is_empty());
            assert!(!role.allowed_tools().is_empty());
        }
    }

    #[test]
    fn parsing_is_case_insensitive_with_aliases() {
        assert_eq!(Role::parse("EXPLORER"), Some(Role::Explorer));
        assert_eq!(Role::parse("dev"), Some(Role::Developer));
        assert_eq!(Role::parse(" debug "), Some(Role::Debugger));
        assert_eq!(Role::parse("nope"), None);
    }

    #[test]
    fn read_only_roles_cannot_write() {
        for role in [Role::Explorer, Role::Reviewer] {
            let tools = role.allowed_tools();
            assert!(!tools.contains(&"write_file"));
            assert!(!tools.contains(&"edit_file"));
            assert!(!tools.contains(&"shell"));
        }
    }

    #[test]
    fn researcher_has_network_but_no_shell() {
        let tools = Role::Researcher.allowed_tools();
        assert!(tools.contains(&"fetch_url"));
        assert!(!tools.contains(&"shell"));
    }
}
