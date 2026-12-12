use crate::config::{Config, FailsafeConfig};
use crate::curve::{Controller, Decision, Failsafe, Reason, TickInput};
use crate::discover::{self, SesDev};
use crate::logging::log;
use crate::runstate::{self, DeviceState, Override, RunDir, State, ThermalStatus};
use crate::ses::{self, ApplyOptions, ElementKind, FanReading, Status, Transport};
use crate::sg::{SES_TIMEOUT, Sg};
use crate::smart::{self, DriveSample};
use anyhow::{Context, Result, ensure};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::{SigId, flag, low_level};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const REAPPLY_INTERVAL: Duration = Duration::from_secs(300);
const SIGNAL_POLL_INTERVAL: Duration = Duration::from_millis(200);
const STARTUP_LOCK_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_secs(1);
const READBACK_MISMATCH_LIMIT: u32 = 3;

#[derive(Clone, Copy)]
struct TickTime {
    instant: Instant,
    unix: u64,
}

trait Clock {
    fn now(&self) -> TickTime;
    fn sleep(&self, duration: Duration);
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> TickTime {
        TickTime {
            instant: Instant::now(),
            unix: runstate::unix_now(),
        }
    }

    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }
}

trait DeviceIo {
    type Connection: Transport;

    fn discover(&mut self) -> Result<Vec<SesDev>>;
    fn open(&mut self, dev: &SesDev) -> Result<Self::Connection>;
    fn configure_drives(&mut self, devices: &[SesDev], period: Option<Duration>) -> Result<()>;
    fn drive_sample(&mut self, now: Instant) -> Option<Arc<DriveSample>>;
}

#[derive(Default)]
struct SystemDevices {
    smart: Option<smart::Poller>,
}

impl DeviceIo for SystemDevices {
    type Connection = Sg;

    fn discover(&mut self) -> Result<Vec<SesDev>> {
        discover::discover()
    }

    fn open(&mut self, dev: &SesDev) -> Result<Sg> {
        let open = || -> Result<Sg> {
            let sg = Sg::open_with_timeout(&dev.sg_path, SES_TIMEOUT)?;
            dev.verify_open_device(sg.device_number()?)?;
            Ok(sg)
        };
        open().with_context(|| format!("open verified SES device {}", dev.sg_path.display()))
    }

    fn configure_drives(&mut self, devices: &[SesDev], period: Option<Duration>) -> Result<()> {
        if let Some(poller) = &mut self.smart {
            poller.configure(devices, period)?;
        } else if let Some(period) = period {
            self.smart = Some(smart::Poller::start(devices.to_vec(), period)?);
        }
        Ok(())
    }

    fn drive_sample(&mut self, _: Instant) -> Option<Arc<DriveSample>> {
        self.smart.as_ref()?.latest()
    }
}

pub(crate) fn run(config_path: &Path, run_dir: &Path) -> Result<()> {
    let run_dir = RunDir::open(run_dir)?;
    let signals = Signals::install()?;
    let _lock = run_dir.acquire_lock(STARTUP_LOCK_TIMEOUT)?;
    let cfg = Config::load(config_path)?;
    let mut daemon = Daemon::new(cfg, run_dir, SystemDevices::default());
    daemon.run_loop(config_path, &signals, &SystemClock);
    daemon.shutdown(&SystemClock)
}

struct ExpectedDevice {
    path: PathBuf,
    identity: Option<SesDev>,
    sensors: Option<Vec<(usize, usize)>>,
    names: Option<(u32, Option<Vec<u8>>)>,
    last_sent: Option<(u8, Instant)>,
    mismatches: u32,
}

impl ExpectedDevice {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            identity: None,
            sensors: None,
            names: None,
            last_sent: None,
            mismatches: 0,
        }
    }

    fn match_device(&mut self, discovered: &[SesDev]) -> Result<SesDev> {
        let device = discovered
            .iter()
            .find(|dev| dev.sg_path == self.path)
            .context("expected SES device is missing")?;
        if let Some(expected) = &self.identity {
            ensure!(
                expected.same_identity(device),
                "expected SES device identity changed"
            );
        } else {
            ensure!(
                device.is_sa120(),
                "expected a Lenovo ThinkServer SA120 SES device"
            );
            self.identity = Some(device.clone());
        }
        Ok(device.clone())
    }

    fn sensors_degraded(&mut self, status: &Status) -> bool {
        let expected = self.sensors.get_or_insert_with(|| {
            status
                .temps()
                .map(|element| (element.type_index, element.index_in_type))
                .collect()
        });
        expected.iter().any(|&sensor| {
            !status.temps().any(|element| {
                (element.type_index, element.index_in_type) == sensor
                    && matches!(
                        element.kind,
                        ElementKind::TempSensor {
                            temp_c: Some(_),
                            fail: false,
                            ..
                        }
                    )
            })
        })
    }

    fn check_readback(&mut self, status: Option<&Status>) -> bool {
        if let Some((code, _)) = self.last_sent
            && status.is_some_and(|status| !fans_at_code(status, code))
        {
            self.mismatches = self.mismatches.saturating_add(1);
            if self.mismatches == READBACK_MISMATCH_LIMIT {
                log(format_args!(
                    "warning: {}: fans have not reported sent code {code} for {READBACK_MISMATCH_LIMIT} ticks",
                    self.path.display()
                ));
            }
        } else {
            self.mismatches = 0;
        }
        self.mismatches >= READBACK_MISMATCH_LIMIT
    }

    fn needs_apply(&self, status: Option<&Status>, now: Instant, code: u8) -> bool {
        self.last_sent.is_none_or(|(last_code, last)| {
            last_code != code || now.saturating_duration_since(last) > REAPPLY_INTERVAL
        }) || status.is_none_or(|status| !fans_at_code(status, code))
    }

    fn label_status(&mut self, conn: &mut impl Transport, status: &mut Status) {
        let (generation, page) = self
            .names
            .get_or_insert_with(|| (status.generation, conn.recv_diag(7).ok()));
        if *generation != status.generation {
            (*generation, *page) = (status.generation, conn.recv_diag(7).ok());
        }
        if let Some(page) = page {
            let _ = ses::names::apply(status, page);
        }
    }
}

