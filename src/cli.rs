use crate::daemon;
use crate::discover::{self, SesDev};
use crate::logging::log;
use crate::report::{DeviceStatus, StatusReport};
use crate::runstate::{self, DEFAULT_OVERRIDE_MINUTES, DEFAULT_RUN_DIR, RunDir};
use crate::ses::{self, ApplyOptions, ElementKind};
use crate::sg::Sg;
use crate::smart;
use crate::tui;
use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use std::fs;
use std::io::{self, Write};
use std::num::ParseIntError;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Directory for the daemon lock, state, and manual override.
    #[arg(long, global = true, default_value = DEFAULT_RUN_DIR)]
    run_dir: PathBuf,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Args)]
struct DeviceArgs {
    /// SCSI generic device path. Repeat to select multiple devices.
    #[arg(long, value_name = "/dev/sgN")]
    dev: Vec<PathBuf>,
    /// Allow non-SA120 SES devices selected with --dev.
    #[arg(long, requires = "dev")]
    any_ses: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// List selected SCSI Enclosure Services devices.
    List(DeviceArgs),
    /// Read a diagnostic page from the selected device or all SA120 devices.
    Dump {
        #[command(flatten)]
        selection: DeviceArgs,
        /// Diagnostic page code in decimal or 0x-prefixed hexadecimal.
        #[arg(value_parser = parse_page)]
        page: u8,
        /// Raw output file for one device or output directory for multiple devices.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
    /// Read enclosure health and sensor data.
    Status {
        #[command(flatten)]
        selection: DeviceArgs,
        /// Emit a JSON document.
        #[arg(long)]
        json: bool,
        /// Include SMART temperatures for drives behind the enclosure.
        #[arg(long)]
        drives: bool,
    },
    /// Request a fan speed on each selected enclosure.
    Set {
        #[command(flatten)]
        selection: DeviceArgs,
        /// Fan speed code 1–7, min (1), or max (7).
        #[arg(value_parser = parse_speed_code)]
        code: u8,
        /// Permit code 0.
        #[arg(long)]
        allow_stop: bool,
        /// Send directly even when the daemon holds the lock.
        #[arg(long)]
        force: bool,
        /// Wait up to this many seconds for the fans to report the requested code.
        #[arg(long, value_name = "SECS", default_value_t = 0)]
        wait: u64,
    },
    /// Display live enclosure status and control fan speed interactively.
    Tui {
        #[command(flatten)]
        selection: DeviceArgs,
        /// Seconds between enclosure polls.
        #[arg(long, value_name = "SECS", default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..))]
        interval: u64,
        /// Enable SMART temperatures for drives behind the enclosure.
        #[arg(long)]
        drives: bool,
    },
    /// Run automatic fan control.
    Daemon {
        /// Read configuration from this TOML file.
        #[arg(
            short = 'c',
            long,
            value_name = "FILE",
            default_value = "/etc/sa120-fan.toml"
        )]
        config: PathBuf,
    },
    /// Set or clear the daemon's temporary manual speed.
    Override {
        #[command(subcommand)]
        action: OverrideAction,
    },
}

#[derive(Subcommand)]
enum OverrideAction {
    /// Request a fan speed for a limited time.
    Set {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=7))]
        code: u8,
        #[arg(long, default_value_t = DEFAULT_OVERRIDE_MINUTES, value_parser = clap::value_parser!(u32).range(1..))]
        minutes: u32,
    },
    /// Remove the manual request.
    Clear,
}

pub fn run() -> ExitCode {
    match run_cli(Cli::parse()) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            log(format_args!("error: {error:#}"));
            ExitCode::FAILURE
        }
    }
}

