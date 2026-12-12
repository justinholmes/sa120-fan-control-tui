use crate::discover::SesDev;
use crate::ses::{Element, ElementKind, Occupancy, Status, StatusCode, StatusFlags};
use crate::smart::DriveTemperature;
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::path::Path;

#[derive(Serialize)]
pub(crate) struct StatusReport<'a> {
    pub devices: Vec<DeviceStatus<'a>>,
    pub drives: Vec<DriveTemperature>,
}

#[derive(Serialize)]
pub(crate) struct DeviceStatus<'a> {
    dev: &'a Path,
    hctl: &'a str,
    vendor: &'a str,
    model: &'a str,
    rev: &'a str,
    generation: u32,
    #[serde(with = "EnclosureFlags")]
    flags: StatusFlags,
    #[serde(flatten)]
    thermal: ThermalStatus,
    psus: Vec<PowerSupply<'a>>,
    volts: Vec<Voltage<'a>>,
    slots: Slots,
}

#[derive(Serialize)]
#[serde(remote = "StatusFlags")]
struct EnclosureFlags {
    invop: bool,
    info: bool,
    non_crit: bool,
    crit: bool,
    unrecov: bool,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct ThermalStatus {
    pub fans: Vec<Fan>,
    pub temps: Vec<Temperature>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Fan {
    pub label: String,
    pub rpm: u32,
    pub actual_code: u8,
    pub fail: bool,
    pub off: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Temperature {
    pub label: String,
    pub temp_c: Option<i16>,
    pub fail: bool,
    pub ot_warning: bool,
    pub ot_failure: bool,
    pub ut_warning: bool,
    pub ut_failure: bool,
}

impl ThermalStatus {
    pub(crate) fn new(status: &Status) -> Self {
        let fans = status
            .fans()
            .filter_map(|element| match element.kind {
                ElementKind::Cooling {
                    rpm,
                    actual_code,
                    fail,
                    off,
                    ..
                } => Some(Fan {
                    label: element_label(element).to_owned(),
                    rpm,
                    actual_code,
                    fail,
                    off,
                }),
                _ => None,
            })
            .collect();
        let temps = status
            .temps()
            .filter_map(|element| match element.kind {
                ElementKind::TempSensor {
                    temp_c,
                    fail,
                    ot_warning,
                    ot_failure,
                    ut_warning,
                    ut_failure,
                    ..
                } => Some(Temperature {
                    label: element_label(element).to_owned(),
                    temp_c,
                    fail,
                    ot_warning,
                    ot_failure,
                    ut_warning,
                    ut_failure,
                }),
                _ => None,
            })
            .collect();
        Self { fans, temps }
    }
}

#[derive(Serialize)]
struct PowerSupply<'a> {
    label: &'a str,
    status: &'static str,
    fail: bool,
    ac_fail: bool,
    dc_fail: bool,
}

#[derive(Serialize)]
struct Voltage<'a> {
    label: &'a str,
    volts: f64,
    warn_over: bool,
    warn_under: bool,
    crit_over: bool,
    crit_under: bool,
}

#[derive(Default, Serialize)]
struct Slots {
    present: usize,
    absent: usize,
    unknown: usize,
    fault: usize,
}

impl<'a> DeviceStatus<'a> {
    pub fn new(dev: &'a SesDev, status: &'a Status) -> Self {
        let mut report = Self {
            dev: &dev.sg_path,
            hctl: &dev.hctl,
            vendor: &dev.vendor,
            model: &dev.model,
            rev: &dev.rev,
            generation: status.generation,
            flags: status.flags,
            thermal: ThermalStatus::new(status),
            psus: Vec::new(),
            volts: Vec::new(),
            slots: Slots::default(),
        };
        for element in status.individuals() {
            let label = element_label(element);
            match element.kind {
                ElementKind::PowerSupply {
                    fail,
                    ac_fail,
                    dc_fail,
                    ..
                } => {
                    report.psus.push(PowerSupply {
                        label,
                        status: status_name(element.status_code),
                        fail,
                        ac_fail,
                        dc_fail,
                    });
                }
                ElementKind::VoltageSensor {
                    volts,
                    warn_over,
                    warn_under,
                    crit_over,
                    crit_under,
                } => {
                    report.volts.push(Voltage {
                        label,
                        volts,
                        warn_over,
                        warn_under,
                        crit_over,
                        crit_under,
                    });
                }
                ElementKind::Slot {
                    occupancy,
                    fault_sensed,
                } => {
                    match occupancy {
                        Occupancy::Present => report.slots.present += 1,
                        Occupancy::Absent => report.slots.absent += 1,
                        Occupancy::Unknown => report.slots.unknown += 1,
                    }
                    if fault_sensed
                        || matches!(
                            element.status_code,
                            StatusCode::Critical
                                | StatusCode::NonCritical
                                | StatusCode::Unrecoverable
                        )
                    {
                        report.slots.fault += 1;
                    }
                }
                ElementKind::Cooling { .. }
                | ElementKind::TempSensor { .. }
                | ElementKind::Raw(_) => (),
            }
        }
        report
    }

