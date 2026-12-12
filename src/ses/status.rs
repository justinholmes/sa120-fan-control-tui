//! Enclosure Status diagnostic page (0x02).

use super::{Config, ElementType, Page, PageLengthError, STATUS_PAGE, check_generation};
use anyhow::{Context, Result, ensure};

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub generation: u32,
    pub flags: StatusFlags,
    pub elements: Vec<Element>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StatusFlags {
    pub invop: bool,
    pub info: bool,
    pub non_crit: bool,
    pub crit: bool,
    pub unrecov: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Element {
    /// Index into `Config::types`.
    pub type_index: usize,
    pub elem_type: ElementType,
    pub subenc_id: u8,
    /// Zero-based individual index within the type header. Overall elements use zero.
    pub index_in_type: usize,
    pub overall: bool,
    pub label: Option<String>,
    pub status_code: StatusCode,
    pub prdfail: bool,
    pub disabled: bool,
    pub swap: bool,
    pub kind: ElementKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StatusCode {
    Unsupported,
    Ok,
    Critical,
    NonCritical,
    Unrecoverable,
    NotInstalled,
    Unknown,
    NotAvailable,
    NoAccessAllowed,
    Other(u8),
}

impl From<u8> for StatusCode {
    fn from(code: u8) -> Self {
        match code {
            0 => Self::Unsupported,
            1 => Self::Ok,
            2 => Self::Critical,
            3 => Self::NonCritical,
            4 => Self::Unrecoverable,
            5 => Self::NotInstalled,
            6 => Self::Unknown,
            7 => Self::NotAvailable,
            8 => Self::NoAccessAllowed,
            _ => Self::Other(code),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ElementKind {
    Cooling {
        rpm: u32,
        ident: bool,
        hot_swap: bool,
        fail: bool,
        requested_on: bool,
        off: bool,
        actual_code: u8,
    },
    TempSensor {
        temp_c: Option<i16>,
        ident: bool,
        fail: bool,
        ot_failure: bool,
        ot_warning: bool,
        ut_failure: bool,
        ut_warning: bool,
    },
    PowerSupply {
        ident: bool,
        dc_over_volt: bool,
        dc_under_volt: bool,
        dc_over_current: bool,
        hot_swap: bool,
        fail: bool,
        requested_on: bool,
        off: bool,
        overtemp_fail: bool,
        temp_warn: bool,
        ac_fail: bool,
        dc_fail: bool,
    },
    VoltageSensor {
        volts: f64,
        warn_over: bool,
        warn_under: bool,
        crit_over: bool,
        crit_under: bool,
    },
    Slot {
        occupancy: Occupancy,
        fault_sensed: bool,
    },
    Raw([u8; 4]),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Occupancy {
    Present,
    Absent,
    Unknown,
}

impl Status {
    pub fn parse(config: &Config, data: &[u8]) -> Result<Self> {
        let Page {
            generation,
            byte1,
            body: mut descriptors,
        } = Page::parse(data, STATUS_PAGE)?;
        check_generation(config.generation, generation)?;
        let element_count = config.element_count();
        ensure!(
            descriptors.len() == 4 * element_count,
            PageLengthError(format!(
                "SES enclosure status length mismatch: expected {} descriptor bytes, got {}",
                4 * element_count,
                descriptors.len()
            ))
        );
        let flags = StatusFlags {
            invop: bit(byte1, 4),
            info: bit(byte1, 3),
            non_crit: bit(byte1, 2),
            crit: bit(byte1, 1),
            unrecov: bit(byte1, 0),
        };
        let mut elements = Vec::with_capacity(element_count);
        for (type_index, header) in config.types.iter().enumerate() {
            for ordinal in 0..=usize::from(header.possible) {
                let (&raw, rest) = descriptors
                    .split_first_chunk::<4>()
                    .context("truncated SES status element")?;
                descriptors = rest;
                let status_code = StatusCode::from(raw[0] & 0x0f);
                let index_in_type = ordinal.saturating_sub(1);
                elements.push(Element {
                    type_index,
                    elem_type: header.elem_type,
                    subenc_id: header.subenc_id,
                    index_in_type,
                    overall: ordinal == 0,
                    label: Some(format!("{} {}", header.elem_type.name(), index_in_type + 1)),
                    status_code,
                    prdfail: bit(raw[0], 6),
                    disabled: bit(raw[0], 5),
                    swap: bit(raw[0], 4),
                    kind: ElementKind::decode(header.elem_type, status_code, raw),
                });
            }
        }
        Ok(Self {
            generation,
            flags,
            elements,
        })
    }

    pub fn individuals(&self) -> impl Iterator<Item = &Element> {
        self.elements.iter().filter(|element| !element.overall)
    }

    pub fn fans(&self) -> impl Iterator<Item = &Element> {
        self.individuals()
            .filter(|element| element.elem_type == ElementType::Cooling)
    }

    pub fn temps(&self) -> impl Iterator<Item = &Element> {
        self.individuals()
            .filter(|element| element.elem_type == ElementType::TempSensor)
    }

    pub fn psus(&self) -> impl Iterator<Item = &Element> {
        self.individuals()
            .filter(|element| element.elem_type == ElementType::PowerSupply)
    }

    pub fn slots(&self) -> impl Iterator<Item = &Element> {
        self.individuals().filter(|element| {
            matches!(
                element.elem_type,
                ElementType::ArrayDeviceSlot | ElementType::DeviceSlot
            )
        })
    }

    pub fn occupied_count(&self) -> usize {
        self.slots()
            .filter(|slot| {
                matches!(
                    slot.kind,
                    ElementKind::Slot {
                        occupancy: Occupancy::Present,
                        ..
                    }
                )
            })
            .count()
    }

    pub fn volts(&self) -> impl Iterator<Item = &Element> {
        self.individuals()
            .filter(|element| element.elem_type == ElementType::VoltageSensor)
    }

    pub fn max_temp_c(&self) -> Option<i16> {
        self.temps()
            .filter_map(|element| match element.kind {
                ElementKind::TempSensor { temp_c, .. } => temp_c,
                _ => None,
            })
            .max()
    }

    pub fn any_fan_fail(&self) -> bool {
        self.fans()
            .any(|element| matches!(element.kind, ElementKind::Cooling { fail: true, .. }))
    }
}

impl ElementKind {
    fn decode(elem_type: ElementType, status_code: StatusCode, raw: [u8; 4]) -> Self {
        let [_, b1, b2, b3] = raw;
        match elem_type {
            ElementType::Cooling => {
                let speed = u32::from(u16::from_be_bytes([b1 & 0x07, b2]));
                // SES-4 factors from sg3_utils, sg_ses.c, calc_fan_speed:
                // https://github.com/doug-gilbert/sg3_utils/blob/main/src/sg_ses.c#L3030-L3044
                let rpm = match (b1 >> 3) & 0x03 {
                    0 => speed * 10,
                    1 => speed * 10 + 20_480,
                    2 => speed * 100,
                    _ => 0, // Reserved factor carries no usable RPM measurement.
                };
                Self::Cooling {
                    rpm,
                    ident: bit(b1, 7),
                    hot_swap: bit(b3, 7),
                    fail: bit(b3, 6),
                    requested_on: bit(b3, 5),
                    off: bit(b3, 4),
                    actual_code: b3 & 0x07,
                }
            }
            ElementType::TempSensor => Self::TempSensor {
                temp_c: (b2 != 0).then(|| i16::from(b2) - 20),
                ident: bit(b1, 7),
                fail: bit(b1, 6),
                ot_failure: bit(b3, 3),
                ot_warning: bit(b3, 2),
                ut_failure: bit(b3, 1),
                ut_warning: bit(b3, 0),
            },
            ElementType::PowerSupply => Self::PowerSupply {
                ident: bit(b1, 7),
                dc_over_volt: bit(b2, 3),
                dc_under_volt: bit(b2, 2),
                dc_over_current: bit(b2, 1),
                hot_swap: bit(b3, 7),
                fail: bit(b3, 6),
                requested_on: bit(b3, 5),
                off: bit(b3, 4),
                overtemp_fail: bit(b3, 3),
                temp_warn: bit(b3, 2),
                ac_fail: bit(b3, 1),
                dc_fail: bit(b3, 0),
            },
            ElementType::VoltageSensor => Self::VoltageSensor {
                volts: f64::from(i16::from_be_bytes([b2, b3])) / 100.0,
                warn_over: bit(b1, 3),
                warn_under: bit(b1, 2),
                crit_over: bit(b1, 1),
                crit_under: bit(b1, 0),
            },
            ElementType::ArrayDeviceSlot | ElementType::DeviceSlot => Self::Slot {
                occupancy: match status_code {
                    StatusCode::NotInstalled => Occupancy::Absent,
                    StatusCode::Unsupported | StatusCode::Unknown | StatusCode::NotAvailable => {
                        Occupancy::Unknown
                    }
                    _ => Occupancy::Present,
                },
                fault_sensed: bit(b3, 6),
            },
            _ => Self::Raw(raw),
        }
    }
}

fn bit(byte: u8, index: u8) -> bool {
    byte & (1 << index) != 0
}
