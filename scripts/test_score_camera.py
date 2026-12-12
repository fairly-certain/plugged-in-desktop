import unittest

from score_camera import score


class CameraTests(unittest.TestCase):
    def test_nearest_rank_and_quantisation(self):
        rows = [[str(i), str(i * 30), str(i * 31), str(i)] for i in range(1, 21)]
        result = score(iter(rows), 240, 20)
        self.assertEqual(result["frame_ms"], 4.1667)
        self.assertEqual(result["p50_ms"], 41.667)
        self.assertEqual(result["p95_ms"], 79.167)
        self.assertEqual(result["max_ms"], 83.333)
        self.assertEqual(score([["1", "0", "0", "0001"]], 240, 1)["p95_ms"], 0)

    def test_unmatched_trials_cannot_improve_latency(self):
        result = score([["1", "0", "1", "1"], ["2", "5", "", ""],
                        ["3", "7", "8", "2"]], 120, 3)
        self.assertEqual((result["matched"], result["misses"], result["wrong"]), (1, 1, 1))
        self.assertNotIn("p95_ms", result)

    def test_reject_incomplete_or_ambiguous_evidence(self):
        valid = ["1", "2", "3", "1"]
        for rows in ([], [valid], [valid, valid], [valid, ["2", "3", "4", "2"]],
                     [valid, ["2", "5", "4", "2"]], [valid, ["2", "5", "6", ""]],
                     [valid, ["2", "5", ""]], [valid, ["3", "5", "6", "3"]]):
            with self.subTest(rows=rows), self.assertRaises(ValueError):
                score(rows, 240, 2)
        for rate in (float("nan"), float("inf"), 0, -1):
            with self.assertRaises(ValueError):
                score([valid], rate, 1)
