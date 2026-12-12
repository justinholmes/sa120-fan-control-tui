mod app;
mod poller;
mod ui;

use self::app::{App, Message};
use self::poller::{Poller, device_name};
use crate::discover::SesDev;
use anyhow::{Context, Result, ensure};
use ratatui::backend::CrosstermBackend;
use ratatui::crossterm::cursor::Show;
use ratatui::crossterm::event::{self, Event};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::{DefaultTerminal, Terminal};
use std::io::{self, IsTerminal};
use std::panic;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub(super) fn run(
    devices: Vec<SesDev>,
    run_dir: PathBuf,
    interval: Duration,
    drives: bool,
    selection_failed: bool,
) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "tui requires an interactive terminal"
    );
    let names = devices.iter().map(|device| device_name(&device.sg_path));
    let mut app = App::new(names, drives);
    if selection_failed {
        app.messages.push(Message::error(
            "Some requested SES devices could not be selected",
        ));
    }

    let previous = Arc::new(panic::take_hook());
    let hook = Arc::clone(&previous);
    panic::set_hook(Box::new(move |info| {
        let _ = restore_terminal();
        hook(info);
    }));

    let result = (|| {
        enable_raw_mode().context("enable terminal raw mode")?;
        execute!(io::stdout(), EnterAlternateScreen).context("enter alternate terminal screen")?;
        let mut terminal =
            Terminal::new(CrosstermBackend::new(io::stdout())).context("initialize terminal")?;
        let poller = Poller::start(devices, run_dir, interval, drives)?;
        run_loop(&mut terminal, &mut app, &poller)
    })();

    let restored = restore_terminal().context("restore terminal");
    panic::set_hook(Box::new(move |info| previous(info)));
    result.and(restored)
}

fn restore_terminal() -> io::Result<()> {
    let raw = disable_raw_mode();
    let screen = execute!(io::stdout(), LeaveAlternateScreen, Show);
    raw.and(screen)
}

fn run_loop(terminal: &mut DefaultTerminal, app: &mut App, poller: &Poller) -> Result<()> {
    let mut redraw = true;
    while !app.quit {
        for update in poller.updates.try_iter() {
            app.update(update);
            redraw = true;
        }
        if redraw {
            terminal
                .draw(|frame| ui::render(frame, app))
                .context("draw dashboard")?;
            redraw = false;
        }
        if event::poll(Duration::from_millis(100)).context("poll terminal input")? {
            match event::read().context("read terminal input")? {
                Event::Key(key) => {
                    app.key(key, |command| poller.send(command));
                    redraw = true;
                }
                Event::Resize(..) => redraw = true,
                _ => (),
            }
        }
    }
    Ok(())
}
