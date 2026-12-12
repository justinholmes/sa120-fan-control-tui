use super::app::{Command, DaemonMode, Message, Update};
use crate::discover::SesDev;
use crate::runstate::{self, RunDir};
use crate::ses::{self, ApplyOptions};
use crate::sg::{SES_TIMEOUT, Sg};
use crate::smart;
use anyhow::{Context, Result};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const DRIVE_INTERVAL: Duration = Duration::from_secs(30);

pub(super) struct Poller {
    commands: mpsc::SyncSender<Command>,
    pub updates: mpsc::Receiver<Update>,
    stop: Arc<AtomicBool>,
    _drive_lifetime: Option<mpsc::Sender<()>>,
}

impl Poller {
    pub fn start(
        devices: Vec<SesDev>,
        run_dir: PathBuf,
        interval: Duration,
        drives: bool,
    ) -> Result<Self> {
        let (commands, requests) = mpsc::sync_channel(1);
        let (send, updates) = mpsc::channel();
        let devices: Arc<[SesDev]> = devices.into();
        let stop = Arc::new(AtomicBool::new(false));
        let drive_lifetime = if drives {
            let (lifetime, done) = mpsc::channel();
            let (devices, send) = (Arc::clone(&devices), send.clone());
            // SMART can take a long time on a shelf full of disks. Keep SES and
            // manual controls independent of that schedule.
            thread::Builder::new()
                .name("sa120-smart".into())
                .spawn(move || {
                    loop {
                        let started = Instant::now();
                        if send
                            .send(Update::Drives(smart::read_drive_temperatures(&devices)))
                            .is_err()
                            || done.recv_timeout(DRIVE_INTERVAL.saturating_sub(started.elapsed()))
                                != Err(mpsc::RecvTimeoutError::Timeout)
                        {
                            break;
                        }
                    }
                })
                .context("start SMART poller")?;
            Some(lifetime)
        } else {
            None
        };

        let stopping = Arc::clone(&stop);
        thread::Builder::new()
            .name("sa120-ses".into())
            .spawn(move || {
                poll(&devices, &run_dir, interval, &requests, &send, &stopping);
            })
            .context("start SES poller")?;

        Ok(Self {
            commands,
            updates,
            stop,
            _drive_lifetime: drive_lifetime,
        })
    }

