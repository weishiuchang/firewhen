//! `firewhen`: the service and its command-line client (SPEC.md §10.5).

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use firewhen::{CONFIG_DIR, Client, ServeOptions, Service};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "firewhen",
    version,
    about = "When something happens (and a condition holds), do something.",
    after_help = "Client commands (status, emit, call, test) talk to FIREWHEN_URL \
                  (default http://127.0.0.1:7790) and send FIREWHEN_TOKEN when it is set."
)]
struct Cli {
    /// Data directory: the history database and, by default, the config
    /// [default: $XDG_DATA_HOME/firewhen, else ~/.local/share/firewhen]
    #[arg(long, global = true, env = "FIREWHEN_DATA", value_name = "DIR")]
    data: Option<PathBuf>,
    /// Config directory [default: <data>/config]
    #[arg(long, global = true, env = "FIREWHEN_CONFIG", value_name = "DIR")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the service
    Serve {
        /// Listen address; overrides FIREWHEN_LISTEN and `listen` in firewhen.yaml
        /// [default: 127.0.0.1:7790]
        #[arg(long, value_name = "HOST:PORT")]
        listen: Option<String>,
    },
    /// Check the configuration files (works without the service)
    Validate,
    /// Fire a trigger, optionally with JSON data
    Emit {
        trigger: String,
        json: Option<String>,
        /// Answer once the event's runs have ended (at most 5m), with their results
        #[arg(long, value_name = "DURATION")]
        wait: Option<String>,
    },
    /// Call a tool on an MCP server from the settings, with JSON arguments
    Call { server: String, tool: String, json: Option<String> },
    /// Dry-run a rule, optionally with a JSON event; --execute runs it for real
    Test {
        rule: String,
        json: Option<String>,
        #[arg(long)]
        execute: bool,
    },
    /// Show the service's status
    Status,
    /// Shrink the history database (only while the service is stopped)
    Vacuum,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("firewhen")
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("firewhen: cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(run(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("firewhen: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// `FIREWHEN_LOG` filter (default `info`), compact single lines on stderr.
fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("FIREWHEN_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .compact()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
}

fn data_dir(cli: &Cli) -> Result<PathBuf> {
    match &cli.data {
        Some(d) => Ok(d.clone()),
        None => default_data_dir(|key| std::env::var_os(key)),
    }
}

/// `$XDG_DATA_HOME/firewhen` when that is an absolute path (the XDG base directory rule), else
/// `$HOME/.local/share/firewhen`.
fn default_data_dir(env: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    if let Some(xdg) = env("XDG_DATA_HOME").map(PathBuf::from).filter(|p| p.is_absolute()) {
        return Ok(xdg.join("firewhen"));
    }
    let home = env("HOME")
        .filter(|h| !h.is_empty())
        .ok_or_else(|| anyhow!("HOME is not set: pass --data or set FIREWHEN_DATA"))?;
    Ok(PathBuf::from(home).join(".local/share/firewhen"))
}

fn config_dir(cli: &Cli) -> Result<PathBuf> {
    match &cli.config {
        Some(c) => Ok(c.clone()),
        None => Ok(data_dir(cli)?.join(CONFIG_DIR)),
    }
}

/// A JSON command-line argument.
fn parse_json(what: &str, arg: Option<&str>) -> Result<Option<Value>> {
    arg.map(|s| serde_json::from_str(s).with_context(|| format!("{what} is not valid JSON: {s}")))
        .transpose()
}

fn print(v: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match &cli.command {
        Command::Serve { listen } => {
            let data = data_dir(&cli)?;
            let opts = ServeOptions {
                config_dir: config_dir(&cli)?,
                data_dir: data,
                listen: listen.clone(),
                token: std::env::var("FIREWHEN_TOKEN").ok(),
            };
            Service::start(opts).await?.run_until(shutdown_signal()).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Validate => {
            let dir = config_dir(&cli)?;
            let errors = tokio::task::spawn_blocking(move || {
                firewhen::validate(&dir, &mut std::io::stdout().lock())
            })
            .await??;
            Ok(if errors == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        Command::Vacuum => {
            let dir = data_dir(&cli)?;
            let v = tokio::task::spawn_blocking(move || firewhen::vacuum(&dir)).await??;
            let size = fw_core::util::format_bytes;
            println!("vacuumed: {} -> {}", size(v.before_bytes), size(v.after_bytes));
            Ok(ExitCode::SUCCESS)
        }
        Command::Status => {
            print(&Client::from_env()?.get(&["api", "status"]).await?)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Emit { trigger, json, wait } => {
            let body = parse_json("the payload", json.as_deref())?.unwrap_or_else(|| json!({}));
            let query: Vec<(&str, &str)> = wait.iter().map(|w| ("wait", w.as_str())).collect();
            let segments = ["api", "events", trigger.as_str()];
            print(&Client::from_env()?.post_query(&segments, &query, Some(&body)).await?)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Call { server, tool, json } => {
            let args = parse_json("the arguments", json.as_deref())?.unwrap_or_else(|| json!({}));
            let result =
                Client::from_env()?.post(&["api", "mcp", server, tool], Some(&args)).await?;
            let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
            print(&result)?;
            Ok(if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE })
        }
        Command::Test { rule, json, execute } => {
            let mut body = json!({ "execute": execute });
            if let Some(event) = parse_json("the event", json.as_deref())? {
                body["event"] = event;
            }
            print(&Client::from_env()?.post(&["api", "rules", rule, "test"], Some(&body)).await?)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// SIGTERM or SIGINT.
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        Err(e) => {
            tracing::warn!("cannot listen for SIGTERM ({e}); stop with Ctrl-C");
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_commands_and_global_dirs() {
        let cli = Cli::try_parse_from(["firewhen", "serve", "--listen", "127.0.0.1:1"]).unwrap();
        assert!(
            matches!(cli.command, Command::Serve { listen: Some(ref l) } if l == "127.0.0.1:1")
        );
        let cli = Cli::try_parse_from(["firewhen", "vacuum", "--data", "/x"]).unwrap();
        assert_eq!(data_dir(&cli).unwrap(), PathBuf::from("/x"));
        assert_eq!(config_dir(&cli).unwrap(), PathBuf::from("/x/config"));
        let cli = Cli::try_parse_from(["firewhen", "--config", "/c", "validate"]).unwrap();
        assert_eq!(config_dir(&cli).unwrap(), PathBuf::from("/c"));
        // Service managers' settings carry environment variables (install.sh rewrites the
        // command line of the launchd agent and the systemd unit, and keeps the variables).
        let env = |id: &str| {
            let cmd = Cli::command();
            let arg = cmd.get_arguments().find(|a| a.get_id() == id).unwrap();
            arg.get_env().map(|e| e.to_string_lossy().into_owned())
        };
        assert_eq!(env("data").as_deref(), Some("FIREWHEN_DATA"));
        assert_eq!(env("config").as_deref(), Some("FIREWHEN_CONFIG"));
        let cli = Cli::try_parse_from(["firewhen", "test", "r", "{}", "--execute"]).unwrap();
        assert!(matches!(cli.command, Command::Test { execute: true, .. }));
        let cli = Cli::try_parse_from(["firewhen", "call", "srv", "tool"]).unwrap();
        assert!(matches!(cli.command, Command::Call { json: None, .. }));
        assert!(parse_json("x", Some("{")).is_err());
    }

    #[test]
    fn default_data_dir_follows_xdg() {
        let env = |vars: &'static [(&str, &str)]| {
            move |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| OsString::from(v))
        };
        let dir = |vars| default_data_dir(env(vars)).ok();
        let home = Some(PathBuf::from("/home/u/.local/share/firewhen"));
        assert_eq!(dir(&[("HOME", "/home/u")]), home);
        assert_eq!(
            dir(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "/data")]),
            Some(PathBuf::from("/data/firewhen"))
        );
        // Relative or empty values are ignored, as the XDG rules say.
        assert_eq!(dir(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "rel")]), home);
        assert_eq!(dir(&[("HOME", "/home/u"), ("XDG_DATA_HOME", "")]), home);
        assert_eq!(dir(&[("XDG_DATA_HOME", "/data")]), Some(PathBuf::from("/data/firewhen")));
        assert_eq!(dir(&[]), None, "no HOME");
    }
}
