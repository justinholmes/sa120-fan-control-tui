//! Configuration diagnostic page (0x01).

use super::{CONFIG_PAGE, ElementType, Page, PageLengthError, take};
use anyhow::{Context, Result, ensure};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    pub generation: u32,
    pub enclosures: Vec<EnclosureDesc>,
    pub types: Vec<TypeHeader>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnclosureDesc {
    pub subenc_id: u8,
    pub type_header_count: u8,
    pub vendor: Option<String>,
    pub product: Option<String>,
    pub rev: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TypeHeader {
    pub elem_type: ElementType,
    pub possible: u8,
    pub subenc_id: u8,
    pub text: String,
}

impl Config {
    pub fn parse(data: &[u8]) -> Result<Self> {
        let Page {
            byte1,
            generation,
            body: mut remaining,
        } = Page::parse(data, CONFIG_PAGE)?;
        let enclosure_count = usize::from(byte1) + 1;
        let mut enclosures = Vec::with_capacity(enclosure_count);
        let mut type_count = 0;
        for _ in 0..enclosure_count {
            let &[_, subenc_id, type_header_count, length] =
                remaining.first_chunk::<4>().with_context(|| {
                    PageLengthError("truncated SES enclosure descriptor header".into())
                })?;
            ensure!(
                length >= 36,
                PageLengthError(format!(
                    "SES enclosure descriptor body is {length} bytes, minimum is 36"
                ))
            );
            let descriptor = take(&mut remaining, usize::from(length) + 4)
                .with_context(|| PageLengthError("truncated SES enclosure descriptor".into()))?;
            enclosures.push(EnclosureDesc {
                subenc_id,
                type_header_count,
                vendor: descriptor.get(12..20).map(identity_text),
                product: descriptor.get(20..36).map(identity_text),
                rev: descriptor.get(36..40).map(identity_text),
            });
            type_count += usize::from(type_header_count);
        }

        let headers = take(&mut remaining, type_count * 4)
            .with_context(|| PageLengthError("truncated SES type descriptor headers".into()))?;
        let mut types = Vec::with_capacity(type_count);
        for header in headers.as_chunks::<4>().0 {
            let text = take(&mut remaining, usize::from(header[3]))
                .with_context(|| PageLengthError("truncated SES type descriptor text".into()))?;
            types.push(TypeHeader {
                elem_type: header[0].into(),
                possible: header[1],
                subenc_id: header[2],
                text: String::from_utf8_lossy(text).replace('\0', ""),
            });
        }
        ensure!(
            remaining.iter().all(|&byte| byte == 0),
            PageLengthError("unexpected bytes after SES type descriptor texts".into())
        );
        Ok(Self {
            generation,
            enclosures,
            types,
        })
    }

    pub(super) fn element_count(&self) -> usize {
        self.types
            .iter()
            .map(|header| 1 + usize::from(header.possible))
            .sum()
    }
}

fn identity_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .trim_matches(['\0', ' '])
        .to_owned()
}
