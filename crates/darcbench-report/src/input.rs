//! Check the source JSON before making claims about a typed bundle.
//!
//! Deserializing alone can lose unknown members, duplicated map entries,
//! defaulted fields and values normalized by a type's serializer. Parsing
//! through a generic JSON tree first would also lose duplicate object keys.

use std::fmt;
use std::io::{self, Write};

use darcbench_protocol::ModuleResult;
use serde::de::{DeserializeSeed, Error, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Number, Value};

use crate::Bundle;

impl Bundle {
    /// Read a complete bundle with no fields discarded or silently rewritten.
    /// Accept DCJ/1-equivalent spacing, escaping, decimal spelling and key order.
    /// Call [`Bundle::verify_signature`] separately to check the signature.
    pub fn from_json(bytes: &[u8]) -> serde_json::Result<Self> {
        let mut bundle: Self = serde_json::from_slice(bytes)?;
        // Keep historical mount data only inside this local comparison. Other
        // private fields must match the redacted values that were signed.
        darcbench_inventory::redact::with_legacy_mounts(|| {
            // Most inputs came directly from the agent. An exact match to
            // what the typed serializer produces proves no field was lost.
            if matches_agent_encoding(&bundle, bytes.trim_ascii()) {
                return Ok(());
            }
            // As in the canonical writer, avoid a second JSON tree containing
            // every repetition from every cycle of an Endurance run.
            let modules = std::mem::take(&mut bundle.modules);
            let envelope = serde_json::to_value(&bundle)?;
            bundle.modules = modules;
            let mut input = serde_json::Deserializer::from_slice(bytes);
            Expected::Envelope(envelope, &bundle.modules).deserialize(&mut input)?;
            input.end()
        })?;
        Ok(bundle)
    }
}

/// Compare in place without allocating another potentially large document.
/// A different spelling falls through to the order-independent check below.
fn matches_agent_encoding(bundle: &Bundle, bytes: &[u8]) -> bool {
    struct Compare<'a>(&'a [u8]);

    impl Write for Compare<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 = self.0.strip_prefix(buf).ok_or(io::ErrorKind::InvalidData)?;
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut output = Compare(bytes);
    let result = if bytes.starts_with(b"{\n") {
        serde_json::to_writer_pretty(&mut output, bundle)
    } else {
        serde_json::to_writer(&mut output, bundle)
    };
    result.is_ok() && output.0.is_empty()
}

enum Expected<'a> {
    Envelope(Value, &'a [ModuleResult]),
    Modules(&'a [ModuleResult]),
    Field(Value),
}

// Never include an untrusted field name or a sensitive value in this error.
const MISMATCH: &str = "bundle JSON has duplicate, missing, unknown or normalized fields";

impl<'de> DeserializeSeed<'de> for Expected<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<(), D::Error> {
        let same = match self {
            Self::Envelope(..) | Self::Field(Value::Object(_)) => {
                return input.deserialize_map(self)
            }
            Self::Modules(_) | Self::Field(Value::Array(_)) => return input.deserialize_seq(self),
            Self::Field(Value::Null) => return <()>::deserialize(input),
            Self::Field(Value::Bool(value)) => bool::deserialize(input)? == value,
            Self::Field(Value::String(value)) => String::deserialize(input)? == value,
            Self::Field(Value::Number(value)) => {
                let parsed = Number::deserialize(input)?;
                // DCJ/1 distinguishes negative zero and positive zero.
                parsed == value
                    && (!value.is_f64()
                        || parsed.as_f64().map(f64::to_bits) == value.as_f64().map(f64::to_bits))
            }
        };
        same.then_some(()).ok_or_else(|| D::Error::custom(MISMATCH))
    }
}