    fn is_critical(&self) -> bool {
        self.flags.crit
            || self.flags.unrecov
            || self.thermal.fans.iter().any(|fan| fan.fail)
            || self.thermal.temps.iter().any(|temp| temp.ot_failure)
    }

    fn write_human(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(
            out,
            "{}  {}  {} {} rev {}  generation {}",
            self.dev.display(),
            self.hctl,
            self.vendor,
            self.model,
            self.rev,
            self.generation
        )?;
        let flags = active_flags([
            (self.flags.invop, "INVOP"),
            (self.flags.info, "INFO"),
            (self.flags.non_crit, "NONCRIT"),
            (self.flags.crit, "CRIT"),
            (self.flags.unrecov, "UNRECOV"),
        ]);
        writeln!(out, "  Enclosure flags  {flags}")?;

        writeln!(
            out,
            "  {:<24} {:>7} {:>6} {:>5} {:>5}",
            "Fans", "RPM", "Code", "Fail", "Off"
        )?;
        for fan in &self.thermal.fans {
            writeln!(
                out,
                "  {:<24} {:>7} {:>6} {:>5} {:>5}",
                fan.label,
                fan.rpm,
                fan.actual_code,
                yes_no(fan.fail),
                yes_no(fan.off)
            )?;
        }

        writeln!(out, "  {:<24} {:>7}  Flags", "Temperatures", "°C")?;
        for temp in &self.thermal.temps {
            let flags = active_flags([
                (temp.fail, "FAIL"),
                (temp.ot_warning, "OT WARNING"),
                (temp.ot_failure, "OT FAILURE"),
                (temp.ut_warning, "UT WARNING"),
                (temp.ut_failure, "UT FAILURE"),
            ]);
            writeln!(
                out,
                "  {:<24} {:>7}  {flags}",
                temp.label,
                degrees(temp.temp_c)
            )?;
        }

        writeln!(
            out,
            "  {:<24} {:<17} {:>5} {:>8} {:>8}",
            "PSUs", "Status", "Fail", "AC fail", "DC fail"
        )?;
        for psu in &self.psus {
            writeln!(
                out,
                "  {:<24} {:<17} {:>5} {:>8} {:>8}",
                psu.label,
                psu.status,
                yes_no(psu.fail),
                yes_no(psu.ac_fail),
                yes_no(psu.dc_fail)
            )?;
        }

        writeln!(out, "  {:<24} {:>7}  Flags", "Voltages", "V")?;
        for volt in &self.volts {
            let flags = active_flags([
                (volt.warn_over, "OVER WARNING"),
                (volt.warn_under, "UNDER WARNING"),
                (volt.crit_over, "OVER CRITICAL"),
                (volt.crit_under, "UNDER CRITICAL"),
            ]);
            writeln!(out, "  {:<24} {:>7.2}  {flags}", volt.label, volt.volts)?;
        }
        let Slots {
            present,
            absent,
            unknown,
            fault,
        } = self.slots;
        writeln!(
            out,
            "  Slots  {present} present, {absent} absent, {unknown} unknown, {fault} fault"
        )
    }
}

impl StatusReport<'_> {
    pub fn exit_code(&self, had_errors: bool) -> u8 {
        if self.devices.iter().any(DeviceStatus::is_critical) {
            2
        } else {
            u8::from(had_errors)
        }
    }

    pub fn write_human(&self, out: &mut impl Write, show_drives: bool) -> io::Result<()> {
        for device in &self.devices {
            device.write_human(out)?;
            writeln!(out)?;
        }
        if show_drives {
            writeln!(out, "{:<14} {:>5}  {:<32} SERIAL", "Drives", "°C", "MODEL")?;
            for drive in &self.drives {
                writeln!(
                    out,
                    "{:<14} {:>5}  {:<32} {}",
                    drive.dev.display(),
                    drive.temp_c,
                    drive.model.as_deref().unwrap_or("-"),
                    drive.serial.as_deref().unwrap_or("-")
                )?;
            }
        }
        Ok(())
    }
}

fn element_label(element: &Element) -> &str {
    element
        .label
        .as_deref()
        .unwrap_or_else(|| element.elem_type.name())
}

fn status_name(code: StatusCode) -> &'static str {
    match code {
        StatusCode::Unsupported => "unsupported",
        StatusCode::Ok => "ok",
        StatusCode::Critical => "critical",
        StatusCode::NonCritical => "non-critical",
        StatusCode::Unrecoverable => "unrecoverable",
        StatusCode::NotInstalled => "not installed",
        StatusCode::Unknown => "unknown",
        StatusCode::NotAvailable => "not available",
        StatusCode::NoAccessAllowed => "no access allowed",
        StatusCode::Other(_) => "reserved",
    }
}