fn run_cli(Cli { command, run_dir }: Cli) -> Result<u8> {
    let _set_lock = if let Commands::Set {
        code,
        allow_stop,
        force,
        ..
    } = command
    {
        validate_speed_code(code, allow_stop)?;
        let run_dir = RunDir::open(&run_dir)?;
        match route_set(&run_dir, code, force, &mut io::stdout().lock())? {
            SetRoute::Direct(lock) => lock,
            SetRoute::Override => return Ok(0),
        }
    } else {
        None
    };
    let selection = match &command {
        Commands::Daemon { config } => {
            daemon::run(config, &run_dir)?;
            return Ok(0);
        }
        Commands::Override { action } => {
            match *action {
                OverrideAction::Set { code, minutes } => {
                    runstate::write_override(&run_dir, code, minutes)?
                }
                OverrideAction::Clear => runstate::clear_override(&run_dir)?,
            }
            return Ok(0);
        }
        Commands::Set { selection, .. }
        | Commands::List(selection)
        | Commands::Dump { selection, .. }
        | Commands::Status { selection, .. }
        | Commands::Tui { selection, .. } => selection,
    };
    let multiple_requested = selection.dev.len() > 1;
    let (devices, selection_failed) =
        discover::select(discover::discover()?, &selection.dev, selection.any_ses)?;
    if devices.is_empty() {
        return Ok(1);
    }
    if let Commands::Tui {
        interval, drives, ..
    } = command
    {
        tui::run(
            devices,
            run_dir,
            Duration::from_secs(interval),
            drives,
            selection_failed,
        )?;
        return Ok(u8::from(selection_failed));
    }
    let mut out = io::stdout().lock();
    match command {
        Commands::List(_) => list(&devices, &mut out)?,
        Commands::Dump {
            page, out: file, ..
        } => {
            let multiple = devices.len() > 1 || (multiple_requested && selection_failed);
            dump(page, &devices, file.as_deref(), multiple, &mut out)?;
        }
        Commands::Status { json, drives, .. } => {
            return status(&devices, json, drives, selection_failed, &mut out);
        }
        Commands::Set {
            code,
            allow_stop,
            wait,
            ..
        } => {
            let failed = set(
                &devices,
                code,
                allow_stop,
                Duration::from_secs(wait),
                &mut out,
            )?;
            return Ok(u8::from(selection_failed || failed));
        }
        Commands::Tui { .. } | Commands::Daemon { .. } | Commands::Override { .. } => {
            unreachable!()
        }
    }
    Ok(u8::from(selection_failed))
}

fn list(devices: &[SesDev], out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        "{:<12} {:<12} {:<8} {:<16} {:<4} SA120",
        "DEVICE", "HCTL", "VENDOR", "MODEL", "REV"
    )?;
    for device in devices {
        writeln!(
            out,
            "{:<12} {:<12} {:<8} {:<16} {:<4} {}",
            device.sg_path.display(),
            device.hctl,
            device.vendor,
            device.model,
            device.rev,
            if device.is_sa120() { "yes" } else { "-" },
        )?;
    }
    Ok(())
}

fn parse_page(value: &str) -> Result<u8, ParseIntError> {
    if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        u8::from_str_radix(hex, 16)
    } else {
        value.parse()
    }
}

fn dump(
    page: u8,
    devices: &[SesDev],
    out: Option<&Path>,
    multiple: bool,
    stdout: &mut impl Write,
) -> Result<()> {
    if let Some(dir) = out.filter(|_| multiple) {
        fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    }

    for device in devices {
        let dev = &device.sg_path;
        let sg = open_device(device)?;
        let data = sg
            .recv_diag(page)
            .with_context(|| format!("read page {page:#04x} from {}", dev.display()))?;

        if let Some(out) = out {
            let path = if multiple {
                let sg_name = dev.file_name().context("missing SCSI device name")?;
                out.join(format!("{}-page{page:02X}.bin", sg_name.to_string_lossy()))
            } else {
                out.to_owned()
            };
            fs::write(&path, data).with_context(|| format!("write {}", path.display()))?;
        } else {
            if multiple {
                writeln!(stdout, "{} page {page:#04x}", dev.display())?;
            }
            for (row, bytes) in data.chunks(16).enumerate() {
                write!(stdout, "{:04x}", row * 16)?;
                for byte in bytes {
                    write!(stdout, " {byte:02x}")?;
                }
                writeln!(stdout)?;
            }
        }
    }
    Ok(())
}

fn open_device(device: &SesDev) -> Result<Sg> {
    Sg::open(&device.sg_path).with_context(|| format!("open {}", device.sg_path.display()))
}

fn status(
    devices: &[SesDev],
    json: bool,
    drives: bool,
    mut failed: bool,
    out: &mut impl Write,
) -> Result<u8> {
    let mut statuses = Vec::new();
    for dev in devices {
        match open_device(dev).and_then(|mut sg| ses::read_all(&mut sg)) {
            Ok(status) => statuses.push((dev, status)),
            Err(error) => {
                log(format_args!("error: {}: {error:#}", dev.sg_path.display()));
                failed = true;
            }
        }
    }
    let drive_report = if drives {
        smart::read_drive_temperatures(devices)
    } else {
        smart::DriveReport::default()
    };
    for warning in drive_report.warnings {
        log(format_args!("warning: {warning}"));
    }
    let report = StatusReport {
        devices: statuses
            .iter()
            .map(|(dev, status)| DeviceStatus::new(dev, status))
            .collect(),
        drives: drive_report.drives,
    };
    if json {
        serde_json::to_writer_pretty(&mut *out, &report)?;
        writeln!(out)?;
    } else {
        report.write_human(out, drives)?;
    }
    Ok(report.exit_code(failed))
}

