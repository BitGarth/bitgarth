mod args;
mod client;
mod commands;
mod context;
mod model;
mod profiles;
mod ui;

use std::io::{IsTerminal as _, Write as _};

use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{ArgMatches, Command, CommandFactory as _, FromArgMatches as _};

use context::{CliError, Context};

fn main() {
    let argv: Vec<_> = std::env::args_os().collect();
    let terminal = std::io::stderr().is_terminal();
    let mut parser = args::Args::command();
    let matches = match parser.try_get_matches_from_mut(&argv) {
        Ok(matches) => matches,
        Err(error) if error.kind() == ErrorKind::MissingRequiredArgument => {
            if error.print().is_ok() {
                let lines = commands::guidance::missing(&argv, terminal);
                let mut stderr = std::io::stderr().lock();
                for line in lines {
                    if writeln!(stderr, "{}", ui::terminal_text(&line)).is_err() {
                        break;
                    }
                }
            }
            std::process::exit(error.exit_code());
        }
        Err(error) => error.exit(),
    };
    let explicit_profile = matches.value_source("profile") == Some(ValueSource::CommandLine);
    let args = args::Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    let (global, command) = args.into_command().unwrap_or_else(|error| error.exit());
    let context = Context::new(global, explicit_profile, terminal);
    let exit_code = match commands::run(&context, command) {
        Ok(()) => 0,
        Err(error) => report(&error, terminal, &mut parser, &matches),
    };
    std::process::exit(exit_code);
}

fn report(error: &CliError, terminal: bool, parser: &mut Command, matches: &ArgMatches) -> i32 {
    ui::diagnostic(format_args!(
        "{} {}",
        ui::epaint(ui::Style::Red, "✗"),
        ui::epaint(ui::Style::Bold, &error.to_string())
    ));
    for detail in error.details() {
        ui::diagnostic(format_args!(
            "  {}",
            ui::epaint(ui::Style::Red, &format!("• {detail}"))
        ));
    }
    if terminal && !error.choices().is_empty() {
        ui::diagnostic(format_args!(""));
        for choice in error.choices() {
            ui::diagnostic(format_args!("  {}", ui::terminal_text(choice)));
        }
        ui::diagnostic(format_args!(""));
    }
    if matches!(error, CliError::Ambiguous { .. }) {
        ui::diagnostic(format_args!("{}", command_usage(parser, matches)));
    } else if let Some(usage) = error.usage() {
        ui::diagnostic(format_args!("Usage: {usage}"));
    }
    if let Some(hint) = error.hint() {
        ui::hint(&hint);
    }
    error.exit_code()
}

fn command_usage(command: &mut Command, matches: &ArgMatches) -> clap::builder::StyledStr {
    if let Some((name, submatches)) = matches.subcommand()
        && let Some(subcommand) = command.find_subcommand_mut(name)
    {
        return command_usage(subcommand, submatches);
    }
    command.render_usage()
}
