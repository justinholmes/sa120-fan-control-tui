use crate::curve::Decision;
pub use crate::curve::Override;
use crate::logging::log;
pub use crate::report::{Fan, Temperature, ThermalStatus};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::ffi::CStr;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_RUN_DIR: &str = "/run/sa120-fan";
pub const DEFAULT_OVERRIDE_MINUTES: u32 = 30;
const MAX_OVERRIDE_BYTES: u64 = 4096;
const LOCK_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Deserialize, Serialize)]
pub struct State {
    pub updated_unix: u64,
    pub decision: Decision,
    pub max_temp_c: Option<f32>,
    #[serde(default)]
    pub degraded: bool,
    pub devices: Vec<DeviceState>,
    #[serde(rename = "override")]
    pub override_request: Option<Override>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct DeviceState {
    pub dev: PathBuf,
    #[serde(flatten)]
    pub thermal: ThermalStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sent_code: Option<u8>,
}

pub fn read_state(run_dir: &Path) -> Result<Option<State>> {
    let path = run_dir.join("state.json");
    match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

pub fn read_override(run_dir: &Path, now: u64) -> Result<Option<Override>> {
    match RunDir::open_existing(run_dir, 0)? {
        Some(dir) => dir.read_override(now),
        None => Ok(None),
    }
}

pub fn write_override(run_dir: &Path, code: u8, minutes: u32) -> Result<()> {
    RunDir::open(run_dir)?.write_override(code, minutes)
}

pub fn clear_override(run_dir: &Path) -> Result<()> {
    if let Some(dir) = RunDir::open_existing(run_dir, 0)? {
        dir.clear_override()?;
    }
    Ok(())
}

pub fn lock_path(run_dir: &Path) -> PathBuf {
    run_dir.join("daemon.lock")
}

pub fn daemon_running(run_dir: &Path) -> bool {
    let Ok(Some(dir)) = RunDir::open_existing(run_dir, 0) else {
        return false;
    };
    match dir.open_lock(c"daemon.lock", false) {
        Ok(file) => {
            flock(&file, libc::LOCK_SH).is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock)
        }
        // Unprivileged viewers cannot open the root-only lock.
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::PermissionDenied) =>
        {
            read_state(run_dir).is_ok_and(|state| state.is_some())
        }
        Err(_) => false,
    }
}

pub(crate) struct RunDir {
    path: PathBuf,
    fd: File,
    owner: u32,
}

