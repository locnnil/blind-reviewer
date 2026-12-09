//! Command-line entry point of the blind-loop orchestrator.

use std::path::{Path, PathBuf};
use std::time::Duration;

use blind_orchestrator::backlog::{self, Selection};
use blind_orchestrator::config::{Config, DEFAULT_CONFIG};
use blind_orchestrator::error::{Error, Result};
use blind_orchestrator::exec::ProcessRunner;
use blind_orchestrator::orchestrator::Orchestrator;
use blind_orchestrator::state::{Lock, Store, TicketState};
use blind_orchestrator::ticket::MarkdownDir;
use blind_orchestrator::util::expand_home;

const USAGE: &str = "\
Usage: blind-orchestrator [--config PATH] [--quiet] <command>

Commands:
  run [TICKET]      work through the ticket queue (or just TICKET)
  status            show where every ticket stands
  pin               hash the workshop definitions into the pin manifest
  setup             configure both workshops (run after launch and restore)
  reopen TICKET     resume an escalated ticket where it stopped
  import-tickets FILE --id REGEX [--context HEADING]... [--exclude ID]... [--force]
                    write each ticket of the Markdown backlog FILE (a heading
                    whose first word matches REGEX in full) to the tickets
                    directory, with the HEADING sections appended; --force
                    overwrites ticket files whose text changed
  example-config    print an example configuration
  help              show this help

Options:
  --config PATH     configuration file (default: ~/blind/orch/config.json)
  --quiet           no progress lines on stderr (the ticket logs still get them)

Exit status: 0 success, 1 error, 2 a ticket was escalated, 64 usage error.";

/// Exit status when at least one ticket was escalated.
const EXIT_ESCALATED: i32 = 2;
/// Exit status for command-line mistakes (sysexits `EX_USAGE`).
const EXIT_USAGE: i32 = 64;

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run(Option<String>),
    Status,
    Pin,
    Setup,
    Reopen(String),
    ImportTickets(Import),
    ExampleConfig,
    Help,
}

/// Arguments of `import-tickets`.
#[derive(Debug, PartialEq, Eq)]
struct Import {
    file: PathBuf,
    selection: Selection,
    force: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Args {
    config: Option<PathBuf>,
    quiet: bool,
    command: Command,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> std::result::Result<Args, String> {
    let mut config = None;
    let mut quiet = false;
    let mut help = false;
    let mut id = None;
    let mut context = Vec::new();
    let mut exclude = Vec::new();
    let mut force = false;
    let mut words = Vec::new();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (arg.as_str(), None),
        };
        let mut value = |name: &str| match inline {
            Some(v) => Ok(v.to_owned()),
            None => args.next().ok_or(format!("{name} needs a value")),
        };
        match flag {
            "--config" => config = Some(PathBuf::from(value(flag)?)),
            "--id" => id = Some(value(flag)?),
            "--context" => context.push(value(flag)?),
            "--exclude" => exclude.push(value(flag)?),
            "--quiet" | "-q" if inline.is_none() => quiet = true,
            "--force" if inline.is_none() => force = true,
            "--help" | "-h" if inline.is_none() => help = true,
            _ if arg.starts_with('-') => return Err(format!("unknown option `{arg}`")),
            _ => words.push(arg),
        }
    }
    let import_options = id.is_some() || !context.is_empty() || !exclude.is_empty() || force;
    if help {
        return Ok(Args {
            config,
            quiet,
            command: Command::Help,
        });
    }
    let mut words = words.into_iter();
    let name = words.next().unwrap_or_else(|| "help".to_owned());
    let arg = words.next();
    if let Some(extra) = words.next() {
        return Err(format!("unexpected argument `{extra}`"));
    }
    let command = match (name.as_str(), arg) {
        ("run", ticket) => Command::Run(ticket),
        ("reopen", Some(ticket)) => Command::Reopen(ticket),
        ("reopen", None) => return Err("reopen needs a ticket id".to_owned()),
        ("import-tickets", Some(file)) => Command::ImportTickets(Import {
            file: PathBuf::from(file),
            selection: Selection {
                id: id.ok_or("import-tickets needs --id REGEX")?,
                context,
                exclude,
            },
            force,
        }),
        ("import-tickets", None) => return Err("import-tickets needs a backlog file".to_owned()),
        ("status", None) => Command::Status,
        ("pin", None) => Command::Pin,
        ("setup", None) => Command::Setup,
        ("example-config", None) => Command::ExampleConfig,
        ("help", None) => Command::Help,
        (other @ ("status" | "pin" | "setup" | "example-config" | "help"), Some(a)) => {
            return Err(format!("`{other}` takes no argument (got `{a}`)"));
        }
        (other, _) => return Err(format!("unknown command `{other}`")),
    };
    if import_options && !matches!(command, Command::ImportTickets(_)) {
        return Err("--id, --context, --exclude and --force go with import-tickets".to_owned());
    }
    Ok(Args {
        config,
        quiet,
        command,
    })
}

