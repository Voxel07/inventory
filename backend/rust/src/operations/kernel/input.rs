//! Validation of request values shared by the services.

use serde::Deserialize;

use super::Failure;

/// Calendar date in the API contract: epoch milliseconds at midnight UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CalendarDate(pub(crate) i64);

const DAY_MILLIS: i64 = 86_400_000;

impl<'de> Deserialize<'de> for CalendarDate {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let millis = i64::deserialize(deserializer)?;
        if millis.rem_euclid(DAY_MILLIS) != 0 {
            return Err(serde::de::Error::custom(
                "Calendar dates must be midnight UTC epoch milliseconds",
            ));
        }
        Ok(Self(millis))
    }
}

impl serde::Serialize for CalendarDate {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i64(self.0)
    }
}

pub(crate) fn like_pattern(search: &str) -> String {
    search
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

pub(crate) fn validated_text(value: &str, max: usize, field: &str) -> Result<String, Failure> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > max {
        return Err(Failure::Invalid(format!(
            "{field} must contain 1 to {max} characters"
        )));
    }
    Ok(value.to_owned())
}

pub(crate) fn optional_note(
    text: &str,
    max: usize,
    label: &str,
) -> Result<Option<String>, Failure> {
    if text.trim().is_empty() {
        Ok(None)
    } else {
        validated_text(text, max, label).map(Some)
    }
}

/// Decodes a command input given as JSON (an MCP tool input, a queued offline command or an import row) into
/// the type its REST request body has; a mismatch fails validation as a malformed body does.
pub(crate) fn decode<T: serde::de::DeserializeOwned>(
    value: &serde_json::Value,
) -> Result<T, Failure> {
    serde_json::from_value(value.clone()).map_err(|error| Failure::Validation(error.to_string()))
}
