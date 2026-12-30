import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import offline_fetch_marks
from offline_fetch_marks import coverage_end, fetch_funding, merge_recent, month_ms


class CoverageEnd(unittest.TestCase):
    def test_a_recent_gap_stops_coverage_even_when_a_later_day_exists(self):
        first = {"A": 80, "B": 80}
        self.assertEqual(coverage_end(first, {"A": [], "B": [99]}, 100), (98, []))
        self.assertEqual(coverage_end(first, {"A": [100], "B": []}, 100), (99, []))
        self.assertEqual(coverage_end(first, {"A": [], "B": []}, 100), (100, []))

    def test_a_delisted_symbol_does_not_hold_the_rest_back(self):
        absent = {"A": [], "B": list(range(90, 101))}
        self.assertEqual(coverage_end({"A": 80, "B": 80}, absent, 100), (100, ["B"]))


class Funding(unittest.TestCase):
    def test_files_fill_complete_months_and_recent_rates_the_rest(self):
        start, december = month_ms(2026, 11), month_ms(2026, 12)
        end = december + 20 * 86_400_000
        asked = []

        def files(url, _parse):
            asked.append(url)
            if "2026-11" not in url:
                return None
            if "/daily/" in url:
                return [[str(start), "100.5"]] if url.endswith("2026-11-01.zip") else None
            if "markPrice" in url:  # lacks the first settlement
                return [[str(start + 8 * 3_600_000), "101.5"]]
            return [[str(start + 1), "8", "0.0001"], [str(start + 8 * 3_600_000 + 3), "8", "-0.0002"]]

        with tempfile.TemporaryDirectory() as folder, mock.patch.object(offline_fetch_marks, "fetch", files):
            root = Path(folder)
            held = lambda: json.loads((root / "BTCUSDC.json").read_text())
            self.assertEqual(fetch_funding(root, "BTCUSDC", start + 5, end), december)
            self.assertEqual(held()["rows"], [[start + 1, 0.0001, 100.5], [start + 8 * 3_600_000 + 3, -0.0002, 101.5]])
            # Repeating asks for nothing that is already held or not due.
            asked.clear()
            self.assertEqual(fetch_funding(root, "BTCUSDC", start + 5, end), december)
            self.assertEqual(asked, [])
            merge_recent(root, {"BTCUSDC": [december, end + 9, [[december, 0.0003, 99.0]]]})
            merge_recent(root, {"BTCUSDC": [december, end + 9, [[december + 2, 0.0003, 99.0]]]})
            self.assertEqual(len(held()["rows"]), 3)
            self.assertIsNone(fetch_funding(root, "BTCUSDC", start + 5, end))
            with self.assertRaises(RuntimeError):
                merge_recent(root, {"BTCUSDC": [end + 99_999, end + 100_000, []]})


if __name__ == "__main__":
    unittest.main()
