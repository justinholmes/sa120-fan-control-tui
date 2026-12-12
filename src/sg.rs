use std::error::Error;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::ptr;
use std::time::{Duration, Instant};

const SG_IO: libc::Ioctl = 0x2285;
const SG_DXFER_FROM_DEV: libc::c_int = -3;
const SG_DXFER_TO_DEV: libc::c_int = -2;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const SES_TIMEOUT: Duration = Duration::from_secs(5);
const SENSE_LEN: usize = 32;
const DIAG_HEADER_LEN: usize = 4;
const INQUIRY_LEN: usize = 36;

#[repr(C)]
#[derive(Default)]
struct SgIoHdr {
    interface_id: libc::c_int,
    dxfer_direction: libc::c_int,
    cmd_len: u8,
    mx_sb_len: u8,
    iovec_count: u16,
    dxfer_len: libc::c_uint,
    dxferp: *mut libc::c_void,
    cmdp: *mut u8,
    sbp: *mut u8,
    timeout: libc::c_uint,
    flags: libc::c_uint,
    pack_id: libc::c_int,
    usr_ptr: *mut libc::c_void,
    status: u8,
    masked_status: u8,
    msg_status: u8,
    sb_len_wr: u8,
    host_status: u16,
    driver_status: u16,
    resid: libc::c_int,
    duration: libc::c_uint,
    info: libc::c_uint,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<SgIoHdr>() == 88);

type Result<T> = std::result::Result<T, SgError>;

#[derive(Debug)]
pub enum SgError {
    Ioctl(io::Error),
    ScsiStatus {
        status: u8,
        sense: Option<Sense>,
        host_status: u16,
        driver_status: u16,
        resid: i32,
    },
    HostStatus {
        status: u16,
        driver_status: u16,
        resid: i32,
    },
    DriverStatus {
        status: u16,
        sense: Option<Sense>,
        resid: i32,
    },
    InvalidResidual {
        requested: usize,
        resid: i32,
    },
    ShortTransfer {
        expected: usize,
        actual: usize,
    },
    UnexpectedPage {
        requested: u8,
        returned: u8,
    },
    EnclosureBusy {
        requested: u8,
    },
    ShortPage {
        page: u8,
        expected: usize,
        actual: usize,
    },
    ParameterListTooLong(usize),
}

impl fmt::Display for SgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ioctl(_) => f.write_str("SG_IO failed"),
            Self::ScsiStatus {
                status,
                sense,
                host_status,
                driver_status,
                resid,
            } => {
                write!(f, "SCSI status {status:#04x}")?;
                if *status == 0x02 {
                    f.write_str(" (CHECK CONDITION)")?;
                }
                write!(
                    f,
                    ", host {host_status:#06x}, driver {driver_status:#06x}, resid {resid}"
                )?;
                if let Some(sense) = sense {
                    write!(f, ", {sense}")?;
                }
                Ok(())
            }
            Self::HostStatus {
                status,
                driver_status,
                resid,
            } => write!(
                f,
                "SG_IO host status {status:#06x}, driver {driver_status:#06x}, resid {resid}"
            ),
            Self::DriverStatus {
                status,
                sense,
                resid,
            } => {
                write!(f, "SG_IO driver status {status:#06x}, resid {resid}")?;
                if let Some(sense) = sense {
                    write!(f, ", {sense}")?;
                }
                Ok(())
            }
            Self::InvalidResidual { requested, resid } => {
                write!(
                    f,
                    "SG_IO returned residual {resid} for a {requested}-byte transfer"
                )
            }
            Self::ShortTransfer { expected, actual } => {
                write!(f, "short SCSI transfer ({actual} of {expected} bytes)")
            }
            Self::UnexpectedPage {
                requested,
                returned,
            } => write!(
                f,
                "requested diagnostic page {requested:#04x}, received {returned:#04x}"
            ),
            Self::EnclosureBusy { requested } => write!(
                f,
                "received Enclosure Busy (page 0x10) in response to page {requested:#04x}"
            ),
            Self::ShortPage {
                page,
                expected,
                actual,
            } => write!(
                f,
                "short diagnostic page {page:#04x} ({actual} of {expected} bytes)"
            ),
            Self::ParameterListTooLong(len) => {
                write!(
                    f,
                    "SEND DIAGNOSTIC parameter list exceeds 65535 bytes ({len} bytes)"
                )
            }
        }
    }
}

impl Error for SgError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Ioctl(err) => Some(err),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sense {
    pub response_code: u8,
    pub key: u8,
    pub asc: Option<u8>,
    pub ascq: Option<u8>,
}