fn main() {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(msg) => {
            eprintln!("error: {msg}\n\n{USAGE}");
            std::process::exit(EXIT_USAGE);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start the async runtime: {e}");
            std::process::exit(1);
        }
    };
    let code = match runtime.block_on(dispatch(args)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    };
    // A definitions scan that hit its timeout may still be running on the
    // blocking pool; don't wait for it.
    runtime.shutdown_timeout(Duration::from_secs(1));
    std::process::exit(code);
}

async fn dispatch(args: Args) -> Result<i32> {
    match args.command {
        Command::Help => {
            println!("{USAGE}");
            return Ok(0);
        }
        Command::ExampleConfig => {
            println!("{}", serde_json::to_string_pretty(&Config::example())?);
            return Ok(0);
        }
        _ => {}
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path = match args.config {
        Some(path) => path,
        None => expand_home(Path::new(DEFAULT_CONFIG), home.as_deref())?,
    };
    let cfg = Config::load(&path, home.as_deref())?;
    let runner = ProcessRunner;

    if args.command == Command::Status {
        print_status(&Store::new(&cfg.state_dir), &cfg)?;
        return Ok(0);
    }

    std::fs::create_dir_all(&cfg.state_dir)?;
    let _lock = Lock::acquire(&cfg.state_dir)?;
    if let Command::ImportTickets(import) = &args.command {
        return import_tickets(import, &cfg.tickets_dir);
    }
    let tickets = MarkdownDir::new(&cfg.tickets_dir);
    let orch = Orchestrator::new(cfg, &runner)?.quiet(args.quiet);
    match args.command {
        Command::Pin => {
            let manifest = orch.pin().await?;
            println!("pinned {} definition file(s)", manifest.len());
            Ok(0)
        }
        Command::Setup => {
            for line in orch.setup().await? {
                println!("{line}");
            }
            Ok(0)
        }
        Command::Reopen(ticket) => {
            let step = orch.reopen(&ticket)?;
            println!(
                "{ticket} will continue at `{}` on the next run",
                step.label()
            );
            Ok(0)
        }
        Command::Run(only) => {
            let summary = orch.run(&tickets, only.as_deref()).await?;
            for id in &summary.done {
                println!("{id}: approved, ready to merge");
            }
            for (id, reason) in &summary.escalated {
                println!("{id}: escalated: {reason}");
            }
            for id in &summary.skipped {
                println!("{id}: skipped (already finished)");
            }
            Ok(if summary.escalated.is_empty() {
                0
            } else {
                EXIT_ESCALATED
            })
        }
        Command::Status | Command::Help | Command::ExampleConfig | Command::ImportTickets(_) => {
            Ok(0)
        }
    }
}

/// Splits the backlog into `<ID>.md` files in the tickets directory.
fn import_tickets(import: &Import, dir: &Path) -> Result<i32> {
    let text = std::fs::read_to_string(&import.file)
        .map_err(|e| Error::Ticket(format!("cannot read {}: {e}", import.file.display())))?;
    let files = backlog::split(&text, &import.selection)?;
    let outcomes = backlog::write(dir, &files, import.force)?;
    for (file, outcome) in files.iter().zip(outcomes) {
        println!("{}: {}", file.id, outcome.label());
    }
    println!("{} ticket(s) in {}", files.len(), dir.display());
    Ok(0)
}

fn print_status(store: &Store, cfg: &Config) -> Result<()> {
    let states = match store.all() {
        Ok(states) => states,
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    if states.is_empty() {
        println!(
            "no tickets started yet (state in {})",
            cfg.state_dir.display()
        );
        return Ok(());
    }
    for st in &states {
        println!("{}", status_line(st));
        if let Some(esc) = &st.escalation {
            for (i, line) in esc.reason.lines().enumerate() {
                let label = if i == 0 { "reason:" } else { "       " };
                println!("    {label} {line}");
            }
            println!(
                "    then:   blind-orchestrator reopen {} (continues at `{}`)",
                st.ticket,
                esc.resume.label()
            );
        }
    }
    Ok(())
}

fn status_line(st: &TicketState) -> String {
    let version = st
        .delivered
        .as_ref()
        .map_or_else(|| "-".to_owned(), |v| v.tag.clone());
    let open = st.threads.iter().filter(|t| t.is_blocking_open()).count();
    format!(
        "{:<12} {:<10} round {:<2} {} (MR !{}, {version}, {open} open blocking) {}",
        st.ticket,
        st.step.label(),
        st.round,
        st.branch,
        st.mr,
        st.title
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> std::result::Result<Args, String> {
        parse_args(args.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn parses_commands_and_options() {
        let args = parse(&["--config", "/c.json", "run", "ABC-1"]).expect("parses");
        assert_eq!(args.config, Some(PathBuf::from("/c.json")));
        assert_eq!(args.command, Command::Run(Some("ABC-1".to_owned())));
        let args = parse(&["status", "--config=/x", "-q"]).expect("parses");
        assert_eq!(args.command, Command::Status);
        assert!(args.quiet);
        assert_eq!(args.config, Some(PathBuf::from("/x")));
        assert_eq!(parse(&[]).expect("parses").command, Command::Help);
        assert_eq!(
            parse(&["pin", "--help"]).expect("parses").command,
            Command::Help
        );
        assert_eq!(parse(&["run"]).expect("parses").command, Command::Run(None));
    }

    #[test]
    fn rejects_bad_usage() {
        assert!(parse(&["reopen"]).is_err());
        assert!(parse(&["status", "x"]).is_err());
        assert!(parse(&["run", "a", "b"]).is_err());
        assert!(parse(&["--config"]).is_err());
        assert!(parse(&["--verbose", "run"]).is_err());
        assert!(parse(&["merge"]).is_err());
        assert!(parse(&["--quiet=yes", "status"]).is_err());
    }

    #[test]
    fn parses_import_tickets() {
        let args = parse(&[
            "import-tickets",
            "backlog.md",
            "--id",
            r"ABC-\d+",
            "--context=Background",
            "--context",
            "Ticket overview",
            "--exclude",
            "ABC-7",
            "--force",
        ])
        .expect("parses");
        assert_eq!(
            args.command,
            Command::ImportTickets(Import {
                file: PathBuf::from("backlog.md"),
                selection: Selection {
                    id: r"ABC-\d+".to_owned(),
                    context: vec!["Background".to_owned(), "Ticket overview".to_owned()],
                    exclude: vec!["ABC-7".to_owned()],
                },
                force: true,
            })
        );
        let args = parse(&["--id=A=B", "import-tickets", "f.md"]).expect("parses");
        assert!(matches!(
            args.command,
            Command::ImportTickets(Import { ref selection, force: false, .. })
                if selection.id == "A=B" && selection.context.is_empty()
        ));
        assert!(parse(&["import-tickets", "f.md"]).is_err());
        assert!(parse(&["import-tickets", "--id", "X"]).is_err());
        assert!(parse(&["import-tickets", "f.md", "--id"]).is_err());
        assert!(parse(&["run", "--force"]).is_err());
        assert!(parse(&["status", "--context", "x"]).is_err());
    }
}
