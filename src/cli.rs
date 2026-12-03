use clap::{Args, Parser, Subcommand};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;

use crate::config::{self, AuthMode};
use crate::display;
use crate::runner::{self, Cancellation, RunOptions};

#[derive(Parser)]
#[command(name = "sup", about = "Run local development update jobs")]
struct Cli {
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[arg(long, global = true, action = clap::ArgAction::Append, value_delimiter = ',')]
    only: Vec<String>,
    #[arg(long, global = true, action = clap::ArgAction::Append, value_delimiter = ',')]
    skip: Vec<String>,
    #[arg(long, global = true, default_value_t = 40)]
    tail: usize,
    #[arg(long, global = true)]
    log_retention_days: Option<i64>,
    #[arg(long, global = true)]
    no_log_cleanup: bool,
    #[arg(long, global = true)]
    no_tui: bool,
    #[arg(long, global = true)]
    no_copy: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    List,
    Plan,
    Run,
    /// Print the latest run's Markdown summary.
    Last {
        /// Copy the summary to the clipboard instead of printing it.
        #[arg(long)]
        copy: bool,
    },
    Config(ConfigCommand),
}

#[derive(Args)]
struct ConfigCommand {
    #[command(subcommand)]
    command: ConfigAction,
}

struct RunSettings {
    no_tui: bool,
    tail: usize,
    retention_days: Option<i64>,
    no_log_cleanup: bool,
    no_copy: bool,
}

#[derive(Subcommand)]
enum ConfigAction {
    Init {
        #[arg(long)]
        output: Option<PathBuf>,
    },
    Migrate {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        to: PathBuf,
    },
}

pub fn run<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = match parse_args(args) {
        Ok(cli) => cli,
        Err(code) => return code,
    };
    let env: HashMap<String, String> = std::env::vars().collect();
    let home = match env.get("HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home),
        _ => {
            eprintln!("sup: cannot locate home directory: HOME is unset");
            return 2;
        }
    };
    if let Some(Command::Config(config_command)) = cli.command {
        return run_config(config_command.command, cli.config.as_deref(), &home, &env);
    }

    if let Some(Command::Last { copy }) = cli.command {
        return last(&home, copy);
    }
    let loaded = match config::load(cli.config.as_deref(), &home, &env) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("sup: {error}");
            return 2;
        }
    };
    let command = cli.command.unwrap_or(Command::Run);
    let selected = match config::selectors(&loaded.jobs, &loaded.aliases, &cli.only, &cli.skip) {
        Ok(jobs) => jobs,
        Err(error) => {
            eprintln!("sup: {error}");
            return 2;
        }
    };
    dispatch(
        &RunSettings {
            no_tui: cli.no_tui,
            tail: cli.tail,
            retention_days: cli.log_retention_days,
            no_log_cleanup: cli.no_log_cleanup,
            no_copy: cli.no_copy,
        },
        loaded,
        selected,
        &command,
        home,
    )
}

fn parse_args<I, T>(args: I) -> Result<Cli, i32>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    match Cli::try_parse_from(std::iter::once("sup".into()).chain(args.into_iter().map(Into::into)))
    {
        Ok(cli) => Ok(cli),
        Err(error) => {
            let code = error.exit_code();
            if let Err(print_error) = error.print() {
                eprintln!("sup: cannot print command-line error: {print_error}");
            }
            Err(code)
        }
    }
}

fn run_config(
    command: ConfigAction,
    config_path: Option<&std::path::Path>,
    home: &std::path::Path,
    env: &HashMap<String, String>,
) -> i32 {
    match command {
        ConfigAction::Init { output } => {
            let default_path = match config::resolve_path(config_path, env) {
                Ok((path, _)) => path,
                Err(error) => {
                    eprintln!("sup: {error}");
                    return 2;
                }
            };
            create_exclusive(
                &output.unwrap_or(default_path),
                config::USER_CONFIG_TEMPLATE.as_bytes(),
            )
        }
        ConfigAction::Migrate { from, to } => migrate(&from, &to, home, env),
    }
}