impl<'de> Visitor<'de> for Expected<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the recorded bundle structure")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        let (mut fields, modules) = match self {
            Self::Envelope(Value::Object(fields), modules) => (fields, Some(modules)),
            Self::Field(Value::Object(fields)) => (fields, None),
            _ => return Err(M::Error::custom(MISMATCH)),
        };
        // Consume each decoded key exactly once, including escaped aliases.
        while let Some(name) = map.next_key::<String>()? {
            let value = fields
                .remove(&name)
                .ok_or_else(|| M::Error::custom(MISMATCH))?;
            let next = match modules {
                Some(results) if name == "modules" => Self::Modules(results),
                _ => Self::Field(value),
            };
            map.next_value_seed(next)?;
        }
        fields
            .is_empty()
            .then_some(())
            .ok_or_else(|| M::Error::custom(MISMATCH))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<(), S::Error> {
        let mut consume = |value| {
            seq.next_element_seed(Self::Field(value))?
                .ok_or_else(|| S::Error::custom(MISMATCH))
        };
        match self {
            Self::Modules(modules) => {
                for result in modules {
                    consume(serde_json::to_value(result).map_err(S::Error::custom)?)?;
                }
            }
            Self::Field(Value::Array(values)) => {
                for value in values {
                    consume(value)?;
                }
            }
            _ => return Err(S::Error::custom(MISMATCH)),
        }
        if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
            return Err(S::Error::custom(MISMATCH));
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    const ORIGINAL: &str =
        include_str!("../../../corpus/2026-08/run_091150b5bd82f17a78f8b500771d65c8.json");

    fn rewritten(old: &str, new: &str) -> String {
        let changed = ORIGINAL.replacen(old, new, 1);
        assert_ne!(changed, ORIGINAL);
        changed
    }

    #[test]
    fn rejects_fields_lost_before_signature_verification() {
        for changed in [
            rewritten(r#""meta": {"#, r#""meta": {"comment":true,"#),
            rewritten(r#""signature": {"#, r#""signature": {"extra":123,"#),
            rewritten(r#""samples": ["#, r#""comment":false, "samples": ["#),
            rewritten(r#""virtualization": null,"#, ""),
            rewritten(
                r#""signature": {"#,
                r#""sustained_diagnosis":null, "signature": {"#,
            ),
            rewritten(
                r#""hostname": "[redacted]""#,
                r#""hostname":"example.invalid""#,
            ),
            rewritten("13:44:13.081514623Z", "13:44:13.081514623+00:00"),
            rewritten(
                r#""build_target": "x86_64-linux""#,
                r#""build_target":"alternate","build_t\u0061rget":"x86_64-linux""#,
            ),
        ] {
            // Establish why a typed signature check alone is insufficient.
            let projected: Bundle = serde_json::from_str(&changed).expect("typed bundle");
            projected.verify_signature().expect("projected signature");
            assert!(Bundle::from_json(changed.as_bytes()).is_err());
        }
    }

    #[test]
    fn accepts_different_json_formats_and_equivalent_float_spelling() {
        let value: Value = serde_json::from_str(ORIGINAL).expect("input");
        let compact = serde_json::to_vec(&value).expect("sorted JSON");
        for bytes in [
            compact,
            rewritten("205.97006136944555", "205.9700613694455500").into_bytes(),
            rewritten("x86_64-linux", r"x86_64\u002dlinux").into_bytes(),
            format!("\r\n{ORIGINAL}\n ").into_bytes(),
        ] {
            let bundle = Bundle::from_json(&bytes).expect("lossless");
            bundle.verify_signature().expect("signature");
        }
    }

    #[test]
    fn exact_encoding_requires_the_entire_document_and_current_redaction() {
        let mut bundle = Bundle::from_json(ORIGINAL.as_bytes()).expect("historical input");
        bundle.environment.redact_for_signing();
        for mut bytes in [
            serde_json::to_vec(&bundle).expect("compact"),
            serde_json::to_vec_pretty(&bundle).expect("pretty"),
        ] {
            assert!(matches_agent_encoding(&bundle, &bytes));
            assert!(!matches_agent_encoding(&bundle, &bytes[..bytes.len() - 1]));
            bytes.push(b'}');
            assert!(!matches_agent_encoding(&bundle, &bytes));
        }
        let mut different = serde_json::to_vec(&bundle).expect("compact");
        different[1] = b' ';
        assert!(!matches_agent_encoding(&bundle, &different));
    }

    #[test]
    fn changing_a_recorded_value_still_reports_a_signature_failure() {
        let changed = rewritten("205.97006136944555", "203.0");
        let bundle = Bundle::from_json(changed.as_bytes()).expect("parsable");
        assert!(bundle.verify_signature().is_err());
    }

    #[test]
    fn number_kind_and_sign_and_collection_members_are_exact() {
        for (expected, source) in [
            (serde_json::json!(0.0), "-0.0"),
            (serde_json::json!(1.0), "1"),
            (serde_json::json!(1), "1.0"),
            (serde_json::json!([true]), "[true,false]"),
            (serde_json::json!([null, 42]), "[null]"),
            (serde_json::json!({"a":1}), r#"{"a":1,"a":1}"#),
        ] {
            assert!(Expected::Field(expected)
                .deserialize(&mut serde_json::Deserializer::from_str(source))
                .is_err());
        }
    }
}
