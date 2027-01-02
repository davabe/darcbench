//! Avoid retaining a second copy of a long, agent-formatted recording.
//!
//! Field separators here are a performance hint only. A tentative decode
//! never escapes unless serializing it under the normal input policy
//! reproduces the entire file byte for byte, including its end. All other
//! spellings go through the ordinary lossless JSON reader on the same handle.

use crate::Bundle;
use darcbench_inventory::redact::with_legacy_mounts;
use darcbench_protocol::ModuleResult;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, Write};

const BUFFER: usize = 128 * 1024;
const LARGE: u64 = 4 * 1024 * 1024;
// Limits the optimization only. An unusually large envelope or single
// module should not cause us to allocate the whole input twice.
const PART: usize = 2 * 1024 * 1024;

impl Bundle {
    /// Decode an open bundle file with the same input checks as
    /// [`Bundle::from_json`]. The caller still checks its signature.
    /// Reads from the current position. Large, regular files at offset
    /// zero can be checked a module at a time.
    pub fn from_json_file(mut file: File) -> io::Result<Self> {
        let info = file.metadata()?;
        if info.is_file() && info.len() >= LARGE && matches!(file.stream_position(), Ok(0)) {
            let mut reader = BufReader::with_capacity(BUFFER, &mut file);
            if let Some(b) = checked_candidate(&mut reader)? {
                return Ok(b);
            }
            reader.rewind()?;
        }
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;
        Ok(Self::from_json(&raw)?)
    }
}

fn checked_candidate<R: BufRead + Seek>(reader: &mut R) -> io::Result<Option<Bundle>> {
    let Some((bundle, layout)) = candidate(reader)? else {
        return Ok(None);
    };
    reader.rewind()?;
    let same = with_legacy_mounts(|| matches_file(&bundle, reader, &layout))?;
    Ok(same.then_some(bundle))
}

// Look only for separators the agent writes. These are hints for cutting
// the input into bounded pieces, never a JSON grammar. Even a separator
// inside an unknown field can only lead to a failed exact comparison.
struct Layout {
    first: &'static [u8],
    next: &'static [u8],
    end: &'static [u8],
    compact: bool,
    line_feed: bool,
}
const PRETTY: Layout = Layout {
    first: b",\n  \"modules\": [\n    {\n      \"module\":",
    next: b"},\n    {\n      \"module\":",
    end: b"}\n  ],\n  \"scores\":",
    compact: false,
    line_feed: false,
};
const COMPACT: Layout = Layout {
    first: b",\"modules\":[{\"module\":",
    next: b"},{\"module\":",
    end: b"}],\"scores\":",
    compact: true,
    line_feed: false,
};

fn append(input: &mut impl BufRead, buf: &mut Vec<u8>) -> io::Result<bool> {
    let limit = PART.saturating_sub(buf.len()) as u64;
    let n = input.take(limit).read_until(b':', buf)?;
    Ok(n != 0 && buf.len() < PART && buf.last() == Some(&b':'))
}

fn candidate(input: &mut impl BufRead) -> io::Result<Option<(Bundle, Layout)>> {
    let mut envelope = Vec::new();
    let mut layout = loop {
        if !append(input, &mut envelope)? {
            return Ok(None);
        }
        if envelope.ends_with(PRETTY.first) {
            break PRETTY;
        }
        if envelope.ends_with(COMPACT.first) {
            break COMPACT;
        }
    };
    // Decode the envelope separately, with an empty array in place of
    // the real modules. The original spelling is checked in the second pass.
    envelope.truncate(envelope.len() - layout.first.len());
    envelope.extend_from_slice(b",\"modules\":[],\"scores\":");

    let mut modules = Vec::new();
    let mut block = Vec::new();
    loop {
        block.clear();
        // Keep both levels of the document's JSON recursion budget.
        block.extend_from_slice(b"[[{\"module\":");
        let last = loop {
            if !append(input, &mut block)? {
                return Ok(None);
            }
            if block.ends_with(layout.next) {
                break false;
            }
            if block.ends_with(layout.end) {
                break true;
            }
        };
        let separator = if last { layout.end } else { layout.next };
        block.truncate(block.len() - separator.len());
        block.extend_from_slice(b"}]]");
        let Ok([[mut module]]) = serde_json::from_slice::<[[ModuleResult; 1]; 1]>(&block) else {
            return Ok(None);
        };
        module.share_repeated_context(&mut modules);
        modules.push(module);
        if last {
            break;
        }
    }
    input
        .take(PART.saturating_sub(envelope.len()) as u64)
        .read_to_end(&mut envelope)?;
    if envelope.len() >= PART {
        return Ok(None);
    }
    // CLI stdout adds a single LF to either encoding. Remember it from
    // the first pass so adding or removing it on rewind fails comparison.
    layout.line_feed = envelope.last() == Some(&b'\n');
    let Ok(mut bundle) = serde_json::from_slice::<Bundle>(&envelope) else {
        return Ok(None);
    };
    if !bundle.modules.is_empty() {
        return Ok(None);
    }
    bundle.modules = modules;
    Ok(Some((bundle, layout)))
}