impl fmt::Display for Sense {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "sense key {:#04x}", self.key)?;
        if let Some(asc) = self.asc {
            write!(f, ", ASC {asc:#04x}")?;
        }
        if let Some(ascq) = self.ascq {
            write!(f, ", ASCQ {ascq:#04x}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Inquiry {
    pub peripheral_type: u8,
    pub vendor: String,
    pub product: String,
    pub revision: String,
}

#[derive(Debug)]
pub struct Sg {
    file: File,
    timeout: Duration,
    deadline: Option<Instant>,
}

enum Transfer<'a> {
    FromDev(&'a mut [u8]),
    ToDev(&'a [u8]),
}

impl Sg {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::open_with_timeout(path, DEFAULT_TIMEOUT)
    }

    pub fn open_with_timeout(path: impl AsRef<Path>, timeout: Duration) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        Ok(Self {
            file,
            timeout,
            deadline: None,
        })
    }

    pub(crate) fn device_number(&self) -> io::Result<libc::dev_t> {
        let metadata = self.file.metadata()?;
        if !metadata.file_type().is_char_device() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a character device",
            ));
        }
        Ok(metadata.rdev())
    }

    pub(crate) fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
    }

    fn command_timeout_ms(&self) -> io::Result<u32> {
        let timeout = if let Some(deadline) = self.deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "SES deadline elapsed",
                ));
            }
            self.timeout.min(remaining)
        } else {
            self.timeout
        };
        Ok(timeout
            .as_nanos()
            .div_ceil(1_000_000)
            .clamp(1, u128::from(u32::MAX)) as u32)
    }

    /// Returns the complete diagnostic page, including the header.
    pub fn recv_diag(&self, page: u8) -> Result<Vec<u8>> {
        receive_diag(page, |cdb, data| self.read(cdb, data))
    }

    pub fn send_diag(&self, data: &[u8]) -> Result<()> {
        let len =
            u16::try_from(data.len()).map_err(|_| SgError::ParameterListTooLong(data.len()))?;
        let resid = self.execute(send_diag_cdb(len), Transfer::ToDev(data))?;
        require_bytes(data.len(), transfer_len(data.len(), resid)?)
    }

    pub fn inquiry(&self) -> Result<Inquiry> {
        let mut data = [0; INQUIRY_LEN];
        let actual = self.read(inquiry_cdb(), &mut data)?;
        require_bytes(INQUIRY_LEN, actual)?;
        Ok(Inquiry {
            peripheral_type: data[0] & 0x1f,
            vendor: inquiry_string(&data[8..16]),
            product: inquiry_string(&data[16..32]),
            revision: inquiry_string(&data[32..36]),
        })
    }

    fn read(&self, cdb: [u8; 6], data: &mut [u8]) -> Result<usize> {
        let resid = self.execute(cdb, Transfer::FromDev(data))?;
        transfer_len(data.len(), resid)
    }

    fn execute(&self, mut cdb: [u8; 6], transfer: Transfer<'_>) -> Result<i32> {
        let mut sense = [0; SENSE_LEN];
        let (direction, data, len) = match transfer {
            Transfer::FromDev(buf) => (SG_DXFER_FROM_DEV, buf.as_mut_ptr(), buf.len()),
            Transfer::ToDev(buf) => (SG_DXFER_TO_DEV, buf.as_ptr().cast_mut(), buf.len()),
        };
        let mut hdr = SgIoHdr {
            interface_id: libc::c_int::from(b'S'),
            dxfer_direction: direction,
            cmd_len: cdb.len() as u8,
            mx_sb_len: sense.len() as u8,
            dxfer_len: len as libc::c_uint,
            dxferp: if len == 0 {
                ptr::null_mut()
            } else {
                data.cast()
            },
            cmdp: cdb.as_mut_ptr(),
            sbp: sense.as_mut_ptr(),
            timeout: self.command_timeout_ms().map_err(SgError::Ioctl)?,
            ..SgIoHdr::default()
        };

        // SAFETY: File owns the open descriptor. The C-layout header and its buffers
        // remain valid for this synchronous, indirect SG_IO call. Their lengths match
        // the lengths supplied in the header. The kernel reads the TO_DEV buffer
        // and writes to the uniquely borrowed FROM_DEV buffer.
        if unsafe { libc::ioctl(self.file.as_raw_fd(), SG_IO, &raw mut hdr) } < 0 {
            return Err(SgError::Ioctl(io::Error::last_os_error()));
        }

        hdr.residual(&sense)
    }
}

