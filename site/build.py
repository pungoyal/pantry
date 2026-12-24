"""Builds the site into site/_site: python3 site/build.py

home.html and guide/*.html hold each page's own content; the header, guide navigation, page contents
and footer are added here, so every page shares one navigation.

Nothing about the bot is copied by hand: {{name}} takes a number or list from the bot's source (FACTS),
and every element with class "bot" quotes the bot, line by line, as its code words it. Either going
out of date fails the build, so the site can't say what the bot no longer does.
"""

import html
import re
import shutil
import sys
from html.parser import HTMLParser
from pathlib import Path

SITE = Path(__file__).parent
OUT = SITE / "_site"
CODE = SITE.parent / "src"
URL = "https://www.vaari.dev/pantry/"
BOT = "pantry_butler_bot"
ASSETS = ("style.css", "favicon.svg", "og.png")

GUIDE = [
    ("Start", [
        ("index", "Welcome", "What Pantry does, and where to find everything"),
        ("getting-started", "Join and connect", "Get in, connect your Zepto account, place a first order"),
    ]),
    ("Order", [
        ("asking", "Ask for groceries", "Voice or text, Hinglish, counts and amounts"),
        ("products", "Choose your products", "Pick once from photos; Pantry remembers"),
        ("basket", "Your basket", "The minimum, the 3-minute wait, Order now, changes"),
        ("delivery", "Delivery and payment", "Your address, another one for one order, how you pay"),
        ("after", "After you order", "What the ✅ means, and what to do when it's missing"),
    ]),
    ("Family and settings", [
        ("family", "Order as a family", "Invite people, owner and members, leaving"),
        ("settings", "Settings and limits", "Daily limit, smallest order, cart-only mode"),
    ]),
    ("Trust", [
        ("safety", "How your money stays safe", "Every bill checked; never ordered twice"),
        ("privacy", "Privacy and your data", "What Pantry keeps, who sees what, deleting it"),
    ]),
    ("Help", [
        ("trouble", "When something goes wrong", "What Pantry does when an order can't go through, and what to do"),
        ("reference", "Everything you can say", "Every command and everyday phrase"),
        ("faq", "Questions", "Short answers to common questions"),
    ]),
]  # fmt: skip
PAGES = [(section, *page) for section, pages in GUIDE for page in pages]

TELEGRAM_ICON = (
    '<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><path d="M21.9 4.3 18.7 19.4c-.2 1-.9 1.3-1.8.8'
    "l-4.8-3.6-2.3 2.2c-.3.3-.5.5-1 .5l.3-4.9 8.9-8c.4-.3-.1-.5-.6-.2L6.4 13.1l-4.7-1.5c-1-.3-1-1 .2-1.5L20.5 3c.9-.3"
    ' 1.6.2 1.4 1.3z"/></svg>'
)


def shell(title: str, description: str, body: str, root: str, path: str) -> str:
    links = [("guide/index.html", "Guide"), ("guide/safety.html", "Safety"), ("guide/privacy.html", "Privacy"),
             ("guide/faq.html", "Questions")]  # fmt: skip
    nav = "".join(f'<li><a href="{root}{href}">{label}</a></li>' for href, label in links)
    return f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>{html.escape(title)}</title>
<meta name="description" content="{html.escape(description)}">
<meta property="og:title" content="{html.escape(title)}">
<meta property="og:description" content="{html.escape(description)}">
<meta property="og:type" content="website">
<meta property="og:image" content="{URL}og.png">
<meta name="twitter:card" content="summary_large_image">
<meta name="theme-color" content="#fbf8f1" media="(prefers-color-scheme: light)">
<meta name="theme-color" content="#0c130f" media="(prefers-color-scheme: dark)">
<meta name="referrer" content="no-referrer">
<link rel="canonical" href="{URL}{path}">
<link rel="icon" href="{root}favicon.svg" type="image/svg+xml">
<link rel="stylesheet" href="{root}style.css">
</head>
<body>
<a class="skip" href="#main">Skip to content</a>
<header class="nav">
  <nav class="wrap" aria-label="Main">
    <a class="brand" href="{root}index.html"><img src="{root}favicon.svg" alt="" width="28" height="28">Pantry</a>
    <ul>{nav}</ul>
    <a class="btn primary small" href="https://t.me/{BOT}">Start on Telegram</a>
  </nav>
