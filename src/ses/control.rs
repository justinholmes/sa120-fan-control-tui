//! Enclosure Control diagnostic page (0x02) and fan-speed requests.

use super::{
    CONFIG_PAGE, Config, ElementKind, ElementType, GenerationMismatch, MAX_ATTEMPTS, NAMES_PAGE,
    PAGE_HEADER_LEN, PageLengthError, STATUS_PAGE, Status, Transport, names,
};
use crate::sg::SgError;
use anyhow::{Context, Result, ensure};

pub type PreSendGuard<'a> = &'a dyn Fn(&Status) -> Option<u8>;

#[derive(Clone, Copy, Default)]
pub struct ApplyOptions<'a> {
    /// Permit speed code 0. With `RQST ON` set, SES-3 defines this code as
    /// retaining the current speed. The SA120 firmware behavior is unverified.
    pub allow_stop: bool,
    /// May raise the requested code using the fresh status for each send attempt.
    pub pre_send: Option<PreSendGuard<'a>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApplyReport {
    pub requested_code: u8,
    pub sent_code: u8,
    pub attempts: usize,
    pub generation: u32,
    pub fans: Vec<FanReading>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FanReading {
    pub type_index: usize,
    pub subenc_id: u8,
    pub index_in_type: usize,
    pub actual_code: u8,
    pub rpm: u32,
}

/// A configuration and the status decoded using its ordered element layout.
#[derive(Debug)]
pub struct Snapshot {
    config: Config,
    status: Status,
    config_page: Vec<u8>,
}

impl Snapshot {
    /// Reads one pair of configuration and status pages and checks their generation.
    pub fn read(transport: &mut impl Transport) -> Result<Self> {
        let config_page = read_config_page(transport)?;
        let config = Config::parse(&config_page).context("parse SES configuration")?;
        let status = read_status(transport, &config)?;
        Ok(Self {
            config,
            status,
            config_page,
        })
    }
}

/// Reads matching configuration and status pages, then applies any usable labels.
pub fn read_all(transport: &mut impl Transport) -> Result<Status> {
    let mut status = read_status_only(transport)?;
    if let Ok(page) = transport.recv_diag(NAMES_PAGE) {
        let _ = names::apply(&mut status, &page);
    }
    Ok(status)
}

