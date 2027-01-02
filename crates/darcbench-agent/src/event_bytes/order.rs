//! Write new typed events in transport order. For the canonical copy,
//! reuse the exact encodings of strings, numbers and arrays. Only object
//! members move. The reader still independently canonicalises the entire
//! wire document, including unknown fields, with serde_json::Value.
//!
//! The formatter observes serde_json's boundaries during the original
//! write. It never parses JSON. Use the reference encoder for uncommon
//! representations and for events larger than the scratch budget.

use darcbench_report::canonical::{canonical_json, CanonicalError};
use serde::Serialize;
use serde_json::ser::{CompactFormatter, Formatter};
use std::{
    borrow::Cow,
    cell::Cell,
    io::{self, Write},
};

const MAX_BYTES: usize = 64 * 1024;
const MAX_FIELDS: usize = 1024;
const MAX_DEPTH: usize = 32;

#[derive(Debug, Default)]
pub(super) struct Encoder {
    layout: Layout,
    canonical: Vec<u8>,
    object: Vec<u8>,
}

#[derive(Debug, Default)]
struct Layout {
    open: Vec<usize>,
    pending: Vec<Field>,
    fields: Vec<Field>,
    ends: Vec<usize>,
    fallback: bool,
}

#[derive(Debug, Clone, Copy)]
struct Field {
    start: usize,
    colon: usize,
    end: usize,
}

impl Field {
    fn key<'a>(&self, wire: &'a [u8]) -> &'a [u8] {
        // CompactFormatter writes quotes around every object key.
        &wire[self.start + 1..self.colon - 1]
    }
}

impl Encoder {
    pub(super) fn encode<'a, T: Serialize>(
        &'a mut self,
        wire: &mut Vec<u8>,
        event: &T,
    ) -> Result<Cow<'a, [u8]>, CanonicalError> {
        let start = wire.len();
        let pos = Cell::new(0);
        self.layout.reset();
        let out = Counting { pos: &pos, wire };
        let fmt = Observe {
            pos: &pos,
            layout: &mut self.layout,
        };
        event.serialize(&mut serde_json::Serializer::with_formatter(out, fmt))?;
        let line = &wire[start..];
        if !self.layout.fallback && line.len() <= MAX_BYTES && self.reorder(line) {
            Ok(Cow::Borrowed(&self.canonical))
        } else {
            // Do not retain an unusually large document for the next tick.
            canonical_json(event).map(Cow::Owned)
        }
    }

    fn reorder(&mut self, line: &[u8]) -> bool {
        self.canonical.clear();
        let mut first = 0;
        let total = self.layout.fields.len();
        for &limit in &self.layout.ends {
            let members = &mut self.layout.fields[first..limit];
            first = limit;
            let start = members[0].start;
            let end = members[members.len() - 1].end;
            // Escaped names would need decoding for a bytewise comparison.
            // Duplicate keys need the reference map's collision semantics.
            if members.iter().any(|f| f.key(line).contains(&b'\\')) {
                return false;
            }
            members.sort_unstable_by_key(|f| f.key(line));
            if members.windows(2).any(|p| p[0].key(line) == p[1].key(line)) {
                return false;
            }

            // Children close before their parents. Reordering never changes
            // their length, so all offsets remain valid in the working copy.
            let join = |dest: &mut Vec<u8>, source: &[u8]| {
                for (i, f) in members.iter().enumerate() {
                    if i != 0 {
                        dest.push(b',');
                    }
                    dest.extend_from_slice(&source[f.start..f.end]);
                }
            };
            if limit == total && self.canonical.is_empty() {
                // The common flat event needs only one copy.
                self.canonical.extend_from_slice(&line[..start]);
                join(&mut self.canonical, line);
                self.canonical.extend_from_slice(&line[end..]);
            } else {
                if self.canonical.is_empty() {
                    self.canonical.extend_from_slice(line);
                }
                self.object.clear();
                join(&mut self.object, &self.canonical);
                self.canonical[start..end].copy_from_slice(&self.object);
            }
        }
        self.canonical.len() == line.len()
    }

    #[cfg(test)]
    pub(super) fn retained_bytes(&self) -> usize {
        (self.layout.open.capacity() + self.layout.ends.capacity()) * size_of::<usize>()
            + (self.layout.fields.capacity() + self.layout.pending.capacity()) * size_of::<Field>()
            + self.canonical.capacity()
            + self.object.capacity()
    }
}

