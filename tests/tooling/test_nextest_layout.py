"""Host sizing must preserve lane coverage, strict separation and watchdogs."""

from pathlib import Path
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools/gate"))
import nextest_layout as layout


class NextestLayoutTests(unittest.TestCase):
    def test_width_respects_host_and_reviewed_cap(self):
        for slots, expected in ((0, 1), (1, 1), (10, 10), (24, 16)):
            self.assertEqual(layout.capped_width({"test-threads": 16}, slots), expected)

    def test_cgroup_v2_quota_walks_ancestors_and_ignores_max(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proc_cgroup = root / "cgroup"
            proc_cgroup.write_text("0::/user.slice/child\n", encoding="utf-8")
            cg = root / "sys"
            (cg / "user.slice/child").mkdir(parents=True)
            (cg / "cpu.max").write_text("max 100000\n", encoding="utf-8")
            (cg / "user.slice/cpu.max").write_text("400000 100000\n", encoding="utf-8")
            (cg / "user.slice/child/cpu.max").write_text("600000 100000\n", encoding="utf-8")
            self.assertEqual(layout._cgroup_cpu_quota(proc_cgroup, cg), 4)

            (cg / "user.slice/cpu.max").write_text("max 100000\n", encoding="utf-8")
            (cg / "user.slice/child/cpu.max").write_text("50000 100000\n", encoding="utf-8")
            self.assertEqual(layout._cgroup_cpu_quota(proc_cgroup, cg), 1)

            (cg / "user.slice/child/cpu.max").write_text("max 100000\n", encoding="utf-8")
            self.assertIsNone(layout._cgroup_cpu_quota(proc_cgroup, cg))

    def test_cgroup_v1_quota_respects_positive_quota_and_skips_unlimited(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proc_cgroup = root / "cgroup"
            proc_cgroup.write_text("4:cpu,cpuacct:/box\n", encoding="utf-8")
            cg = root / "sys"
            (cg / "cpu/box").mkdir(parents=True)
            (cg / "cpu/cpu.cfs_quota_us").write_text("-1\n", encoding="utf-8")
            (cg / "cpu/cpu.cfs_period_us").write_text("100000\n", encoding="utf-8")
            (cg / "cpu/box/cpu.cfs_quota_us").write_text("300000\n", encoding="utf-8")
            (cg / "cpu/box/cpu.cfs_period_us").write_text("100000\n", encoding="utf-8")
            self.assertEqual(layout._cgroup_cpu_quota(proc_cgroup, cg), 3)

            (cg / "cpu/box/cpu.cfs_quota_us").write_text("-1\n", encoding="utf-8")
            self.assertIsNone(layout._cgroup_cpu_quota(proc_cgroup, cg))


if __name__ == "__main__":
    unittest.main()
