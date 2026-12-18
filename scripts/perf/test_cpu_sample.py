"""Run: python3 -m unittest discover -s scripts/perf"""

import os
import unittest

from cpu_sample import descendants, parse_cputime


class CpuSampleTest(unittest.TestCase):
    def test_parse_cputime(self) -> None:
        self.assertEqual(parse_cputime("0:01.50"), 1.5)
        self.assertEqual(parse_cputime("48:24.97"), 2904.97)
        self.assertEqual(parse_cputime("1:00:00"), 3600.0)
        self.assertEqual(parse_cputime("2-00:00:01"), 172801.0)

    def test_descendants_skips_sampler(self) -> None:
        me = os.getpid()
        table = {
            10: (1, 0.0, 0, "root"),
            11: (10, 0.0, 0, "child"),
            12: (11, 0.0, 0, "grandchild"),
            me: (10, 0.0, 0, "sampler"),
            99: (me, 0.0, 0, "ps"),
            20: (1, 0.0, 0, "other"),
        }
        self.assertEqual(descendants(table, 10), {11, 12})


if __name__ == "__main__":
    unittest.main()