</header>
{body}
<footer>
  <div class="wrap">
    <span>Pantry · groceries by voice · made for families in India</span>
    <span><a href="{root}guide/index.html">Guide</a> · <a href="{root}guide/privacy.html">Privacy</a>
      · Not affiliated with Zepto</span>
  </div>
</footer>
</body>
</html>
"""


def slug(text: str) -> str:
    return re.sub(r"[^a-z0-9]+", "-", re.sub(r"<[^>]+>", "", text).lower()).strip("-")


def with_ids(content: str) -> tuple[str, list[tuple[str, str]]]:
    """Gives every <h2> an id; returns the content and its (id, title) list."""
    headings = []

    def name(m: re.Match) -> str:
        title = m.group(1)
        headings.append((slug(title), re.sub(r"<[^>]+>", "", title)))
        return f'<h2 id="{headings[-1][0]}">{title}</h2>'

    return re.sub(r"<h2>(.*?)</h2>", name, content), headings


def guide_page(n: int, content: str) -> str:
    section, page, title, summary = PAGES[n]
    content, headings = with_ids(content)
    side = "".join(
        f"<h4>{name}</h4><ul>"
        + "".join(
            f'<li><a href="{p}.html"{' aria-current="page"' if p == page else ""}>{t}</a></li>' for p, t, _ in pages
        )
        + "</ul>"
        for name, pages in GUIDE
    )
    toc = "".join(f'<li><a href="#{i}">{t}</a></li>' for i, t in headings)
    pager = ""
    if n:
        pager += f'<a class="prev" href="{PAGES[n - 1][1]}.html"><small>Previous</small><b>{PAGES[n - 1][2]}</b></a>'
    if n + 1 < len(PAGES):
        pager += f'<a class="next" href="{PAGES[n + 1][1]}.html"><small>Next</small><b>{PAGES[n + 1][2]}</b></a>'
    body = f"""<main id="main" class="wrap doc">
  <aside class="side-nav" aria-label="Guide"><details open><summary>Guide contents</summary>{side}</details></aside>
  <article class="prose">
    <p class="crumb">{section}</p>
    <h1>{title}</h1>
    {content}
    <nav class="pager" aria-label="Previous and next">{pager}</nav>
  </article>
  <nav class="toc" aria-label="On this page">{"<p>On this page</p><ul>" + toc + "</ul>" if toc else ""}</nav>
