import unittest

from slugs import slug


class Slugs(unittest.TestCase):
    def test_words(self):
        self.assertEqual(slug("Hello World"), "hello-world")
        self.assertEqual(slug("Hello, World!"), "hello-world")

    def test_one_dash_between_words(self):
        self.assertEqual(slug("Salt & Pepper"), "salt-pepper")
        self.assertEqual(slug("one  -  two"), "one-two")

    def test_no_dash_at_the_ends(self):
        self.assertEqual(slug("  Draft: "), "draft")
        self.assertEqual(slug("- a -"), "a")

    def test_limit(self):
        self.assertEqual(slug("alpha beta gamma", limit=10), "alpha-beta")
        self.assertEqual(slug("alpha beta gamma", limit=11), "alpha-beta")


if __name__ == "__main__":
    unittest.main()
