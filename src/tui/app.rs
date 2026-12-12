use crate::curve::Decision;
use crate::report::ThermalStatus;
use crate::runstate::DEFAULT_OVERRIDE_MINUTES;
use crate::ses::Status;
use crate::smart::DriveReport;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

const OVERRIDE_STEP: u32 = 15;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Command {
    Refresh,
    Set { code: u8, minutes: u32 },
    ClearOverride,
}

#[derive(Default)]
pub(super) enum DaemonMode {
    #[default]
    Checking,
    Off,
    Waiting,
    Active(Decision),
}

pub(super) struct Message {
    pub text: String,
    pub error: bool,
}

impl Message {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            error: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            error: true,
        }
    }
}

pub(super) enum Update {
    Device(usize, Result<Status, String>),
    Daemon(DaemonMode, Option<String>),
    Drives(DriveReport),
    Command(Vec<Message>),
}

pub(super) struct DeviceReading {
    pub status: Status,
    pub thermal: ThermalStatus,
}

pub(super) struct DeviceView {
    pub name: String,
    pub reading: Option<DeviceReading>,
    pub error: Option<String>,
}

pub(super) struct App {
    pub devices: Vec<DeviceView>,
    pub selected: usize,
    pub daemon: DaemonMode,
    pub daemon_error: Option<String>,
    pub messages: Vec<Message>,
    pub max_rpm: u32,
    pub drives: Option<DriveReport>,
    pub show_drives: bool,
    drives_enabled: bool,
    pub override_minutes: u32,
    pub quit: bool,
}

impl App {
    pub fn new(names: impl IntoIterator<Item = String>, drives: bool) -> Self {
        let devices = names
            .into_iter()
            .map(|name| DeviceView {
                name,
                reading: None,
                error: None,
            })
            .collect();
        Self {
            devices,
            selected: 0,
            daemon: DaemonMode::default(),
            daemon_error: None,
            messages: Vec::new(),
            max_rpm: 1,
            drives: None,
            show_drives: drives,
            drives_enabled: drives,
            override_minutes: DEFAULT_OVERRIDE_MINUTES,
            quit: false,
        }
    }

    pub fn update(&mut self, update: Update) {
        match update {
            Update::Device(index, result) => {
                let device = &mut self.devices[index];
                device.error = match result {
                    Ok(status) => {
                        let thermal = ThermalStatus::new(&status);
                        for fan in &thermal.fans {
                            self.max_rpm = self.max_rpm.max(fan.rpm);
                        }
                        device.reading = Some(DeviceReading { status, thermal });
                        None
                    }
                    Err(error) => Some(error),
                };
            }
            Update::Daemon(mode, error) => {
                self.daemon = mode;
                self.daemon_error = error;
            }
            Update::Drives(report) => self.drives = Some(report),
            Update::Command(messages) => self.messages = messages,
        }
    }

    pub fn key(
        &mut self,
        key: KeyEvent,
        mut send: impl FnMut(Command) -> Result<(), &'static str>,
    ) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.code == KeyCode::Char('c') && key.modifiers == KeyModifiers::CONTROL {
            self.quit = true;
            return;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return;
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Right | KeyCode::Down | KeyCode::Tab if self.devices.len() > 1 => {
                self.selected = (self.selected + 1) % self.devices.len();
            }
            KeyCode::Left | KeyCode::Up | KeyCode::BackTab if self.devices.len() > 1 => {
                self.selected = (self.selected + self.devices.len() - 1) % self.devices.len();
            }
            KeyCode::Char('d') if self.drives_enabled => self.show_drives = !self.show_drives,
            KeyCode::Char('d') => {
                self.messages = vec![Message::info(
                    "Start with --drives to show drive temperatures",
                )];
            }
            KeyCode::Char('+') => {
                self.override_minutes = self.override_minutes.saturating_add(OVERRIDE_STEP)
            }
            KeyCode::Char('-') => {
                self.override_minutes = self
                    .override_minutes
                    .saturating_sub(OVERRIDE_STEP)
                    .max(OVERRIDE_STEP)
            }
            KeyCode::Char('r') => self.send(Command::Refresh, &mut send),
            KeyCode::Char('c') => self.send(Command::ClearOverride, &mut send),
            KeyCode::Char(key @ ('1'..='7' | 'm' | 'n')) => {
                let code = match key {
                    'm' => 7,
                    'n' => 1,
                    digit => digit as u8 - b'0',
                };
                self.send(
                    Command::Set {
                        code,
                        minutes: self.override_minutes,
                    },
                    &mut send,
                );
            }
            _ => (),
        }
    }

    fn send(&mut self, command: Command, send: impl FnOnce(Command) -> Result<(), &'static str>) {
        self.messages = vec![match send(command) {
            Ok(()) => Message::info(match command {
                Command::Refresh => "Refreshing enclosure status…",
                Command::Set { .. } => "Sending speed request…",
                Command::ClearOverride => "Clearing daemon override…",
            }),
            Err(error) => Message::error(error),
        }];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_send_commands_with_the_current_duration() {
        let mut app = App::new(["sg2".into()], false);
        let mut commands = Vec::new();
        let mut press = |key| {
            app.key(KeyEvent::from(key), |command| {
                commands.push(command);
                Ok(())
            })
        };

        for digit in '1'..='7' {
            press(KeyCode::Char(digit));
        }
        for key in ['0', '8', '+', 'm', '-', '-', '-', 'n', 'c', 'r'] {
            press(KeyCode::Char(key));
        }
        let mut expected: Vec<_> = (1..=7)
            .map(|code| Command::Set { code, minutes: 30 })
            .collect();
        expected.extend([
            Command::Set {
                code: 7,
                minutes: 45,
            },
            Command::Set {
                code: 1,
                minutes: 15,
            },
            Command::ClearOverride,
            Command::Refresh,
        ]);
        assert_eq!(commands, expected);
    }

    #[test]
    fn navigation_drives_and_quit_need_no_worker() {
        let mut app = App::new(["sg2".into(), "sg3".into()], true);
        let press =
            |app: &mut App, key| app.key(KeyEvent::from(key), |_| panic!("unexpected command"));
        for (key, selected) in [
            (KeyCode::Left, 1),
            (KeyCode::Tab, 0),
            (KeyCode::Right, 1),
            (KeyCode::Up, 0),
            (KeyCode::Down, 1),
        ] {
            press(&mut app, key);
            assert_eq!(app.selected, selected);
        }
        press(&mut app, KeyCode::Char('d'));
        assert!(!app.show_drives);
        press(&mut app, KeyCode::Char('d'));
        assert!(app.show_drives);
        for key in [KeyCode::Esc, KeyCode::Char('q')] {
            app.quit = false;
            press(&mut app, key);
            assert!(app.quit);
        }

        let mut disabled = App::new(["sg2".into()], false);
        press(&mut disabled, KeyCode::Char('d'));
        press(&mut disabled, KeyCode::Left);
        assert!(!disabled.show_drives);
        assert_eq!(disabled.selected, 0);
    }

    #[test]
    fn command_errors_remain_in_the_app() {
        let mut app = App::new(["sg2".into()], false);
        app.key(KeyEvent::from(KeyCode::Char('4')), |_| Err("poller busy"));
        assert!(app.messages[0].error);
        assert_eq!(app.messages[0].text, "poller busy");
        assert!(!app.quit);
    }
}