fn parse_speed_code(value: &str) -> Result<u8, &'static str> {
    match value.as_bytes() {
        b"min" => Ok(1),
        b"max" => Ok(7),
        [digit @ b'0'..=b'7'] => Ok(digit - b'0'),
        _ => Err("expected 1–7, min, max, or 0 with --allow-stop"),
    }
}

fn validate_speed_code(code: u8, allow_stop: bool) -> Result<()> {
    ensure!(
        code != 0 || allow_stop,
        "fan speed code 0 requires --allow-stop"
    );
    Ok(())
}

enum SetRoute {
    Direct(Option<fs::File>),
    Override,
}

fn route_set(run_dir: &RunDir, code: u8, force: bool, out: &mut impl Write) -> Result<SetRoute> {
    let lock = run_dir.try_lock()?;
    if lock.is_some() || force {
        return Ok(SetRoute::Direct(lock));
    }
    run_dir.write_override(code, DEFAULT_OVERRIDE_MINUTES)?;
    writeln!(
        out,
        "Daemon lock is held. Wrote an override for fan code {code} for {DEFAULT_OVERRIDE_MINUTES} minutes."
    )?;
    Ok(SetRoute::Override)
}

struct SpeedReadback<'a> {
    dev: &'a SesDev,
    sg: Sg,
    fans: Vec<(u8, u32)>,
    failed: bool,
}

impl SpeedReadback<'_> {
    fn settled(&self, code: u8) -> bool {
        self.fans
            .iter()
            .all(|&(actual_code, _)| actual_code == code)
    }

    fn refresh(&mut self) -> Result<()> {
        let status = ses::read_all(&mut self.sg)?;
        self.fans = status
            .fans()
            .filter_map(|fan| match fan.kind {
                ElementKind::Cooling {
                    actual_code, rpm, ..
                } => Some((actual_code, rpm)),
                _ => None,
            })
            .collect();
        Ok(())
    }
}

