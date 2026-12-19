use super::*;

// Frozen pre-conversion decoders check accepted values and exact serde errors.
#[derive(Debug, PartialEq)]
struct LegacyLimit(LimitOverflow);

impl<'de> Deserialize<'de> for LegacyLimit {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = LimitOverflowWire::deserialize(deserializer)?;
        if wire.required <= wire.available {
            return Err(serde::de::Error::custom(
                "context overflow must exceed available capacity",
            ));
        }
        Ok(Self(LimitOverflow {
            required: wire.required,
            available: wire.available,
        }))
    }
}

fn outcome<T>(result: Result<T, serde_json::Error>) -> Result<T, (String, usize, usize, String)> {
    result.map_err(|error| {
        (
            error.to_string(),
            error.line(),
            error.column(),
            format!("{:?}", error.classify()),
        )
    })
}

#[test]
fn limit_overflow_derived_decoder_matches_manual_errors_and_values() {
    for json in [
        r#"{"required":1,"available":0}"#,
        r#"{"available":0,"required":18446744073709551615}"#,
        r#"{"required":0,"available":0}"#,
        r#"{"required":1,"available":2}"#,
        r#"{"required":1}"#,
        r#"{"required":-1,"available":0}"#,
        r#"{"required":1.5,"available":0}"#,
        r#"{"required":1,"available":0,"extra":1}"#,
        r#"{"required":1,"required":2,"available":0}"#,
        "[1,0]",
        "[1,0,2]",
        "null",
        r#"{"required":"1","available":0}"#,
        "{\n\"required\": 2,\n\"available\": 2\n}",
        "{",
    ] {
        assert_eq!(
            outcome(serde_json::from_str::<LimitOverflow>(json)),
            outcome(serde_json::from_str::<LegacyLimit>(json).map(|value| value.0)),
            "{json}"
        );
    }
}
