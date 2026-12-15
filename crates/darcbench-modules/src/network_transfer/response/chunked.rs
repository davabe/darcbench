//! Incremental decoding of the single transfer coding accepted by the
//! measurement client. No extensions or trailers are needed for this API.
//! The caller caps all framing bytes and supplies the exact payload target.

use std::io;

#[derive(Debug, Clone, Copy)]
enum State {
    Size { digits: u8, value: u64 },
    SizeLf(u64),
    Data(u64),
    DataCr,
    DataLf,
    EndCr,
    EndLf,
    Done,
}

const INITIAL: State = State::Size {
    digits: 0,
    value: 0,
};

pub(super) struct Decoder {
    state: State,
    remaining: u64,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "unsupported or incomplete HTTP chunk framing",
    )
}

impl Decoder {
    pub(super) fn new(wanted: u64) -> Self {
        Self {
            state: INITIAL,
            remaining: wanted,
        }
    }

    pub(super) fn complete(&self) -> bool {
        matches!(self.state, State::Done)
    }

    /// Return the number of payload octets in this input fragment.
    pub(super) fn consume(&mut self, mut bytes: &[u8]) -> io::Result<u64> {
        let before = self.remaining;
        while let Some((&byte, rest)) = bytes.split_first() {
            bytes = rest;
            self.state = match self.state {
                State::Size { digits, value } if digits > 0 && byte == b'\r' => {
                    State::SizeLf(value)
                }
                State::Size { digits, value } if digits < 16 => {
                    let digit = char::from(byte).to_digit(16).ok_or_else(invalid)?;
                    let next = (value << 4) | u64::from(digit);
                    if next > self.remaining {
                        return Err(invalid());
                    }
                    State::Size {
                        digits: digits + 1,
                        value: next,
                    }
                }
                State::SizeLf(0) if byte == b'\n' && self.remaining == 0 => State::EndCr,
                State::SizeLf(size) if byte == b'\n' && size > 0 => State::Data(size),
                State::Data(left) => {
                    // The first byte has already been taken from this slice.
                    let extra = (left - 1).min(bytes.len() as u64);
                    bytes = &bytes[extra as usize..];
                    let count = 1 + extra;
                    self.remaining -= count;
                    if count == left {
                        State::DataCr
                    } else {
                        State::Data(left - count)
                    }
                }
                State::DataCr if byte == b'\r' => State::DataLf,
                State::DataLf if byte == b'\n' => INITIAL,
                State::EndCr if byte == b'\r' => State::EndLf,
                State::EndLf if byte == b'\n' => State::Done,
                _ => return Err(invalid()),
            };
        }
        Ok(before - self.remaining)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn every_boundary_and_single_byte_fragments_preserve_binary_payload_counts() {
        let body = b"3\r\n\0\r\n\r\na\r\n0123456789\r\n00\r\n\r\n";
        for split in 0..=body.len() {
            let mut decoder = Decoder::new(13);
            let n = decoder.consume(&body[..split]).unwrap();
            assert_eq!(decoder.complete(), split == body.len());
            assert_eq!(n + decoder.consume(&body[split..]).unwrap(), 13);
            assert!(decoder.complete());
        }
        let mut decoder = Decoder::new(13);
        let n: u64 = body.chunks(1).map(|x| decoder.consume(x).unwrap()).sum();
        assert_eq!(n, 13);
        assert!(decoder.complete());
    }

    #[test]
    fn no_extra_or_missing_payload_ambiguous_framing_or_overflow() {
        for input in [
            "0\r\n\r\n",
            "5\r\n",
            "\r\n",
            " +4\r\n",
            "00000000000000004\r\n",
            "10000000000000004\r\n",
            "q\r\n",
            "4;foo=bar\r\nbody\r\n0\r\n\r\n",
            "4\r\nbody\n0\r\n\r\n",
            "4\r\nbody\r\n0\r\nX: y\r\n\r\n",
            "4\r\nbody\r\n0\r\n\r\nx",
            "4\r\nbody\r\n1\r\nx\r\n0\r\n\r\n",
        ] {
            let mut decoder = Decoder::new(4);
            assert!(decoder.consume(input.as_bytes()).is_err(), "{input:?}");
        }
        let complete = b"4\r\nbody\r\n0\r\n\r\n";
        for n in 0..complete.len() {
            let mut decoder = Decoder::new(4);
            decoder.consume(&complete[..n]).unwrap();
            assert!(!decoder.complete());
        }
    }
}
