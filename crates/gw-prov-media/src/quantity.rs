//! How much a call will use, known before it is sent.

use crate::{too_large, unsupported};
use gw_size::AudioError;
use gw_types::{ApiRequest, GatewayError, Operation, UnitKind, Value};

/// The size of a call in its own unit.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Quantity {
    /// The unit.
    pub kind: UnitKind,
    /// Whole units. Seconds are rounded up.
    pub count: u64,
    /// The exact amount as Python prints it. Only seconds have fractions.
    pub exact: String,
}

/// Size a media request. Audio over the limit is a 413, and anything that can't be sized a 400.
///
/// # Errors
/// As above. Nothing was sent.
pub fn quantity(req: &ApiRequest, max_audio_seconds: u64) -> Result<Quantity, GatewayError> {
    let whole = |kind, count: u64| Quantity { kind, count, exact: count.to_string() };
    let size = match req.op {
        Operation::ImageGenerations | Operation::ImageEdits => {
            images(req).map(|n| whole(UnitKind::Images, n))
        }
        Operation::Speech => req
            .text
            .member_value("input")
            .and_then(|input| input.as_str().map(|text| text.chars().count() as u64))
            .map(|n| whole(UnitKind::Characters, n)),
        Operation::Transcriptions | Operation::Translations => {
            let file = req.upload.as_ref().and_then(|upload| upload.files.first());
            let length = file.filter(|file| !file.data.is_empty()).map(|file| {
                gw_size::probe_seconds(&file.data, file.filename.as_deref(), max_audio_seconds)
            });
            match length {
                Some(Ok(s)) => Some(Quantity {
                    kind: UnitKind::AudioSeconds,
                    count: s.ceil(),
                    exact: s.to_string(),
                }),
                Some(Err(AudioError::TooLong { .. })) => return Err(too_large("Audio too long")),
                _ => None,
            }
        }
        _ => return unsupported("Operation requires unit-specific admission"),
    };
    match size {
        Some(size) if size.count > 0 && !req.alias.is_empty() => Ok(size),
        _ => unsupported("Cannot determine reservation units"),
    }
}

/// The number of images asked for. None if it isn't a whole number.
fn images(req: &ApiRequest) -> Option<u64> {
    let n = match &req.upload {
        // The upload was checked: up to three digits.
        Some(upload) => match upload.fields.iter().find(|(name, _)| name == "n") {
            Some((_, n)) => return n.parse().ok(),
            None => None,
        },
        None => req.text.member_value("n"),
    };
    match n {
        None => Some(1),
        Some(Value::Number(n)) if n.is_int() => {
            // Python has larger integers. The check of the count refuses them next.
            n.as_u64().or_else(|| (!n.as_str().starts_with('-')).then_some(u64::MAX))
        }
        Some(_) => None,
    }
}
