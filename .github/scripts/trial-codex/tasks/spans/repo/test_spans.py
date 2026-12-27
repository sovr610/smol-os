import unittest

from spans import merge


class Spans(unittest.TestCase):
    def test_apart(self):
        self.assertEqual(merge([(1, 2), (5, 6)]), [(1, 2), (5, 6)])

    def test_overlap(self):
        self.assertEqual(merge([(1, 4), (3, 6)]), [(1, 6)])
        self.assertEqual(merge([(1, 3), (3, 5)]), [(1, 5)])

    def test_one_inside_another(self):
        self.assertEqual(merge([(1, 10), (2, 3), (11, 12)]), [(1, 12)])

    def test_next_to_each_other(self):
        self.assertEqual(merge([(1, 3), (4, 6), (8, 9)]), [(1, 6), (8, 9)])

    def test_nothing(self):
        self.assertEqual(merge([]), [])

    def test_the_list_given_stays(self):
        given = [(5, 6), (1, 2)]
        self.assertEqual(merge(given), [(1, 2), (5, 6)])
        self.assertEqual(given, [(5, 6), (1, 2)])


if __name__ == "__main__":
    unittest.main()
