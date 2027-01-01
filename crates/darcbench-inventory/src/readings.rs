//! Short reads from procfs and sysfs. A reported file length may be zero
//! or a whole page even for a single number. Keep common reads on the stack.
//! Use a growing buffer for longer records. Never interpret a prefix as EOF.

use std::io::{self, Read};
use std::path::Path;

fn read(input: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    loop {
        match input.read(buffer) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

pub(crate) fn text<const N: usize, T>(
    path: impl AsRef<Path>,
    parse: impl FnOnce(&str) -> T,
) -> io::Result<T> {
    let mut file = std::fs::File::open(path)?;
    read_text::<N, T>(&mut file, parse)
}

fn read_text<const N: usize, T>(
    input: &mut impl Read,
    parse: impl FnOnce(&str) -> T,
) -> io::Result<T> {
    let mut local = [0; N];
    let mut used = 0;
    while used < local.len() {
        let n = read(input, &mut local[used..])?;
        if n == 0 {
            return decode(&local[..used]).map(parse);
        }
        used += n;
    }
    // A multibyte character can cross the boundary.
    let mut full = local.to_vec();
    input.read_to_end(&mut full)?;
    decode(&full).map(parse)
}

fn decode(bytes: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Like repeated read_until(b'\n'), including the delimiter when present.
/// Retain at most one partial line outside the read buffer.
pub(crate) fn lines(mut input: impl Read, mut consume: impl FnMut(&[u8])) -> io::Result<()> {
    let mut local = [0; 8192];
    let mut pending = Vec::new();
    loop {
        let n = read(&mut input, &mut local)?;
        if n == 0 {
            if !pending.is_empty() {
                consume(&pending);
            }
            return Ok(());
        }
        for part in local[..n].split_inclusive(|b| *b == b'\n') {
            if part.last() != Some(&b'\n') {
                pending.extend_from_slice(part);
            } else if pending.is_empty() {
                consume(part);
            } else {
                pending.extend_from_slice(part);
                consume(&pending);
                pending.clear();
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::BufRead;

    // Reproduce split procfs records without making assumptions about
    // actual sysfs file sizes, the machine's controllers or page size.
    struct Fragmented<'a> {
        bytes: &'a [u8],
        chunk: usize,
        interrupt: bool,
        fail: bool,
    }

    impl Read for Fragmented<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.interrupt = !self.interrupt;
            if self.interrupt {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if self.fail && self.bytes.is_empty() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            let end = self.chunk.min(buf.len());
            self.bytes.read(&mut buf[..end])
        }
    }

    fn input(bytes: &[u8], chunk: usize, fail: bool) -> Fragmented<'_> {
        Fragmented {
            bytes,
            chunk,
            fail,
            interrupt: false,
        }
    }

    #[test]
    fn small_text_checks_the_whole_file_including_a_split_utf8_tail() {
        for chunk in [1, 3, 8, 9, 1024] {
            for bytes in [
                "",
                "65000\n",
                "68000  \n",
                "1234567é",
                "αβγδεζ",
                &"x".repeat(16738),
            ] {
                let mut f = input(bytes.as_bytes(), chunk, false);
                assert_eq!(read_text::<8, _>(&mut f, str::to_owned).unwrap(), bytes);
            }
            for bytes in [
                b"ok\xff".as_slice(),
                b"1234567\xc3",
                b"12345678\xff",
                b"1234567890\xc3",
            ] {
                let mut f = input(bytes, chunk, false);
                assert_eq!(
                    read_text::<8, _>(&mut f, |_| unreachable!())
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
            }
        }
    }

    #[test]
    fn valid_prefix_is_insufficient_after_a_read_error() {
        for n in [0, 1, 7, 8, 9, 16384] {
            let bytes = vec![b'0'; n];
            let mut reader = input(&bytes, 4, true);
            let error = read_text::<8, _>(&mut reader, |_| unreachable!()).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            let reader = input(&bytes, 4, true);
            let error = lines(reader, |_| unreachable!()).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    #[test]
    fn complete_and_split_lines_match_read_until_byte_for_byte() {
        let mut bytes = b"\nmount\n\n\xff\n".to_vec();
        bytes.resize(8191, b'a');
        bytes.push(b'\n');
        bytes.resize(16385, b'b');
        bytes.extend_from_slice(b"\n\n");
        bytes.resize(41000, b'c');
        for end in [
            0,
            1,
            7,
            8,
            8191,
            8192,
            8193,
            16384,
            16385,
            16386,
            bytes.len(),
        ] {
            let data = &bytes[..end];
            let mut reference = Vec::new();
            let mut reader = io::BufReader::new(data);
            loop {
                let mut buf = Vec::new();
                if reader.read_until(b'\n', &mut buf).unwrap() == 0 {
                    break;
                }
                reference.push(buf);
            }
            for chunk in [1, 3, 517, 8191, 8192, 16384] {
                let mut received = Vec::new();
                lines(input(data, chunk, false), |part| {
                    received.push(part.to_vec())
                })
                .unwrap();
                assert_eq!(received, reference);
            }
        }
    }
}
