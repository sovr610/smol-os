import unittest

from sizes import format_size, parse_size


class Sizes(unittest.TestCase):
    def test_format(self):
        self.assertEqual(format_size(1536), "1.5K")

    def test_plain(self):
        self.assertEqual(parse_size("10"), 10)
        self.assertEqual(parse_size("10B"), 10)

    def test_units(self):
        self.assertEqual(parse_size("1.5K"), 1536)
        self.assertEqual(parse_size("2 mb"), 2 * 1024**2)
        self.assertEqual(parse_size(" 3GB "), 3 * 1024**3)
        self.assertIsInstance(parse_size("1.5K"), int)

    def test_what_is_no_size(self):
        for text in ("", "K", "ten", "1.2.3", "5X", "5KK", "-1K"):
            with self.assertRaises(ValueError, msg=text):
                parse_size(text)


if __name__ == "__main__":
    unittest.main()