impl Layout {
    fn reset(&mut self) {
        self.open.clear();
        self.pending.clear();
        self.fields.clear();
        self.ends.clear();
        self.fallback = false;
    }
}

struct Counting<'a> {
    pos: &'a Cell<usize>,
    wire: &'a mut Vec<u8>,
}

impl Write for Counting<'_> {
    #[inline]
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.wire.extend_from_slice(bytes);
        self.pos.set(self.pos.get() + bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Observe<'a> {
    pos: &'a Cell<usize>,
    layout: &'a mut Layout,
}

// serde_json calls these methods in pairs for each object, including
// objects within arrays. Fields of a parent stay pending until it closes.
impl Formatter for Observe<'_> {
    fn begin_object<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        let l = &mut self.layout;
        l.fallback |= l.open.len() >= MAX_DEPTH;
        if !l.fallback {
            l.open.push(l.pending.len());
        }
        CompactFormatter.begin_object(w)
    }

    fn end_object<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        let l = &mut self.layout;
        if let Some(base) = l.open.pop().filter(|_| !l.fallback) {
            if l.pending.len() > base {
                l.fields.extend_from_slice(&l.pending[base..]);
                l.pending.truncate(base);
                l.ends.push(l.fields.len());
            }
        }
        CompactFormatter.end_object(w)
    }

    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        CompactFormatter.begin_object_key(w, first)?;
        let l = &mut self.layout;
        l.fallback |= l.pending.len() + l.fields.len() >= MAX_FIELDS;
        if !l.fallback {
            l.pending.push(Field {
                start: self.pos.get(),
                colon: 0,
                end: 0,
            });
        }
        Ok(())
    }

    fn end_object_key<W: ?Sized + Write>(&mut self, _w: &mut W) -> io::Result<()> {
        if let Some(field) = self.layout.pending.last_mut() {
            field.colon = self.pos.get();
        }
        Ok(())
    }

    fn end_object_value<W: ?Sized + Write>(&mut self, _w: &mut W) -> io::Result<()> {
        if let Some(field) = self.layout.pending.last_mut() {
            field.end = self.pos.get();
        }
        Ok(())
    }

    // Value promotes f32 to f64 and can reject out-of-range integers.
    // Leave those conversions and raw fragments to the existing encoder.
    fn write_f32<W: ?Sized + Write>(&mut self, w: &mut W, v: f32) -> io::Result<()> {
        self.layout.fallback = true;
        CompactFormatter.write_f32(w, v)
    }

    fn write_i128<W: ?Sized + Write>(&mut self, w: &mut W, v: i128) -> io::Result<()> {
        self.layout.fallback = true;
        CompactFormatter.write_i128(w, v)
    }

    fn write_u128<W: ?Sized + Write>(&mut self, w: &mut W, v: u128) -> io::Result<()> {
        self.layout.fallback = true;
        CompactFormatter.write_u128(w, v)
    }

    fn write_raw_fragment<W: ?Sized + Write>(&mut self, w: &mut W, v: &str) -> io::Result<()> {
        self.layout.fallback = true;
        CompactFormatter.write_raw_fragment(w, v)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde::ser::SerializeMap;

    fn compare<T: Serialize>(encoder: &mut Encoder, input: &T, fast: bool) {
        let mut wire = b"previous line\n".to_vec();
        let got = encoder.encode(&mut wire, input).unwrap();
        assert_eq!(matches!(got, Cow::Borrowed(_)), fast);
        assert_eq!(&*got, canonical_json(input).unwrap());
        let mut expected = b"previous line\n".to_vec();
        expected.extend(serde_json::to_vec(input).unwrap());
        assert_eq!(wire, expected);
    }

    // Allow arbitrary member order and repeated names, unlike Value.
    struct Pairs<'a, T>(Vec<(&'a str, T)>);

    impl<T: Serialize> Serialize for Pairs<'_, T> {
        fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            let mut map = s.serialize_map(Some(self.0.len()))?;
            for (key, value) in &self.0 {
                map.serialize_entry(key, value)?;
            }
            map.end()
        }
    }

    #[test]
    fn keys_are_sorted_recursively_without_reencoding_values_or_moving_array_entries() {
        let mut encoder = Encoder::default();
        let mut keys = ["foo.bar", "foo", "", "9", "🌒", "¡", " ", "α", "alpha"];
        for i in 0..keys.len() {
            keys.rotate_right(1);
            let values = Pairs(
                keys.iter()
                    .map(|&k| (k, format!("{k}\n\\\"}}],[{{:💡")))
                    .collect(),
            );
            let outer = Pairs(vec![
                ("z", [Some(&values), None]),
                ("a", [None, Some(&values)]),
            ]);
            compare(&mut encoder, &outer, true);
            compare(&mut encoder, &vec![&outer; i + 1], true);
        }
        compare(
            &mut encoder,
            &serde_json::json!({"b": [{}, [], {"k": "a,b:"}]}),
            true,
        );
        compare(&mut encoder, &Pairs(vec![("z", u64::MAX), ("a", 0)]), true);
        let numbers = [
            -0.,
            0.,
            f64::from_bits(1),
            f64::MIN_POSITIVE,
            f64::MAX,
            -5.5e-87,
        ];
        compare(
            &mut encoder,
            &Pairs(vec![("b", numbers), ("a", numbers)]),
            true,
        );
    }

    #[test]
    fn ambiguous_names_and_non_native_numbers_use_the_reference_path() {
        let mut encoder = Encoder::default();
        for name in ["a\"b", "bell\u{7}", "new\nline", "slash\\", "\0"] {
            compare(&mut encoder, &Pairs(vec![("z", 1), (name, 2)]), false);
        }
        compare(
            &mut encoder,
            &Pairs(vec![("r", 1), ("a", 2), ("r", 3)]),
            false,
        );
        compare(&mut encoder, &Pairs(vec![("v", 1.2345_f32)]), false);
        compare(
            &mut encoder,
            &Pairs(vec![("v", i128::MIN + i128::MAX)]),
            false,
        );
        compare(
            &mut encoder,
            &Pairs(vec![("v", u128::from(u64::MAX))]),
            false,
        );
        compare(&mut encoder, &Pairs(vec![("v", 1.2345_f64)]), true);
    }

    #[test]
    fn limits_switch_paths_without_retaining_an_oversized_line_or_disabling_later_ticks() {
        let mut encoder = Encoder::default();
        let mut item = serde_json::json!(1);
        for depth in 1..=MAX_DEPTH + 1 {
            item = serde_json::json!({"a": item});
            compare(&mut encoder, &item, depth <= MAX_DEPTH);
        }
        let mut fields = vec![serde_json::json!({"a":1}); MAX_FIELDS];
        compare(&mut encoder, &fields, true);
        fields.push(serde_json::json!({"a":1}));
        compare(&mut encoder, &fields, false);
        compare(
            &mut encoder,
            &Pairs(vec![("k", "x".repeat(MAX_BYTES - 8))]),
            true,
        );
        let retained = encoder.retained_bytes();
        compare(
            &mut encoder,
            &Pairs(vec![("k", "x".repeat(4 * MAX_BYTES))]),
            false,
        );
        assert_eq!(encoder.retained_bytes(), retained);
        compare(&mut encoder, &Pairs(vec![("z", 2), ("a", 3)]), true);
    }
}
