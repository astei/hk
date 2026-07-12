//! Shell type detection and quoting utilities.
//!
//! This module provides shell-specific functionality for:
//! - Detecting which shell is being used for a step
//! - Properly quoting strings for different shell types

use shell_quote::{QuoteInto, QuoteRefExt};

/// Whether a command must be interpreted by a shell rather than being executed
/// directly as an argv vector.
///
/// This deliberately recognizes only syntax whose meaning would change when
/// passed to `Command::new`. Quotes and backslash escapes are handled by
/// `shell_words` when the command is converted to argv, so they do not by
/// themselves require a shell.
pub(crate) fn command_requires_shell(command: &str) -> bool {
    let mut quote = None;
    let mut escaped = false;
    let mut at_word_start = true;
    let mut first_word = true;

    for ch in command.chars() {
        if escaped {
            escaped = false;
            at_word_start = false;
            continue;
        }

        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                }
                continue;
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    escaped = true;
                } else if matches!(ch, '$' | '`') {
                    return true;
                }
                continue;
            }
            Some(_) => unreachable!(),
            None => {}
        }

        match ch {
            '\'' | '"' => quote = Some(ch),
            '\\' => escaped = true,
            // Shell control operators, expansion, globbing, and line-oriented
            // syntax all need a shell to preserve their configured meaning.
            '|' | '&' | ';' | '<' | '>' | '(' | ')' | '$' | '`' | '*' | '?' | '[' | ']' | '\n'
            | '\r' => return true,
            // `~` is expanded only at the beginning of a shell word.
            '~' if at_word_start => return true,
            // A comment starts only at the beginning of a shell word.
            '#' if at_word_start => return true,
            // A leading assignment changes the environment of the command.
            '=' if first_word => return true,
            c if c.is_whitespace() => {
                at_word_start = true;
                first_word = false;
            }
            _ => at_word_start = false,
        }
    }

    // An unmatched quote or escape cannot reliably be parsed as argv. Shell
    // builtins also have no executable to resolve on PATH (or have different
    // behavior from a similarly named executable), so retain shell execution
    // for them.
    if quote.is_some() || escaped {
        return true;
    }
    let Ok(words) = shell_words::split(command) else {
        return true;
    };
    matches!(
        words.first().map(String::as_str),
        None | Some(
            "." | ":"
                | "alias"
                | "bg"
                | "break"
                | "cd"
                | "command"
                | "continue"
                | "eval"
                | "exec"
                | "exit"
                | "export"
                | "fc"
                | "fg"
                | "getopts"
                | "hash"
                | "jobs"
                | "let"
                | "local"
                | "logout"
                | "popd"
                | "pushd"
                | "read"
                | "readonly"
                | "return"
                | "set"
                | "shift"
                | "source"
                | "suspend"
                | "times"
                | "trap"
                | "type"
                | "typeset"
                | "ulimit"
                | "umask"
                | "unalias"
                | "unset"
                | "wait"
        )
    )
}

/// The type of shell used to execute step commands.
///
/// Different shells have different quoting rules, so knowing the shell type
/// allows for proper escaping of file paths and arguments.
pub enum ShellType {
    /// GNU Bash
    Bash,
    /// Dash (Debian Almquist Shell)
    Dash,
    /// Fish shell
    Fish,
    /// POSIX sh
    Sh,
    /// Z shell
    Zsh,
    /// Windows Command Prompt
    Cmd,
    /// Windows PowerShell
    PowerShell,
    /// Other/unknown shell
    #[allow(unused)]
    Other(String),
}

impl ShellType {
    /// Quote a string appropriately for this shell type.
    ///
    /// This ensures special characters are properly escaped so the string
    /// can be safely passed as an argument to shell commands.
    ///
    /// # Arguments
    ///
    /// * `s` - The string to quote
    ///
    /// # Returns
    ///
    /// A properly quoted string for the target shell
    pub fn quote(&self, s: &str) -> String {
        match self {
            ShellType::Bash | ShellType::Zsh => s.quoted(shell_quote::Bash),
            ShellType::Fish => s.quoted(shell_quote::Fish),
            ShellType::Cmd => {
                // Windows cmd.exe quoting: wrap in double quotes, escape special characters
                // - Double quotes are escaped as ""
                // - Percent signs are escaped as %% to prevent environment variable expansion
                let escaped = s.replace('%', "%%").replace('"', "\"\"");
                format!("\"{}\"", escaped)
            }
            ShellType::PowerShell => {
                // PowerShell quoting: wrap in single quotes, double internal single quotes
                let escaped = s.replace('\'', "''");
                format!("'{}'", escaped)
            }
            ShellType::Dash | ShellType::Sh | ShellType::Other(_) => {
                let mut o = vec![];
                shell_quote::Sh::quote_into(s, &mut o);
                String::from_utf8(o).unwrap_or_default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::command_requires_shell;

    #[test]
    fn plain_commands_do_not_require_a_shell() {
        assert!(!command_requires_shell("wc -c {{files}}"));
        assert!(!command_requires_shell("tool --flag 'a path.txt'"));
    }

    #[test]
    fn shell_syntax_requires_a_shell() {
        for command in [
            "tool {{files}} | wc -l",
            "FOO=bar tool {{files}}",
            "tool $HOME",
            "tool *.txt",
            "tool > output",
            "tool && other",
            "tool # comment",
            "tool\nother",
            "cd subdirectory",
        ] {
            assert!(command_requires_shell(command), "{command}");
        }
    }
}