struct Reading<T> {
    connection: Option<T>,
    status: Option<Status>,
    error: Option<String>,
    attempted: Option<u8>,
}

impl<T: Transport> Reading<T> {
    fn new(connection: Result<T>, path: &Path) -> Self {
        let (connection, status) = match connection {
            Ok(mut conn) => {
                let status = ses::read_status_only(&mut conn);
                (Some(conn), status)
            }
            Err(error) => (None, Err(error)),
        };
        let (status, error) = match status {
            Ok(status) => (Some(status), None),
            Err(error) => {
                let error = format!("{error:#}");
                log(format_args!("error: {}: read SES: {error}", path.display()));
                (None, Some(error))
            }
        };
        Self {
            connection,
            status,
            error,
            attempted: None,
        }
    }
}

#[derive(Clone, Copy)]
struct ActiveOverride {
    request: Override,
    deadline: Instant,
}

impl ActiveOverride {
    fn active(self, now: TickTime) -> bool {
        self.request.active(now.unix) && now.instant < self.deadline
    }
}

#[derive(Clone, Copy)]
struct FaultPolicy {
    crit_c: f32,
    fan_fail: bool,
}

impl From<&FailsafeConfig> for FaultPolicy {
    fn from(config: &FailsafeConfig) -> Self {
        Self {
            crit_c: config.crit_c,
            fan_fail: config.fan_fail,
        }
    }
}

impl FaultPolicy {
    fn fault(self, status: &Status) -> Option<Failsafe> {
        if status
            .max_temp_c()
            .is_some_and(|temp| f32::from(temp) >= self.crit_c)
        {
            Some(Failsafe::CriticalTemperature)
        } else if status.flags.crit || status.flags.unrecov {
            Some(Failsafe::EnclosureCritical)
        } else if self.fan_fail && status.any_fan_fail() {
            Some(Failsafe::FanFailure)
        } else {
            None
        }
    }
}

struct Daemon<I> {
    controller: Controller,
    io: I,
    run_dir: RunDir,
    expected: Vec<ExpectedDevice>,
    apply_failed: bool,
    last_tick_unhealthy: bool,
    last_decision: Option<Decision>,
    last_drive_warnings: Vec<String>,
    drive_degraded: bool,
    seen_override: Option<(Override, ActiveOverride)>,
}

impl<I: DeviceIo> Daemon<I> {
    fn new(cfg: Config, run_dir: RunDir, io: I) -> Self {
        let mut paths = cfg.devices.clone();
        paths.sort();
        paths.dedup();
        let expected = paths.into_iter().map(ExpectedDevice::new).collect();
        Self {
            controller: Controller::new(cfg),
            io,
            run_dir,
            expected,
            apply_failed: false,
            last_tick_unhealthy: true,
            last_decision: None,
            last_drive_warnings: Vec::new(),
            drive_degraded: false,
            seen_override: None,
        }
    }

    fn run_loop(&mut self, config_path: &Path, signals: &Signals, clock: &impl Clock) {
        let mut last_tick = None;
        while !signals.stop.load(Ordering::Relaxed) {
            if signals.reload.swap(false, Ordering::Relaxed) {
                match self.reload(config_path) {
                    Ok(()) => log(format_args!(
                        "reloaded configuration {}",
                        config_path.display()
                    )),
                    Err(error) => log(format_args!("error: reload configuration: {error:#}")),
                }
            }
            let now = clock.now();
            let interval = Duration::from_secs(self.controller.config().interval_secs);
            let wait = last_tick.map_or(Duration::ZERO, |last| {
                interval.saturating_sub(now.instant.duration_since(last))
            });
            if wait.is_zero() {
                last_tick = Some(now.instant);
                if let Err(error) = self.step(clock) {
                    log(format_args!("error: {error:#}"));
                }
            } else {
                clock.sleep(wait.min(SIGNAL_POLL_INTERVAL));
            }
        }
    }

    fn reload(&mut self, config_path: &Path) -> Result<()> {
        let mut cfg = Config::load(config_path)?;
        if cfg.devices != self.controller.config().devices {
            log(format_args!("warning: devices change requires restart"));
            cfg.devices.clone_from(&self.controller.config().devices);
        }
        self.controller.reconfigure(cfg);
        Ok(())
    }

    fn expected_devices(&mut self) -> Vec<Result<SesDev>> {
        let devices = match self.io.discover() {
            Ok(devices) => devices,
            Err(error) => {
                log(format_args!("error: discover SES devices: {error:#}"));
                return self
                    .expected
                    .iter()
                    .map(|_| Err(anyhow::anyhow!("SES discovery failed")))
                    .collect();
            }
        };
        if self.expected.is_empty() {
            self.expected = devices
                .iter()
                .filter(|dev| dev.is_sa120())
                .map(|dev| ExpectedDevice::new(dev.sg_path.clone()))
                .collect();
        }
        self.expected
            .iter_mut()
            .map(|expected| expected.match_device(&devices))
            .collect()
    }

    fn drive_temps(&mut self, now: Instant, period: Option<Duration>) -> (Option<f32>, bool) {
        let Some(period) = period else {
            self.last_drive_warnings.clear();
            self.drive_degraded = false;
            return (None, false);
        };
        let sample = self.io.drive_sample(now);
        let mut temp = None;
        let mut degraded = true;
        if let Some(sample) = sample {
            let report = &sample.report;
            if report.warnings != self.last_drive_warnings {
                for warning in &report.warnings {
                    log(format_args!("warning: {warning}"));
                }
                self.last_drive_warnings.clone_from(&report.warnings);
            }
            temp = report
                .drives
                .iter()
                .map(|drive| f32::from(drive.temp_c))
                .reduce(f32::max);
            degraded = sample.is_degraded(now, period);
        }
        if degraded && !self.drive_degraded {
            log(format_args!("warning: drive telemetry degraded"));
        }
        self.drive_degraded = degraded;
        (temp, degraded)
    }

