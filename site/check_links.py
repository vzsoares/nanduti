#!/usr/bin/env python3
"""Fail on a broken link or anchor in target/site. Lists outside links."""

import sys
from html.parser import HTMLParser
from pathlib import Path
from urllib.parse import unquote, urljoin, urlsplit

SITE = Path(__file__).resolve().parent.parent / "target" / "site"
LOCAL = "http://site.invalid"


class Page(HTMLParser):
    def __init__(self):
        super().__init__()
        self.links: list[str] = []
        self.ids: set[str] = set()

    def handle_starttag(self, tag, attrs):
        for name, value in attrs:
            if value is None:
                continue
            if name in ("href", "src"):
                self.links.append(value)
            elif name == "id" or (tag == "a" and name == "name"):
                self.ids.add(value)


def parse(path):
    page = Page()
    page.feed(path.read_text())
    return page


def main():
    pages = {path: parse(path) for path in SITE.rglob("*.html")}
    if not pages:
        sys.exit("nothing built: run just site")
    broken, outside, count = [], set(), 0
    for path, page in pages.items():
        here = f"{LOCAL}/{path.relative_to(SITE)}"
        for link in page.links:
            url = urlsplit(urljoin(here, link))
            if f"{url.scheme}://{url.netloc}" != LOCAL:
                outside.add(url.geturl())
                continue
            count += 1
            target = SITE / unquote(url.path).lstrip("/")
            if target.is_dir():
                target = target / "index.html"
            # mdBook's 404.html uses the absolute site-url.
            if not target.is_file() or not url.path.startswith("/nanduti/"):
                broken.append(f"{path.relative_to(SITE)}: {link}")
            elif url.fragment and target in pages:
                if unquote(url.fragment) not in pages[target].ids:
                    broken.append(f"{path.relative_to(SITE)}: no anchor {link}")
    if "--outside" in sys.argv:
        print(*sorted(outside), sep="\n")
    print(f"{len(pages)} pages, {count} local links, {len(broken)} broken")
    if broken:
        sys.exit("\n".join(broken))


if __name__ == "__main__":
    main()
