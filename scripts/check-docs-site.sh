#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Validate docs/site/ HTML structure, inline & external JS syntax (node --check),
# local relative asset/file links, and in-page anchors ahead of GitHub Pages deploy.
#
# Usage:
#   ./scripts/check-docs-site.sh [--root <repo_dir>]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --root)
      if [[ $# -lt 2 || -z "${2:-}" ]]; then
        echo "Error: --root requires a directory path" >&2
        exit 2
      fi
      ROOT_DIR="$2"
      shift 2
      ;;
    -h|--help)
      sed -n '2,8p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

SITE_DIR="${ROOT_DIR}/docs/site"
if [[ ! -d "${SITE_DIR}" || ! -f "${SITE_DIR}/index.html" ]]; then
  echo "FAIL: missing docs/site/index.html under ${ROOT_DIR}" >&2
  exit 1
fi

for tool in python3 node; do
  if ! command -v "${tool}" >/dev/null 2>&1; then
    echo "FAIL: required tool '${tool}' not found on PATH" >&2
    exit 1
  fi
done

TMP_JS_DIR="$(mktemp -d /tmp/mzd-docs-site-check.XXXXXX)"
trap 'rm -rf "${TMP_JS_DIR}"' EXIT

python3 -B - "${SITE_DIR}" "${TMP_JS_DIR}" <<'PYEOF'
import os
import sys
from html.parser import HTMLParser
from urllib.parse import urlsplit

site_dir = os.path.realpath(sys.argv[1])
tmp_js_dir = sys.argv[2]

VOID_TAGS = {
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link",
    "meta", "param", "source", "track", "wbr",
    # SVG void / self-contained primitives
    "path", "rect", "line", "polygon", "polyline", "circle", "ellipse", "use", "stop",
}

class SiteHtmlChecker(HTMLParser):
    def __init__(self, rel_path: str):
        super().__init__(convert_charrefs=False)
        self.rel_path = rel_path
        self.stack = []
        self.ids = set()
        self.local_refs = []      # (attr, value, line)
        self.hash_refs = []       # (attr, anchor, line)
        self.http_refs = []       # (attr, value, line)
        self.scripts = []         # (line, text)
        self._in_script = False
        self._script_line = 0
        self._script_chunks = []
        self.errors = []

    def handle_starttag(self, tag: str, attrs):
        line, _ = self.getpos()
        attr_map = dict(attrs)
        if tag not in VOID_TAGS:
            self.stack.append((tag, line))
        if tag == "script" and not attr_map.get("src"):
            self._in_script = True
            self._script_line = line
            self._script_chunks = []
        elem_id = attr_map.get("id")
        if elem_id:
            if elem_id in self.ids:
                self.errors.append(f"{self.rel_path}:{line}: duplicate id=\"{elem_id}\"")
            self.ids.add(elem_id)

        for attr_name in ("href", "src", "data-lb-img", "data-api-anchor"):
            val = attr_map.get(attr_name)
            if not val:
                continue
            val = val.strip()
            if val.startswith("http://"):
                self.http_refs.append((attr_name, val, line))
            elif val.startswith(("https://", "mailto:", "tel:", "data:", "javascript:")):
                continue
            elif val.startswith("#"):
                if len(val) > 1:
                    self.hash_refs.append((attr_name, val[1:], line))
            else:
                self.local_refs.append((attr_name, val, line))

    def handle_startendtag(self, tag: str, attrs):
        line, _ = self.getpos()
        attr_map = dict(attrs)
        elem_id = attr_map.get("id")
        if elem_id:
            if elem_id in self.ids:
                self.errors.append(f"{self.rel_path}:{line}: duplicate id=\"{elem_id}\"")
            self.ids.add(elem_id)
        for attr_name in ("href", "src", "data-lb-img", "data-api-anchor"):
            val = attr_map.get(attr_name)
            if not val:
                continue
            val = val.strip()
            if val.startswith("http://"):
                self.http_refs.append((attr_name, val, line))
            elif val.startswith(("https://", "mailto:", "tel:", "data:", "javascript:")):
                continue
            elif val.startswith("#"):
                if len(val) > 1:
                    self.hash_refs.append((attr_name, val[1:], line))
            else:
                self.local_refs.append((attr_name, val, line))

    def handle_data(self, data: str):
        if self._in_script:
            self._script_chunks.append(data)

    def handle_endtag(self, tag: str):
        line, _ = self.getpos()
        if tag == "script" and self._in_script:
            self.scripts.append((self._script_line, "".join(self._script_chunks)))
            self._in_script = False
            self._script_chunks = []
        if tag in VOID_TAGS:
            return
        if not self.stack:
            self.errors.append(f"{self.rel_path}:{line}: unexpected closing </{tag}>")
            return
        top, open_line = self.stack.pop()
        if top != tag:
            self.errors.append(
                f"{self.rel_path}:{line}: mismatched </{tag}> (expected </{top}> opened at line {open_line})"
            )

html_files = []
for dirpath, _, filenames in os.walk(site_dir):
    for fn in sorted(filenames):
        if fn.endswith(".html"):
            html_files.append(os.path.join(dirpath, fn))

if not html_files:
    print("FAIL: no .html files found in docs/site/", file=sys.stderr)
    sys.exit(1)

all_errors = []
script_idx = 0
local_ref_count = 0
anchor_ref_count = 0

for full_path in sorted(html_files):
    rel = os.path.relpath(full_path, site_dir)
    text = open(full_path, "r", encoding="utf-8").read()
    checker = SiteHtmlChecker(rel)
    checker.feed(text)
    checker.close()

    for tag, open_line in checker.stack:
        checker.errors.append(f"{rel}:{open_line}: unclosed <{tag}>")

    for attr, val, line in checker.http_refs:
        checker.errors.append(f"{rel}:{line}: insecure http:// URL in {attr}=\"{val}\"")

    base_dir = os.path.dirname(full_path)
    for attr, val, line in checker.local_refs:
        local_ref_count += 1
        parsed = urlsplit(val)
        target_rel = parsed.path
        target_abs = os.path.realpath(os.path.join(base_dir, target_rel))
        if not (target_abs == site_dir or target_abs.startswith(site_dir + os.sep)):
            checker.errors.append(
                f"{rel}:{line}: {attr}=\"{val}\" escapes docs/site/ root"
            )
        elif not os.path.isfile(target_abs):
            checker.errors.append(
                f"{rel}:{line}: missing local asset/file referenced by {attr}=\"{val}\""
            )

    for attr, anchor, line in checker.hash_refs:
        anchor_ref_count += 1
        if anchor not in checker.ids:
            checker.errors.append(
                f"{rel}:{line}: broken in-page anchor {attr}=\"#{anchor}\" (no matching id=\"{anchor}\")"
            )

    for s_line, body in checker.scripts:
        script_idx += 1
        out_js = os.path.join(tmp_js_dir, f"inline_{script_idx}_line{s_line}.js")
        with open(out_js, "w", encoding="utf-8") as f:
            f.write(body)

    all_errors.extend(checker.errors)

if all_errors:
    for err in all_errors:
        print(f"FAIL: {err}", file=sys.stderr)
    sys.exit(1)

print(
    f"PASS: HTML balance, {local_ref_count} local asset/file link(s), "
    f"{anchor_ref_count} in-page anchor(s), and {script_idx} inline <script> block(s) extracted across {len(html_files)} HTML file(s)"
)
PYEOF

JS_CHECKED=0
while IFS= read -r jsf; do
  [[ -z "${jsf}" ]] && continue
  node --check "${jsf}"
  JS_CHECKED=$((JS_CHECKED + 1))
done < <(find "${TMP_JS_DIR}" -type f -name '*.js' | sort)

while IFS= read -r jsf; do
  [[ -z "${jsf}" ]] && continue
  node --check "${jsf}"
  JS_CHECKED=$((JS_CHECKED + 1))
done < <(find "${SITE_DIR}" -type f \( -name '*.js' -o -name '*.mjs' \) | sort)

if [[ ${JS_CHECKED} -eq 0 ]]; then
  echo "FAIL: expected at least 1 JavaScript block/file in docs/site/" >&2
  exit 1
fi
echo "PASS: node --check validated ${JS_CHECKED} JavaScript block(s)/file(s) in docs/site/"