    fn step(&mut self, clock: &impl Clock) -> Result<()> {
        let started = clock.now();
        let devices = self.expected_devices();
        let cfg = self.controller.config();
        let policy = FaultPolicy::from(&cfg.failsafe);
        let period = cfg
            .drives
            .enabled
            .then(|| smart::collection_period(cfg.interval_secs));
        let drive_devices: Vec<_> = devices
            .iter()
            .filter_map(|device| device.as_ref().ok().cloned())
            .collect();
        if let Err(error) = self.io.configure_drives(&drive_devices, period) {
            log(format_args!(
                "warning: configure SMART collector: {error:#}"
            ));
        }
        let mut read_ok = !devices.is_empty() && !std::mem::take(&mut self.apply_failed);
        let mut degraded = false;
        let mut readings = Vec::with_capacity(devices.len());
        let mut ses_temp = None;
        let mut fan_fail = false;
        let mut crit = false;
        let mut early_fault = false;

        for (index, device) in devices.into_iter().enumerate() {
            let expected = &mut self.expected[index];
            let reading = Reading::new(device.and_then(|dev| self.io.open(&dev)), &expected.path);
            degraded |= expected.check_readback(reading.status.as_ref());
            if let Some(status) = &reading.status {
                ses_temp = max_temp(ses_temp, status.max_temp_c().map(f32::from));
                fan_fail |= status.any_fan_fail();
                crit |= status.flags.crit || status.flags.unrecov;
                degraded |= expected.sensors_degraded(status);
                early_fault |= policy.fault(status).is_some();
            } else {
                read_ok = false;
            }
            readings.push(reading);
            // Send max to reachable devices as soon as a fault is known.
            if early_fault {
                for (expected, reading) in
                    self.expected[..=index].iter_mut().zip(&mut readings).rev()
                {
                    if reading.attempted.is_none()
                        && expected.needs_apply(reading.status.as_ref(), started.instant, 7)
                    {
                        self.apply_failed |=
                            apply_tick(expected, reading, 7, policy, None, clock).failed;
                    }
                }
            }
        }

        let now = clock.now();
        read_ok &= ses_temp.is_some();
        let (drive_temp, drive_degraded) = self.drive_temps(now.instant, period);
        degraded |= drive_degraded;
        let max_temp_c = max_temp(
            ses_temp,
            drive_temp.map(|temp| temp + self.controller.config().drives.weight_offset_c),
        );
        let mut active = self.active_override(now);
        let previously_healthy = self.controller.had_healthy_tick();
        let mut decision = self.controller.tick(TickInput {
            max_temp_c,
            raw_max_temp_c: max_temp(ses_temp, drive_temp),
            read_ok,
            degraded,
            fan_fail,
            crit,
            override_request: active.map(|active| active.request),
            now: now.unix,
        });

        let mut expired = None;
        let mut late_fault = false;
        for (expected, reading) in self.expected.iter_mut().zip(&mut readings) {
            if reading.attempted.is_some()
                || !expected.needs_apply(reading.status.as_ref(), started.instant, decision.code)
            {
                continue;
            }
            let outcome = apply_tick(expected, reading, decision.code, policy, active, clock);
            self.apply_failed |= outcome.failed;
            if let Some(fault) = outcome.fault {
                late_fault = true;
                decision = self
                    .controller
                    .trip_late_failsafe(fault, previously_healthy);
            }
            if let Some(at) = outcome.expired {
                expired = Some(at);
                active = None;
                if !matches!(decision.reason, Reason::Failsafe(_)) {
                    decision = self.controller.hold_max();
                }
            }
        }
        if late_fault {
            // Correct peers already serviced at a lower code before the fresh fault.
            for (expected, reading) in self.expected.iter_mut().zip(&mut readings) {
                let needs_max = reading.attempted.map_or_else(
                    || expected.needs_apply(reading.status.as_ref(), started.instant, 7),
                    |code| code < 7,
                );
                if needs_max {
                    self.apply_failed |=
                        apply_tick(expected, reading, 7, policy, None, clock).failed;
                }
            }
        }
        if let Some(at) = expired {
            self.active_override(at);
        }

        if self
            .last_decision
            .is_none_or(|last| decision_changed(last, decision))
        {
            log(format_args!(
                "fan code {} ({:?})",
                decision.code, decision.reason
            ));
        }
        self.last_decision = Some(decision);
        self.last_tick_unhealthy = !read_ok
            || degraded
            || self.apply_failed
            || matches!(decision.reason, Reason::Failsafe(_));

        let devices = self
            .expected
            .iter_mut()
            .zip(readings)
            .map(|(expected, mut reading)| {
                if let (Some(conn), Some(status)) = (&mut reading.connection, &mut reading.status) {
                    expected.label_status(conn, status);
                }
                DeviceState {
                    dev: expected.path.clone(),
                    thermal: reading
                        .status
                        .as_ref()
                        .map(ThermalStatus::new)
                        .unwrap_or_default(),
                    read_error: reading.error,
                    last_sent_code: expected.last_sent.map(|(code, _)| code),
                }
            })
            .collect();
        self.run_dir.write_state(&State {
            updated_unix: started.unix,
            decision,
            max_temp_c,
            degraded,
            devices,
            override_request: active.map(|active| active.request),
        })
    }

    fn active_override(&mut self, now: TickTime) -> Option<ActiveOverride> {
        let mut seen = None;
        let max_seconds = u64::from(self.controller.config().overrides.max_minutes) * 60;
        let request = self.run_dir.expire_override(now.unix, |original| {
            let mut request = original;
            request.expires_at_unix = request
                .expires_at_unix
                .min(now.unix.saturating_add(max_seconds));
            let mut deadline =
                now.instant + Duration::from_secs(request.expires_at_unix.saturating_sub(now.unix));
            if let Some((previous, active)) = self.seen_override
                && previous == original
            {
                request.expires_at_unix =
                    request.expires_at_unix.min(active.request.expires_at_unix);
                deadline = deadline.min(active.deadline);
            }
            if now.instant >= deadline {
                request.expires_at_unix = request.expires_at_unix.min(now.unix);
            }
            seen = Some((original, ActiveOverride { request, deadline }));
            request
        });
        match request {
            Ok(request) => {
                self.seen_override = seen.filter(|_| request.is_some());
                self.seen_override.map(|(_, active)| active)
            }
            Err(error) => {
                log(format_args!("warning: read override: {error:#}"));
                None
            }
        }
    }

    fn shutdown(&mut self, clock: &impl Clock) -> Result<()> {
        let apply = self.apply_on_exit(clock);
        let remove = self.run_dir.remove_state();
        if apply.is_err()
            && let Err(error) = &remove
        {
            log(format_args!("error: {error:#}"));
        }
        apply.and(remove)
    }