fn matches_file(value: &Bundle, input: &mut impl BufRead, layout: &Layout) -> io::Result<bool> {
    struct Compare<'a, R>(&'a mut R);

    impl<R: BufRead> Write for Compare<'_, R> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.is_empty() {
                return Ok(0);
            }
            let source = self.0.fill_buf()?;
            let n = source.len().min(bytes.len());
            if n == 0 || bytes[..n] != source[..n] {
                return Err(io::ErrorKind::InvalidData.into());
            }
            self.0.consume(n);
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut out = BufWriter::with_capacity(BUFFER, Compare(input));
    let result = if layout.compact {
        serde_json::to_writer(&mut out, value)
    } else {
        serde_json::to_writer_pretty(&mut out, value)
    }
    .map_err(io::Error::from)
    .and_then(|()| {
        if layout.line_feed {
            out.write_all(b"\n")?;
        }
        out.flush()
    });
    // Do not retry a failed comparison from BufWriter::drop.
    let _ = out.into_parts();
    match result {
        Ok(()) => Ok(input.fill_buf()?.is_empty()),
        Err(err) if err.kind() == io::ErrorKind::InvalidData => Ok(false),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const RECORDING: &[u8] =
        include_bytes!("../../../../corpus/2026-08/run_091150b5bd82f17a78f8b500771d65c8.json");

    fn fixture() -> (Bundle, String) {
        let b = Bundle::from_json(RECORDING).unwrap();
        let json = with_legacy_mounts(|| serde_json::to_string_pretty(&b)).unwrap();
        (b, json)
    }

    #[test]
    fn exact_input_matches_every_byte_across_buffer_boundaries() {
        let (b, json) = fixture();
        for size in [1, 17, 8193, BUFFER] {
            let mut f = BufReader::with_capacity(size, Cursor::new(json.as_bytes()));
            let result = checked_candidate(&mut f).unwrap().unwrap();
            assert_eq!(result, b);
            assert_eq!(f.stream_position().unwrap(), json.len() as u64);
            result.verify_signature().unwrap();
        }
    }

    #[test]
    fn the_shortcut_rejects_changes_inside_or_outside_the_projection() {
        let (_, raw) = fixture();
        for altered in [
            raw.replacen(r#""meta": {"#, r#""meta": {"extra":123,"#, 1),
            raw.replacen(r#""samples": ["#, r#""extra":123,"samples": ["#, 1),
            raw.replacen(r#""signature": {"#, r#""signature": {"extra":123,"#, 1),
            raw.replacen(r#""samples": ["#, r#""samples":[],"samples": ["#, 1),
            raw.replacen(r#""hostname": "[redacted]""#, r#""hostname":"changed""#, 1),
            format!("{raw}x"),
            raw[..raw.len() - 1].to_owned(),
        ] {
            assert_ne!(altered, raw);
            assert!(checked_candidate(&mut Cursor::new(altered.as_bytes()))
                .unwrap()
                .is_none());
            assert!(Bundle::from_json(altered.as_bytes()).is_err());
        }
    }

    #[test]
    fn inner_separators_fall_back_to_the_complete_value() {
        for tree in [
            serde_json::json!([{},{"module":"inner"}]),
            serde_json::json!({"inner":[{}],"scores":[]}),
        ] {
            let (mut b, _) = fixture();
            b.modules[0].context.insert("custom".into(), tree);
            let raw = with_legacy_mounts(|| serde_json::to_string(&b)).unwrap();
            for capacity in [1, 7, BUFFER] {
                let mut input = BufReader::with_capacity(capacity, Cursor::new(raw.as_bytes()));
                assert!(checked_candidate(&mut input).unwrap().is_none());
            }
            let result = Bundle::from_json(raw.as_bytes()).unwrap();
            assert_eq!(result, b);
            assert!(result.verify_signature().is_err());
            let duplicate = raw.replacen("\"custom\":", "\"custom\":null,\"custom\":", 1);
            assert_ne!(raw, duplicate);
            assert!(Bundle::from_json(duplicate.as_bytes()).is_err());
        }
    }

    #[test]
    fn separate_modules_keep_the_same_nesting_limit_as_the_full_reader() {
        let (mut b, _) = fixture();
        let mut accepted = 0;
        for depth in 120..=128 {
            let mut nested = serde_json::Value::Null;
            for _ in 0..depth {
                nested = serde_json::Value::Array(vec![nested]);
            }
            b.modules[0].context.insert("nested".into(), nested);
            for pretty in [false, true] {
                let raw = with_legacy_mounts(|| {
                    if pretty {
                        serde_json::to_vec_pretty(&b)
                    } else {
                        serde_json::to_vec(&b)
                    }
                })
                .unwrap();
                let normal = Bundle::from_json(&raw);
                let partial = checked_candidate(&mut Cursor::new(&raw)).unwrap();
                assert_eq!(normal.is_ok(), partial.is_some(), "depth {depth}");
                if let Ok(complete) = normal {
                    assert_eq!(Some(complete), partial);
                    accepted += 1;
                }
            }
        }
        // Exercise both sides of the boundary, even if the fixture changes.
        assert!(accepted > 0 && accepted < 18);
    }

    #[test]
    fn large_file_limit_applies_to_the_shortcut_only() {
        let (mut b, _) = fixture();
        b.modules[0]
            .context
            .insert("comment".into(), serde_json::json!("a".repeat(PART)));
        let raw = with_legacy_mounts(|| serde_json::to_vec(&b)).unwrap();
        assert!(checked_candidate(&mut Cursor::new(&raw)).unwrap().is_none());
        assert_eq!(Bundle::from_json(&raw).unwrap(), b);
    }

    #[test]
    fn cli_lines_use_the_shortcut_with_exactly_one_lf() {
        let (b, pretty) = fixture();
        let compact = with_legacy_mounts(|| serde_json::to_string(&b)).unwrap();
        for mut raw in [pretty, compact] {
            raw.push('\n');
            // Put the final LF in a new buffer on the comparison pass.
            for capacity in [1, 11, raw.len() - 1, BUFFER] {
                let mut input = BufReader::with_capacity(capacity, Cursor::new(raw.as_bytes()));
                let parsed = checked_candidate(&mut input).unwrap().unwrap();
                assert_eq!(input.stream_position().unwrap(), raw.len() as u64);
                assert_eq!(parsed, b);
                parsed.verify_signature().unwrap();
            }
            for suffix in ["\n", " ", "\r\n", "{}", "\0"] {
                let extra = format!("{raw}{suffix}");
                assert!(checked_candidate(&mut Cursor::new(extra.as_bytes()))
                    .unwrap()
                    .is_none());
                assert_eq!(
                    Bundle::from_json(extra.as_bytes()).is_ok(),
                    suffix.trim().is_empty()
                );
            }
        }
    }

    #[test]
    fn both_layouts_check_the_source_again_after_seeking() {
        struct ReplaceOnRewind(Cursor<Vec<u8>>, Option<u8>);
        impl Read for ReplaceOnRewind {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0.read(buf)
            }
        }
        impl Seek for ReplaceOnRewind {
            fn seek(&mut self, from: std::io::SeekFrom) -> io::Result<u64> {
                let pos = self.0.seek(from)?;
                if pos == 0 {
                    match self.1 {
                        Some(byte) => self.0.get_mut().push(byte),
                        None => {
                            self.0.get_mut().pop();
                        }
                    }
                }
                Ok(pos)
            }
        }
        let (b, pretty) = fixture();
        let compact = with_legacy_mounts(|| serde_json::to_string(&b)).unwrap();
        for raw in [pretty, compact] {
            for (original, change) in [
                (raw.clone(), Some(b' ')),
                (raw.clone(), Some(b'\n')),
                (format!("{raw}\n"), None),
                (format!("{raw}\n"), Some(b'\n')),
            ] {
                let size = original.len();
                let mut input = BufReader::with_capacity(
                    7,
                    ReplaceOnRewind(Cursor::new(original.into_bytes()), change),
                );
                assert!(checked_candidate(&mut input).unwrap().is_none());
                assert_eq!(input.get_ref().0.get_ref().len().abs_diff(size), 1);
            }
        }
    }

    #[test]
    fn compact_input_still_checks_the_entire_second_pass() {
        let (b, _) = fixture();
        let raw = with_legacy_mounts(|| serde_json::to_string(&b)).unwrap();
        for capacity in [1, 11, 4096, BUFFER] {
            let mut file = BufReader::with_capacity(capacity, Cursor::new(raw.as_bytes()));
            let parsed = checked_candidate(&mut file).unwrap().unwrap();
            assert_eq!(parsed, b);
            assert_eq!(file.stream_position().unwrap(), raw.len() as u64);
            parsed.verify_signature().unwrap();
        }
        for altered in [
            raw.replacen(r#""meta":{"#, r#""meta":{"unused":2,"#, 1),
            raw.replacen(r#""samples":["#, r#""unused":2,"samples":["#, 1),
            raw.replacen(r#""signature":{"#, r#""signature":{"unused":2,"#, 1),
            raw.replacen(r#""hostname":"[redacted]""#, r#""hostname":"changed""#, 1),
            format!("{raw}x"),
            raw[..raw.len() - 1].to_owned(),
        ] {
            assert_ne!(altered, raw);
            assert!(checked_candidate(&mut Cursor::new(altered.as_bytes()))
                .unwrap()
                .is_none());
            assert!(Bundle::from_json(altered.as_bytes()).is_err());
        }
        for input in [
            format!("{raw}\n"),
            raw.replacen("cpu.mixed", "cpu.other", 1),
            raw[..raw.len() - 1].to_owned(),
        ] {
            assert!(!with_legacy_mounts(|| matches_file(
                &b,
                &mut Cursor::new(input.as_bytes()),
                &COMPACT
            ))
            .unwrap());
        }
        for partial in [b"".as_slice(), b"{"] {
            assert!(checked_candidate(&mut Cursor::new(partial))
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn valid_alternate_input_stays_eligible_for_the_regular_reader() {
        let (b, pretty) = fixture();
        let compact = with_legacy_mounts(|| serde_json::to_string(&b)).unwrap();
        for data in [
            format!("{compact}\n\n"),
            pretty.replace('\n', "\r\n"),
            format!("{pretty}\n "),
            pretty.replacen("  \"modules\": [", "\"modules\":[", 1),
            pretty.replacen("    {", &format!("{}{{", " ".repeat(PART)), 1),
        ] {
            assert_eq!(Bundle::from_json(data.as_bytes()).unwrap(), b);
            assert!(checked_candidate(&mut Cursor::new(data.as_bytes()))
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn a_short_read_and_a_different_second_pass_cannot_pass_as_complete() {
        let (b, json) = fixture();
        let changed = json.replacen("cpu.mixed", "cpu.other", 1);
        assert_ne!(changed, json);
        for input in [changed.as_bytes(), &json.as_bytes()[..json.len() - 1]] {
            assert!(
                !with_legacy_mounts(|| matches_file(&b, &mut Cursor::new(input), &PRETTY)).unwrap()
            );
        }
    }

    #[test]
    fn large_open_file_accepts_equivalent_input_and_rejects_unknown_fields() {
        let (b, pretty) = fixture();
        let path =
            std::env::temp_dir().join(darcbench_protocol::RunId::try_new().unwrap().as_str());
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        // No parsing shortcut applies when the document starts with this
        // much whitespace. The same handle must be rewound before fallback.
        let padding = vec![b' '; LARGE as usize];
        file.write_all(&padding).unwrap();
        file.write_all(pretty.as_bytes()).unwrap();
        file.rewind().unwrap();
        let first = Bundle::from_json_file(file.try_clone().unwrap()).unwrap();
        assert_eq!(first, b);
        first.verify_signature().unwrap();
        file.rewind().unwrap();
        file.set_len(0).unwrap();
        file.write_all(
            pretty
                .replacen(r#""meta": {"#, r#""meta": {"extra":true,"#, 1)
                .as_bytes(),
        )
        .unwrap();
        file.write_all(&padding).unwrap();
        file.rewind().unwrap();
        let invalid = Bundle::from_json_file(file);
        std::fs::remove_file(path).unwrap();
        assert!(invalid.is_err());
    }

    #[test]
    fn repeated_context_keeps_exact_bytes_and_independent_edits_on_the_file_path() {
        let (mut b, _) = fixture();
        let mut sample = b.modules[0].clone();
        b.modules.clear();
        for (cycle, value) in [(0, -0.0), (1, -0.0), (2, 0.0), (3, 0.0)] {
            sample.cycle = cycle;
            sample.context.insert(
                "settings".into(),
                serde_json::json!({"flags":[null,{"v":value}],"unknown":u64::MAX}),
            );
            b.modules.push(sample.clone());
        }
        // We changed this fixture. Its signature must stay invalid.
        let compact = with_legacy_mounts(|| serde_json::to_vec(&b)).unwrap();
        let alternate = [compact.as_slice(), b"\n"].concat();
        for mut parsed in [
            checked_candidate(&mut Cursor::new(compact.as_slice()))
                .unwrap()
                .unwrap(),
            Bundle::from_json(&alternate).unwrap(),
        ] {
            assert!(parsed.verify_signature().is_err());
            assert_eq!(
                with_legacy_mounts(|| serde_json::to_vec(&parsed)).unwrap(),
                compact
            );
            let same = |i: usize, j: usize| {
                std::ptr::eq(
                    &parsed.modules[i].context["settings"],
                    &parsed.modules[j].context["settings"],
                )
            };
            assert!(same(0, 1));
            assert!(!same(1, 2));
            assert!(same(2, 3));
            parsed.modules[0].context["settings"]["unknown"] = serde_json::json!(0);
            assert_eq!(parsed.modules[1].context["settings"]["unknown"], u64::MAX);
        }
        let original = with_legacy_mounts(|| serde_json::to_vec_pretty(&b)).unwrap();
        let mut input = BufReader::with_capacity(11, Cursor::new(original.as_slice()));
        let mut parsed = checked_candidate(&mut input).unwrap().unwrap();
        assert_eq!(parsed, b);
        assert_eq!(
            with_legacy_mounts(|| serde_json::to_vec_pretty(&parsed)).unwrap(),
            original
        );
        assert!(parsed.verify_signature().is_err());
        let same = |i: usize, j: usize| {
            std::ptr::eq(
                &parsed.modules[i].context["settings"],
                &parsed.modules[j].context["settings"],
            )
        };
        assert!(same(0, 1));
        assert!(!same(1, 2));
        assert!(same(2, 3));

        parsed.modules[1].context["settings"]["unknown"] = serde_json::json!(0);
        assert_eq!(parsed.modules[0].context["settings"]["unknown"], u64::MAX);
        let mut changed = Cursor::new(original.as_slice());
        assert!(!with_legacy_mounts(|| matches_file(&parsed, &mut changed, &PRETTY)).unwrap());
    }
}
