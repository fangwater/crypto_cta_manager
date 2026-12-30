import unittest

from offline_fetch_marks import coverage_end


class CoverageEnd(unittest.TestCase):
    def test_a_recent_gap_stops_coverage_even_when_a_later_day_exists(self):
        first = {"A": 80, "B": 80}
        self.assertEqual(coverage_end(first, {"A": [], "B": [99]}, 100), (98, []))
        self.assertEqual(coverage_end(first, {"A": [100], "B": []}, 100), (99, []))
        self.assertEqual(coverage_end(first, {"A": [], "B": []}, 100), (100, []))

    def test_a_delisted_symbol_does_not_hold_the_rest_back(self):
        absent = {"A": [], "B": list(range(90, 101))}
        self.assertEqual(coverage_end({"A": 80, "B": 80}, absent, 100), (100, ["B"]))


if __name__ == "__main__":
    unittest.main()
