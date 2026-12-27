import subprocess
import sys
import unittest

import report
import store


class Orders(unittest.TestCase):
    def test_the_new_name(self):
        self.assertEqual(store.find_order(2)["item"], "chair")
        self.assertIsNone(store.find_order(9))

    def test_the_old_name_is_gone(self):
        self.assertFalse(hasattr(store, "get"))

    def test_who_uses_it(self):
        self.assertEqual(store.total([1, 2, 9]), 115)
        self.assertEqual(report.line(1), "1: lamp, 30")
        self.assertEqual(report.line(9), "9: no such order")

    def test_the_command(self):
        out = subprocess.run([sys.executable, "cli.py", "1", "2"], capture_output=True, text=True)
        self.assertEqual(out.stdout, "1: lamp, 30\n2: chair, 85\ntotal 115\n", out.stderr)


if __name__ == "__main__":
    unittest.main()
