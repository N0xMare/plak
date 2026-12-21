"""Scripts invoked directly by just must run from a fresh checkout."""

import os
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


class RecipeTests(unittest.TestCase):
    def test_direct_script_targets_are_executable(self):
        for recipe in [ROOT / "Justfile", *ROOT.glob("tools/**/*.just")]:
            for target in re.findall(r"^ +@?((?:tools|deploy)/\S+)", recipe.read_text(), re.M):
                with self.subTest(recipe=recipe, target=target):
                    self.assertTrue(os.access(ROOT / target, os.X_OK), target)
