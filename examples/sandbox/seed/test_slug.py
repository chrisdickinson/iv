import unittest

from slug import slugify


class SlugTest(unittest.TestCase):
    def test_words(self):
        self.assertEqual(slugify("Hello World"), "hello-world")

    def test_punctuation(self):
        self.assertEqual(slugify("What's new, iv?"), "whats-new-iv")

    def test_extra_spaces(self):
        self.assertEqual(slugify("  two   spaces "), "two-spaces")


if __name__ == "__main__":
    unittest.main()
