//! Element Descriptor diagnostic page (0x07).

use super::{NAMES_PAGE, Page, Status, check_generation, take};
use anyhow::{Context, Result, ensure};

/// Applies nonblank labels after validating the entire page and its generation.
pub fn apply(status: &mut Status, data: &[u8]) -> Result<()> {
    let page = Page::parse(data, NAMES_PAGE)?;
    check_generation(status.generation, page.generation)?;
    let mut remaining = page.body;
    let mut labels = Vec::new();
    for _ in &status.elements {
        let (&[_, _, len_hi, len_lo], rest) = remaining
            .split_first_chunk::<4>()
            .context("truncated SES element descriptor header")?;
        remaining = rest;
        let length = usize::from(u16::from_be_bytes([len_hi, len_lo]));
        let text = take(&mut remaining, length).context("truncated SES element descriptor text")?;
        ensure!(text.is_ascii(), "SES element descriptor text is not ASCII");
        let label = std::str::from_utf8(text)?.trim_matches(['\0', ' ']);
        labels.push(label);
    }
    ensure!(
        remaining.is_empty(),
        "unexpected bytes after SES element descriptors"
    );

    for (element, label) in status.elements.iter_mut().zip(labels) {
        if !label.is_empty() {
            element.label = Some(label.to_owned());
        }
    }
    Ok(())
}
