mod app;
mod catalog;
mod download;
mod net;
mod resolve;
mod ui;

use anyhow::{Context, Result, bail};
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use std::{io::IsTerminal, path::PathBuf, process::ExitCode, time::Duration};

const HELP: &str = "\
dl-u [DIR]     open the tui, save into DIR (default: current dir)
dl-u --check   resolve every source and print which ones are broken
dl-u --help | --version";

fn main() -> Result<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if args.next().is_some() {
        bail!("too many args\n\n{HELP}");
    }
    let dir = match first.as_ref().map(|a| a.to_string_lossy()).as_deref() {
        Some("-h" | "--help") => {
            println!("{HELP}");
            return Ok(ExitCode::SUCCESS);
        }
        Some("-V" | "--version") => {
            println!("dl-u {}", env!("CARGO_PKG_VERSION"));
            return Ok(ExitCode::SUCCESS);
        }
        Some("--check") => {
            return Ok(if app::check() { ExitCode::SUCCESS } else { ExitCode::FAILURE });
        }
        Some(f) if f.starts_with('-') => bail!("unknown flag {f}\n\n{HELP}"),
        _ => PathBuf::from(first.unwrap_or_else(|| ".".into())),
    };
    let dir = dir.canonicalize().with_context(|| format!("{}", dir.display()))?;
    if !dir.is_dir() {
        bail!("{} isn't a directory", dir.display());
    }
    if !std::io::stdout().is_terminal() {
        bail!("needs a terminal");
    }

    // init() also installs a panic hook that puts the terminal back
    let mut term = ratatui::init();
    let res = run(&mut term, app::App::new(dir));
    ratatui::restore();
    res.map(|()| ExitCode::SUCCESS)
}

fn run(term: &mut ratatui::DefaultTerminal, mut a: app::App) -> Result<()> {
    while !a.quit {
        a.tick();
        term.draw(|f| ui::draw(f, &mut a))?;
        if event::poll(Duration::from_millis(100))?
            && let Event::Key(k) = event::read()?
            && k.kind == KeyEventKind::Press
        {
            a.note.clear();
            a.key(k);
        }
    }
    Ok(())
}