</main>"""
    return shell(f"{title} · Pantry guide", summary, body, "../", f"guide/{page}.html")


_CFG_TEST_RE = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
_ESCAPES = {"n": "\n", "r": "\r", "t": "\t", "\\": "\\", '"': '"', "'": "'", "0": "\0"}


def _read_rust_string(src: str, pos: int) -> tuple[str, int]:
    """Reads a quoted Rust string starting at `pos` (pointing at `"`)."""
    i, n, buf = pos + 1, len(src), []
    while i < n:
        ch = src[i]
        if ch == '"':
            return "".join(buf), i + 1
        if ch == "\\" and i + 1 < n:
            nxt = src[i + 1]
            if nxt in ("\n", "\r"):
                i += 2
                while i < n and src[i] in (" ", "\t", "\n", "\r"):
                    i += 1
                continue
            if nxt in _ESCAPES:
                buf.append(_ESCAPES[nxt])
                i += 2
                continue
            if nxt == "x" and i + 3 < n:
                try:
                    buf.append(chr(int(src[i + 2 : i + 4], 16)))
                    i += 4
                    continue
                except ValueError:
                    pass
            if nxt == "u" and i + 2 < n and src[i + 2] == "{":
                close = src.find("}", i + 3)
                if close != -1:
                    try:
                        buf.append(chr(int(src[i + 3 : close].replace("_", ""), 16)))
                        i = close + 1
                        continue
                    except ValueError:
                        pass
            buf.append(nxt)
            i += 2
        else:
            buf.append(ch)
            i += 1
    return "".join(buf), n


def _read_rust_raw_string(src: str, pos: int) -> tuple[str, int] | None:
    """Reads a Rust raw string (`r"..."`, `r#"..."#`, ...) starting at `r`."""
    n = len(src)
    k = pos + 1
    while k < n and src[k] == "#":
        k += 1
    if k >= n or src[k] != '"':
        return None
    end_delim = '"' + "#" * (k - pos - 1)
    end = src.find(end_delim, k + 1)
    if end == -1:
        return src[k + 1 :], n
    return src[k + 1 : end], end + len(end_delim)


def _rust_tokens(src: str, *, skip_tests: bool = True):
    """Yields `(kind, value)` tokens from Rust source, skipping comments, char/byte literals, and `#[cfg(test)]`."""
    i, n = 0, len(src)
    skip_item = False
    skip_depth = 0
    while i < n:
        ch = src[i]
        if ch.isspace():
            i += 1
            continue
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            nl = src.find("\n", i + 2)
            i = n if nl == -1 else nl + 1
            continue
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            depth, i = 1, i + 2
            while i < n and depth > 0:
                if src[i : i + 2] == "/*":
                    depth += 1
                    i += 2
                elif src[i : i + 2] == "*/":
                    depth -= 1
                    i += 2
                else:
                    i += 1
            continue
        if skip_tests and not skip_item and ch == "#":
            m = _CFG_TEST_RE.match(src, i)
            if m:
                skip_item, skip_depth = True, 0
                i = m.end()
                continue
        if ch == "'":
            if i + 1 < n and src[i + 1] == "\\":
                i += 2
                while i < n and src[i] != "'":
                    i += 1
                i += 1
            elif i + 2 < n and src[i + 2] == "'":
                i += 3
            else:
                i += 1
            continue
        if ch in ("b", "c") and i + 1 < n:
            if src[i + 1] == '"':
                _, i = _read_rust_string(src, i + 1)
                continue
            if src[i + 1] == "r":
                raw = _read_rust_raw_string(src, i + 1)
                if raw is not None:
                    _, i = raw
                    continue
        if ch == "r":
            raw = _read_rust_raw_string(src, i)
            if raw is not None:
                value, i = raw
                if not skip_item:
                    yield ("str", value)
                continue
        if ch == '"':
            value, i = _read_rust_string(src, i)
            if not skip_item:
                yield ("str", value)
            continue
        if skip_item:
            if ch == "{":
                skip_depth += 1
            elif ch == "}":
                skip_depth -= 1
                if skip_depth == 0:
                    skip_item = False
            elif ch == ";" and skip_depth == 0:
                skip_item = False
            i += 1
            continue
        if ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and (src[j].isalnum() or src[j] == "_"):
                j += 1
            yield ("ident", src[i:j])
            i = j
            continue
        if ch.isdigit():
            j = i + 1
            while j < n and (src[j].isdigit() or src[j] == "_"):
                j += 1
            if j + 1 < n and src[j] == "." and src[j + 1].isdigit():
                j += 1
                while j < n and (src[j].isdigit() or src[j] == "_"):
                    j += 1
            yield ("num", src[i:j])
            i = j
            continue
        yield ("punct", ch)
        i += 1


def _parse_const_value(tokens: list[tuple[str, str]]):
    if len(tokens) == 1:
        kind, val = tokens[0]
        if kind == "str":
            return val
        if kind == "ident" and val in ("true", "false"):
            return val == "true"
        if kind == "num":
            clean = val.replace("_", "")
            return float(clean) if "." in clean else int(clean)
    if (
        len(tokens) >= 3
        and all(t[0] == "num" or t == ("punct", "*") for t in tokens)
        and tokens[0][0] == "num"
        and tokens[-1][0] == "num"
    ):
        acc: int | float = 1
        for kind, val in tokens:
            if kind == "num":
                clean = val.replace("_", "")
                acc *= float(clean) if "." in clean else int(clean)
        return acc
    if len(tokens) >= 3 and tokens[:2] == [("punct", "&"), ("punct", "[")] and tokens[-1] == ("punct", "]"):
        pairs: dict[str, str] = {}
        i, inner = 0, tokens[2:-1]
        while i < len(inner):
            if (
                i + 4 < len(inner)
                and inner[i] == ("punct", "(")
                and inner[i + 1][0] == "str"
                and inner[i + 2] == ("punct", ",")
                and inner[i + 3][0] == "str"
                and inner[i + 4] == ("punct", ")")
            ):
                pairs[inner[i + 1][1]] = inner[i + 3][1]
                i += 5
                if i < len(inner) and inner[i] == ("punct", ","):
                    i += 1
            else:
                return None
        return pairs
    return None


def constants(module: str) -> dict:
    """A module's top-level Rust `const` literals and `&[(&str, &str)]` tables."""
    found = {}
    tokens = list(_rust_tokens((CODE / f"{module}.rs").read_text()))
    i, n, depth = 0, len(tokens), 0
    while i < n:
        tok = tokens[i]
        if tok == ("punct", "{"):
            depth += 1
        elif tok == ("punct", "}"):
            depth = max(0, depth - 1)
        elif depth == 0 and tok == ("ident", "const") and i + 2 < n and tokens[i + 1][0] == "ident":
            name = tokens[i + 1][1]
            j = i + 2
            while j < n and tokens[j] != ("punct", "=") and tokens[j] != ("punct", ";"):
                j += 1
            if j < n and tokens[j] == ("punct", "="):
                k, nested = j + 1, 0
                while k < n:
                    if tokens[k][0] == "punct" and tokens[k][1] in "([{":
                        nested += 1
                    elif tokens[k][0] == "punct" and tokens[k][1] in ")]}":
                        nested = max(0, nested - 1)
                    elif nested == 0 and tokens[k] == ("punct", ";"):
                        break
                    k += 1
                value = _parse_const_value(tokens[j + 1 : k])
                if value is not None:
                    found[name] = value
                i = k + 1
                continue
        i += 1
    return found


