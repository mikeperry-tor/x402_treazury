"""Verify AGENTS.md stays ASCII and within the agent-framework prompt budget."""

from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parents[2]
MAX_AGENTS_MD_CHARS = 24_000


def validate_agents_md(raw: bytes, limit: int = MAX_AGENTS_MD_CHARS) -> int:
    """Validate that raw AGENTS.md bytes are strict ASCII within limit chars."""
    try:
        text = raw.decode("ascii")
    except UnicodeDecodeError as exc:
        raise AssertionError(f"AGENTS.md must be strict ASCII: {exc}") from exc
    length = len(text)
    if length > limit:
        raise AssertionError(
            f"AGENTS.md is {length} characters, exceeding the {limit}-character "
            "agent-framework prompt budget"
        )
    return length


class AgentsMdBudgetTests(unittest.TestCase):
    def test_agents_md_within_prompt_budget(self):
        raw = (ROOT / "AGENTS.md").read_bytes()
        length = validate_agents_md(raw)
        self.assertGreater(length, 0)
        self.assertLessEqual(length, MAX_AGENTS_MD_CHARS)

    def test_validate_accepts_exact_limit_and_rejects_overflow(self):
        self.assertEqual(validate_agents_md(b"a" * 64, limit=64), 64)
        with self.assertRaisesRegex(AssertionError, "exceeding the 64-character"):
            validate_agents_md(b"a" * 65, limit=64)

    def test_validate_rejects_non_ascii(self):
        with self.assertRaisesRegex(AssertionError, "strict ASCII"):
            validate_agents_md("non-ascii \u2014 dash".encode("utf-8"), limit=64)


if __name__ == "__main__":
    unittest.main()