impl RunDir {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::open_owned(path, 0)
    }

    #[cfg(test)]
    pub(crate) fn for_test(path: &Path) -> Result<Self> {
        // SAFETY: geteuid has no arguments and does not modify process state.
        Self::open_owned(path, unsafe { libc::geteuid() })
    }

    fn open_owned(path: &Path, owner: u32) -> Result<Self> {
        if let Some(dir) = Self::open_existing(path, owner)? {
            return Ok(dir);
        }
        let created = match DirBuilder::new().mode(0o755).create(path) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
            Err(error) => return Err(error).with_context(|| format!("create {}", path.display())),
        };
        let dir = Self::open_existing(path, owner)?
            .with_context(|| format!("run directory {} disappeared", path.display()))?;
        if created {
            dir.fd.set_permissions(Permissions::from_mode(0o755))?;
        }
        Ok(dir)
    }

    fn open_existing(path: &Path, owner: u32) -> Result<Option<Self>> {
        let fd = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(fd) => fd,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
        };
        let metadata = fd.metadata()?;
        ensure!(
            metadata.uid() == owner && metadata.mode() & 0o022 == 0,
            "run directory {} must be owned by uid {owner} with no group or other write access",
            path.display()
        );
        Ok(Some(Self {
            path: path.to_owned(),
            fd,
            owner,
        }))
    }

    fn open_file(&self, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        // SAFETY: The directory descriptor and NUL-terminated basename stay valid.
        let fd = unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
                0o600 as libc::mode_t,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new, uniquely owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn open_lock(&self, name: &CStr, create: bool) -> Result<File> {
        let path = self.path.join(name.to_string_lossy().as_ref());
        let file = if create {
            match self.open_file(name, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL) {
                Ok(file) => {
                    file.set_permissions(Permissions::from_mode(0o600))?;
                    Ok(file)
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    self.open_file(name, libc::O_RDWR)
                }
                Err(error) => Err(error),
            }
        } else {
            self.open_file(name, libc::O_RDONLY)
        }
        .with_context(|| format!("open {}", path.display()))?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.uid() == self.owner && metadata.mode() & 0o777 == 0o600,
            "{} must be a regular file owned by uid {} with mode 0600",
            path.display(),
            self.owner
        );
        Ok(file)
    }

    fn try_named_lock(&self, name: &CStr) -> Result<Option<File>> {
        let lock = self.open_lock(name, true)?;
        match flock(&lock, libc::LOCK_EX) {
            Ok(()) => Ok(Some(lock)),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error).with_context(|| format!("lock {}", name.to_string_lossy())),
        }
    }

    pub(crate) fn try_lock(&self) -> Result<Option<File>> {
        self.try_named_lock(c"daemon.lock")
    }

    pub(crate) fn acquire_lock(&self, timeout: Duration) -> Result<File> {
        let started = Instant::now();
        loop {
            if let Some(lock) = self.try_lock()? {
                return Ok(lock);
            }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                bail!(
                    "{} is locked by another sa120-fan process",
                    lock_path(&self.path).display()
                );
            }
            thread::sleep(remaining.min(LOCK_POLL_INTERVAL));
        }
    }

    fn override_lock(&self) -> Result<File> {
        self.try_named_lock(c"override.lock")?
            .context("another sa120-fan process is updating the override")
    }

    fn raw_override(&self) -> Option<Override> {
        match self.read_override_file() {
            Ok(request) => request,
            Err(error) => {
                log(format_args!(
                    "warning: ignoring {}: {error:#}",
                    self.path.join("override").display()
                ));
                None
            }
        }
    }

    fn read_override_file(&self) -> Result<Option<Override>> {
        let file = match self.open_file(c"override", libc::O_RDONLY) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.uid() == self.owner && metadata.mode() & 0o022 == 0,
            "expected a regular file owned by uid {} with no group or other write access",
            self.owner
        );
        ensure!(
            metadata.len() <= MAX_OVERRIDE_BYTES,
            "override exceeds {MAX_OVERRIDE_BYTES} bytes"
        );
        let mut bytes = Vec::new();
        file.take(MAX_OVERRIDE_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_OVERRIDE_BYTES,
            "override exceeds {MAX_OVERRIDE_BYTES} bytes"
        );
        let request: Override = serde_json::from_slice(&bytes)?;
        ensure!(
            (1..=7).contains(&request.code),
            "override code must be in 1..=7"
        );
        Ok(Some(request))
    }

    pub(crate) fn read_override(&self, now: u64) -> Result<Option<Override>> {
        Ok(self.raw_override().filter(|request| request.active(now)))
    }

    pub(crate) fn expire_override(
        &self,
        now: u64,
        adjust: impl FnOnce(Override) -> Override,
    ) -> Result<Option<Override>> {
        let _lock = self.override_lock()?;
        let Some(request) = self.raw_override() else {
            return Ok(None);
        };
        let request = adjust(request);
        if request.active(now) {
            Ok(Some(request))
        } else {
            remove_if_present(&self.dir_path().join("override"))?;
            Ok(None)
        }
    }

    pub(crate) fn write_override(&self, code: u8, minutes: u32) -> Result<()> {
        ensure!((1..=7).contains(&code), "override code must be in 1..=7");
        ensure!(minutes > 0, "override minutes must be positive");
        let _lock = self.override_lock()?;
        let request = Override {
            code,
            expires_at_unix: unix_now() + u64::from(minutes) * 60,
        };
        self.write_json("override", &request, 0o600)
    }

    pub(crate) fn clear_override(&self) -> Result<()> {
        let _lock = self.override_lock()?;
        remove_if_present(&self.dir_path().join("override"))
    }

    pub(crate) fn write_state(&self, state: &State) -> Result<()> {
        self.write_json("state.json", state, 0o644)
    }

    pub(crate) fn remove_state(&self) -> Result<()> {
        remove_if_present(&self.dir_path().join("state.json"))
    }

    fn dir_path(&self) -> PathBuf {
        // Anchor tempfile creation, rename and unlink to the verified directory.
        PathBuf::from(format!("/proc/self/fd/{}", self.fd.as_raw_fd()))
    }

    fn write_json(&self, name: &str, data: &impl Serialize, mode: u32) -> Result<()> {
        let path = self.path.join(name);
        let dir = self.dir_path();
        let mut tmp = tempfile::Builder::new()
            .tempfile_in(&dir)
            .with_context(|| format!("create temporary file for {}", path.display()))?;
        serde_json::to_writer(&mut tmp, data)
            .with_context(|| format!("encode {}", path.display()))?;
        tmp.write_all(b"\n")
            .with_context(|| format!("write {}", path.display()))?;
        tmp.as_file()
            .set_permissions(Permissions::from_mode(mode))?;
        tmp.persist(dir.join(name))
            .with_context(|| format!("replace {}", path.display()))?;
        Ok(())
    }
}

