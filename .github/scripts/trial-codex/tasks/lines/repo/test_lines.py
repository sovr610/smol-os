import subprocess
import sys
import unittest


def run(text, *args):
    out = subprocess.run([sys.executable, "lines.py", *args], input=text, capture_output=True, text=True)
    return out.stdout if out.returncode == 0 else f"error {out.returncode}: {out.stderr}"


class Lines(unittest.TestCase):
    def test_sorted(self):
        self.assertEqual(run("b\na\nb\n"), "a\nb\nb\n")
        self.assertEqual(run("b\na\n", "--reverse"), "b\na\n")

    def test_unique(self):
        self.assertEqual(run("b\na\nb\na\n", "--unique"), "a\nb\n")
        self.assertEqual(run("b\na\nb\n", "--unique", "--reverse"), "b\na\n")

    def test_count(self):
        self.assertEqual(run("b\na\nb\n", "--count"), "1 a\n2 b\n")
        self.assertEqual(run("b\na\nb\n", "--count", "--reverse"), "2 b\n1 a\n")


if __name__ == "__main__":
    unittest.main()
