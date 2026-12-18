use std::process::ExitCode;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::Parser;
use clap::Subcommand;
use clap::ValueEnum;

use crate::settings::Changes;
use crate::settings::Outcome;
use crate::settings::SETTINGS;
use crate::settings::State;
use crate::settings::Value;
use crate::settings::find;
use crate::settings::timezone;
use crate::text::Encoding;
use crate::transport::Logger;
use crate::tui;
use crate::units::TempUnit;
use crate::units::UtcOffset;

const NAME_WIDTH: usize = 15;
const LABEL_WIDTH: usize = 22;
const FAILED: &str = "FAILED: ";
const SETTINGS_HINT: &str = "(try: frigga settings)";

/// Configure a Frigga M1/M2 USB temperature logger.
#[derive(Debug, Parser)]
#[command(name = "frigga", version)]
pub(crate) struct Args {
    /// Logger to use: HID path or serial number (default: $FRIGGA_DEVICE, else the first found)
    #[arg(long, global = true)]
    device: Option<String>,
    /// Show temperatures in Fahrenheit, and read bare typed ones as Fahrenheit
    #[arg(short = 'F', long, global = true)]
    fahrenheit: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show every setting (the default)
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Print one or more settings
    Get {
        #[arg(required = true, value_name = "NAME")]
        names: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Write settings and read them back
    Set {
        #[arg(required = true, value_name = "NAME=VALUE")]
        assignments: Vec<String>,
    },
    /// Set the logger's clock from this computer
    SyncTime {
        /// UTC offset such as -08:00, utc or local (default: keep the logger's)
        #[arg(long, value_name = "OFFSET", allow_hyphen_values = true)]
        tz: Option<String>,
    },
    /// Full-screen editor
    Tui,
    /// Send one AT command and print the reply
    Raw {
        command: String,
        #[arg(long, value_enum, default_value_t = Encoding::Ascii)]
        encoding: Encoding,
    },
    /// Device actions
    Action {
        name: Action,
        /// Really do it
        #[arg(long)]
        yes: bool,
    },
    /// List setting names and accepted values
    Settings,
}

/// Commands that act on the logger rather than change a setting.
#[derive(Clone, Copy, Debug, ValueEnum)]
enum Action {
    Restore,
    Reset,
    Format,
    Reboot,
    Bootmode,
}

impl Action {
    fn command(self) -> &'static str {
        match self {
            Self::Restore => "AT+DEVRESTORE:",
            Self::Reset => "AT+DEVRESET:",
            Self::Format => "AT+FORMATFS:",
            Self::Reboot => "AT+REBOOTMCU",
            Self::Bootmode => "AT+BOOTMODE=2",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Restore => "reset the logger back to its silent (not started) state",
            Self::Reset => "restart the logger",
            Self::Format => "format the logger's USB disk",
            Self::Reboot => "reboot the logger's microcontroller",
            Self::Bootmode => {
                "send the 'start writing parameters' command the vendor app sends before a save"
            }
        }
    }
}

pub(crate) fn run(args: Args) -> Result<ExitCode> {
    let command = args.command.unwrap_or(Command::Status { json: false });
    let unit = if args.fahrenheit {
        TempUnit::Fahrenheit
    } else {
        TempUnit::Celsius
    };
    if let Command::Settings = command {
        return Ok(list_settings());
    }
    let logger = Logger::open(args.device.as_deref())?;
    match command {
        Command::Status { json } => status(&logger, json, unit),
        Command::Get { names, json } => get(&logger, &names, json, unit),
        Command::Set { assignments } => set(&logger, &assignments, unit),
        Command::SyncTime { tz } => sync_time(&logger, tz.as_deref()),
        Command::Tui => tui::run(&logger, unit).map(|()| ExitCode::SUCCESS),
        Command::Raw { command, encoding } => {
            let reply = logger.command(&command, encoding)?;
            println!("{reply}");
            Ok(exit_code(!reply.is_empty()))
        }
        Command::Action { name, yes } => action(&logger, name, yes),
        Command::Settings => unreachable!("handled before opening the logger"),
    }
}

