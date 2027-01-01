//! Reading numbers and times that Twitch writes in more than one way.

use std::num::NonZeroU64;

use sonic_rs::JsonValueTrait as _;

/// An epoch timestamp (Hermes seconds, sometimes already ms) as ms.
pub(super) fn epoch_ms(value: &sonic_rs::Value) -> Option<i64> {
    let raw = value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))?;
    Some(if raw < 10_000_000_000 {
        raw * 1000
    } else {
        raw
    })
}

/// An ISO timestamp as ms epoch.
pub(super) fn iso_ms(value: &sonic_rs::Value) -> Option<i64> {
    value.as_str().and_then(crate::time::parse_iso_ms)
}

/// A person's ID, which Twitch sends as text in some payloads and a number in
/// others.
pub(super) fn user_id(value: &sonic_rs::Value) -> Option<NonZeroU64> {
    value
        .as_str()
        .and_then(|text| text.parse().ok())
        .or_else(|| value.as_u64().and_then(NonZeroU64::new))
}

/// One numeric field under any of its spellings (snake/camel), as `u64`.
pub(super) fn num_any(value: &sonic_rs::Value, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|key| {
            value[*key]
                .as_u64()
                .or_else(|| value[*key].as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(0)
}

/// One timestamp field as ms epoch (Hermes seconds or GQL ISO, either key).
pub(super) fn ts_any(value: &sonic_rs::Value, snake: &str, camel: &str) -> Option<i64> {
    epoch_ms(&value[snake])
        .or_else(|| epoch_ms(&value[camel]))
        .or_else(|| iso_ms(&value[snake]))
        .or_else(|| iso_ms(&value[camel]))
}