impl SgIoHdr {
    fn residual(&self, sense: &[u8]) -> Result<i32> {
        let sense = &sense[..sense.len().min(usize::from(self.sb_len_wr))];
        if self.status != 0 {
            return Err(SgError::ScsiStatus {
                status: self.status,
                sense: decode_sense(sense),
                host_status: self.host_status,
                driver_status: self.driver_status,
                resid: self.resid,
            });
        }
        if self.host_status != 0 {
            return Err(SgError::HostStatus {
                status: self.host_status,
                driver_status: self.driver_status,
                resid: self.resid,
            });
        }
        if self.driver_status != 0 {
            return Err(SgError::DriverStatus {
                status: self.driver_status,
                sense: decode_sense(sense),
                resid: self.resid,
            });
        }
        Ok(self.resid)
    }
}

fn transfer_len(requested: usize, resid: i32) -> Result<usize> {
    usize::try_from(resid)
        .ok()
        .and_then(|resid| requested.checked_sub(resid))
        .ok_or(SgError::InvalidResidual { requested, resid })
}

fn require_bytes(expected: usize, actual: usize) -> Result<()> {
    if actual < expected {
        return Err(SgError::ShortTransfer { expected, actual });
    }
    Ok(())
}

fn recv_diag_cdb(page: u8, len: u16) -> [u8; 6] {
    let [hi, lo] = len.to_be_bytes();
    [0x1c, 0x01, page, hi, lo, 0]
}

fn send_diag_cdb(len: u16) -> [u8; 6] {
    let [hi, lo] = len.to_be_bytes();
    [0x1d, 0x10, 0, hi, lo, 0]
}

fn inquiry_cdb() -> [u8; 6] {
    [0x12, 0, 0, 0, INQUIRY_LEN as u8, 0]
}

fn receive_diag(
    page: u8,
    read: impl FnOnce([u8; 6], &mut [u8]) -> Result<usize>,
) -> Result<Vec<u8>> {
    // A header probe would consume the one-shot INVOP and INFO status flags.
    let mut data = vec![0; usize::from(u16::MAX)];
    let actual = read(recv_diag_cdb(page, u16::MAX), &mut data)?;
    let &[returned, _, len_hi, len_lo] =
        data[..actual]
            .first_chunk::<DIAG_HEADER_LEN>()
            .ok_or(SgError::ShortPage {
                page,
                expected: DIAG_HEADER_LEN,
                actual,
            })?;
    if returned != page {
        return Err(if returned == 0x10 {
            SgError::EnclosureBusy { requested: page }
        } else {
            SgError::UnexpectedPage {
                requested: page,
                returned,
            }
        });
    }
    let expected = usize::from(u16::from_be_bytes([len_hi, len_lo])) + DIAG_HEADER_LEN;
    if expected > actual {
        return Err(SgError::ShortPage {
            page,
            expected,
            actual,
        });
    }
    data.truncate(expected);
    Ok(data)
}

fn inquiry_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_matches(|ch: char| ch == '\0' || ch.is_ascii_whitespace())
        .to_owned()
}