def _minutes(seconds: float) -> str:
    return f"{seconds / 60:g} minute{'s' * (seconds != 60)}"


def _rupees(value: float) -> str:
    return f"₹{value:,.0f}"


def facts() -> dict[str, str]:
    bot, accounts, fill_, intent = (constants(m) for m in ("bot", "accounts", "fill", "intent"))
    commands = {f"/{c}": d for c, d in bot["COMMANDS"].items()} | {
        f"{c} {example}": "Change a setting (owner only)" for c, example in bot["SETTINGS_SPEC"].items()
    }
    rows = "".join(f"<tr><td><b>{html.escape(c)}</b></td><td>{html.escape(d)}</td></tr>" for c, d in commands.items())
    said = re.findall(r'^"(.+)" -> (?!nothing)', intent["PROMPT"], re.M)
    return {
        "BOT": f"https://t.me/{BOT}",
        "HANDLE": f"@{BOT}",
        "ICON": TELEGRAM_ICON,
        "hold": _minutes(bot["HOLD_SECS"]),
        "pick_wait": _minutes(bot["PICK_WAIT_SECS"]),
        "code_wait": _minutes(bot["OTP_WAIT_SECS"]),
        "cards": str(bot["CARDS"]),
        "min_order": _rupees(accounts["DEFAULT_MIN_ORDER"]),
        "daily_cap": _rupees(accounts["DEFAULT_DAILY_CAP"]),
        "invite_valid": f"{accounts['INVITE_VALID_HOURS']:g} hours",
        "max_packs": str(fill_["MAX_PACKS"]),
        "commands": f"<table><thead><tr><th>Send</th><th>What it does</th></tr></thead><tbody>{rows}</tbody></table>",
        "phrases": '<ul class="phrases">' + "".join(f"<li>“{html.escape(s)}”</li>" for s in said) + "</ul>",
    }


def _format_parts(text: str) -> list[str | None]:
    """Splits a Rust string on `{...}` format placeholders, unescaping `{{` and `}}`."""
    parts: list[str | None] = []
    buf: list[str] = []
    i, n = 0, len(text)
    while i < n:
        ch = text[i]
        if ch == "{":
            if i + 1 < n and text[i + 1] == "{":
                buf.append("{")
                i += 2
            else:
                close = text.find("}", i + 1)
                if close != -1 and "\n" not in text[i + 1 : close]:
                    if buf:
                        parts.append("".join(buf))
                        buf = []
                    parts.append(None)
                    i = close + 1
                else:
                    buf.append(ch)
                    i += 1
        elif ch == "}" and i + 1 < n and text[i + 1] == "}":
            buf.append("}")
            i += 2
        else:
            buf.append(ch)
            i += 1
    if buf:
        parts.append("".join(buf))
    return parts


