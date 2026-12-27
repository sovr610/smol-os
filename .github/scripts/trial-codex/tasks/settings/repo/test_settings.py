import unittest

from app.settings import load


class Settings(unittest.TestCase):
    def test_on_top_of_the_defaults(self):
        got = load({"editor": {"tabs": 2}})
        self.assertEqual(got["editor"], {"tabs": 2, "wrap": False})
        self.assertEqual(got["theme"], "dark")

    def test_two_users(self):
        load({"theme": "light", "editor": {"wrap": True}, "keys": {"save": "s"}})
        got = load({})
        self.assertEqual(got["theme"], "dark")
        self.assertEqual(got["editor"], {"tabs": 4, "wrap": False})
        self.assertEqual(got["keys"], {"quit": "q"})


if __name__ == "__main__":
    unittest.main()