fn decode_sense(sense: &[u8]) -> Option<Sense> {
    let response_code = sense.first()? & 0x7f;
    match response_code {
        0x70 | 0x71 => {
            let end = 8 + usize::from(sense.get(7).copied().unwrap_or_default());
            let valid = &sense[..sense.len().min(end)];
            Some(Sense {
                response_code,
                key: valid.get(2)? & 0x0f,
                asc: valid.get(12).copied(),
                ascq: valid.get(13).copied(),
            })
        }
        0x72 | 0x73 => Some(Sense {
            response_code,
            key: sense.get(1)? & 0x0f,
            asc: sense.get(2).copied(),
            ascq: sense.get(3).copied(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cdbs_are_byte_exact() {
        assert_eq!(recv_diag_cdb(0x02, 4), [0x1c, 0x01, 0x02, 0, 4, 0]);
        assert_eq!(
            recv_diag_cdb(0x07, 0x1234),
            [0x1c, 0x01, 0x07, 0x12, 0x34, 0]
        );
        assert_eq!(send_diag_cdb(0x1234), [0x1d, 0x10, 0, 0x12, 0x34, 0]);
        assert_eq!(inquiry_cdb(), [0x12, 0, 0, 0, 36, 0]);
    }

    #[test]
    fn fixed_sense() {
        let sense = [
            0x70, 0, 0xe5, 0, 0, 0, 0, 0x0a, 0, 0, 0, 0, 0x24, 0x01, 0, 0, 0, 0,
        ];
        let decoded = Sense {
            response_code: 0x70,
            key: 5,
            asc: Some(0x24),
            ascq: Some(1),
        };
        assert_eq!(decode_sense(&sense), Some(decoded));
        assert_eq!(
            decode_sense(&sense[..13]),
            Some(Sense {
                ascq: None,
                ..decoded
            })
        );
        let mut sense = sense;
        sense[0] = 0xf0;
        sense[7] = 0;
        assert_eq!(
            decode_sense(&sense),
            Some(Sense {
                asc: None,
                ascq: None,
                ..decoded
            })
        );
    }

    #[test]
    fn descriptor_sense() {
        let sense = [0x72, 0x06, 0x29, 0x04, 0, 0, 0, 0];
        assert_eq!(
            decode_sense(&sense),
            Some(Sense {
                response_code: 0x72,
                key: 6,
                asc: Some(0x29),
                ascq: Some(4),
            })
        );
        assert_eq!(decode_sense(&[0x72]), None);
        assert_eq!(decode_sense(&[0x7f, 0, 0, 0]), None);
        assert_eq!(decode_sense(&[]), None);
    }

    #[test]
    fn completion_distinguishes_scsi_host_and_driver_status() {
        let sense = [0x72, 5, 0x24, 0, 0, 0, 0, 0];
        let mut hdr = SgIoHdr {
            status: 0x02,
            driver_status: 0x08,
            sb_len_wr: 4,
            resid: 4,
            ..SgIoHdr::default()
        };
        assert!(matches!(
            hdr.residual(&sense),
            Err(SgError::ScsiStatus {
                status: 0x02,
                sense: Some(Sense {
                    key: 5,
                    asc: Some(0x24),
                    ascq: Some(0),
                    ..
                }),
                driver_status: 0x08,
                resid: 4,
                ..
            })
        ));
        hdr.status = 0;
        assert!(matches!(
            hdr.residual(&sense),
            Err(SgError::DriverStatus { status: 0x08, .. })
        ));
        hdr.host_status = 0x03;
        assert!(matches!(
            hdr.residual(&sense),
            Err(SgError::HostStatus { status: 0x03, .. })
        ));
        hdr.host_status = 0;
        hdr.driver_status = 0;
        assert_eq!(hdr.residual(&sense).unwrap(), 4);
    }

    #[test]
    fn transfer_lengths() {
        assert_eq!(transfer_len(36, 4).unwrap(), 32);
        assert_eq!(transfer_len(4, 4).unwrap(), 0);
        assert!(matches!(
            transfer_len(4, -1),
            Err(SgError::InvalidResidual { .. })
        ));
        assert!(matches!(
            transfer_len(4, 5),
            Err(SgError::InvalidResidual { .. })
        ));
    }

    #[test]
    fn receive_uses_one_maximum_allocation_and_preserves_one_shot_flags() {
        let mut reads = 0;
        let data = receive_diag(0x02, |cdb, buffer| {
            reads += 1;
            assert_eq!(cdb, [0x1c, 0x01, 0x02, 0xff, 0xff, 0]);
            assert_eq!(buffer.len(), 0xffff);
            let flags = if reads == 1 { 0x18 } else { 0 };
            buffer[..9].copy_from_slice(&[0x02, flags, 0, 4, 1, 2, 3, 4, 0xff]);
            Ok(9)
        })
        .unwrap();

        assert_eq!(reads, 1);
        assert_eq!(data, [0x02, 0x18, 0, 4, 1, 2, 3, 4]);
    }

    #[test]
    fn receive_validates_page_code_and_declared_length() {
        let receive = |reply: &[u8]| {
            receive_diag(0x02, |_, buffer| {
                buffer[..reply.len()].copy_from_slice(reply);
                Ok(reply.len())
            })
        };
        assert!(matches!(
            receive(&[0x01, 0, 0, 0]),
            Err(SgError::UnexpectedPage {
                requested: 2,
                returned: 1
            })
        ));
        assert!(matches!(
            receive(&[0x10, 0, 0, 0]),
            Err(SgError::EnclosureBusy { requested: 2 })
        ));
        assert!(matches!(
            receive(&[0x02, 0, 0]),
            Err(SgError::ShortPage {
                page: 2,
                expected: 4,
                actual: 3
            })
        ));
        assert!(matches!(
            receive(&[0x02, 0, 0, 4, 0xde, 0xad]),
            Err(SgError::ShortPage {
                page: 2,
                expected: 8,
                actual: 6
            })
        ));

        let mut reply = vec![0; 0xffff];
        reply[..4].copy_from_slice(&[0x02, 0, 0xff, 0xfb]);
        assert_eq!(receive(&reply).unwrap(), reply);
        reply[3] = 0xfc;
        assert!(matches!(
            receive(&reply),
            Err(SgError::ShortPage {
                page: 2,
                expected: 65_536,
                actual: 65_535
            })
        ));
    }

    #[test]
    fn open_with_timeout_sets_the_command_budget() {
        let sg = Sg::open_with_timeout("/dev/null", Duration::from_secs(5)).unwrap();
        assert_eq!(sg.command_timeout_ms().unwrap(), 5_000);
        let previous = Sg::open("/dev/null").unwrap();
        assert_eq!(previous.command_timeout_ms().unwrap(), 30_000);
    }
}
