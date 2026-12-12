//! Optional drive temperatures for disks attached to selected SA120 enclosures.

use crate::discover::SesDev;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const SMARTCTL_TIMEOUT: Duration = Duration::from_secs(10);
const WAIT_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct DriveTemperature {
    pub dev: PathBuf,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub temp_c: i16,
}

#[derive(Default)]
pub struct DriveReport {
    pub drives: Vec<DriveTemperature>,
    pub warnings: Vec<String>,
}

#[derive(Default)]
pub(crate) struct DriveCollection {
    pub report: DriveReport,
    failed: BTreeSet<PathBuf>,
    standby: BTreeSet<PathBuf>,
    incomplete: bool,
}

pub fn read_drive_temperatures(devices: &[SesDev]) -> DriveReport {
    collect_drive_temperatures(devices).report
}

fn collect_drive_temperatures(devices: &[SesDev]) -> DriveCollection {
    read_drive_temperatures_in(Path::new("/sys/class"), devices, |args| {
        let mut command = Command::new("smartctl");
        command.args(args);
        output_with_timeout(command, SMARTCTL_TIMEOUT)
    })
}

fn output_with_timeout(mut command: Command, timeout: Duration) -> io::Result<Output> {
    // A file lets the child write without blocking on a full pipe.
    let mut stdout = tempfile::tempfile()?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let started = Instant::now();
    let status = loop {
        let remaining = timeout.saturating_sub(started.elapsed());
        let error = match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if !remaining.is_zero() => {
                thread::sleep(remaining.min(WAIT_INTERVAL));
                continue;
            }
            Ok(None) => io::Error::new(io::ErrorKind::TimedOut, "smartctl timed out"),
            Err(error) => error,
        };
        let _ = child.kill();
        child.wait()?;
        return Err(error);
    };
    stdout.rewind()?;
    let mut data = Vec::new();
    stdout.read_to_end(&mut data)?;
    Ok(Output {
        status,
        stdout: data,
        stderr: Vec::new(),
    })
}

pub(crate) fn collection_period(interval_secs: u64) -> Duration {
    Duration::from_secs(interval_secs.max(30))
}

pub(crate) struct DriveSample {
    collected_at: Instant,
    pub report: DriveReport,
    degraded: bool,
}

impl DriveSample {
    pub(crate) fn new(
        collected_at: Instant,
        collection: DriveCollection,
        readable: &mut BTreeSet<PathBuf>,
    ) -> Self {
        let DriveCollection {
            report,
            failed,
            standby,
            incomplete,
        } = collection;
        readable.extend(report.drives.iter().map(|drive| drive.dev.clone()));
        let degraded = failed.iter().any(|dev| readable.contains(dev))
            || (incomplete
                && readable.iter().any(|dev| {
                    !standby.contains(dev) && !report.drives.iter().any(|drive| &drive.dev == dev)
                }));
        Self {
            collected_at,
            report,
            degraded,
        }
    }

    pub(crate) fn is_degraded(&self, now: Instant, period: Duration) -> bool {
        self.degraded || now.saturating_duration_since(self.collected_at) > period.saturating_mul(3)
    }
}

type Collection = (Vec<SesDev>, Duration);

pub(crate) struct Poller {
    settings: Option<Collection>,
    changes: mpsc::Sender<Option<Collection>>,
    latest: Arc<Mutex<Option<Arc<DriveSample>>>>,
}

impl Poller {
    pub(crate) fn start(devices: Vec<SesDev>, period: Duration) -> io::Result<Self> {
        Self::start_with(devices, period, collect_drive_temperatures)
    }