def templates_from_source(src: str) -> set[str]:
    """Regex patterns for each line of every Rust string literal in `src`."""
    patterns: set[str] = set()
    for kind, value in _rust_tokens(src):
        if kind != "str":
            continue
        line, said, has_placeholder = "", "", False
        for part in _format_parts(value):
            if part is None:
                line += ".+?"
                has_placeholder = True
            else:
                for n, piece in enumerate(part.split("\n")):
                    if n:
                        if said.strip() and (not has_placeholder or len(said) >= 2):
                            patterns.add(line)
                        line, said, has_placeholder = "", "", False
                    line += re.escape(_plain(piece))
                    said += piece
        if said.strip() and (not has_placeholder or len(said) >= 2):
            patterns.add(line)
    return patterns


def templates() -> list[re.Pattern]:
    """Each line of every string in the bot's Rust code, its {fields} matching anything."""
    patterns: set[str] = set()
    for path in sorted(CODE.glob("*.rs")):
        patterns |= templates_from_source(path.read_text())
    return [re.compile(line) for line in patterns]


def _plain(text: str) -> str:
    return text.translate(str.maketrans("‘’“”", "''\"\""))


class Quotes(HTMLParser):
    """The text of each element with class "bot", without its buttons (class "kb")."""

    VOID = frozenset({"br", "img", "input", "meta", "link", "path", "rect"})

    def __init__(self):
        super().__init__()
        self.quotes, self.open = [], []  # open: (is a quote, is a button) per open element

    def handle_starttag(self, tag, attrs):
        if tag in self.VOID:
            return
        classes = (dict(attrs).get("class") or "").split()
        self.open.append(("bot" in classes, "kb" in classes))
        if "bot" in classes:
            self.quotes.append("")

    def handle_endtag(self, tag):
        if tag not in self.VOID and self.open:
            self.open.pop()

    def handle_data(self, data):
        if any(q for q, _ in self.open) and not any(b for _, b in self.open):
            self.quotes[-1] += data


def stale(page: str, text: str, known: list[re.Pattern]) -> list[str]:
    """The lines quoted from the bot on a page that no message in its code can say."""
    parser = Quotes()
    parser.feed(text)
    lines = [_plain(line).strip() for quote in parser.quotes for line in quote.split("\n")]
    return [f"{page}: {line}" for line in lines if line and not any(t.fullmatch(line) for t in known)]


def fill(text: str, values: dict[str, str]) -> str:
    def value(m: re.Match) -> str:
        if m.group(1) not in values:
            raise SystemExit(f"unknown {{{{{m.group(1)}}}}}")
        return values[m.group(1)]

    return re.sub(r"\{\{(\w+)\}\}", value, text)


def build(out: Path = OUT) -> None:
    values, known, problems = facts(), templates(), []
    pages = {"index.html": fill((SITE / "home.html").read_text(), values)}
    for page in (p for _, p, *_ in PAGES):
        pages[f"guide/{page}.html"] = fill((SITE / "guide" / f"{page}.html").read_text(), values)
    for page, text in pages.items():
        problems += stale(page, text, known)
    if problems:
        raise SystemExit("quoted from the bot, but no longer in its code:\n" + "\n".join(problems))
    shutil.rmtree(out, ignore_errors=True)
    (out / "guide").mkdir(parents=True)
    for asset in ASSETS:
        shutil.copy(SITE / asset, out / asset)
    title = "Pantry · Groceries from a voice note"
    description = "Say what you need on Telegram. Pantry orders it from Zepto, checks the bill, and never spends more than you allow."  # noqa: E501
    (out / "index.html").write_text(shell(title, description, pages["index.html"], "", ""))
    for n, (_, page, *_) in enumerate(PAGES):
        (out / "guide" / f"{page}.html").write_text(guide_page(n, pages[f"guide/{page}.html"]))


if __name__ == "__main__":
    build(Path(sys.argv[1]) if len(sys.argv) > 1 else OUT)