fn set(
    devices: &[SesDev],
    code: u8,
    allow_stop: bool,
    wait: Duration,
    out: &mut impl Write,
) -> Result<bool> {
    let mut failed = false;
    let mut readbacks = Vec::new();
    for dev in devices {
        let apply = || {
            let mut sg = open_device(dev)?;
            let report = ses::apply_speed(
                &mut sg,
                code,
                ApplyOptions {
                    allow_stop,
                    ..ApplyOptions::default()
                },
            )?;
            let fans = report
                .fans
                .iter()
                .map(|fan| (fan.actual_code, fan.rpm))
                .collect();
            Ok::<_, anyhow::Error>(SpeedReadback {
                dev,
                sg,
                fans,
                failed: false,
            })
        };
        match apply() {
            Ok(readback) => readbacks.push(readback),
            Err(error) => {
                log(format_args!("error: {}: {error:#}", dev.sg_path.display()));
                failed = true;
            }
        }
    }
    if readbacks.is_empty() {
        return Ok(failed);
    }

    writeln!(
        out,
        "Requested speed code {code}. Fans can take a few seconds to settle."
    )?;
    out.flush()?;
    let started = Instant::now();
    while started.elapsed() < wait && readbacks.iter().any(|r| !r.failed && !r.settled(code)) {
        thread::sleep(Duration::from_secs(1).min(wait.saturating_sub(started.elapsed())));
        for readback in readbacks.iter_mut().filter(|r| !r.failed) {
            if let Err(error) = readback.refresh() {
                log(format_args!(
                    "error: {}: poll fan speeds: {error:#}",
                    readback.dev.sg_path.display()
                ));
                readback.failed = true;
                failed = true;
            }
        }
    }

    for readback in readbacks {
        let path = readback.dev.sg_path.display();
        writeln!(out, "{path}")?;
        for (index, (actual_code, rpm)) in readback.fans.iter().enumerate() {
            writeln!(out, "  Fan {}  code {actual_code}  {rpm} RPM", index + 1)?;
        }
        if !wait.is_zero() && !readback.failed && !readback.settled(code) {
            log(format_args!(
                "error: {path}: timed out waiting for speed code {code}"
            ));
            failed = true;
        }
    }
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fan_speed_and_checks_stop_opt_in() {
        for (input, expected) in [
            ("0", 0),
            ("1", 1),
            ("2", 2),
            ("3", 3),
            ("4", 4),
            ("5", 5),
            ("6", 6),
            ("7", 7),
            ("min", 1),
            ("max", 7),
        ] {
            assert_eq!(parse_speed_code(input), Ok(expected));
            assert_eq!(validate_speed_code(expected, false).is_ok(), expected != 0);
            assert!(validate_speed_code(expected, true).is_ok());
        }
        for invalid in ["", "-1", "8", "30", "0x2", "minimum"] {
            assert!(parse_speed_code(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn any_ses_requires_explicit_devices() {
        assert!(Cli::try_parse_from(["sa120-fan", "status", "--any-ses"]).is_err());
        let cli = Cli::try_parse_from([
            "sa120-fan",
            "set",
            "max",
            "--wait",
            "3",
            "--any-ses",
            "--dev",
            "/dev/sg3",
            "--dev",
            "/dev/sg0",
        ])
        .unwrap();
        let Commands::Set {
            selection,
            code,
            wait,
            allow_stop,
            ..
        } = cli.command
        else {
            panic!("expected Set command");
        };
        assert!(selection.any_ses);
        assert_eq!(
            selection.dev,
            [PathBuf::from("/dev/sg3"), PathBuf::from("/dev/sg0")]
        );
        assert_eq!((code, wait, allow_stop), (7, 3, false));
    }

    #[test]
    fn selects_both_sa120_devices_by_default_and_honors_overrides() {
        let discovered = || {
            [
                ("/dev/sg2", "ThinkServerSA120"),
                ("/dev/sg3", "ThinkServerSA120"),
                ("/dev/sg4", "Other"),
            ]
            .into_iter()
            .map(|(path, model)| SesDev {
                sg_path: path.into(),
                hctl: String::new(),
                vendor: "LENOVO".into(),
                model: model.into(),
                rev: String::new(),
            })
            .collect()
        };
        let select = |paths: &[&str], any_ses| {
            let args = DeviceArgs {
                dev: paths.iter().map(PathBuf::from).collect(),
                any_ses,
            };
            let (devices, failed) =
                discover::select(discovered(), &args.dev, args.any_ses).unwrap();
            (
                devices
                    .into_iter()
                    .map(|dev| dev.sg_path)
                    .collect::<Vec<_>>(),
                failed,
            )
        };
        assert_eq!(
            select(&[], false),
            (vec!["/dev/sg2".into(), "/dev/sg3".into()], false)
        );
        assert_eq!(
            select(&["/dev/sg4", "/dev/sg3"], false),
            (vec!["/dev/sg3".into()], true)
        );
        assert_eq!(
            select(&["/dev/sg4"], true),
            (vec!["/dev/sg4".into()], false)
        );
    }

    #[test]
    fn set_routes_through_a_held_lock_and_force_parses() {
        let cli = Cli::try_parse_from(["sa120-fan", "set", "max", "--force"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Set {
                code: 7,
                force: true,
                ..
            }
        ));
        let temp = tempfile::tempdir().unwrap();
        let run_dir = runstate::RunDir::for_test(temp.path()).unwrap();
        let mut out = Vec::new();
        let guard = match route_set(&run_dir, 5, false, &mut out).unwrap() {
            SetRoute::Direct(Some(lock)) => lock,
            _ => panic!("an unlocked set must hold the exclusive lock"),
        };
        assert!(run_dir.try_lock().unwrap().is_none());
        assert!(matches!(
            route_set(&run_dir, 5, false, &mut out).unwrap(),
            SetRoute::Override
        ));
        assert!(
            String::from_utf8(out.clone())
                .unwrap()
                .contains("30 minutes")
        );
        assert_eq!(
            run_dir
                .read_override(runstate::unix_now())
                .unwrap()
                .unwrap()
                .code,
            5
        );
        assert!(matches!(
            route_set(&run_dir, 7, true, &mut out).unwrap(),
            SetRoute::Direct(None)
        ));
        drop(guard);
        assert!(run_dir.try_lock().unwrap().is_some());
    }
}
