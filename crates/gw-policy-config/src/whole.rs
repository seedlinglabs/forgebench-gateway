//! Python's `type(value) is int`, with the ranges the native types can hold.

use crate::json::{Int, Json};
use crate::refuse;
use gw_types::{ConfigError, Units};

pub(crate) fn is_positive(value: &Json) -> bool {
    matches!(value, Json::Int(Int::Small(1..) | Int::Huge(true)))
}

pub(crate) fn is_nonnegative(value: &Json) -> bool {
    matches!(value, Json::Int(Int::Small(0..) | Int::Huge(true)))
}

/// Python has no upper bound here. A larger value can't be stored, so say so instead of changing it.
pub(crate) fn to_u64(value: &Json, field: &str) -> Result<u64, ConfigError> {
    let fits = match value {
        Json::Int(Int::Small(value)) => u64::try_from(*value).ok(),
        _ => None,
    };
    fits.map_or_else(|| refuse(format!("Use an integer below 2^64 for {field}")), Ok)
}

pub(crate) fn to_units(value: &Json, field: &str) -> Result<Units, ConfigError> {
    match value {
        Json::Int(Int::Small(value)) if *value >= 0 => Ok(Units(value.unsigned_abs())),
        _ => refuse(format!("Use an integer below 2^127 for {field}")),
    }
}
