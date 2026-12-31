import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

import offline_fetch_marks
import offline_recent_funding
from offline_fetch_marks import coverage_end, fetch_funding, fetch_symbol, merge_recent, month_ms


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

        with tempfile.TemporaryDirectory() as folder, mock.patch.object(offline_fetch_marks, "fetch", files), \
                mock.patch.object(offline_fetch_marks.time, "time", return_value=end / 1000):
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

    def test_an_earlier_start_keeps_the_rates_already_held(self):
        months = []

        def files(url, _parse):
            month = url[-11:-4]
            if "fundingRate" in url:
                months.append(month)
                return [[str(month_ms(int(month[:4]), int(month[5:]))), "8", "0.0001"]]
            return [[str(month_ms(int(month[:4]), int(month[5:]))), "100.5"]]

        may, end = month_ms(2025, 5), month_ms(2025, 6) + 86_400_000
        with tempfile.TemporaryDirectory() as folder, mock.patch.object(offline_fetch_marks, "fetch", files):
            root = Path(folder)
            path = root / "BTCUSDT.json"
            path.write_text(json.dumps({"from_ms": may, "through_ms": end, "rows": [[end - 5, 0.5, 9.0]]}))
            self.assertIsNone(fetch_funding(root, "BTCUSDT", month_ms(2025, 3), end))
            held = json.loads(path.read_text())
            self.assertEqual(months, ["2025-03", "2025-04"])
            self.assertEqual((held["from_ms"], held["through_ms"]), (month_ms(2025, 3), end))
            self.assertEqual([row[0] for row in held["rows"]], [month_ms(2025, 3), month_ms(2025, 4), end - 5])

    def test_an_old_month_without_a_file_is_not_asked_for_again(self):
        with tempfile.TemporaryDirectory() as folder, \
                mock.patch.object(offline_fetch_marks, "fetch", return_value=None):
            end = month_ms(2025, 6) + 5 * 86_400_000  # ends within a month
            self.assertIsNone(fetch_funding(Path(folder), "GONEUSDT", month_ms(2025, 3), end))

    def test_recent_rates_page_through_the_market(self):
        # Two symbols settle together, so a page can end between them.
        market = [{"symbol": s, "fundingTime": t, "fundingRate": "0.0001", "markPrice": "2"}
                  for t in range(100, 900, 100) for s in ("AUSDT", "龙虾USDT")]
        pages = []

        def get_page(start, through):
            pages.append(start)
            return [r for r in market if start <= r["fundingTime"] <= through][:3]

        with mock.patch.object(offline_recent_funding, "LIMIT", 3):
            got = offline_recent_funding.collect({"龙虾USDT": 300, "NEWUSDT": 250}, 700, get_page)
            self.assertEqual(got["龙虾USDT"], [300, 700, [[t, 0.0001, 2.0] for t in range(300, 800, 100)]])
            self.assertEqual(got["NEWUSDT"], [250, 700, []])
            self.assertEqual(pages, [250, 400, 500, 600, 700])
        with mock.patch.object(offline_recent_funding, "LIMIT", 2), self.assertRaises(SystemExit):
            offline_recent_funding.collect({"AUSDT": 100}, 700, lambda start, through: market[:2])


class Candles(unittest.TestCase):
    def test_days_that_never_appear_are_asked_for_once(self):
        asked = []

        def files(url, *_):
            asked.append(url)
            return {20_000: offline_fetch_marks.array.array("d", [1.0]) * 1440} if "2024-10-04" in url else None

        with tempfile.TemporaryDirectory() as folder, mock.patch.object(offline_fetch_marks, "fetch", files):
            self.assertEqual(fetch_symbol(Path(folder), "币安人生USDT", 20_000, 20_002), [20_001, 20_002])
            self.assertEqual(len(asked), 3)
            self.assertEqual(fetch_symbol(Path(folder), "币安人生USDT", 20_000, 20_002), [20_001, 20_002])
            self.assertEqual(len(asked), 3)
            for unsafe in ("../X", "A.B", "A/B", "btc", ""):
                with self.assertRaises(RuntimeError):
                    fetch_symbol(Path(folder), unsafe, 20_000, 20_000)


if __name__ == "__main__":
    unittest.main()