    fn start_with(
        devices: Vec<SesDev>,
        period: Duration,
        collect: impl Fn(&[SesDev]) -> DriveCollection + Send + 'static,
    ) -> io::Result<Self> {
        let settings = Some((devices, period));
        let (changes, requests) = mpsc::channel();
        let latest = Arc::new(Mutex::new(None));
        let shared = Arc::clone(&latest);
        let mut next = settings.clone();
        thread::Builder::new()
            .name("sa120-smart".into())
            .spawn(move || {
                let mut readable = BTreeSet::new();
                let mut started = None;
                loop {
                    if let Some((devices, period)) = &next {
                        let wait = started.map_or(Duration::ZERO, |last: Instant| {
                            period.saturating_sub(last.elapsed())
                        });
                        match requests.recv_timeout(wait) {
                            Ok(settings) => next = settings,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                let now = Instant::now();
                                started = Some(now);
                                let sample = DriveSample::new(now, collect(devices), &mut readable);
                                if let Ok(mut cache) = shared.lock() {
                                    *cache = Some(Arc::new(sample));
                                }
                            }
                        }
                    } else {
                        let Ok(settings) = requests.recv() else { break };
                        started = None;
                        next = settings;
                    }
                }
            })?;
        Ok(Self {
            settings,
            changes,
            latest,
        })
    }

    pub(crate) fn configure(
        &mut self,
        devices: &[SesDev],
        period: Option<Duration>,
    ) -> io::Result<()> {
        if self
            .settings
            .as_ref()
            .map(|(current, period)| (current.as_slice(), *period))
            != period.map(|period| (devices, period))
        {
            let settings = period.map(|period| (devices.to_vec(), period));
            self.changes
                .send(settings.clone())
                .map_err(|_| io::Error::other("SMART poller stopped"))?;
            self.settings = settings;
        }
        Ok(())
    }

    pub(crate) fn latest(&self) -> Option<Arc<DriveSample>> {
        self.latest.lock().ok()?.clone()
    }
}

fn read_drive_temperatures_in(
    sys_class: &Path,
    devices: &[SesDev],
    mut run: impl FnMut(&[&OsStr]) -> io::Result<Output>,
) -> DriveCollection {
    let mut collection = DriveCollection::default();
    let mut mappings = Vec::new();
    for dev in devices.iter().filter(|dev| dev.is_sa120()) {
        match DriveMapping::for_enclosure(sys_class, dev) {
            Ok(mapping) => mappings.push(mapping),
            Err(error) => {
                collection.incomplete = true;
                collection
                    .report
                    .warnings
                    .push(format!("{}: {error:#}", dev.sg_path.display()));
            }
        }
    }
    if mappings.is_empty() {
        return collection;
    }

    let disks = match find_disks(sys_class, &mappings) {
        Ok(disks) => disks,
        Err(error) => {
            collection.report.warnings.push(format!("{error:#}"));
            collection.incomplete = true;
            return collection;
        }
    };
    for (dev, scsi_path) in disks {
        let Some(kind) = smart_device_type(sys_class, &scsi_path) else {
            collection.report.warnings.push(format!(
                "{}: cannot determine SMART device type from sysfs",
                dev.display()
            ));
            collection.failed.insert(dev);
            continue;
        };
        let output = match run(&[
            OsStr::new("-j"),
            OsStr::new("-i"),
            OsStr::new("-A"),
            OsStr::new("-n"),
            OsStr::new("standby"),
            OsStr::new("-d"),
            OsStr::new(kind),
            dev.as_os_str(),
        ]) {
            Ok(output) => output,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                collection.report.warnings.push(
                    "smartctl is missing. Install smartmontools to report drive temperatures."
                        .into(),
                );
                collection.incomplete = true;
                break;
            }
            Err(error) => {
                collection
                    .report
                    .warnings
                    .push(format!("run smartctl for {}: {error}", dev.display()));
                collection.failed.insert(dev);
                continue;
            }
        };
        match parse_temperature(&dev, &output) {
            Ok(Some(drive)) => collection.report.drives.push(drive),
            Ok(None) => {
                collection.standby.insert(dev);
            }
            Err(error) => {
                collection
                    .report
                    .warnings
                    .push(format!("smartctl for {}: {error:#}", dev.display()));
                collection.failed.insert(dev);
            }
        }
    }
    collection
}

enum DriveMapping {
    Slots(BTreeSet<PathBuf>),
    SasBranch {
        branch: PathBuf,
        host_channel: String,
    },
}

