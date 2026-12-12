//! SCSI Enclosure Services pages and fan control.

pub mod config;
pub mod control;
pub mod names;
pub mod status;

#[cfg(test)]
pub(crate) mod test_util;
#[cfg(test)]
mod tests;

pub use config::{Config, EnclosureDesc, TypeHeader};
pub use control::{
    ApplyOptions, ApplyReport, FanReading, Snapshot, apply_speed, build_cooling_control, read_all,
    read_status_only,
};
pub use status::{Element, ElementKind, Occupancy, Status, StatusCode, StatusFlags};

use crate::sg::Sg;
use anyhow::{Context, Result, ensure};
use std::fmt;

const CONFIG_PAGE: u8 = 0x01;
const STATUS_PAGE: u8 = 0x02;
const NAMES_PAGE: u8 = 0x07;
const PAGE_HEADER_LEN: usize = 8;
const MAX_ATTEMPTS: usize = 3;

pub trait Transport {
    /// Receives a diagnostic page. Preserve a typed `SgError` in the error chain
    /// for SCSI status and short transfers so required reads can be retried.
    fn recv_diag(&mut self, page: u8) -> Result<Vec<u8>>;
    fn send_diag(&mut self, data: &[u8]) -> Result<()>;
    fn set_deadline(&mut self, _deadline: std::time::Instant) {}
}

impl Transport for Sg {
    fn recv_diag(&mut self, page: u8) -> Result<Vec<u8>> {
        Ok(Sg::recv_diag(self, page)?)
    }

    fn send_diag(&mut self, data: &[u8]) -> Result<()> {
        Ok(Sg::send_diag(self, data)?)
    }

    fn set_deadline(&mut self, deadline: std::time::Instant) {
        Sg::set_deadline(self, deadline);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ElementType {
    Unspecified,
    DeviceSlot,
    PowerSupply,
    Cooling,
    TempSensor,
    Door,
    AudibleAlarm,
    EsController,
    ScController,
    Nvc,
    Ups,
    Display,
    KeyPad,
    Enclosure,
    ScsiPort,
    Language,
    CommPort,
    VoltageSensor,
    CurrentSensor,
    ScsiTargetPort,
    ScsiInitiatorPort,
    SimpleSubenclosure,
    ArrayDeviceSlot,
    SasExpander,
    SasConnector,
    Other(u8),
}

impl From<u8> for ElementType {
    fn from(code: u8) -> Self {
        match code {
            0x00 => Self::Unspecified,
            0x01 => Self::DeviceSlot,
            0x02 => Self::PowerSupply,
            0x03 => Self::Cooling,
            0x04 => Self::TempSensor,
            0x05 => Self::Door,
            0x06 => Self::AudibleAlarm,
            0x07 => Self::EsController,
            0x08 => Self::ScController,
            0x09 => Self::Nvc,
            0x0b => Self::Ups,
            0x0c => Self::Display,
            0x0d => Self::KeyPad,
            0x0e => Self::Enclosure,
            0x0f => Self::ScsiPort,
            0x10 => Self::Language,
            0x11 => Self::CommPort,
            0x12 => Self::VoltageSensor,
            0x13 => Self::CurrentSensor,
            0x14 => Self::ScsiTargetPort,
            0x15 => Self::ScsiInitiatorPort,
            0x16 => Self::SimpleSubenclosure,
            0x17 => Self::ArrayDeviceSlot,
            0x18 => Self::SasExpander,
            0x19 => Self::SasConnector,
            _ => Self::Other(code),
        }
    }
}

impl ElementType {
    pub fn name(self) -> &'static str {
        match self {
            Self::Unspecified => "Unspecified Element",
            Self::DeviceSlot => "Device Slot",
            Self::PowerSupply => "Power Supply",
            Self::Cooling => "Fan",
            Self::TempSensor => "Temp Sensor",
            Self::Door => "Door",
            Self::AudibleAlarm => "Audible Alarm",
            Self::EsController => "ES Controller",
            Self::ScController => "SC Controller",
            Self::Nvc => "Nonvolatile Cache",
            Self::Ups => "UPS",
            Self::Display => "Display",
            Self::KeyPad => "Key Pad",
            Self::Enclosure => "Enclosure",
            Self::ScsiPort => "SCSI Port",
            Self::Language => "Language",
            Self::CommPort => "Communication Port",
            Self::VoltageSensor => "Voltage Sensor",
            Self::CurrentSensor => "Current Sensor",
            Self::ScsiTargetPort => "SCSI Target Port",
            Self::ScsiInitiatorPort => "SCSI Initiator Port",
            Self::SimpleSubenclosure => "Simple Subenclosure",
            Self::ArrayDeviceSlot => "Array Device Slot",
            Self::SasExpander => "SAS Expander",
            Self::SasConnector => "SAS Connector",
            Self::Other(_) => "Unknown Element",
        }
    }
}

struct Page<'a> {
    byte1: u8,
    generation: u32,
    body: &'a [u8],
}

impl<'a> Page<'a> {
    fn parse(data: &'a [u8], expected_code: u8) -> Result<Self> {
        let (&[code, byte1, len_hi, len_lo, g0, g1, g2, g3], body) = data
            .split_first_chunk::<PAGE_HEADER_LEN>()
            .with_context(|| {
                PageLengthError(format!("truncated SES page {expected_code:#04x} header"))
            })?;
        ensure!(
            code == expected_code,
            "expected SES page {expected_code:#04x}, got {code:#04x}"
        );
        let length = usize::from(u16::from_be_bytes([len_hi, len_lo])) + 4;
        ensure!(
            length == data.len(),
            PageLengthError(format!(
                "SES page {code:#04x} length mismatch: header declares {length} bytes, got {}",
                data.len()
            ))
        );
        Ok(Self {
            byte1,
            generation: u32::from_be_bytes([g0, g1, g2, g3]),
            body,
        })
    }
}

#[derive(Debug)]
struct PageLengthError(String);

impl fmt::Display for PageLengthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PageLengthError {}

#[derive(Debug)]
struct GenerationMismatch {
    expected: u32,
    actual: u32,
}

impl fmt::Display for GenerationMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "SES generation mismatch: expected {:#010x}, got {:#010x}",
            self.expected, self.actual
        )
    }
}

impl std::error::Error for GenerationMismatch {}

fn check_generation(expected: u32, actual: u32) -> Result<()> {
    ensure!(expected == actual, GenerationMismatch { expected, actual });
    Ok(())
}

fn take<'a>(remaining: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    let (taken, rest) = remaining.split_at_checked(length)?;
    *remaining = rest;
    Some(taken)
}