    fn apply_on_exit(&mut self, clock: &impl Clock) -> Result<()> {
        let cfg = &self.controller.config().failsafe;
        let mut code = if self.last_tick_unhealthy {
            7
        } else {
            cfg.on_exit
        };
        let policy = FaultPolicy::from(cfg);
        let devices = self.expected_devices();
        if devices.iter().any(Result::is_err) {
            code = 7;
        }
        let mut failed = devices.is_empty();
        let fault = Cell::new(false);
        let guard = |status: &Status| {
            fault.set(fault.get() || policy.fault(status).is_some());
            fault.get().then_some(7)
        };
        let opts = ApplyOptions {
            pre_send: Some(&guard),
            ..ApplyOptions::default()
        };
        let mut targets = Vec::new();
        for (device, expected) in devices.into_iter().zip(&self.expected) {
            match device.and_then(|dev| self.io.open(&dev)) {
                Ok(mut conn) => {
                    let applied = ses::apply_speed(&mut conn, code, opts);
                    targets.push((expected.path.as_path(), conn, applied));
                }
                Err(error) => {
                    log(format_args!(
                        "error: {}: open for shutdown: {error:#}",
                        expected.path.display()
                    ));
                    failed = true;
                }
            }
        }
        if fault.get() && code < 7 {
            code = 7;
            for (_, conn, applied) in &mut targets {
                if !applied.as_ref().is_ok_and(|report| report.sent_code == 7) {
                    *applied = ses::apply_speed(conn, code, opts);
                }
            }
        }
        let mut pending = Vec::new();
        for (path, conn, applied) in targets {
            match applied {
                Ok(report) => {
                    if !report.fans.is_empty()
                        && report
                            .fans
                            .iter()
                            .all(|fan| fan.actual_code == report.sent_code)
                    {
                        log_shutdown(path, report.sent_code, true);
                    } else {
                        pending.push((path, conn, report.sent_code, report.fans));
                    }
                }
                Err(error) => {
                    log(format_args!(
                        "error: {}: apply shutdown code {code}: {error:#}",
                        path.display()
                    ));
                    failed = true;
                }
            }
        }
        let deadline = clock.now().instant + SHUTDOWN_SETTLE_TIMEOUT;
        while !pending.is_empty() {
            let remaining = deadline.saturating_duration_since(clock.now().instant);
            if remaining.is_zero() {
                break;
            }
            clock.sleep(remaining.min(SHUTDOWN_POLL_INTERVAL));
            pending.retain_mut(|(path, conn, code, fans)| {
                if clock.now().instant >= deadline {
                    return true;
                }
                conn.set_deadline(deadline);
                let settled = ses::read_status_only(conn).is_ok_and(|status| {
                    clock.now().instant <= deadline && shutdown_fans_settled(&status, *code, fans)
                });
                if settled {
                    log_shutdown(path, *code, true);
                }
                !settled
            });
        }
        for (path, _, code, _) in pending {
            log_shutdown(path, code, false);
            failed = true;
        }
        ensure!(
            !failed,
            "shutdown speed could not be verified on every expected SES device"
        );
        Ok(())
    }
}

fn max_temp(first: Option<f32>, second: Option<f32>) -> Option<f32> {
    first.into_iter().chain(second).reduce(f32::max)
}

fn fans_at_code(status: &Status, code: u8) -> bool {
    let mut fans = status.fans().peekable();
    fans.peek().is_some() && fans.all(|fan| {
        matches!(fan.kind, ElementKind::Cooling { actual_code, .. } if actual_code == code)
    })
}

fn shutdown_fans_settled(status: &Status, code: u8, expected: &[FanReading]) -> bool {
    fans_at_code(status, code)
        && expected.iter().all(|reading| {
            status.fans().any(|fan| {
                (fan.subenc_id, fan.type_index, fan.index_in_type)
                    == (reading.subenc_id, reading.type_index, reading.index_in_type)
            })
        })
}

fn log_shutdown(path: &Path, code: u8, settled: bool) {
    if settled {
        log(format_args!(
            "{}: verified shutdown fan code {code}",
            path.display()
        ));
    } else {
        log(format_args!(
            "error: {}: fans did not reach shutdown code {code} within 10 seconds",
            path.display()
        ));
    }
}

#[derive(Default)]
struct ApplyOutcome {
    failed: bool,
    fault: Option<Failsafe>,
    expired: Option<TickTime>,
}

fn apply_tick(
    expected: &mut ExpectedDevice,
    reading: &mut Reading<impl Transport>,
    code: u8,
    policy: FaultPolicy,
    override_request: Option<ActiveOverride>,
    clock: &impl Clock,
) -> ApplyOutcome {
    let Some(conn) = &mut reading.connection else {
        return ApplyOutcome::default();
    };
    let fault = Cell::new(None);
    let expired = Cell::new(None);
    let guard = |status: &Status| {
        if let Some(why) = policy.fault(status) {
            fault.set(Some(why));
        }
        if let Some(active) = override_request {
            let now = clock.now();
            if !active.active(now) {
                expired.set(Some(now));
            }
        }
        (fault.get().is_some() || expired.get().is_some()).then_some(7)
    };
    let result = ses::control::apply_speed_tracked(
        conn,
        code,
        ApplyOptions {
            pre_send: Some(&guard),
            ..ApplyOptions::default()
        },
        |sent| expected.last_sent = Some((sent, clock.now().instant)),
    );
    if let Err(error) = &result {
        log(format_args!(
            "error: {}: apply code {code}: {error:#}",
            expected.path.display()
        ));
    }
    let fault = fault.get();
    let expired = expired.get();
    reading.attempted = Some(if fault.is_some() || expired.is_some() {
        7
    } else {
        code
    });
    ApplyOutcome {
        failed: result.is_err(),
        fault,
        expired,
    }
}

fn decision_changed(previous: Decision, next: Decision) -> bool {
    previous.code != next.code
        || (previous.reason != next.reason
            && !matches!(
                (previous.reason, next.reason),
                (Reason::HoldingDown { .. }, Reason::HoldingDown { .. })
            ))
}

