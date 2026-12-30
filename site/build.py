#!/usr/bin/env python3
"""Build the landing page and the docs into target/site/nanduti."""

import os
import posixpath
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SITE = ROOT / "site"
STAGE = ROOT / "target" / "site-book"
OUT = ROOT / "target" / "site" / "nanduti"
REPO = "https://github.com/vzsoares/nanduti"
MDBOOK = os.environ.get("MDBOOK", "mdbook")
LINK = re.compile(r"(\]\()([^)\s]+)(\))")


def pages():
    """Repo path to book path of every page and image the book holds."""
    found = {
        "README.md": "overview.md",
        "CONTRIBUTING.md": "contributing.md",
        "SECURITY.md": "security.md",
    }
    for doc in sorted((ROOT / "docs").glob("*.md")):
        found[f"docs/{doc.name}"] = doc.name
    for image in sorted((ROOT / "docs" / "images").iterdir()):
        found[f"docs/images/{image.name}"] = f"images/{image.name}"
    return found


def relink(source, text, book):
    """Point relative links at the book page, or at GitHub if it has none."""

    def swap(match):
        target = match.group(2)
        if re.match(r"[a-z]+:|#", target):
            return match.group(0)
        path, mark, anchor = target.partition("#")
        repo_path = posixpath.normpath(posixpath.join(posixpath.dirname(source), path))
        if repo_path in book:
            start = posixpath.dirname(book[source]) or "."
            new = posixpath.relpath(book[repo_path], start)
        elif (ROOT / repo_path).exists():
            kind = "tree" if (ROOT / repo_path).is_dir() else "blob"
            new = f"{REPO}/{kind}/main/{repo_path}"
        else:
            sys.exit(f"{source}: link to a missing file: {target}")
        return f"{match.group(1)}{new}{mark}{anchor}{match.group(3)}"

    return LINK.sub(swap, text)


def check_version():
    workflow = (ROOT / ".github" / "workflows" / "pages.yml").read_text()
    pinned = re.search(r"MDBOOK_VERSION: (\S+)", workflow)
    if pinned is None:
        sys.exit("pages.yml has no MDBOOK_VERSION")
    try:
        got = subprocess.run(
            [MDBOOK, "--version"], check=True, capture_output=True, text=True
        ).stdout.split()[-1]
    except FileNotFoundError:
        sys.exit(f"mdbook not found: cargo install mdbook --version {pinned[1]} --locked")
    if got.lstrip("v") != pinned[1]:
        sys.exit(f"mdbook {pinned[1]} is pinned, found {got}")


def main():
    check_version()
    for folder in (STAGE, OUT):
        shutil.rmtree(folder, ignore_errors=True)
    source = STAGE / "src"
    source.mkdir(parents=True)
    shutil.copy(SITE / "book.toml", STAGE)
    shutil.copytree(SITE / "theme", STAGE / "theme")
    shutil.copy(SITE / "favicon.svg", STAGE / "theme")
    shutil.copy(SITE / "SUMMARY.md", source)

    book = pages()
    summary = (SITE / "SUMMARY.md").read_text()
    for repo_path, book_path in book.items():
        target = source / book_path
        target.parent.mkdir(parents=True, exist_ok=True)
        if not repo_path.endswith(".md"):
            shutil.copy(ROOT / repo_path, target)
            continue
        if f"({book_path})" not in summary:
            sys.exit(f"{repo_path} is not in site/SUMMARY.md")
        target.write_text(relink(repo_path, (ROOT / repo_path).read_text(), book))

    OUT.mkdir(parents=True)
    subprocess.run([MDBOOK, "build", str(STAGE), "-d", str(OUT / "docs")], check=True)
    for name in ("index.html", "style.css", "favicon.svg"):
        shutil.copy(SITE / name, OUT)
    shutil.copy(ROOT / "docs" / "images" / "tui.png", OUT)
    print(f"built {OUT}")


if __name__ == "__main__":
    main()