fn exit_code(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn print_json(value: &serde_json::Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn status(logger: &Logger, json: bool, unit: TempUnit) -> Result<ExitCode> {
    let state = State::read(logger, None)?;
    if json {
        print_json(&state.to_json(None))?;
    } else {
        for setting in &SETTINGS {
            if let Some(value) = state.get(setting.name) {
                println!(
                    "{:<NAME_WIDTH$} {:<LABEL_WIDTH$} {}",
                    setting.name,
                    setting.label,
                    setting.display(value, unit)
                );
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn get(logger: &Logger, names: &[String], json: bool, unit: TempUnit) -> Result<ExitCode> {
    let settings = names
        .iter()
        .map(|name| find(name).with_context(|| format!("unknown setting {name:?} {SETTINGS_HINT}")))
        .collect::<Result<Vec<_>>>()?;
    let names: Vec<&str> = settings.iter().map(|setting| setting.name).collect();
    let state = State::read(logger, Some(&names))?;
    let mut ok = true;
    for setting in &settings {
        match state.get(setting.name) {
            None => {
                eprintln!("{}: not supported by this logger", setting.name);
                ok = false;
            }
            Some(value) if !json => println!("{}", setting.display(value, unit)),
            Some(_) => {}
        }
    }
    if json {
        print_json(&state.to_json(Some(&names)))?;
    }
    Ok(exit_code(ok))
}

fn print_outcomes(outcomes: &[Outcome], with_names: bool) -> ExitCode {
    for outcome in outcomes {
        let status = if outcome.ok { "" } else { FAILED };
        if with_names {
            println!(
                "{:<NAME_WIDTH$} {status}{}",
                outcome.setting.name, outcome.message
            );
        } else {
            println!("{status}{}", outcome.message);
        }
    }
    exit_code(outcomes.iter().all(|outcome| outcome.ok))
}

fn set(logger: &Logger, assignments: &[String], unit: TempUnit) -> Result<ExitCode> {
    let mut changes = Changes::new();
    for assignment in assignments {
        let Some((setting, text)) = assignment
            .split_once('=')
            .and_then(|(name, text)| Some((find(name)?, text)))
        else {
            bail!("expected NAME=VALUE with a known name, got {assignment:?} {SETTINGS_HINT}");
        };
        if !setting.writable() {
            bail!("{} is read-only", setting.name);
        }
        let value = setting.parse(text, unit).context(setting.name)?;
        changes.insert(setting.name, value);
    }
    let mut state = State::read(logger, None)?;
    if let Some(name) = changes.keys().find(|name| state.get(name).is_none()) {
        bail!("{name} is not supported by this logger");
    }
    Ok(print_outcomes(&state.apply(logger, &changes, unit), true))
}

fn sync_time(logger: &Logger, tz: Option<&str>) -> Result<ExitCode> {
    let offset = match tz {
        Some(text) => UtcOffset::parse(text)?,
        None => match timezone().read(logger)? {
            Some(Value::Clock(clock)) => clock.offset,
            _ => UtcOffset::local(),
        },
    };
    let changes: Changes = [(timezone().name, Value::Offset(offset))]
        .into_iter()
        .collect();
    Ok(print_outcomes(
        &State::default().apply(logger, &changes, TempUnit::default()),
        false,
    ))
}

fn action(logger: &Logger, action: Action, yes: bool) -> Result<ExitCode> {
    if !yes {
        bail!(
            "this will {} ({}); repeat with --yes to go ahead",
            action.description(),
            action.command()
        );
    }
    let reply = logger.command(action.command(), Encoding::Ascii)?;
    println!(
        "{}",
        if reply.is_empty() {
            "(no reply)"
        } else {
            &reply
        }
    );
    Ok(ExitCode::SUCCESS)
}

fn list_settings() -> ExitCode {
    for setting in &SETTINGS {
        let hint = if setting.writable() {
            setting.hint()
        } else {
            "read-only".to_owned()
        };
        println!(
            "{:<NAME_WIDTH$} {:<LABEL_WIDTH$} {hint}",
            setting.name, setting.label
        );
    }
    ExitCode::SUCCESS
}