#[derive(Default)]
struct Signals {
    stop: Arc<AtomicBool>,
    reload: Arc<AtomicBool>,
    registered: Vec<SigId>,
}

impl Signals {
    fn install() -> Result<Self> {
        let mut signals = Self::default();
        for (signal, target) in [
            (SIGTERM, &signals.stop),
            (SIGINT, &signals.stop),
            (SIGHUP, &signals.reload),
        ] {
            let id = flag::register(signal, Arc::clone(target))
                .with_context(|| format!("install handler for signal {signal}"))?;
            signals.registered.push(id);
        }
        Ok(signals)
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for id in self.registered.drain(..) {
            low_level::unregister(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::curve::Failsafe;
    use crate::ses::test_util::{FakeTransport, OK, SendOutcome, config_page, status_page};
    use crate::smart::{DriveCollection, DriveTemperature};
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use std::fs;
    use std::rc::Rc;
    use tempfile::TempDir;

    impl Transport for Rc<RefCell<FakeTransport>> {
        fn recv_diag(&mut self, page: u8) -> Result<Vec<u8>> {
            self.borrow_mut().recv_diag(page)
        }

        fn send_diag(&mut self, data: &[u8]) -> Result<()> {
            self.borrow_mut().send_diag(data)
        }
    }

    struct TestClock {
        time: Cell<TickTime>,
        calls: Cell<usize>,
        advance_at: Cell<Option<usize>>,
    }

    impl TestClock {
        fn new(time: TickTime) -> Self {
            Self {
                time: Cell::new(time),
                calls: Cell::new(0),
                advance_at: Cell::new(None),
            }
        }

        fn expire_on_call(&self, call: usize) {
            self.advance_at.set(Some(call));
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> TickTime {
            let calls = self.calls.get();
            self.calls.set(calls + 1);
            if self.advance_at.get() == Some(calls) {
                self.sleep(Duration::from_secs(1));
            }
            self.time.get()
        }

        fn sleep(&self, duration: Duration) {
            let now = self.time.get();
            self.time.set(TickTime {
                instant: now.instant + duration,
                unix: now.unix + duration.as_secs(),
            });
        }
    }

    #[derive(Default)]
    struct FakeDevices {
        esm: Vec<Rc<RefCell<FakeTransport>>>,
        drive_temp: Option<i16>,
        drive_reads: u32,
        opens: usize,
        applied_when_second_opened: Vec<usize>,
        drive_sample_age: Duration,
        missing: Option<usize>,
        replaced: Option<usize>,
    }

    impl DeviceIo for FakeDevices {
        type Connection = Rc<RefCell<FakeTransport>>;

        fn discover(&mut self) -> Result<Vec<SesDev>> {
            Ok((0..self.esm.len())
                .filter(|index| self.missing != Some(*index))
                .map(|index| SesDev {
                    sg_path: format!("/dev/sg{index}").into(),
                    hctl: if self.replaced == Some(index) {
                        "replaced".into()
                    } else {
                        index.to_string()
                    },
                    vendor: "LENOVO".into(),
                    model: "ThinkServerSA120".into(),
                    rev: "1.00".into(),
                })
                .collect())
        }

        fn open(&mut self, dev: &SesDev) -> Result<Self::Connection> {
            self.opens += 1;
            let index = dev.hctl.parse::<usize>()?;
            if index == 1 {
                self.applied_when_second_opened
                    .push(self.esm[0].borrow().sent.len());
            }
            Ok(Rc::clone(&self.esm[index]))
        }

        fn configure_drives(&mut self, _: &[SesDev], _: Option<Duration>) -> Result<()> {
            Ok(())
        }

        fn drive_sample(&mut self, now: Instant) -> Option<Arc<DriveSample>> {
            self.drive_reads += 1;
            let mut report = DriveCollection::default();
            report
                .report
                .drives
                .extend(self.drive_temp.map(|temp_c| DriveTemperature {
                    dev: "/dev/sda".into(),
                    model: None,
                    serial: None,
                    temp_c,
                }));
            Some(Arc::new(DriveSample::new(
                now - self.drive_sample_age,
                report,
                &mut BTreeSet::new(),
            )))
        }
    }

    struct TestDaemon {
        daemon: Daemon<FakeDevices>,
        dir: TempDir,
        start: TickTime,
    }

    impl TestDaemon {
        fn new(cfg: Config, temps: &[u8]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let esm = temps
                .iter()
                .map(|&temp| {
                    let mut transport = FakeTransport::new([
                        (
                            1,
                            config_page(&[(0, &[(3, 1, "Cooling"), (4, 1, "Temps")])]),
                        ),
                        (2, shelf_status(1, temp, false, 0)),
                    ]);
                    transport.reflect_speed = true;
                    Rc::new(RefCell::new(transport))
                })
                .collect();
            let daemon = Daemon::new(
                cfg,
                RunDir::for_test(dir.path()).unwrap(),
                FakeDevices {
                    esm,
                    ..FakeDevices::default()
                },
            );
            Self {
                daemon,
                dir,
                start: SystemClock.now(),
            }
        }

        fn step(&mut self, seconds: u64) -> State {
            self.daemon
                .step(&TestClock::new(TickTime {
                    instant: self.start.instant + Duration::from_secs(seconds),
                    unix: self.start.unix + seconds,
                }))
                .unwrap();
            runstate::read_state(self.dir.path()).unwrap().unwrap()
        }

        fn status(&mut self, index: usize, code: u8, temp: u8, fan_fail: bool, flags: u8) {
            self.daemon.io.esm[index]
                .borrow_mut()
                .pages
                .insert(2, shelf_status(code, temp, fan_fail, flags));
        }

        fn applied(&self, index: usize) -> Vec<u8> {
            self.daemon.io.esm[index]
                .borrow()
                .sent
                .iter()
                .map(|packet| {
                    // The first individual cooling element follows the overall element.
                    packet[15] & 7
                })
                .collect()
        }

        fn set_override(&self, code: u8, expires_at_unix: u64) {
            let request = Override {
                code,
                expires_at_unix,
            };
            fs::write(
                self.dir.path().join("override"),
                serde_json::to_vec(&request).unwrap(),
            )
            .unwrap();
        }
    }

    fn shelf_status(code: u8, temp: u8, fan_fail: bool, flags: u8) -> Vec<u8> {
        let fan = [1, 0, 100, 0x20 | (u8::from(fan_fail) << 6) | code];
        status_page(flags, &[OK, fan, OK, [1, 0, temp + 20, 0]])
    }

    #[test]
    fn reapplies_after_an_esm_reset_and_refreshes_each_device_after_five_minutes() {
        let mut shelf = TestDaemon::new(Config::default(), &[40, 38]);
        assert_eq!(shelf.step(0).decision.code, 3);
        assert_eq!(shelf.applied(0), [3]);
        assert_eq!(shelf.applied(1), [3]);
        shelf.step(5);
        assert_eq!(shelf.applied(0), [3]);
        shelf.status(0, 1, 40, false, 0);
        shelf.step(10);
        assert_eq!(shelf.applied(0), [3, 3]);
        assert_eq!(shelf.applied(1), [3]);
        shelf.step(300);
        assert_eq!(shelf.applied(1), [3]);
        shelf.step(301);
        assert_eq!(shelf.applied(0), [3, 3]);
        assert_eq!(shelf.applied(1), [3, 3]);
        shelf.step(311);
        assert_eq!(shelf.applied(0), [3, 3, 3]);
    }

    #[test]
    fn state_reports_the_maximum_weighted_temperature_and_readback() {
        let mut cfg = Config::default();
        cfg.drives.weight_offset_c = 2.0;
        let mut shelf = TestDaemon::new(cfg, &[31, 38]);
        shelf.daemon.io.drive_temp = Some(42);
        let initial = shelf.step(0);
        assert_eq!(initial.decision.code, 4);
        assert_eq!(initial.max_temp_c, Some(44.0));
        assert_eq!(initial.updated_unix, shelf.start.unix);
        assert!(initial.override_request.is_none());
        let latest = shelf.step(10);
        assert_eq!(latest.devices.len(), 2);
        assert_eq!(latest.devices[1].dev, Path::new("/dev/sg1"));
        assert_eq!(latest.devices[1].thermal.fans[0].actual_code, 4);
        assert_eq!(latest.devices[1].thermal.temps[0].temp_c, Some(38));
        assert_eq!(shelf.daemon.io.drive_reads, 2);
        let state: serde_json::Value =
            serde_json::from_slice(&fs::read(shelf.dir.path().join("state.json")).unwrap())
                .unwrap();
        assert_eq!(state["decision"]["reason"]["kind"], "curve");
        assert!(state["override"].is_null());
        assert_eq!(state["devices"][1]["fans"][0]["actual_code"], 4);
    }

    #[test]
    fn honors_override_and_does_not_extend_its_capped_expiry() {
        let mut cfg = Config::default();
        cfg.overrides.max_minutes = 1;
        let mut shelf = TestDaemon::new(cfg, &[31]);
        let start = shelf.start.unix;
        shelf.step(0);
        shelf.set_override(5, start + 3_600);
        let deadline = start + 61;
        for seconds in [1, 30, 60] {
            let state = shelf.step(seconds);
            assert_eq!(
                state.decision,
                Decision {
                    code: 5,
                    reason: Reason::Override { until: deadline }
                }
            );
            assert_eq!(state.override_request.unwrap().expires_at_unix, deadline);
        }
        let state = shelf.step(61);
        assert!(!shelf.dir.path().join("override").exists());
        assert!(state.override_request.is_none());
        assert_eq!(state.decision.reason, Reason::HoldingDown { remaining: 5 });
        assert_eq!(shelf.applied(0), [1, 5]);
    }

    #[test]
    fn removes_stale_override() {
        let mut shelf = TestDaemon::new(Config::default(), &[34]);
        shelf.set_override(5, shelf.start.unix - 1);
        let state = shelf.step(0);
        assert!(!shelf.dir.path().join("override").exists());
        assert!(state.override_request.is_none());
        assert_eq!(
            state.decision,
            Decision {
                code: 1,
                reason: Reason::Curve
            }
        );
        assert_eq!(shelf.applied(0), [1]);
    }

    #[test]
    fn failsafe_uses_faults_from_any_device_and_skips_disabled_smart() {
        for (fan_fail, flags, why) in [
            (true, 0, Failsafe::FanFailure),
            (false, 0x02, Failsafe::EnclosureCritical),
            (false, 0x01, Failsafe::EnclosureCritical),
        ] {
            let mut cfg = Config::default();
            cfg.drives.enabled = false;
            let mut shelf = TestDaemon::new(cfg, &[30, 31]);
            shelf.status(1, 1, 31, fan_fail, flags);
            shelf.set_override(2, shelf.start.unix + 30);
            let state = shelf.step(0);
            assert_eq!(
                state.decision,
                Decision {
                    code: 7,
                    reason: Reason::Failsafe(why)
                }
            );
            assert_eq!(state.override_request.unwrap().code, 2);
            assert_eq!(shelf.applied(0), [7]);
            assert_eq!(shelf.applied(1), [7]);
            assert_eq!(shelf.daemon.io.drive_reads, 0);
        }
    }

    #[test]
    fn apply_errors_count_as_failures_on_the_next_tick() {
        let mut cfg = Config::default();
        cfg.failsafe.max_read_failures = 2;
        let mut shelf = TestDaemon::new(cfg, &[40]);
        shelf.daemon.io.esm[0]
            .borrow_mut()
            .send_outcomes
            .extend([SendOutcome::CheckCondition; 6]);
        assert_eq!(shelf.step(0).decision.code, 3);
        assert_eq!(shelf.step(10).decision.code, 3);
        assert_eq!(
            shelf.step(20).decision.reason,
            Reason::Failsafe(Failsafe::ReadFailures)
        );
        assert_eq!(shelf.applied(0), [3, 3, 3, 3, 3, 3, 7]);
    }

    #[test]
    fn invalid_reload_keeps_config_and_valid_reload_preserves_the_current_speed() {
        let mut shelf = TestDaemon::new(Config::default(), &[55]);
        let config_path = shelf.dir.path().join("config.toml");
        assert_eq!(shelf.step(0).decision.code, 7);
        fs::write(&config_path, "interval_secs = 0").unwrap();
        assert!(shelf.daemon.reload(&config_path).is_err());
        assert_eq!(shelf.daemon.controller.config().interval_secs, 10);
        fs::write(
            &config_path,
            "interval_secs = 5\ndevices = [\"/dev/sg999\"]\n[curve]\ndown_delay_ticks = 2",
        )
        .unwrap();
        shelf.daemon.reload(&config_path).unwrap();
        assert_eq!(shelf.daemon.controller.config().interval_secs, 5);
        assert!(shelf.daemon.controller.config().devices.is_empty());
        shelf.status(0, 7, 30, false, 0);
        let decision = shelf.step(5).decision;
        assert_eq!(
            decision,
            Decision {
                code: 7,
                reason: Reason::HoldingDown { remaining: 1 }
            }
        );
    }

    #[test]
    fn shutdown_applies_on_exit_to_all_devices_and_removes_state() {
        let mut cfg = Config::default();
        cfg.failsafe.on_exit = 6;
        let mut shelf = TestDaemon::new(cfg, &[30, 31]);
        shelf.step(0);
        shelf.daemon.shutdown(&TestClock::new(shelf.start)).unwrap();
        assert_eq!(shelf.applied(0), [1, 6]);
        assert_eq!(shelf.applied(1), [1, 6]);
        assert!(runstate::read_state(shelf.dir.path()).unwrap().is_none());
    }

    #[test]
    fn control_uses_names_only_on_startup_and_reuses_the_open_handle() {
        let mut shelf = TestDaemon::new(Config::default(), &[40]);
        shelf.step(0);
        assert_eq!(shelf.daemon.io.opens, 1);
        shelf.step(10);
        let packet_reads = &shelf.daemon.io.esm[0].borrow().received;
        assert_eq!(packet_reads.iter().filter(|&&page| page == 7).count(), 1);
    }

    #[test]
    fn raw_smart_temperature_trips_even_with_a_negative_curve_offset() {
        let mut cfg = Config::default();
        cfg.drives.weight_offset_c = -10.0;
        let mut shelf = TestDaemon::new(cfg, &[30]);
        shelf.step(0);
        shelf.daemon.io.drive_temp = Some(58);
        shelf.set_override(1, shelf.start.unix + 120);
        let state = shelf.step(30);
        assert_eq!(state.max_temp_c, Some(48.0));
        assert_eq!(
            state.decision.reason,
            Reason::Failsafe(Failsafe::CriticalTemperature)
        );
        assert_eq!(shelf.applied(0), [1, 7]);
    }

    #[test]
    fn a_missing_or_failed_sensor_blocks_step_down_and_all_missing_is_a_read_failure() {
        let mut cfg = Config::default();
        cfg.curve.down_delay_ticks = 1;
        cfg.failsafe.max_read_failures = 1;
        let mut shelf = TestDaemon::new(cfg, &[40, 40]);
        shelf.daemon.io.drive_temp = Some(30);
        assert_eq!(shelf.step(0).decision.code, 3);
        shelf.status(1, 3, 30, false, 0);
        for (seconds, sensor) in [(10, [1, 0, 0, 0]), (20, [1, 0x40, 50, 0])] {
            shelf.daemon.io.esm[0]
                .borrow_mut()
                .pages
                .insert(2, status_page(0, &[OK, [1, 0, 100, 0x23], OK, sensor]));
            let state = shelf.step(seconds);
            assert_eq!(state.decision.code, 3);
            assert!(state.degraded);
        }
        for esm in shelf.daemon.io.esm.iter().take(2) {
            esm.borrow_mut().pages.insert(
                2,
                status_page(0, &[OK, [1, 0, 100, 0x23], OK, [1, 0, 0, 0]]),
            );
        }
        assert_eq!(
            shelf.step(30).decision.reason,
            Reason::Failsafe(Failsafe::ReadFailures)
        );
    }

    #[test]
    fn missing_and_replaced_devices_stay_expected_and_are_never_written() {
        let mut cfg = Config::default();
        cfg.failsafe.max_read_failures = 1;
        let mut shelf = TestDaemon::new(cfg, &[40, 30]);
        shelf.step(0);
        shelf.daemon.io.missing = Some(0);
        let state = shelf.step(10);
        assert_eq!(
            state.decision.reason,
            Reason::Failsafe(Failsafe::ReadFailures)
        );
        assert_eq!(state.devices.len(), 2);
        assert!(state.devices[0].read_error.is_some());
        shelf.daemon.io.missing = None;
        shelf.daemon.io.replaced = Some(0);
        let state = shelf.step(20);
        assert_eq!(
            state.decision.reason,
            Reason::Failsafe(Failsafe::ReadFailures)
        );
        assert!(state.devices[0].read_error.is_some());
        assert_eq!(shelf.applied(0), [3]);
        assert_eq!(shelf.applied(1), [3, 7]);
    }

    #[test]
    fn fresh_ses_faults_raise_the_send_and_latch_failsafe() {
        use crate::ses::test_util::RecvOutcome;
        for (temp, fan_fail, flags, why) in [
            (58, false, 0, Failsafe::CriticalTemperature),
            (30, true, 0, Failsafe::FanFailure),
            (30, false, 0x02, Failsafe::EnclosureCritical),
            (30, false, 0x01, Failsafe::EnclosureCritical),
        ] {
            let mut shelf = TestDaemon::new(Config::default(), &[30, 30]);
            shelf.daemon.io.esm[0].borrow_mut().recv_outcomes.insert(
                2,
                [
                    RecvOutcome::Current,
                    RecvOutcome::Page(shelf_status(1, temp, fan_fail, flags)),
                ]
                .into(),
            );
            let state = shelf.step(0);
            assert_eq!(shelf.applied(0), [7]);
            assert_eq!(shelf.applied(1), [7]);
            assert_eq!(state.devices[0].last_sent_code, Some(7));
            assert_eq!(state.decision.reason, Reason::Failsafe(why));
            assert_eq!(shelf.step(10).decision.code, 1);
        }
    }

    #[test]
    fn three_readback_mismatches_block_step_down_without_spinning() {
        let mut cfg = Config::default();
        cfg.curve.down_delay_ticks = 1;
        let mut shelf = TestDaemon::new(cfg, &[40]);
        shelf.daemon.io.esm[0].borrow_mut().reflect_speed = false;
        assert_eq!(shelf.step(0).decision.code, 3);
        assert!(!shelf.step(10).degraded);
        assert!(!shelf.step(20).degraded);
        shelf.status(0, 1, 30, false, 0);
        let state = shelf.step(30);
        assert!(state.degraded);
        assert_eq!(state.decision.code, 3);
        assert_eq!(shelf.applied(0), [3, 3, 3, 3]);
        shelf.status(0, 3, 30, false, 0);
        assert_eq!(shelf.step(40).decision.code, 2);
    }

    #[test]
    fn shutdown_stays_high_after_bad_telemetry_or_failsafe_and_times_out_on_mismatch() {
        for (temp, flags, expected) in [(30, 2, 7), (30, 0, 2)] {
            let mut cfg = Config::default();
            cfg.failsafe.on_exit = 2;
            let mut shelf = TestDaemon::new(cfg, &[temp]);
            shelf.status(0, 1, temp, false, flags);
            shelf.step(0);
            shelf.daemon.io.esm[0].borrow_mut().reflect_speed = false;
            shelf.status(0, 1, temp, false, flags);
            let clock = TestClock::new(shelf.start);
            assert!(shelf.daemon.shutdown(&clock).is_err());
            assert_eq!(shelf.applied(0).last(), Some(&expected));
            assert_eq!(
                clock.now().instant.duration_since(shelf.start.instant),
                Duration::from_secs(10)
            );
        }

        let mut cfg = Config::default();
        cfg.failsafe.on_exit = 2;
        let mut shelf = TestDaemon::new(cfg, &[30, 30]);
        shelf.step(0);
        shelf.daemon.io.missing = Some(0);
        shelf.step(10);
        assert!(shelf.daemon.shutdown(&TestClock::new(shelf.start)).is_err());
        assert_eq!(shelf.applied(1).last(), Some(&7));
    }

    #[test]
    fn expiry_during_ses_reads_cannot_send_the_old_low_override() {
        let mut shelf = TestDaemon::new(Config::default(), &[48]);
        shelf.step(0);
        shelf.set_override(1, shelf.start.unix + 11);
        let clock = TestClock::new(TickTime {
            instant: shelf.start.instant + Duration::from_secs(10),
            unix: shelf.start.unix + 10,
        });
        // The decision sees the active override. The pre-send check sees expiry.
        clock.expire_on_call(2);
        shelf.daemon.step(&clock).unwrap();
        assert!(shelf.applied(0).iter().all(|&code| code >= 5));
        assert!(!shelf.dir.path().join("override").exists());
    }
    #[test]
    fn a_known_thermal_fault_is_sent_before_sampling_the_next_device() {
        let mut shelf = TestDaemon::new(Config::default(), &[58, 30]);
        assert_eq!(shelf.step(0).decision.code, 7);
        assert_eq!(shelf.daemon.io.applied_when_second_opened, [1]);
    }

    #[test]
    fn an_aged_smart_cache_blocks_downward_overrides_without_a_read_failure() {
        let mut cfg = Config::default();
        cfg.failsafe.max_read_failures = 1;
        let mut shelf = TestDaemon::new(cfg, &[40]);
        assert_eq!(shelf.step(0).decision.code, 3);
        shelf.status(0, 3, 30, false, 0);
        shelf.set_override(1, shelf.start.unix + 300);
        shelf.daemon.io.drive_sample_age = Duration::from_secs(91);
        let state = shelf.step(10);
        assert!(state.degraded);
        assert_eq!(state.decision.code, 3);
        shelf.daemon.io.drive_sample_age = Duration::ZERO;
        assert_eq!(shelf.step(20).decision.code, 1);
    }

    #[test]
    fn shutdown_polls_until_the_old_readback_settles() {
        use crate::ses::test_util::RecvOutcome;
        let mut cfg = Config::default();
        cfg.failsafe.on_exit = 6;
        let mut shelf = TestDaemon::new(cfg, &[30]);
        shelf.step(0);
        shelf.daemon.io.esm[0].borrow_mut().recv_outcomes.insert(
            2,
            [
                RecvOutcome::Current,
                RecvOutcome::Page(shelf_status(1, 30, false, 0)),
            ]
            .into(),
        );
        let clock = TestClock::new(shelf.start);
        shelf.daemon.shutdown(&clock).unwrap();
        assert!(clock.now().instant > shelf.start.instant);
        assert_eq!(shelf.applied(0), [1, 6]);
    }

    #[test]
    fn override_expiry_survives_a_wall_clock_rollback_during_the_run() {
        let mut shelf = TestDaemon::new(Config::default(), &[30]);
        shelf.step(0);
        shelf.set_override(5, shelf.start.unix + 20);
        assert_eq!(shelf.step(10).decision.code, 5);
        let clock = TestClock::new(TickTime {
            instant: shelf.start.instant + Duration::from_secs(21),
            unix: shelf.start.unix + 5,
        });
        shelf.daemon.step(&clock).unwrap();
        assert!(!shelf.dir.path().join("override").exists());
    }
    #[test]
    fn fresh_fault_on_later_device_raises_peers_already_serviced() {
        use crate::ses::test_util::RecvOutcome;
        let mut shelf = TestDaemon::new(Config::default(), &[30, 30]);
        shelf.daemon.io.esm[1].borrow_mut().recv_outcomes.insert(
            2,
            [
                RecvOutcome::Current,
                RecvOutcome::Page(shelf_status(1, 59, false, 0)),
            ]
            .into(),
        );
        assert_eq!(
            shelf.step(0).decision.reason,
            Reason::Failsafe(Failsafe::CriticalTemperature)
        );
        assert_eq!(shelf.applied(0), [1, 7]);
        assert_eq!(shelf.applied(1), [7]);
    }

    #[test]
    fn shutdown_raises_peers_when_a_later_device_reports_a_fresh_fault() {
        let mut cfg = Config::default();
        cfg.failsafe.on_exit = 2;
        let mut shelf = TestDaemon::new(cfg, &[30, 30]);
        shelf.step(0);
        shelf.status(1, 1, 58, false, 0);
        shelf.daemon.shutdown(&TestClock::new(shelf.start)).unwrap();
        assert_eq!(shelf.applied(0), [1, 2, 7]);
        assert_eq!(shelf.applied(1), [1, 7]);
    }
}
