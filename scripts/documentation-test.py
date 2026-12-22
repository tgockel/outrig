#!/usr/bin/env python3
"""Cross-page documentation contracts; run with python3 scripts/documentation-test.py.

Event-kind coverage lives in render-session-test.py; bundled links and symlinks are checked
by the mcp_self Rust tests. This suite covers config fields and the compiled embedding example.
"""

from pathlib import Path
import re
import unittest
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parent.parent


def rust_blocks(text):
    return [
        "\n".join(line for line in block.splitlines() if not line.startswith("# ")).strip()
        for block in re.findall(r"```rust[^\n]*\n(.*?)```", text, re.DOTALL)
    ]


class DocumentationTests(unittest.TestCase):
    def test_config_fields_are_documented(self):
        source = (ROOT / "crates/outrig/src/config/mod.rs").read_text()
        reference = (ROOT / "doc/reference/config.md").read_text()
        # The appended phase added limits, MCP policy, cadence and alias selection here.
        # Config uses kebab-case. Keep nested structures in the check, not only table names.
        for name in ("Config", "ContinuationConfig", "Model", "Agent"):
            match = re.search(r"pub struct " + name + r" \{(.*?)^}", source, re.M | re.S)
            self.assertIsNotNone(match, name)
            fields = re.findall(r"^    pub (\w+):", match[1], re.M)
            self.assertTrue(fields, name)
            for field in fields:
                with self.subTest(struct=name, field=field):
                    self.assertIn(field.replace("_", "-"), reference)

    def test_mcp_transport_fields_are_documented(self):
        source = (ROOT / "crates/outrig/src/config/mod.rs").read_text()
        reference = (ROOT / "doc/reference/config.md").read_text()
        match = re.search(r"pub enum McpServerSpec \{(.*?)^}", source, re.M | re.S)
        self.assertIsNotNone(match)
        fields = re.findall(r"^        (\w+):", match[1], re.M)
        self.assertTrue(fields)
        for field in fields:
            with self.subTest(field=field):
                self.assertIn(field.replace("_", "-"), reference)

    def test_embedding_example_is_compiled_by_the_readme(self):
        guide = rust_blocks((ROOT / "doc/usage/embedding.md").read_text())
        readme = rust_blocks((ROOT / "crates/outrig/README.md").read_text())
        self.assertTrue(guide)
        self.assertIn(guide[0], readme)
        self.assertIn('include_str!("../README.md")',
                      (ROOT / "crates/outrig/src/lib.rs").read_text())

    def test_all_relative_file_links_resolve(self):
        for page in (ROOT / "doc").rglob("*.md"):
            for match in re.finditer(r"\]\(\s*([^\s)]+)\s*\)", page.read_text()):
                target = match[1]
                if target.startswith("#") or urlsplit(target).scheme:
                    continue
                path = unquote(target.split("#", 1)[0])
                with self.subTest(page=str(page.relative_to(ROOT)), target=target):
                    self.assertTrue((page.parent / path).exists())

    def test_new_pages_are_in_the_book(self):
        summary = (ROOT / "doc/SUMMARY.md").read_text()
        for page in ("usage/embedding.md", "concepts/continuation.md"):
            with self.subTest(page=page):
                self.assertTrue((ROOT / "doc" / page).is_file())
                self.assertIn("](" + page + ")", summary)


if __name__ == "__main__":
    unittest.main()