fn dispatch(
    settings: &RunSettings,
    loaded: config::LoadedConfig,
    selected: Vec<config::Job>,
    command: &Command,
    home: PathBuf,
) -> i32 {
    match command {
        Command::List => {
            for job in loaded.jobs {
                println!("{}", job.name);
            }
            0
        }
        Command::Plan => {
            println!("Config: {}", loaded.source);
            for job in selected {
                if job.auth == AuthMode::Preflight && direct_brew(&job.command) {
                    eprintln!(
                        "warning: {} directly mutates Homebrew with preflight auth; use on-demand",
                        job.name
                    );
                }
                println!(
                    "{} [{}] auth={:?}  {}",
                    job.name,
                    job.phase,
                    job.auth,
                    runner::displayed_command(&job)
                        .iter()
                        .map(|v| format!("{:?}", v))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
            }
            0
        }
        Command::Run => run_jobs(settings, &loaded, &selected, home),
        Command::Config(_) | Command::Last { .. } => unreachable!(),
    }
}

/// Runs the selected jobs on a worker thread while the display consumes events, then prints the summary.
fn run_jobs(
    settings: &RunSettings,
    loaded: &config::LoadedConfig,
    selected: &[config::Job],
    home: PathBuf,
) -> i32 {
    let started = std::time::Instant::now();
    let cancellation = Cancellation::new();
    let home_dir = home.clone();
    let interactive =
        !settings.no_tui && std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    let options = RunOptions {
        home,
        retention_days: settings.retention_days.unwrap_or(loaded.retention_days),
        cleanup_logs: loaded.cleanup_logs && !settings.no_log_cleanup,
        request_color: interactive,
    };
    let (events_tx, events_rx) = std::sync::mpsc::sync_channel(128);
    let (auth_tx, auth_rx) = std::sync::mpsc::sync_channel(8);
    let worker_cancel = cancellation.clone();
    let worker_jobs = selected.to_vec();
    let worker = std::thread::spawn(move || {
        runner::run(&worker_jobs, &options, events_tx, auth_tx, &worker_cancel)
    });
    let displayed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        display::run(
            selected,
            &events_rx,
            &auth_rx,
            &cancellation,
            settings.no_tui,
        )
    }))
    .unwrap_or_else(|_| Err("dashboard panicked".to_owned()));
    // Closing both receivers unblocks a runner still sending after the display ended.
    drop(events_rx);
    drop(auth_rx);
    if displayed.is_err() {
        cancellation.cancel();
    }
    let summary = display::SummaryOptions {
        home: home_dir,
        elapsed: started.elapsed(),
        tail_lines: settings.tail,
        copy_failure_report: loaded.copy_failure_report && !settings.no_copy,
        color: interactive && std::env::var_os("NO_COLOR").is_none(),
    };
    match worker.join() {
        Ok(Ok(results)) => match displayed {
            Ok(log_dir) => {
                display::print_summary(&results, log_dir.as_deref(), &summary);
                runner::exit_code(&results, &cancellation)
            }
            Err(error) => {
                eprintln!("sup: dashboard failed: {error}");
                display::print_summary(&results, None, &summary);
                1
            }
        },
        Ok(Err(error)) => {
            eprintln!("sup: {error}");
            1
        }
        Err(_) => {
            eprintln!("sup: runner failed unexpectedly");
            1
        }
    }
}

fn last(home: &std::path::Path, copy: bool) -> i32 {
    let path = match crate::logs::latest_summary(home) {
        Ok(Some(path)) => path,
        Ok(None) => {
            eprintln!("sup: no run summary found");
            return 1;
        }
        Err(error) => {
            eprintln!("sup: cannot read run logs: {error}");
            return 1;
        }
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("sup: cannot read {}: {error}", path.display());
            return 1;
        }
    };
    if !copy {
        print!("{text}");
        return 0;
    }

    match crate::clipboard::copy(&text) {
        Ok(method) => {
            eprintln!("📋 copied {} via {method}", path.display());
            0
        }
        Err(error) => {
            eprintln!("sup: cannot copy {}: {error}", path.display());
            1
        }
    }
}

fn direct_brew(command: &[String]) -> bool {
    command.first().is_some_and(|exe| {
        std::path::Path::new(exe)
            .file_name()
            .and_then(|s| s.to_str())
            == Some("brew")
    }) && command
        .get(1)
        .is_some_and(|arg| matches!(arg.as_str(), "install" | "upgrade" | "reinstall"))
}

fn create_exclusive(path: &PathBuf, bytes: &[u8]) -> i32 {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(error) = fs::create_dir_all(parent)
    {
        eprintln!("sup: cannot create {}: {error}", parent.display());
        return 2;
    }
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = path.with_file_name(format!(".sup-{}-{nonce}.tmp", std::process::id()));
    let mut file = match OpenOptions::new().write(true).create_new(true).open(&temp) {
        Ok(file) => file,
        Err(error) => {
            eprintln!(
                "sup: cannot create temporary output for {}: {error}",
                path.display()
            );
            return 2;
        }
    };
    if let Err(error) = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::hard_link(&temp, path))
    {
        if let Err(cleanup_error) = fs::remove_file(&temp) {
            eprintln!(
                "sup: cannot remove temporary file {}: {cleanup_error}",
                temp.display()
            );
        }
        eprintln!(
            "sup: cannot publish {} without overwriting: {error}",
            path.display()
        );
        return 2;
    }
    if let Err(error) = fs::remove_file(&temp) {
        eprintln!(
            "sup: created {} but cannot remove temporary file {}: {error}",
            path.display(),
            temp.display()
        );
        return 2;
    }
    println!("Created {}", path.display());
    0
}

fn migrate(
    from: &PathBuf,
    to: &PathBuf,
    home: &std::path::Path,
    env: &HashMap<String, String>,
) -> i32 {
    if from == to {
        eprintln!("sup: migration input and output must be different paths");
        return 2;
    }
    let text = match fs::read_to_string(from) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("sup: cannot read {}: {error}", from.display());
            return 2;
        }
    };
    let (toml, notices) = match config::migrate_yaml(&text, home, env) {
        Ok(result) => result,
        Err(error) => {
            eprintln!("sup: {error}");
            return 2;
        }
    };
    if let Err(error) = fs::canonicalize(from).and_then(|input| {
        let output = if to.exists() {
            fs::canonicalize(to)?
        } else {
            to.parent()
                .unwrap_or(std::path::Path::new("."))
                .canonicalize()?
                .join(to.file_name().unwrap_or_default())
        };
        if input == output {
            Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "input and output resolve to the same file",
            ))
        } else {
            Ok(())
        }
    }) {
        eprintln!("sup: {error}");
        return 2;
    }
    for notice in notices {
        eprintln!("notice: {notice}");
    }
    create_exclusive(to, toml.as_bytes())
}
