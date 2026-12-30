//! Static completion scripts derived from the same command tree as --help.
//! Only a copy used for generation has a narrowed list of example values.
//! Parsing still accepts aliases and comma-separated lists as before.

use crate::cli::Cli;
use clap::{builder::PossibleValuesParser, CommandFactory};
use clap_complete::{Generator, Shell};
use darcbench_modules::Registry;
use std::io::{self, Write};

const PROFILES: [&str; 8] = [
    "quick",
    "standard",
    "standard-local",
    "deep",
    "endurance",
    "read-only",
    "web",
    "custom",
];

fn write_script(shell: Shell, output: &mut dyn Write) -> io::Result<()> {
    let mut command = Cli::command().bin_name("darcbench");
    let modules = PossibleValuesParser::new(
        Registry::builtin()
            .ids()
            .into_iter()
            .map(|id| id.to_string()),
    );
    for name in ["doctor", "run"] {
        command = command.mut_subcommand(name, |sub| {
            sub.mut_arg("profile", |a| a.value_parser(PROFILES))
                .mut_arg("modules", |a| a.value_parser(modules.clone()))
        });
    }
    command.build();
    // generate() can panic on a closed pipe. Keep the CLI's output policy.
    shell.try_generate(&command, output)
}

pub(crate) fn print(shell: Shell, json: bool) -> anyhow::Result<i32> {
    let mut script = Vec::new();
    write_script(shell, &mut script)?;
    if json {
        crate::cli::outln!(
            "{}",
            serde_json::json!({
                "shell": shell.to_string(),
                "script": String::from_utf8(script)?,
            })
        );
    } else {
        crate::cli::finish_output(io::stdout().lock().write_all(&script));
    }
    Ok(0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use clap::{Parser, ValueEnum};

    #[test]
    fn each_shell_gets_the_current_commands_and_no_terminal_formatting() {
        for &shell in Shell::value_variants() {
            let mut script = Vec::new();
            write_script(shell, &mut script).unwrap();
            let text = String::from_utf8(script).unwrap();
            assert!(!text.contains(['\0', '\x1b']));
            for command in Cli::command().get_subcommands() {
                assert!(
                    text.contains(command.get_name()),
                    "{shell} {}",
                    command.get_name()
                );
            }
            for option in [
                "local-control",
                "expect-agent-sha256",
                "require-all",
                "samples",
            ] {
                assert!(text.contains(option), "{shell} {option}");
            }
        }
    }

    #[test]
    fn suggested_profiles_parse_without_restricting_spelling_or_module_lists() {
        for command in ["doctor", "run"] {
            for profile in PROFILES
                .into_iter()
                .chain(["READONLY", "standard_local", "web-only"])
            {
                Cli::try_parse_from([
                    "darcbench",
                    command,
                    "--profile",
                    profile,
                    "--modules",
                    "cpu.mixed,memory.bandwidth",
                ])
                .unwrap();
            }
        }
    }
}
