import unittest

from compare_discovery import compare


def profile(name, **changes):
    return {
        "id": name,
        "model": f"org/{name}",
        "runtime": "llama-cpp",
        "tasks": ["language.summarize", "language.translate"],
        "sources": ["org/weights", "mirror/weights"],
        "gib": 5,
        **changes,
    }


class DiscoveryComparison(unittest.TestCase):
    def test_order_additions_and_small_estimates_are_quiet(self):
        a = profile("a")
        b = profile("b", gib=0)
        updated = profile("a", tasks=a["tasks"][::-1], sources=a["sources"][::-1], gib=5.9)
        self.assertEqual(compare([a, b], [b, updated, profile("c")]), ([], 1))

    def test_losses_follow_renamed_profile(self):
        updated = profile("new", model="org/old", tasks=["language.summarize"],
                          sources=["org/weights"], gib=4)
        self.assertEqual(compare([profile("old")], [updated]), ([
            "old: id -> new; lost tasks: language.translate; lost sources: mirror/weights; "
            "disk 5 -> 4 GiB"
        ], 0))

    def test_unique_source_links_changed_model_and_profile_ids(self):
        self.assertEqual(compare([profile("a")], [profile("b", gib=6)]), ([
            "a: possible rename (same sources); id -> b; model org/a -> org/b; disk 5 -> 6 GiB"
        ], 0))

    def test_shared_sources_do_not_hide_removal(self):
        self.assertEqual(
            compare([profile("a"), profile("b")], [profile("b"), profile("c")]),
            (["a: removed (org/a)"], 1),
        )


if __name__ == "__main__":
    unittest.main()