impl DriveMapping {
    fn for_enclosure(sys_class: &Path, dev: &SesDev) -> Result<Self> {
        // Linux SES registers the enclosure under the SCSI device's H:C:T:L.
        let enclosure = sys_class.join("enclosure").join(&dev.hctl);
        let mut slots = BTreeSet::new();
        match fs::read_dir(&enclosure) {
            Ok(entries) => {
                for entry in entries {
                    let entry =
                        entry.with_context(|| format!("read entry in {}", enclosure.display()))?;
                    if let Ok(slot) = entry.path().join("device").canonicalize() {
                        slots.insert(slot);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => {
                return Err(error).with_context(|| format!("read {}", enclosure.display()));
            }
        }
        if !slots.is_empty() {
            return Ok(Self::Slots(slots));
        }

        let sg_name = dev
            .sg_path
            .file_name()
            .context("missing SCSI generic device name")?;
        let link = sys_class.join("scsi_generic").join(sg_name).join("device");
        let scsi = link
            .canonicalize()
            .with_context(|| format!("resolve {}", link.display()))?;
        let branch =
            sas_branch(&scsi).with_context(|| format!("no SAS branch for {}", scsi.display()))?;
        let host_channel = host_channel(&dev.hctl).context("invalid SCSI device address")?;
        Ok(Self::SasBranch {
            branch: branch.to_owned(),
            host_channel: host_channel.to_owned(),
        })
    }

    fn contains(&self, scsi_path: &Path) -> bool {
        match self {
            Self::Slots(slots) => slots.contains(scsi_path),
            Self::SasBranch {
                branch,
                host_channel: prefix,
            } => {
                sas_branch(scsi_path) == Some(branch.as_path())
                    && scsi_path
                        .file_name()
                        .and_then(OsStr::to_str)
                        .and_then(host_channel)
                        == Some(prefix.as_str())
            }
        }
    }
}

fn find_disks(sys_class: &Path, mappings: &[DriveMapping]) -> Result<Vec<(PathBuf, PathBuf)>> {
    let class = sys_class.join("block");
    let entries = fs::read_dir(&class).with_context(|| format!("read {}", class.display()))?;
    let mut disks = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("read entry in {}", class.display()))?;
        let name = entry.file_name();
        // Whole SCSI disks are sd[a-z]+. The block class also contains partitions.
        let is_disk = name
            .to_str()
            .and_then(|name| name.strip_prefix("sd"))
            .is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_lowercase())
            });
        if is_disk
            && let Ok(scsi) = entry.path().join("device").canonicalize()
            && mappings.iter().any(|mapping| mapping.contains(&scsi))
        {
            disks.push((Path::new("/dev").join(name), scsi));
        }
    }
    disks.sort();
    Ok(disks)
}

fn host_channel(hctl: &str) -> Option<&str> {
    let (host_target, _) = hctl.rsplit_once(':')?;
    let (host_channel, _) = host_target.rsplit_once(':')?;
    Some(host_channel)
}

fn sas_branch(scsi_path: &Path) -> Option<&Path> {
    // The nearest expander separates shelves on the same host and channel.
    ["expander-", "port-", "host"]
        .into_iter()
        .find_map(|prefix| {
            scsi_path.ancestors().find(|part| {
                part.file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| name.starts_with(prefix))
            })
        })
}

fn smart_device_type(sys_class: &Path, scsi_path: &Path) -> Option<&'static str> {
    // Supply a type so smartctl does not autodetect the protocol before checking
    // standby. For SATA on a SAS HBA, use SCSI-to-ATA pass-through.
    let end_device = scsi_path
        .iter()
        .rev()
        .find(|part| part.as_encoded_bytes().starts_with(b"end_device-"));
    if let Some(protocols) = end_device.and_then(|name| {
        fs::read_to_string(
            sys_class
                .join("sas_device")
                .join(name)
                .join("target_port_protocols"),
        )
        .ok()
    }) {
        for protocol in protocols.split(|ch: char| ch.is_ascii_whitespace() || ch == ',') {
            match protocol {
                "sata" | "stp" => return Some("sat"),
                "ssp" => return Some("scsi"),
                _ => (),
            }
        }
    }
    let vendor = fs::read_to_string(scsi_path.join("vendor")).ok()?;
    Some(if vendor.trim() == "ATA" {
        "sat"
    } else {
        "scsi"
    })
}

#[derive(Deserialize)]
struct SmartData {
    model_name: Option<String>,
    scsi_model_name: Option<String>,
    #[serde(alias = "product")]
    scsi_product: Option<String>,
    serial_number: Option<String>,
    temperature: Option<Temperature>,
    #[serde(default)]
    smartctl: SmartMetadata,
}

#[derive(Default, Deserialize)]
struct SmartMetadata {
    #[serde(default)]
    messages: Vec<SmartMessage>,
}

#[derive(Deserialize)]
struct SmartMessage {
    string: String,
}

#[derive(Deserialize)]
struct Temperature {
    current: Option<i16>,
}

