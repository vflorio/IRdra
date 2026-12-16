"""Tests of what learn.py decides: run by check.sh, or `python3 -m unittest` in this folder."""

import tempfile
import unittest
from pathlib import Path

from learn import Map, agree, main_protocol, twins, usual_device


def press(code, repeats=0):
    return {"code": code, "repeats": repeats, "irregular": False, "raw": {}}


def raw(intro, repeat=None, min_repeats=0, irregular=False):
    keys = {"carrierHz": 38_000, "intro": intro, "minRepeats": min_repeats}
    if repeat:
        keys["repeat"] = repeat
    return {"code": None, "repeats": min_repeats, "irregular": irregular, "raw": keys}


class Agree(unittest.TestCase):
    def test_codes(self):
        self.assertEqual(agree(press("rc5:5:35"), press("rc5:5:35", 3)), "rc5:5:35")
        self.assertIsNone(agree(press("rc5:5:35"), press("rc5:5:36")))
        self.assertIsNone(agree(press("rc5:5:35"), raw([900, 900, 900, 50_000])))

    def test_the_press_that_repeats_names_the_variant(self):
        self.assertEqual(agree(press("nec1:4:8"), press("nec2:4:8", 2)), "nec2:4:8")
        self.assertEqual(agree(press("necx1:4:8", 2), press("necx2:4:8")), "necx1:4:8")
        self.assertIsNone(agree(press("nec1:4:8", 1), press("nec2:4:8", 2)), "both repeat, differently")
        self.assertIsNone(agree(press("nec1:4:8"), press("nec2:4:9", 2)))

    def test_raw(self):
        a, b = [900, 450, 900, 50_000], [1000, 400, 950, 80_000]
        self.assertEqual(agree(raw(a), raw(b)), {"raw": raw(a)["raw"]})
        self.assertIsNone(agree(raw(a), raw([900, 900, 900, 50_000])))
        self.assertIsNone(agree(raw(a), raw([900, 450, 900, 450, 900, 50_000])))
        self.assertIsNone(agree(raw(a), raw(a, irregular=True)))

    def test_raw_keeps_the_repeat_and_the_fewest_repeats(self):
        a, ditto = [900, 450, 900, 50_000], [900, 50_000]
        self.assertEqual(agree(raw(a), raw(a, ditto, 4)), {"raw": raw(a, ditto, 0)["raw"]})
        self.assertEqual(agree(raw(a, ditto, 3), raw(a, ditto, 2)), {"raw": raw(a, ditto, 2)["raw"]})
        self.assertIsNone(agree(raw(a, ditto, 1), raw(a, a, 1)))


class Warnings(unittest.TestCase):
    CODES = {"A": "nec1:4:1", "B": "nec2:4:2", "C": "sony12:1:3"}

    def test_twins(self):
        self.assertEqual(twins(self.CODES, "D", "nec1:4:2"), ["B"])
        self.assertEqual(twins(self.CODES, "B", "nec2:4:2"), [], "a key is not its own twin")
        self.assertEqual(twins(self.CODES, "D", raw([900, 450, 900, 1])), [])

    def test_usual_device(self):
        self.assertEqual(usual_device(self.CODES, "D"), "nec1:4")
        self.assertIsNone(usual_device({"A": "nec1:4:1"}, "D"), "too few keys to tell")

    def test_main_protocol(self):
        self.assertEqual(main_protocol({**self.CODES, "D": "nec1:4:3"}), "nec1")
        self.assertIsNone(main_protocol({}))


class Resume(unittest.TestCase):
    def test_a_saved_map_is_read_back(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder, "tv.json")
            remote = Map(path, None)
            remote.codes = {"OK": "nec1:4:1", "BACK": {"raw": raw([900, 450, 900, 50_000])["raw"]}}
            remote.save()
            again = Map(path, None)
            self.assertEqual((again.name, again.codes), ("tv", remote.codes))
            self.assertEqual([p.name for p in Path(folder).iterdir()], ["tv.json"])


if __name__ == "__main__":
    unittest.main()