fn flock(file: &File, mode: libc::c_int) -> io::Result<()> {
    loop {
        // SAFETY: the descriptor stays open for the duration of the call.
        if unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) } == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_exclusive_lock_and_keeps_the_lock_inode() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("run");
        let dir = RunDir::for_test(&run_dir).unwrap();
        let lock = dir.try_lock().unwrap().unwrap();
        assert!(dir.try_lock().unwrap().is_none());
        drop(lock);
        assert!(lock_path(&run_dir).exists());
        assert!(dir.try_lock().unwrap().is_some());
    }

    #[test]
    fn overrides_are_validated_replaced_and_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let dir = RunDir::for_test(path).unwrap();
        dir.clear_override().unwrap();
        assert!(dir.write_override(0, 30).is_err());
        assert!(dir.write_override(7, 0).is_err());
        let now = unix_now();
        dir.write_override(1, 30).unwrap();
        dir.write_override(2, 60).unwrap();
        let request = dir.read_override(now).unwrap().unwrap();
        assert_eq!(request.code, 2);
        assert!((now + 3600..=unix_now() + 3600).contains(&request.expires_at_unix));
        assert!(
            dir.read_override(request.expires_at_unix)
                .unwrap()
                .is_none()
        );
        for invalid in [r#"{"code":8,"expires_at_unix":9999999999}"#, "bad JSON"] {
            fs::write(path.join("override"), invalid).unwrap();
            assert!(dir.read_override(now).unwrap().is_none());
        }
        dir.clear_override().unwrap();
        assert!(dir.read_override(now).unwrap().is_none());
    }

    #[test]
    fn unsafe_directories_and_lock_inodes_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("run");
        let dir = RunDir::for_test(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let lock = dir.try_lock().unwrap().unwrap();
        assert_eq!(lock.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        drop(lock);
        fs::set_permissions(lock_path(&path), Permissions::from_mode(0o644)).unwrap();
        assert!(dir.try_lock().is_err());
        fs::remove_file(lock_path(&path)).unwrap();
        std::os::unix::fs::symlink("elsewhere", lock_path(&path)).unwrap();
        assert!(dir.try_lock().is_err());
        fs::set_permissions(&path, Permissions::from_mode(0o775)).unwrap();
        assert!(RunDir::for_test(&path).is_err());
        if fs::metadata(temp.path()).unwrap().uid() != 0 {
            assert!(RunDir::open(temp.path()).is_err());
        }
    }

    #[test]
    fn override_rejects_symlinks_fifos_large_files_and_writable_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = RunDir::for_test(temp.path()).unwrap();
        let path = temp.path().join("override");
        let now = unix_now();
        let valid = format!(r#"{{"code":1,"expires_at_unix":{}}}"#, now + 60);
        let other = temp.path().join("elsewhere");
        fs::write(&other, &valid).unwrap();
        std::os::unix::fs::symlink(&other, &path).unwrap();
        assert!(dir.read_override(now).unwrap().is_none());
        fs::remove_file(&path).unwrap();
        let fifo = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: fifo is a live NUL-terminated filename in the test directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(dir.read_override(now).unwrap().is_none());
        fs::remove_file(&path).unwrap();
        fs::write(&path, "x".repeat(4097)).unwrap();
        assert!(dir.read_override(now).unwrap().is_none());
        fs::write(&path, valid).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o666)).unwrap();
        assert!(dir.read_override(now).unwrap().is_none());
        dir.write_override(4, 30).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(dir.read_override(now).unwrap().unwrap().code, 4);
    }

    #[test]
    fn startup_lock_retries_until_a_direct_write_releases_it() {
        let temp = tempfile::tempdir().unwrap();
        let dir = RunDir::for_test(temp.path()).unwrap();
        let lock = dir.try_lock().unwrap().unwrap();
        assert!(dir.acquire_lock(Duration::from_millis(5)).is_err());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(lock);
        });
        assert!(dir.acquire_lock(Duration::from_secs(1)).is_ok());
    }
}
