/// Metadata describing a `/command` for help and autocomplete display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub usage: &'static str,
    pub description: &'static str,
}

pub const ALL_COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "/project",
        usage: "/project <names>",
        description: "Create project(s), comma-separated",
    },
    CommandSpec {
        name: "/event",
        usage: "/event <names>",
        description: "Create event(s), comma-separated",
    },
    CommandSpec {
        name: "/task",
        usage: "/task <names>",
        description: "Create task(s)/subtask(s) under Today, event, project, or task",
    },
    CommandSpec {
        name: "/details",
        usage: "/details",
        description: "Read-only metadata view",
    },
    CommandSpec {
        name: "/edit",
        usage: "/edit",
        description: "Edit selected entity markdown",
    },
    CommandSpec {
        name: "/done",
        usage: "/done",
        description: "Toggle done status on selected entity",
    },
    CommandSpec {
        name: "/ongoing",
        usage: "/ongoing",
        description: "Toggle ongoing (in-progress) status on selected task",
    },
    CommandSpec {
        name: "/del",
        usage: "/del",
        description: "Delete selected entity",
    },
    CommandSpec {
        name: "/login",
        usage: "/login",
        description: "Sign in to Google Drive auto-sync",
    },
    CommandSpec {
        name: "/logout",
        usage: "/logout",
        description: "Sign out of Google Drive auto-sync",
    },
    CommandSpec {
        name: "/update",
        usage: "/update",
        description: "Update copitask from main branch and restart",
    },
];

/// Parsed CRUD command entered in Command mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedCommand {
    Project(Vec<String>),
    Event(Vec<String>),
    Task(Vec<String>),
    Details,
    Edit,
    Done,
    Ongoing,
    Del,
    Login,
    Logout,
    Update,
}

fn parse_name_list(arg: &str, usage: &str) -> Result<Vec<String>, String> {
    let names: Vec<String> = arg
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    if names.is_empty() {
        Err(format!("Usage: {usage}"))
    } else {
        Ok(names)
    }
}

/// Parses a `/command` line from the bottom input box.
pub fn parse_command(raw: &str) -> Result<ParsedCommand, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Empty command".to_string());
    }
    if !trimmed.starts_with('/') {
        return Err("Commands must start with '/'".to_string());
    }

    let (cmd, arg) = match trimmed.split_once(char::is_whitespace) {
        Some((c, rest)) => (c, rest.trim()),
        None => (trimmed, ""),
    };

    match cmd.to_ascii_lowercase().as_str() {
        "/project" => Ok(ParsedCommand::Project(parse_name_list(
            arg,
            "/project <name[, name2, ...]>",
        )?)),
        "/event" => Ok(ParsedCommand::Event(parse_name_list(
            arg,
            "/event <name[, name2, ...]>",
        )?)),
        "/task" => Ok(ParsedCommand::Task(parse_name_list(
            arg,
            "/task <name[, name2, ...]>",
        )?)),
        "/details" => {
            if !arg.is_empty() {
                Err("Usage: /details (takes no arguments)".to_string())
            } else {
                Ok(ParsedCommand::Details)
            }
        }
        "/edit" => {
            if !arg.is_empty() {
                Err("Usage: /edit (takes no arguments)".to_string())
            } else {
                Ok(ParsedCommand::Edit)
            }
        }
        "/done" => {
            if !arg.is_empty() {
                Err("Usage: /done (takes no arguments)".to_string())
            } else {
                Ok(ParsedCommand::Done)
            }
        }
        "/ongoing" => {
            if !arg.is_empty() {
                Err("Usage: /ongoing (takes no arguments)".to_string())
            } else {
                Ok(ParsedCommand::Ongoing)
            }
        }
        "/del" => {
            if !arg.is_empty() {
                Err("Usage: /del (takes no arguments)".to_string())
            } else {
                Ok(ParsedCommand::Del)
            }
        }
        "/login" => {
            if !arg.is_empty() {
                Err("Usage: /login (takes no arguments)".to_string())
            } else {
                Ok(ParsedCommand::Login)
            }
        }
        "/logout" => {
            if !arg.is_empty() {
                Err("Usage: /logout (takes no arguments)".to_string())
            } else {
                Ok(ParsedCommand::Logout)
            }
        }
        "/update" => {
            if !arg.is_empty() {
                Err("Usage: /update (takes no arguments)".to_string())
            } else {
                Ok(ParsedCommand::Update)
            }
        }
        other => Err(format!("Unknown command: {other}")),
    }
}