fn parse_temperature(dev: &Path, output: &Output) -> Result<Option<DriveTemperature>> {
    let code = output
        .status
        .code()
        .with_context(|| format!("terminated with {}", output.status))?;
    let data: SmartData = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("invalid JSON from smartctl (exit status {code})"))?;
    if code & 2 != 0
        && data.smartctl.messages.iter().any(|message| {
            let message = message.string.to_ascii_lowercase();
            message.contains("mode, exit")
                && ["standby", "sleep", "low power"]
                    .iter()
                    .any(|mode| message.contains(mode))
        })
    {
        return Ok(None);
    }

    let temp_c = data.temperature.and_then(|temp| temp.current);
    // Higher bits can report SMART health issues alongside a valid temperature.
    ensure!(
        code & 3 == 0,
        "exit status {code}{}",
        data.smartctl
            .messages
            .first()
            .map_or(String::new(), |message| format!(" ({})", message.string))
    );
    let temp_c = temp_c.with_context(|| format!("no current temperature (exit status {code})"))?;
    Ok(Some(DriveTemperature {
        dev: dev.to_owned(),
        model: data
            .model_name
            .or(data.scsi_model_name)
            .or(data.scsi_product),
        serial: data.serial_number,
        temp_c,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;
    use std::time::{SystemTime, UNIX_EPOCH};

    const SATA: &str = r#"{
        "json_format_version": [1, 0],
        "smartctl": {"version": [7, 4], "exit_status": 0},
        "device": {"name": "/dev/sda", "type": "sat", "protocol": "ATA"},
        "model_name": "WDC WD80EFZZ-68BTXN0",
        "serial_number": "WD-TEST001",
        "temperature": {"current": 35}
    }"#;

    const SAS: &str = r#"{
        "json_format_version": [1, 0],
        "smartctl": {"version": [7, 4], "exit_status": 0},
        "device": {"name": "/dev/sdb", "type": "scsi", "protocol": "SCSI"},
        "scsi_vendor": "SEAGATE",
        "scsi_product": "ST8000NM0075",
        "scsi_model_name": "SEAGATE ST8000NM0075",
        "serial_number": "ZA1TEST2",
        "temperature": {"current": 31, "drive_trip": 60}
    }"#;

    fn output(code: i32, json: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: json.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn parses_sata_and_sas_temperatures() {
        for (path, sample, model, serial, temp_c, code) in [
            (
                "/dev/sda",
                SATA,
                "WDC WD80EFZZ-68BTXN0",
                "WD-TEST001",
                35,
                0,
            ),
            ("/dev/sdb", SAS, "SEAGATE ST8000NM0075", "ZA1TEST2", 31, 8),
        ] {
            assert_eq!(
                parse_temperature(Path::new(path), &output(code, sample)).unwrap(),
                Some(DriveTemperature {
                    dev: path.into(),
                    model: Some(model.into()),
                    serial: Some(serial.into()),
                    temp_c
                })
            );
        }
    }

    #[test]
    fn skips_standby_but_reports_other_bit_one_errors() {
        let dev = Path::new("/dev/sda");
        for mode in ["STANDBY", "STANDBY BY TIMER", "SLEEP", "LOW POWER"] {
            let json = format!(
                r#"{{"smartctl":{{"messages":[{{"string":"Device is in {mode} mode, exit(2)"}}]}}}}"#
            );
            assert!(parse_temperature(dev, &output(2, &json)).unwrap().is_none());
        }
        let error = r#"{"smartctl":{"messages":[{"string":"Permission denied"}]}}"#;
        assert!(
            parse_temperature(dev, &output(2, error))
                .unwrap_err()
                .to_string()
                .contains("Permission denied")
        );
    }

    struct Sysfs(PathBuf);

    impl Sysfs {
        fn new() -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("sa120-smart-{}-{stamp}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn link(&self, name: &str, target: &Path) {
            let path = self.0.join("class").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            symlink(target, path).unwrap();
        }

        fn disk(&self, name: &str, branch: &str, hctl: &str, vendor: &str) -> PathBuf {
            let path = self.0.join("devices").join(branch).join(hctl);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("vendor"), vendor).unwrap();
            self.link(&format!("block/{name}/device"), &path);
            path
        }
    }

    impl Drop for Sysfs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn prefers_slot_links_and_falls_back_to_the_enclosure_expander() {
        let sysfs = Sysfs::new();
        let hctl = "3:0:0:0";
        let branch = "host3/port-3:0/expander-3:0";
        let ses = sysfs
            .0
            .join("devices")
            .join(branch)
            .join("port-3:0:0/end_device-3:0:0")
            .join(hctl);
        fs::create_dir_all(&ses).unwrap();
        sysfs.link("scsi_generic/sg7/device", &ses);

        let sata = sysfs.disk(
            "sda",
            &format!("{branch}/port-3:0:1/end_device-3:0:1"),
            "3:0:1:0",
            "ATA",
        );
        let sas = sysfs.disk(
            "sdb",
            &format!("{branch}/port-3:0:2/end_device-3:0:2"),
            "3:0:2:0",
            "SEAGATE",
        );
        sysfs.disk("sdc", "host3/port-3:1/expander-3:1", "3:0:3:0", "ATA");
        sysfs.disk("sdd", branch, "3:1:4:0", "ATA");
        sysfs.link("block/sda1/device", &sata);
        sysfs.link(&format!("enclosure/{hctl}/Slot 0/device"), &sata);

        let dev = |sg: &str| SesDev {
            sg_path: sg.into(),
            hctl: hctl.into(),
            vendor: "LENOVO".into(),
            model: "ThinkServerSA120".into(),
            rev: "1.00".into(),
        };
        let devices = [dev("/dev/sg7"), dev("/dev/sg8")];
        let class = sysfs.0.join("class");
        let report = read_drive_temperatures_in(&class, &devices, |args| {
            assert_eq!(
                args,
                ["-j", "-i", "-A", "-n", "standby", "-d", "sat", "/dev/sda"].map(OsStr::new)
            );
            Ok(output(0, SATA))
        });
        assert!(report.report.warnings.is_empty());
        assert_eq!(report.report.drives.len(), 1);

        fs::remove_dir_all(class.join("enclosure")).unwrap();
        let found = find_disks(
            &class,
            &[DriveMapping::for_enclosure(&class, &devices[0]).unwrap()],
        )
        .unwrap();
        assert_eq!(found, [("/dev/sda".into(), sata), ("/dev/sdb".into(), sas)]);
        let mut calls = 0;
        let report = read_drive_temperatures_in(&class, &devices[..1], |_| {
            calls += 1;
            Err(io::ErrorKind::NotFound.into())
        });
        assert_eq!(calls, 1);
        assert!(report.report.drives.is_empty());
        assert_eq!(report.report.warnings.len(), 1);
        assert!(report.report.warnings[0].contains("smartctl is missing"));
    }

    #[test]
    fn smartctl_timeout_kills_and_reaps_and_keeps_stdout_on_success() {
        let mut quick = Command::new("sh");
        quick.args(["-c", "printf '%s' test"]);
        assert_eq!(
            output_with_timeout(quick, Duration::from_secs(1))
                .unwrap()
                .stdout,
            b"test"
        );

        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("pid");
        let mut hung = Command::new("sh");
        hung.args(["-c", "echo $$ > \"$1\"; exec sleep 60", "sh"])
            .arg(&pid_path);
        let started = Instant::now();
        let error = output_with_timeout(hung, Duration::from_millis(250)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(3));
        let pid: i32 = fs::read_to_string(pid_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // SAFETY: Signal zero only checks for the process's existence.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
    }

    #[test]
    fn cached_drive_health_distinguishes_standby_failure_and_staleness() {
        let collected_at = Instant::now();
        let period = collection_period(10);
        assert_eq!(period, Duration::from_secs(30));
        assert_eq!(collection_period(45), Duration::from_secs(45));
        let mut readable = BTreeSet::new();
        let dev = PathBuf::from("/dev/sda");
        let mut report = DriveCollection::default();
        report.failed.insert(dev.clone());
        assert!(!DriveSample::new(collected_at, report, &mut readable).degraded);
        let mut report = DriveCollection::default();
        report.report.drives.push(DriveTemperature {
            dev: dev.clone(),
            model: None,
            serial: None,
            temp_c: 38,
        });
        DriveSample::new(collected_at, report, &mut readable);

        let mut standby = DriveCollection::default();
        standby.standby.insert(dev.clone());
        let sample = DriveSample::new(collected_at, standby, &mut readable);
        assert!(!sample.is_degraded(collected_at + period * 3, period));
        assert!(sample.is_degraded(collected_at + period * 3 + Duration::from_millis(1), period));

        let mut failed = DriveCollection::default();
        failed.failed.insert(dev);
        assert!(DriveSample::new(collected_at, failed, &mut readable).degraded);
    }
    #[test]
    fn blocked_smart_collection_does_not_block_reading_the_cache() {
        let (started, running) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let poller = Poller::start_with(Vec::new(), Duration::from_secs(30), move |_| {
            started.send(()).unwrap();
            blocked.recv().unwrap();
            DriveCollection::default()
        })
        .unwrap();
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(poller.latest().is_none());
        release.send(()).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        while poller.latest().is_none() && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(poller.latest().is_some());
    }
}
