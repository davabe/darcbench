//! Check source JSON before making claims about a typed bundle or event.
//!
//! Deserializing alone can lose unknown members, duplicated map entries,
//! defaulted fields and values normalized by a type's serializer. Parsing
//! through a generic JSON tree first would also lose duplicate object keys.

use std::fmt;
use std::io::{self, Write};

use darcbench_protocol::ModuleResult;
use serde::de::{DeserializeSeed, Error, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Number, Value};

use crate::Bundle;

mod file;

/// Keep storage for repeated settings bounded while deserializing an array.
/// All values are still decoded, including those of unverified documents.
pub(super) fn read_modules<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Vec<ModuleResult>, D::Error> {
    struct Results;

    impl<'de> Visitor<'de> for Results {
        type Value = Vec<ModuleResult>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a sequence")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut modules = Vec::new();
            while let Some(mut module) = seq.next_element::<ModuleResult>()? {
                module.share_repeated_context(&mut modules);
                modules.push(module);
            }
            Ok(modules)
        }
    }

    input.deserialize_seq(Results)
}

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

/// Event digests cover the full JSON tree, including fields that an older
/// or newer envelope type may omit. Preserve it while decoding each key once.
pub(crate) fn event_value(bytes: &[u8]) -> serde_json::Result<Value> {
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let value = EventValue.deserialize(&mut decoder)?;
    decoder.end()?;
    Ok(value)
}

struct EventValue;

impl<'de> DeserializeSeed<'de> for EventValue {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Value, D::Error> {
        input.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for EventValue {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON event with unique object keys")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Value, M::Error> {
        let mut fields = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            let serde_json::map::Entry::Vacant(slot) = fields.entry(key) else {
                return Err(M::Error::custom("duplicate event field"));
            };
            slot.insert(map.next_value_seed(EventValue)?);
        }
        Ok(Value::Object(fields))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Value, S::Error> {
        let mut values = Vec::new();
        while let Some(item) = seq.next_element_seed(EventValue)? {
            values.push(item);
        }
        Ok(Value::Array(values))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_f64<E: Error>(self, v: f64) -> Result<Value, E> {
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite event number"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }
}

/// Compare in place without allocating another potentially large document.
/// A different spelling requires the caller's general JSON path.
pub(crate) fn matches_agent_encoding(value: &impl serde::Serialize, bytes: &[u8]) -> bool {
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
        serde_json::to_writer_pretty(&mut output, value)
    } else {
        serde_json::to_writer(&mut output, value)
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
    fn event_json_preserves_wire_types_and_rejects_ambiguous_members() {
        let raw = br#"{"a":[null,true,false,"x\u0061",-9223372036854775808,18446744073709551615,-0.0,2.13e+11],"extra":{"n":2}}"#;
        let value = event_value(raw).expect("valid JSON");
        let expected: Value = serde_json::from_slice(raw).expect("ordinary JSON");
        assert_eq!(
            serde_json::to_vec(&value).ok(),
            serde_json::to_vec(&expected).ok()
        );
        assert_eq!(
            value["a"][6].as_f64().map(f64::to_bits),
            Some((-0.0f64).to_bits())
        );
        for invalid in [
            r#"{"future":[{"a":0,"\u0061":1}]}"#,
            r#"{"a":{},"a":{}}"#,
            r#"{"a":1}{}"#,
            r#"{"a":1e999}"#,
        ] {
            assert!(event_value(invalid.as_bytes()).is_err());
        }
    }

    #[test]
    fn signed_calibration_timers_survive_both_read_paths_and_reject_duplicates() {
        let key = crate::signing::AgentKey::generate().expect("keygen");
        let mut original = Bundle::from_json(ORIGINAL.as_bytes()).expect("historical input");
        original.environment.redact_for_signing();
        let trace = serde_json::json!({
            "test.metric":[{"iterations":1,"elapsed_ms":[-0.0,1.0,u64::MAX]}]
        });
        original.modules[0]
            .context
            .insert("calibration_probes".into(), trace);
        original.sign(&key).expect("signed");
        let digest = original.digest().expect("digest");
        let encoded = serde_json::to_string(&original).expect("compact");
        let sorted = serde_json::to_value(&original).expect("sorted");
        for bytes in [
            encoded.as_bytes().to_vec(),
            serde_json::to_vec_pretty(&original).expect("pretty"),
            serde_json::to_vec(&sorted).expect("ordered"),
            encoded
                .replace("test.metric", r"test\u002emetric")
                .into_bytes(),
        ] {
            let parsed = Bundle::from_json(&bytes).expect("preserved");
            assert_eq!(parsed.modules[0].context.calibration_size(), Some((1, 1)));
            parsed.verify_signature().expect("signature");
            assert_eq!(parsed.digest().expect("digest"), digest);
            assert_eq!(
                serde_json::to_string(&parsed).expect("same fields"),
                encoded
            );
        }
        let changed = encoded.replacen("[-0.0,1.0,", "[0.0,1.0,", 1);
        assert_ne!(changed, encoded);
        let different = Bundle::from_json(changed.as_bytes()).expect("valid shape");
        assert!(different.verify_signature().is_err());
        for (field, replacement) in [
            (
                r#""elapsed_ms":[-0.0"#,
                r#""elapsed\u005fms":[],"elapsed_ms":[-0.0"#,
            ),
            (r#""test.metric":["#, r#""test.metric":[],"test.metric":["#),
            (
                r#""calibration_probes":{"#,
                r#""calibration_probes":{},"calibration_probes":{"#,
            ),
        ] {
            let duplicate = encoded.replacen(field, replacement, 1);
            assert_ne!(duplicate, encoded);
            assert!(Bundle::from_json(duplicate.as_bytes()).is_err());
        }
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
