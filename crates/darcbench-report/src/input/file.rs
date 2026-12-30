//! Avoid retaining a second copy of a long, agent-formatted recording.
//!
//! Line boundaries here are a performance hint only. A tentative decode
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
    let Some(bundle) = candidate(reader)? else {
        return Ok(None);
    };
    reader.rewind()?;
    let same = with_legacy_mounts(|| matches_file(&bundle, reader))?;
    Ok(same.then_some(bundle))
}

fn append(input: &mut impl BufRead, buf: &mut Vec<u8>, until: u8) -> io::Result<bool> {
    let limit = PART.saturating_sub(buf.len()) as u64;
    let n = input.take(limit).read_until(until, buf)?;
    Ok(n != 0 && buf.len() < PART && buf.last() == Some(&until))
}

fn candidate(input: &mut impl BufRead) -> io::Result<Option<Bundle>> {
    let mut envelope = Vec::new();
    loop {
        let start = envelope.len();
        if !append(input, &mut envelope, b'\n')? {
            return Ok(None);
        }
        if &envelope[start..] == b"  \"modules\": [\n" {
            envelope.pop();
            envelope.extend_from_slice(b"],\n");
            break;
        }
    }

    let mut modules = Vec::new();
    let mut block = Vec::new();
    loop {
        block.clear();
        // The outer object and modules array each consume one level of
        // the JSON recursion budget. Preserve that depth for every result.
        block.extend_from_slice(b"[[");
        while !block.ends_with(b"\n    }") {
            if !append(input, &mut block, b'}')? {
                return Ok(None);
            }
        }
        block.extend_from_slice(b"]]");
        let Ok([[module]]) = serde_json::from_slice::<[[ModuleResult; 1]; 1]>(&block) else {
            return Ok(None);
        };
        modules.push(module);
        block.clear();
        input.take(2).read_until(b'\n', &mut block)?;
        match block.as_slice() {
            b",\n" => {}
            b"\n" => break,
            _ => return Ok(None),
        }
    }
    block.clear();
    input.take(5).read_until(b'\n', &mut block)?;
    if block != b"  ],\n" {
        return Ok(None);
    }
    input
        .take(PART.saturating_sub(envelope.len()) as u64)
        .read_to_end(&mut envelope)?;
    if envelope.len() >= PART {
        return Ok(None);
    }
    let Ok(mut bundle) = serde_json::from_slice::<Bundle>(&envelope) else {
        return Ok(None);
    };
    if !bundle.modules.is_empty() {
        return Ok(None);
    }
    bundle.modules = modules;
    Ok(Some(bundle))
}

fn matches_file(value: &Bundle, input: &mut impl BufRead) -> io::Result<bool> {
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
    let result = serde_json::to_writer_pretty(&mut out, value)
        .map_err(io::Error::from)
        .and_then(|()| out.flush());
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
    fn valid_alternate_input_stays_eligible_for_the_regular_reader() {
        let (b, pretty) = fixture();
        let compact = with_legacy_mounts(|| serde_json::to_string(&b)).unwrap();
        for data in [
            compact,
            pretty.replace('\n', "\r\n"),
            format!("{pretty}\n"),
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
            assert!(!with_legacy_mounts(|| matches_file(&b, &mut Cursor::new(input))).unwrap());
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
}