fn active_flags<const N: usize>(flags: [(bool, &str); N]) -> String {
    let active: Vec<_> = flags
        .into_iter()
        .filter_map(|(set, name)| set.then_some(name))
        .collect();
    if active.is_empty() {
        "-".to_owned()
    } else {
        active.join(", ")
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn degrees(value: Option<i16>) -> String {
    value.map_or_else(|| "-".to_owned(), |temp| temp.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ses::{read_all, test_util::FakeTransport};
    use serde_json::{Value, json};

    fn device() -> SesDev {
        SesDev {
            sg_path: "/dev/sg2".into(),
            hctl: "3:0:2:0".into(),
            vendor: "LENOVO".into(),
            model: "ThinkServerSA120".into(),
            rev: "1.00".into(),
        }
    }

    fn status(flags: u8, fan: u8, temperature: u8) -> Status {
        fn page(code: u8, flags: u8, body: &[u8]) -> Vec<u8> {
            let mut page = vec![code, flags];
            page.extend(u16::try_from(body.len() + 4).unwrap().to_be_bytes());
            page.extend(42_u32.to_be_bytes());
            page.extend(body);
            page
        }

        let mut config = vec![0; 40];
        config[2..4].copy_from_slice(&[5, 36]);
        config.extend([
            0x03, 1, 0, 0, // fan
            0x04, 1, 0, 0, // temperature
            0x02, 1, 0, 0, // PSU
            0x12, 1, 0, 0, // voltage
            0x17, 4, 0, 0, // array slots
        ]);
        let ok = [1, 0, 0, 0];
        let elements = [
            ok,
            [1, 0, 200, fan],
            ok,
            [1, 0, 54, temperature],
            ok,
            [3, 0, 0, 0x43],
            ok,
            [1, 0, 4, 176],
            ok,
            ok,
            [5, 0, 0, 0],
            [6, 0, 0, 0],
            [1, 0, 0, 0x40],
        ];
        read_all(&mut FakeTransport::new([
            (1, page(1, 0, &config)),
            (2, page(2, flags, elements.as_flattened())),
        ]))
        .unwrap()
    }

    #[test]
    fn monitoring_exit_codes() {
        let dev = device();
        for (flags, fan, temp, errors, expected) in [
            (0, 0x10, 0x07, false, 0),
            (0x1c, 0, 0, false, 0),
            (0, 0, 0, true, 1),
            (0x02, 0, 0, false, 2),
            (0x01, 0, 0, true, 2),
            (0, 0x40, 0, false, 2),
            (0, 0, 0x08, false, 2),
        ] {
            let healthy = status(0, 0, 0);
            let sample = status(flags, fan, temp);
            let report = StatusReport {
                devices: vec![
                    DeviceStatus::new(&dev, &healthy),
                    DeviceStatus::new(&dev, &sample),
                ],
                drives: Vec::new(),
            };
            assert_eq!(
                report.exit_code(errors),
                expected,
                "{flags:#x} {fan:#x} {temp:#x}"
            );
        }
    }

    #[test]
    fn serializes_status_read_from_ses_pages() {
        let dev = device();
        let status = status(0x06, 0x53, 0x04);
        let report = StatusReport {
            devices: vec![DeviceStatus::new(&dev, &status)],
            drives: vec![DriveTemperature {
                dev: "/dev/sda".into(),
                model: Some("ST8000NM0075".into()),
                serial: Some("ZA1TEST2".into()),
                temp_c: 31,
            }],
        };
        let value: Value = serde_json::to_value(report).unwrap();
        assert_eq!(
            value["drives"],
            json!([
                {"dev": "/dev/sda", "model": "ST8000NM0075", "serial": "ZA1TEST2", "temp_c": 31}
            ])
        );
        assert_eq!(value["devices"].as_array().unwrap().len(), 1);
        assert_eq!(
            value["devices"][0],
            json!({
                "dev": "/dev/sg2", "hctl": "3:0:2:0",
                "vendor": "LENOVO", "model": "ThinkServerSA120", "rev": "1.00",
                "generation": 42,
                "flags": {"invop": false, "info": false, "non_crit": true, "crit": true, "unrecov": false},
                "fans": [{"label": "Fan 1", "rpm": 2000, "actual_code": 3, "fail": true, "off": true}],
                "temps": [{
                    "label": "Temp Sensor 1", "temp_c": 34, "fail": false,
                    "ot_warning": true, "ot_failure": false, "ut_warning": false, "ut_failure": false
                }],
                "psus": [{"label": "Power Supply 1", "status": "non-critical", "fail": true, "ac_fail": true, "dc_fail": true}],
                "volts": [{
                    "label": "Voltage Sensor 1", "volts": 12.0,
                    "warn_over": false, "warn_under": false, "crit_over": false, "crit_under": false
                }],
                "slots": {"present": 2, "absent": 1, "unknown": 1, "fault": 1}
            })
        );
    }
}
