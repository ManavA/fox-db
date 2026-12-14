"""Exercise the local encoder cache without model weights or Python ML packages."""
import unittest

from rerank import cached_encoder


class EncoderTest(unittest.TestCase):
    def test_reuses_passages_across_questions_and_evicts_cold_entries(self):
        batches = []

        def embed(texts):
            batches.append(texts)
            return [s.upper() for s in texts]

        encode = cached_encoder(embed, capacity=3)
        self.assertEqual(encode(["a", "b", "b"]), ["A", "B", "B"])
        self.assertEqual(encode(["b", "a"]), ["B", "A"])
        self.assertEqual(encode(["c", "b", "d"]), ["C", "B", "D"])
        self.assertEqual(encode(["a", "b"]), ["A", "B"])
        self.assertEqual(batches, [["a", "b"], ["c", "d"], ["a"]])

    def test_large_batch_keeps_order_and_modified_passages_are_reencoded(self):
        encode = cached_encoder(lambda texts: [len(t) for t in texts], capacity=1)
        self.assertEqual(encode(["a", "bb", "ccc", "a"]), [1, 2, 3, 1])
        self.assertEqual(encode(["aa", "bb"]), [2, 2])


if __name__ == "__main__":
    unittest.main()
