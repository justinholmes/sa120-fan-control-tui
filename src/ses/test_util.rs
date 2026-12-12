use super::{CONFIG_PAGE, NAMES_PAGE, Page, STATUS_PAGE, Transport};
use crate::sg::SgError;
use anyhow::{Context, Result, ensure};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SendOutcome {
    Success,
    CheckCondition,
    BumpBeforeSend,
    BumpAfterSend,
    InvalidOperation,
}

pub(crate) enum RecvOutcome {
    Current,
    Page(Vec<u8>),
    Error(SgError),
}

#[derive(Default)]
pub(crate) struct FakeTransport {
    pub pages: HashMap<u8, Vec<u8>>,
    pub sent: Vec<Vec<u8>>,
    pub received: Vec<u8>,
    pub recv_outcomes: HashMap<u8, VecDeque<RecvOutcome>>,
    pub send_outcomes: VecDeque<SendOutcome>,
    pub reflect_speed: bool,
}

impl FakeTransport {
    pub fn new(pages: impl IntoIterator<Item = (u8, Vec<u8>)>) -> Self {
        Self {
            pages: pages.into_iter().collect(),
            ..Self::default()
        }
    }

    fn bump_generation(&mut self) {
        for code in [CONFIG_PAGE, STATUS_PAGE, NAMES_PAGE] {
            if let Some(bytes) = self
                .pages
                .get_mut(&code)
                .and_then(|page| page.get_mut(4..8))
            {
                let generation = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                bytes.copy_from_slice(&generation.wrapping_add(1).to_be_bytes());
            }
        }
    }
}

impl Transport for FakeTransport {
    fn recv_diag(&mut self, code: u8) -> Result<Vec<u8>> {
        self.received.push(code);
        match self
            .recv_outcomes
            .get_mut(&code)
            .and_then(VecDeque::pop_front)
        {
            Some(RecvOutcome::Page(page)) => return Ok(page),
            Some(RecvOutcome::Error(error)) => return Err(error.into()),
            Some(RecvOutcome::Current) | None => (),
        }
        let page = self
            .pages
            .get_mut(&code)
            .with_context(|| format!("no fake page {code:#04x}"))?;
        let received = page.clone();
        if code == STATUS_PAGE
            && let Some(flags) = page.get_mut(1)
        {
            *flags &= !0x10;
        }
        Ok(received)
    }

    fn send_diag(&mut self, data: &[u8]) -> Result<()> {
        self.sent.push(data.to_vec());
        let outcome = self
            .send_outcomes
            .pop_front()
            .unwrap_or(SendOutcome::Success);
        if outcome == SendOutcome::BumpBeforeSend {
            self.bump_generation();
        }

        let control = Page::parse(data, STATUS_PAGE)?;
        let status = self
            .pages
            .get_mut(&STATUS_PAGE)
            .context("no fake status page")?;
        let status_page = Page::parse(status, STATUS_PAGE)?;
        if outcome == SendOutcome::CheckCondition || control.generation != status_page.generation {
            return Err(SgError::ScsiStatus {
                status: 0x02,
                sense: None,
                host_status: 0,
                driver_status: 0,
                resid: 0,
            }
            .into());
        }
        if outcome == SendOutcome::InvalidOperation {
            status[1] |= 0x10;
            return Ok(());
        }

        if self.reflect_speed {
            ensure!(
                data.len() == status.len(),
                "fake control and status page lengths differ"
            );
            for (request, readback) in control
                .body
                .as_chunks::<4>()
                .0
                .iter()
                .zip(status[8..].as_chunks_mut::<4>().0)
            {
                let code = request[3] & 0x07;
                if request[0] & 0x80 != 0 && code != 0 {
                    let [hi, lo] = (u16::from(code) * 100).to_be_bytes();
                    readback[1] = (readback[1] & !0x07) | hi;
                    readback[2] = lo;
                    readback[3] = (readback[3] & !0x07) | code;
                }
            }
        }
        if outcome == SendOutcome::BumpAfterSend {
            self.bump_generation();
        }
        Ok(())
    }
}

pub(crate) const GEN: u32 = 0x1234_5678;
pub(crate) const OK: [u8; 4] = [1, 0, 0, 0];
type TypeSpec<'a> = (u8, u8, &'a str);

pub(crate) fn page(code: u8, byte1: u8, generation: u32) -> Vec<u8> {
    let mut page = vec![code, byte1, 0, 0];
    page.extend(generation.to_be_bytes());
    page
}

pub(crate) fn set_length(page: &mut [u8]) {
    let length = u16::try_from(page.len() - 4).unwrap();
    page[2..4].copy_from_slice(&length.to_be_bytes());
}

pub(crate) fn config_page(enclosures: &[(u8, &[TypeSpec<'_>])]) -> Vec<u8> {
    let mut page = page(0x01, u8::try_from(enclosures.len() - 1).unwrap(), GEN);
    for &(id, types) in enclosures {
        let mut descriptor = [0; 40];
        descriptor[1] = id;
        descriptor[2] = u8::try_from(types.len()).unwrap();
        descriptor[3] = 36;
        descriptor[12..20].copy_from_slice(b"LENOVO  ");
        descriptor[20..36].copy_from_slice(b"ThinkServerSA120");
        descriptor[36..40].copy_from_slice(b"1.00");
        page.extend(descriptor);
    }
    for &(id, types) in enclosures {
        for &(code, count, text) in types {
            page.extend([code, count, id, u8::try_from(text.len()).unwrap()]);
        }
    }
    for &(_, types) in enclosures {
        for &(_, _, text) in types {
            page.extend(text.bytes());
        }
    }
    set_length(&mut page);
    page
}

pub(crate) fn status_page(flags: u8, elements: &[[u8; 4]]) -> Vec<u8> {
    let mut page = page(0x02, flags, GEN);
    for element in elements {
        page.extend(element);
    }
    set_length(&mut page);
    page
}

pub(crate) fn names_page(labels: &[&str]) -> Vec<u8> {
    let mut page = page(0x07, 0, GEN);
    for label in labels {
        page.extend([0, 0]);
        page.extend(u16::try_from(label.len()).unwrap().to_be_bytes());
        page.extend(label.bytes());
    }
    set_length(&mut page);
    page
}
