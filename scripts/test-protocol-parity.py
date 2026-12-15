#!/usr/bin/env python3
"""Negative controls for the event-name parity check."""

from pathlib import Path
import runpy
import unittest

check = runpy.run_path(str(Path(__file__).with_name("check-protocol-parity.py")))["check"]
RUST = """
pub enum Event {
    #[serde(rename = "run.created")]
    Created(Started),
    /// A repeated attempt.
    #[serde(rename = "module.retry_v2")]
    Retry(Box<Attempt>),
}
impl Event {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Created(_) => "run.created",
            Self::Retry(_) => "module.retry_v2",
        }
    }
}
"""
CLIENT = "export const EVENT_KINDS = ['module.retry_v2', 'run.created',] as const;"


class Parity(unittest.TestCase):
    def test_order_is_independent_of_variant_order(self):
        self.assertEqual(check(RUST, CLIENT), 2)

    def test_swapped_event_names_are_wrong_even_when_the_sets_match(self):
        declaration, method = RUST.split("impl Event {")
        swapped = method.replace("run.created", "TEMP").replace("module.retry_v2", "run.created")
        swapped = swapped.replace("TEMP", "module.retry_v2")
        with self.assertRaisesRegex(ValueError, "Created serializes"):
            check(declaration + "impl Event {" + swapped, CLIENT)

    def test_rejects_omissions_and_extras_including_versioned_names(self):
        for replacement in ("", "'run.extra_v2',"):
            client = CLIENT.replace("'module.retry_v2',", replacement)
            with self.subTest(client=client), self.assertRaisesRegex(ValueError, "module.retry_v2"):
                check(RUST, client)
        with self.assertRaisesRegex(ValueError, "module.extra_v3"):
            check(RUST, CLIENT.replace("]", "'module.extra_v3',]"))

    def test_rejects_duplicates_and_unparsed_rows(self):
        for rust, client in [
            (RUST.replace("module.retry_v2", "run.created"), CLIENT),
            (RUST, CLIENT.replace("]", "'run.created',]")),
            (RUST.replace("Retry(Box<Attempt>),", "Retry(Box<Attempt>),\n    Other,"), CLIENT),
            (RUST, CLIENT.replace("]", "SOME_CONSTANT,]")),
            (RUST, ""),
        ]:
            with self.subTest(rust=rust, client=client), self.assertRaises(ValueError):
                check(rust, client)


if __name__ == "__main__":
    unittest.main()
