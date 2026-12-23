import re
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import build


class TestSiteBuild(unittest.TestCase):
    def test_the_site_builds_with_every_link_and_anchor_in_place(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            build.build(tmp_path)
            pages = {p.relative_to(tmp_path).as_posix(): p.read_text() for p in tmp_path.rglob("*.html")}
            self.assertEqual(len(pages), 1 + len(build.PAGES))
            for name, text in pages.items():
                for href in re.findall(r'href="([^"#:]*)(?:#([^"]*))?"', text):
                    target = (Path(name).parent / href[0]).as_posix() if href[0] else name
                    target = re.sub(r"[^/]+/\.\./", "", target)
                    if target.endswith(".html"):
                        self.assertIn(target, pages, f"{name} links to {target}")
                        if href[1]:
                            self.assertIn(f'id="{href[1]}"', pages[target], f"{name} links to {target}#{href[1]}")

    def test_every_command_is_in_the_reference(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            build.build(tmp_path)
            reference = (tmp_path / "guide" / "reference.html").read_text()
            for command in build.constants("bot")["COMMANDS"]:
                self.assertIn(f"<b>/{command}</b>", reference)

    def test_a_quote_the_code_no_longer_says_is_stale(self):
        known = build.templates()
        page = (
            '<p class="chatline bot">Basket emptied.<span class="kb">Order now</span></p>'
            '<p class="bot">Basket deleted.</p>'
        )
        self.assertEqual(build.stale("page", page, known), ["page: Basket deleted."])

    def test_an_unknown_fact_stops_the_build(self):
        with self.assertRaises(SystemExit) as ctx:
            build.fill("{{no_such_fact}}", build.facts())
        self.assertIn("unknown", str(ctx.exception))


class TestRustFactsAndTemplates(unittest.TestCase):
    def test_facts_extracts_all_placeholders(self):
        values = build.facts()
        expected_keys = {
            "BOT",
            "HANDLE",
            "ICON",
            "hold",
            "pick_wait",
            "code_wait",
            "cards",
            "min_order",
            "daily_cap",
            "invite_valid",
            "max_packs",
            "commands",
            "phrases",
        }
        self.assertEqual(set(values), expected_keys)
        self.assertEqual(values["BOT"], "https://t.me/pantry_butler_bot")
        self.assertEqual(values["HANDLE"], "@pantry_butler_bot")
        self.assertEqual(values["hold"], "3 minutes")
        self.assertEqual(values["pick_wait"], "10 minutes")
        self.assertEqual(values["code_wait"], "5 minutes")
        self.assertEqual(values["cards"], "4")
        self.assertEqual(values["min_order"], "₹100")
        self.assertEqual(values["daily_cap"], "₹1,000")
        self.assertEqual(values["invite_valid"], "24 hours")
        self.assertEqual(values["max_packs"], "12")
        for command in build.constants("bot")["COMMANDS"]:
            self.assertIn(f"<b>/{command}</b>", values["commands"])
        for setting, example in build.constants("bot")["SETTINGS_SPEC"].items():
            self.assertIn(f"<b>{setting} {example}</b>", values["commands"])
        self.assertIn("bread aur do anda", values["phrases"])
        self.assertNotIn("remind me to call mom", values["phrases"])

    def test_rust_lexer_handles_strings_raw_strings_escapes_and_format(self):
        sample = r'''
        // "Commented out quote."
        /* "Block comment" /* nested "inner" */ "still comment" */
        pub const MSG: &str = "Basket emptied.\n\
            Second line continued.";
        pub const RAW: &str = r#"Raw quote with "marks" and {name}."#;
        pub const RAW2: &str = r##"Double hash #"{x}"# end."##;

        fn demo<'a>(c: char) {
            let _quote = '"';
            let _esc = '\'';
            let _bytes = b"Byte string ignored.";
            let _raw_bytes = br#"Raw byte ignored."#;
            let _a = format!("🎙️ Heard: \"{text}\"");
            let _b = format!("Total ₹{}", 189);
            let _c = format!("Braces {{literal}} = {val}");
            let _d = format!("{a}{b}.");
            let _e = format!("{p}{m}e{s}{x:02}");
        }

        #[cfg(test)]
        mod tests {
            fn fake() {
                let _brace = "{";
                let _s = "Only in unit tests.";
            }
        }
        '''
        known = [re.compile(p) for p in build.templates_from_source(sample)]
        page = (
            '<p class="bot">Basket emptied.\n'
            "Second line continued.\n"
            'Raw quote with "marks" and Alice.\n'
            'Double hash #"42"# end.\n'
            '🎙️ Heard: "bread aur do anda"\n'
            "Total ₹189\n"
            "Braces {literal} = 7</p>"
            '<p class="bot">Basket deleted.\n'
            "Commented out quote.\n"
            "Block comment\n"
            "Byte string ignored.\n"
            "Raw byte ignored.\n"
            "Only in unit tests.</p>"
        )
        self.assertEqual(
            build.stale("page", page, known),
            [
                "page: Basket deleted.",
                "page: Commented out quote.",
                "page: Block comment",
                "page: Byte string ignored.",
                "page: Raw byte ignored.",
                "page: Only in unit tests.",
            ],
        )


if __name__ == "__main__":
    unittest.main()
