use crate::logging::log;
use anyhow::{Context, Result, ensure};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const SYSFS_CLASS: &str = "/sys/class/scsi_generic";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SesDev {
    pub sg_path: PathBuf,
    pub hctl: String,
    pub vendor: String,
    pub model: String,
    pub rev: String,
}

impl SesDev {
    pub fn is_sa120(&self) -> bool {
        self.vendor.trim() == "LENOVO" && self.model.to_ascii_uppercase().contains("SA120")
    }
}

impl SesDev {
    pub(crate) fn same_identity(&self, other: &Self) -> bool {
        self.hctl == other.hctl && self.vendor == other.vendor && self.model == other.model
    }

    pub(crate) fn verify_open_device(&self, dev_number: libc::dev_t) -> Result<()> {
        let name = self
            .sg_path
            .file_name()
            .context("missing SCSI generic device name")?;
        let entry = Path::new(SYSFS_CLASS).join(name);
        let actual = fs::read_to_string(entry.join("dev"))?;
        let expected_number = format!("{}:{}", libc::major(dev_number), libc::minor(dev_number));
        ensure!(
            actual.trim() == expected_number,
            "SCSI device number changed"
        );
        let device = read_ses_device(&entry.join("device"), self.sg_path.clone())?;
        ensure!(
            device.is_some_and(|dev| self.same_identity(&dev)),
            "SES device identity changed"
        );
        Ok(())
    }
}

pub fn discover() -> Result<Vec<SesDev>> {
    discover_in(SYSFS_CLASS)
}

/// Enumerates SES devices under a SCSI generic class directory.
pub fn discover_in(sysfs_class: impl AsRef<Path>) -> Result<Vec<SesDev>> {
    let sysfs_class = sysfs_class.as_ref();
    let entries = match fs::read_dir(sysfs_class) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("read {}", sysfs_class.display())),
    };

    let mut devices = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("read entry in {}", sysfs_class.display()))?;
        let name = entry.file_name();
        let Some(number) = name.to_str().and_then(sg_number) else {
            continue;
        };
        let device = entry.path().join("device");
        match read_ses_device(&device, Path::new("/dev").join(name)) {
            Ok(Some(ses)) => devices.push((number, ses)),
            Ok(None) => (),
            // SCSI devices can disappear while sysfs is being read.
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err).with_context(|| format!("read {}", device.display())),
        }
    }

    devices.sort_by_key(|(number, _)| *number);
    Ok(devices.into_iter().map(|(_, device)| device).collect())
}

const GATE_0: &str = "Check Gate 0 (/sys/class/enclosure and /sys/class/scsi_generic). The HBA may be passed through to a VM.";

pub(crate) fn select(
    discovered: Vec<SesDev>,
    paths: &[PathBuf],
    any_ses: bool,
) -> Result<(Vec<SesDev>, bool)> {
    if paths.is_empty() {
        let devices: Vec<_> = discovered.into_iter().filter(SesDev::is_sa120).collect();
        ensure!(!devices.is_empty(), "no SA120 SES devices found. {GATE_0}");
        return Ok((devices, false));
    }

    let mut discovered = discovered;
    let mut seen = HashSet::new();
    let mut devices = Vec::new();
    let mut failed = false;
    for path in paths {
        if !seen.insert(path) {
            continue;
        }
        let Some(index) = discovered.iter().position(|dev| dev.sg_path == *path) else {
            log(format_args!(
                "error: {} is not a discovered SES device. {GATE_0}",
                path.display()
            ));
            failed = true;
            continue;
        };
        let dev = discovered.swap_remove(index);
        if any_ses || dev.is_sa120() {
            devices.push(dev);
        } else {
            log(format_args!(
                "error: {} is {} {}. Use --any-ses with --dev to select this SES device.",
                path.display(),
                dev.vendor,
                dev.model
            ));
            failed = true;
        }
    }
    Ok((devices, failed))
}

fn sg_number(name: &str) -> Option<u32> {
    let suffix = name.strip_prefix("sg")?;
    if !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    suffix.parse().ok()
}

fn read_ses_device(device: &Path, sg_path: PathBuf) -> io::Result<Option<SesDev>> {
    if fs::read_to_string(device.join("type"))?.trim() != "13" {
        return Ok(None);
    }

    let target = fs::read_link(device)?;
    let hctl = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing SCSI device address"))?;

    let attr = |name| fs::read_to_string(device.join(name)).map(|value| value.trim().to_owned());
    Ok(Some(SesDev {
        sg_path,
        hctl: hctl.to_owned(),
        vendor: attr("vendor")?,
        model: attr("model")?,
        rev: attr("rev")?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempSysfs(PathBuf);

    impl TempSysfs {
        fn new() -> Self {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("sa120-fan-{}-{timestamp}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn add_device(&self, sg: &str, hctl: &str, dev_type: &str, vendor: &str, model: &str) {
            let device = self.0.join(hctl);
            fs::create_dir(&device).unwrap();
            for (name, value) in [
                ("type", dev_type),
                ("vendor", vendor),
                ("model", model),
                ("rev", " 1.00\n"),
            ] {
                fs::write(device.join(name), value).unwrap();
            }
            let entry = self.0.join("scsi_generic").join(sg);
            fs::create_dir_all(&entry).unwrap();
            symlink(Path::new("../..").join(hctl), entry.join("device")).unwrap();
        }
    }

    impl Drop for TempSysfs {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn discovers_ses_devices_in_numeric_order() {
        let sysfs = TempSysfs::new();
        let class = sysfs.0.join("scsi_generic");
        assert!(discover_in(&class).unwrap().is_empty());

        sysfs.add_device("sg12", "4:0:0:0", "13\n", "OTHER\n", "SA120\n");
        sysfs.add_device(
            "sg2",
            "3:0:2:0",
            "13\n",
            "LENOVO  \n",
            "ThinkServerSa120 \n",
        );
        sysfs.add_device("sg1", "3:0:1:0", "0\n", "LENOVO", "SA120");
        sysfs.add_device("sg+3", "3:0:3:0", "13\n", "LENOVO", "SA120");
        fs::create_dir(class.join("sg9")).unwrap();

        let devices = discover_in(&class).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(
            devices[0],
            SesDev {
                sg_path: PathBuf::from("/dev/sg2"),
                hctl: "3:0:2:0".to_owned(),
                vendor: "LENOVO".to_owned(),
                model: "ThinkServerSa120".to_owned(),
                rev: "1.00".to_owned(),
            }
        );
        assert!(devices[0].is_sa120());
        assert_eq!(devices[1].sg_path, Path::new("/dev/sg12"));
        assert!(!devices[1].is_sa120());
    }
}