    pub fn send(&self, command: Command) -> Result<(), &'static str> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => "poller busy, try again after the pending request",
                mpsc::TrySendError::Disconnected(_) => "SES poller stopped",
            })
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        // Dropping the channels wakes idle workers. An outstanding SG_IO or
        // smartctl call must not delay terminal restoration.
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn poll(
    devices: &[SesDev],
    run_dir: &Path,
    interval: Duration,
    requests: &mpsc::Receiver<Command>,
    send: &mpsc::Sender<Update>,
    stop: &AtomicBool,
) {
    let mut last_poll: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let wait = last_poll.map_or(Duration::ZERO, |last| {
            interval.saturating_sub(last.elapsed())
        });
        let request = requests.recv_timeout(wait);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let refresh = request == Ok(Command::Refresh);
        let messages = match request {
            Ok(Command::Set { code, minutes }) => set_speed(devices, run_dir, code, minutes),
            Ok(Command::ClearOverride) => vec![clear_override(run_dir)],
            Ok(Command::Refresh) | Err(mpsc::RecvTimeoutError::Timeout) => {
                last_poll = Some(Instant::now());
                if !poll_status(devices, run_dir, send, stop) {
                    break;
                }
                if refresh {
                    vec![Message::info("Refresh complete")]
                } else {
                    continue;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if send.send(Update::Command(messages)).is_err() {
            break;
        }
        if !refresh {
            last_poll = None;
        }
    }
}

fn poll_status(
    devices: &[SesDev],
    run_dir: &Path,
    send: &mpsc::Sender<Update>,
    stop: &AtomicBool,
) -> bool {
    let (mode, error) = if runstate::daemon_running(run_dir) {
        match runstate::read_state(run_dir) {
            Ok(Some(state)) => (DaemonMode::Active(state.decision), None),
            Ok(None) => (DaemonMode::Waiting, None),
            Err(error) => (DaemonMode::Waiting, Some(format!("{error:#}"))),
        }
    } else {
        (DaemonMode::Off, None)
    };
    if send.send(Update::Daemon(mode, error)).is_err() {
        return false;
    }

    for (index, device) in devices.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let status = open(device).and_then(|mut sg| ses::read_all(&mut sg));
        if send
            .send(Update::Device(
                index,
                status.map_err(|error| format!("{error:#}")),
            ))
            .is_err()
        {
            return false;
        }
    }
    true
}

fn open(device: &SesDev) -> Result<Sg> {
    Sg::open_with_timeout(&device.sg_path, SES_TIMEOUT).context("open SES device")
}

pub(super) fn device_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn set_speed(devices: &[SesDev], run_dir: &Path, code: u8, minutes: u32) -> Vec<Message> {
    match RunDir::open(run_dir) {
        Ok(dir) => set_speed_locked(devices, &dir, code, minutes),
        Err(error) => vec![override_message(Err(error), "")],
    }
}

fn set_speed_locked(devices: &[SesDev], run_dir: &RunDir, code: u8, minutes: u32) -> Vec<Message> {
    // Keep the lock for the direct write if no daemon is running.
    let _lock = match run_dir.try_lock() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            return vec![override_message(
                run_dir.write_override(code, minutes),
                "override sent to daemon",
            )];
        }
        Err(error) => return vec![override_message(Err(error), "")],
    };
    devices
        .iter()
        .map(|device| {
            let name = device_name(&device.sg_path);
            match open(device)
                .and_then(|mut sg| ses::apply_speed(&mut sg, code, ApplyOptions::default()))
            {
                Ok(report) => {
                    let (codes, rpm): (Vec<_>, Vec<_>) = report
                        .fans
                        .iter()
                        .map(|fan| (fan.actual_code, fan.rpm))
                        .unzip();
                    Message::info(format!(
                        "set {code}: dev {name} fans now codes {codes:?} rpm {rpm:?}"
                    ))
                }
                Err(error) => Message::error(format!("set {code}: dev {name}: {error:#}")),
            }
        })
        .collect()
}

fn clear_override(run_dir: &Path) -> Message {
    if !runstate::daemon_running(run_dir) {
        return Message::info("daemon is off");
    }
    override_message(runstate::clear_override(run_dir), "override cleared")
}

fn override_message(result: Result<()>, success: &str) -> Message {
    match result {
        Ok(()) => Message::info(success),
        Err(error)
            if error.chain().any(|cause| {
                cause
                    .downcast_ref::<io::Error>()
                    .is_some_and(|io| io.kind() == io::ErrorKind::PermissionDenied)
            }) =>
        {
            Message::error("daemon override: permission denied (run as root)")
        }
        Err(error) => Message::error(format!("daemon override: {error:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_lock_routes_set_and_clear_through_runstate() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = RunDir::for_test(dir.path()).unwrap();
        let lock = run_dir.try_lock().unwrap().unwrap();
        let messages = set_speed_locked(&[], &run_dir, 4, 45);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text, "override sent to daemon");
        let now = runstate::unix_now();
        let request = run_dir.read_override(now).unwrap().unwrap();
        assert_eq!(request.code, 4);
        assert!((now + 44 * 60..=now + 45 * 60).contains(&request.expires_at_unix));
        run_dir.clear_override().unwrap();
        assert!(run_dir.read_override(now).unwrap().is_none());
        drop(lock);
        assert!(set_speed_locked(&[], &run_dir, 4, 45).is_empty());
    }

    #[test]
    fn override_permission_error_names_the_required_privilege() {
        let result = Err(io::Error::from_raw_os_error(libc::EACCES)).context("write override");
        let message = override_message(result, "override sent to daemon");
        assert!(message.error);
        assert_eq!(
            message.text,
            "daemon override: permission denied (run as root)"
        );
    }
}