/// Reads matching configuration and status pages without requesting labels.
pub fn read_status_only(transport: &mut impl Transport) -> Result<Status> {
    for attempt in 1.. {
        match Snapshot::read(transport) {
            Ok(snapshot) => return Ok(snapshot.status),
            Err(error) if attempt < MAX_ATTEMPTS && retryable_read(&error) => continue,
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

/// Builds a cooling control page for codes 1 through 7.
///
/// A separately parsed configuration and status cannot be passed to the builder.
///
/// ```compile_fail
/// use sa120_fan::ses::{Config, Status, build_cooling_control};
///
/// fn build(config: &Config, status_from_another_layout: &Status) {
///     let _ = build_cooling_control(config, status_from_another_layout, 7);
/// }
/// ```
pub fn build_cooling_control(snapshot: &Snapshot, code: u8) -> Result<Vec<u8>> {
    validate_speed(code, ApplyOptions::default())?;
    encode_control(snapshot, code)
}

/// Sends a cooling request and reports the next observed speed of each fan.
pub fn apply_speed(
    transport: &mut impl Transport,
    code: u8,
    opts: ApplyOptions<'_>,
) -> Result<ApplyReport> {
    apply_speed_tracked(transport, code, opts, |_| {})
}

pub(crate) fn apply_speed_tracked(
    transport: &mut impl Transport,
    code: u8,
    opts: ApplyOptions<'_>,
    mut on_send: impl FnMut(u8),
) -> Result<ApplyReport> {
    validate_speed(code, opts)?;
    let mut attempts = 0;
    let mut sent_code = code;
    loop {
        attempts += 1;
        let can_retry = attempts < MAX_ATTEMPTS;
        let snapshot = match Snapshot::read(transport) {
            Err(error) if can_retry && retryable_read(&error) => continue,
            result => result?,
        };
        let current_config = match read_config_page(transport) {
            Err(error) if can_retry && retryable_read(&error) => continue,
            result => result.context("re-read SES configuration before SEND DIAGNOSTIC")?,
        };
        if current_config != snapshot.config_page {
            ensure!(
                can_retry,
                "SES configuration changed before SEND DIAGNOSTIC after {attempts} cooling control attempts"
            );
            continue;
        }
        if let Some(raised) = opts.pre_send.and_then(|guard| guard(&snapshot.status)) {
            sent_code = sent_code.max(raised);
            validate_speed(sent_code, opts)?;
        }
        let data = encode_control(&snapshot, sent_code)?;
        if let Err(error) = transport.send_diag(&data) {
            if can_retry {
                continue;
            }
            return Err(error).with_context(|| {
                format!("send SES cooling control failed after {attempts} attempts")
            });
        }

        on_send(sent_code);
        let readback = match read_status(transport, &snapshot.config) {
            Err(error) if can_retry && retryable_read(&error) => continue,
            result => result.context("read back SES cooling status")?,
        };
        if readback.flags.invop {
            ensure!(
                can_retry,
                "SES status reports INVOP after {attempts} cooling control attempts"
            );
            continue;
        }

        let fans = readback
            .fans()
            .filter_map(|fan| {
                let ElementKind::Cooling {
                    actual_code, rpm, ..
                } = fan.kind
                else {
                    return None;
                };
                Some(FanReading {
                    type_index: fan.type_index,
                    subenc_id: fan.subenc_id,
                    index_in_type: fan.index_in_type,
                    actual_code,
                    rpm,
                })
            })
            .collect();
        return Ok(ApplyReport {
            requested_code: code,
            sent_code,
            attempts,
            generation: readback.generation,
            fans,
        });
    }
}

fn validate_speed(code: u8, opts: ApplyOptions<'_>) -> Result<()> {
    ensure!(code <= 7, "cooling speed code {code} is outside 0..=7");
    ensure!(
        code != 0 || opts.allow_stop,
        "cooling speed code 0 requires allow_stop"
    );
    Ok(())
}

fn retryable_read(error: &anyhow::Error) -> bool {
    error.is::<GenerationMismatch>()
        || error.is::<PageLengthError>()
        || matches!(
            error.downcast_ref::<SgError>(),
            Some(
                SgError::ScsiStatus { status: 0x02, .. }
                    | SgError::ShortPage { .. }
                    | SgError::ShortTransfer { .. }
            )
        )
}

fn read_config_page(transport: &mut impl Transport) -> Result<Vec<u8>> {
    transport
        .recv_diag(CONFIG_PAGE)
        .context("read SES page 0x01")
}

fn read_status(transport: &mut impl Transport, config: &Config) -> Result<Status> {
    let page = transport
        .recv_diag(STATUS_PAGE)
        .context("read SES page 0x02")?;
    Status::parse(config, &page).context("parse SES enclosure status")
}

fn encode_control(snapshot: &Snapshot, code: u8) -> Result<Vec<u8>> {
    let length = PAGE_HEADER_LEN + 4 * snapshot.config.element_count();
    let page_length = u16::try_from(length - 4).context("SES cooling control page is too long")?;
    let mut data = Vec::with_capacity(length);
    data.extend([STATUS_PAGE, 0]);
    data.extend(page_length.to_be_bytes());
    data.extend(snapshot.status.generation.to_be_bytes());

    for header in &snapshot.config.types {
        data.extend([0; 4]);
        let element = if header.elem_type == ElementType::Cooling {
            [0x80, 0, 0, 0x20 | (code & 0x07)]
        } else {
            [0; 4]
        };
        for _ in 0..header.possible {
            data.extend(element);
        }
    }
    Ok(data)
}