/// Returns commands whose name starts with the typed command token,
/// ordered with the longest matching command first when a prefix is typed.
pub fn matching_commands(input: &str) -> Vec<&'static CommandSpec> {
    let trimmed = input.trim_start();
    let token = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    if token.is_empty() || token == "/" {
        return ALL_COMMANDS.iter().collect();
    }

    let mut matches: Vec<&'static CommandSpec> = ALL_COMMANDS
        .iter()
        .filter(|spec| spec.name.starts_with(&token))
        .collect();
    matches.sort_by_key(|a| std::cmp::Reverse(a.name.len()));
    matches
}

/// Returns the longest matching command when `input` is an incomplete `/prefix`
/// (at least one character after `/` and no trailing whitespace/arguments yet).
pub fn autocomplete_candidate(input: &str) -> Option<&'static CommandSpec> {
    let trimmed = input.trim_start();
    if trimmed.contains(char::is_whitespace) {
        return None;
    }
    let token = trimmed.to_ascii_lowercase();
    if !token.starts_with('/') || token.len() <= 1 {
        return None;
    }
    let first = *matching_commands(&token).first()?;
    if token != first.name {
        Some(first)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_crud_commands() {
        assert_eq!(
            parse_command("/project Backend API"),
            Ok(ParsedCommand::Project(vec!["Backend API".to_string()]))
        );
        assert_eq!(
            parse_command("/project Backend, Web , Mobile"),
            Ok(ParsedCommand::Project(vec![
                "Backend".to_string(),
                "Web".to_string(),
                "Mobile".to_string()
            ]))
        );
        assert_eq!(
            parse_command("/event Design Sync"),
            Ok(ParsedCommand::Event(vec!["Design Sync".to_string()]))
        );
        assert_eq!(
            parse_command("/event Standup, Design Sync,"),
            Ok(ParsedCommand::Event(vec![
                "Standup".to_string(),
                "Design Sync".to_string()
            ]))
        );
        assert_eq!(
            parse_command("/task Write OpenAPI spec"),
            Ok(ParsedCommand::Task(vec!["Write OpenAPI spec".to_string()]))
        );
        assert_eq!(
            parse_command("/task Setup DB, Write Spec"),
            Ok(ParsedCommand::Task(vec![
                "Setup DB".to_string(),
                "Write Spec".to_string()
            ]))
        );
        assert_eq!(parse_command("/details"), Ok(ParsedCommand::Details));
        assert_eq!(parse_command("/edit"), Ok(ParsedCommand::Edit));
        assert_eq!(parse_command("/done"), Ok(ParsedCommand::Done));
        assert_eq!(parse_command("/ongoing"), Ok(ParsedCommand::Ongoing));
        assert_eq!(parse_command("/del"), Ok(ParsedCommand::Del));
        assert_eq!(parse_command("/login"), Ok(ParsedCommand::Login));
        assert_eq!(parse_command("/logout"), Ok(ParsedCommand::Logout));
        assert_eq!(parse_command("/update"), Ok(ParsedCommand::Update));
    }

    #[test]
    fn reject_invalid_commands() {
        assert!(parse_command("").is_err());
        assert!(parse_command("project Foo").is_err());
        assert!(parse_command("/unknown").is_err());
        assert!(parse_command("/project").is_err());
        assert!(parse_command("/project , ,").is_err());
        assert!(parse_command("/event   ").is_err());
        assert!(parse_command("/task").is_err());
        assert!(parse_command("/details extra").is_err());
        assert!(parse_command("/edit extra").is_err());
        assert!(parse_command("/done extra").is_err());
        assert!(parse_command("/ongoing extra").is_err());
        assert!(parse_command("/del extra").is_err());
        assert!(parse_command("/login extra").is_err());
        assert!(parse_command("/logout extra").is_err());
        assert!(parse_command("/update extra").is_err());
    }

    #[test]
    fn autocomplete_filters_by_prefix() {
        assert_eq!(matching_commands("/").len(), ALL_COMMANDS.len());
        let d_matches: Vec<_> = matching_commands("/de")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(d_matches, vec!["/details", "/del"]);

        let t_matches: Vec<_> = matching_commands("/ta")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(t_matches, vec!["/task"]);

        let e_matches: Vec<_> = matching_commands("/e")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(e_matches, vec!["/event", "/edit"]);

        assert_eq!(autocomplete_candidate("/de").map(|c| c.name), Some("/details"));
        assert_eq!(autocomplete_candidate("/do").map(|c| c.name), Some("/done"));
        let all_d: Vec<_> = matching_commands("/d")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(all_d, vec!["/details", "/done", "/del"]);
        assert_eq!(autocomplete_candidate("/details"), None);
        assert_eq!(autocomplete_candidate("/details "), None);
        assert_eq!(autocomplete_candidate("/"), None);
    }
}
