# /// script
# requires-python = ">=3.11"
# ///
"""Has Claude describe evaluation queries written in LaTeX or Lean in plain
English, for experiment A: the dense lane then embeds the description.

The model sees only the query's text and its format, never the item's id,
answers, exclusions or source (MathlibQR ids carry the target's name).

Writes OUT/descriptions.jsonl as it goes (rerunning skips ids already there)
and OUT/descriptions.json, an object of id to description, for
`pisa-search eval --describe`. Needs ANTHROPIC_API_KEY.
"""

import argparse
import concurrent.futures as cf
import fnmatch
import json
import os
import re
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path

MODEL = "claude-haiku-5-5"
# $ per million tokens: input, output (crates/pisa-search/src/llm.rs).
PRICE = (0.10, 0.50)

SYSTEM = """\
You rewrite queries for a search engine over Lean 4 libraries of mathematics and physics \
(Mathlib, Physlib). A query names a result or definition someone is looking for, written in \
LaTeX or in Lean notation. Write one or two plain English sentences that say what the query is \
looking for, the way a textbook would state it: name the objects and structures involved and \
how they are related, in standard mathematical or physical terms rather than symbols. Keep every \
hypothesis the query states and add none it doesn't. A Lean proof goal lists hypotheses above \
`⊢` and the statement to prove after it: describe the statement, with the hypotheses it needs. \
Write the statement itself, starting with the mathematics, as in "The composition of two open \
immersions of schemes is an open immersion." Never mention the query, the goal or what is asked. \
Don't guess Lean declaration names, and don't prove, judge or answer the query. Output only the \
sentences."""


def mathlib_qr(path, styles):
    for item in json.load(open(path)):
        for style in styles:
            text = (item.get(style) or "").strip()
            if text:
                fmt = "LaTeX" if style == "q1b_latex" else "Lean notation"
                yield {"id": f"{item['full_name']}#{style}", "text": text, "format": fmt,
                       "answers": [item["full_name"]]}


def eval_set(path, globs):
    for item in json.load(open(path))["items"]:
        if not item["answers"] or not any(fnmatch.fnmatch(item["style"], g) for g in globs):
            continue
        q = item["query"]
        if "goal" in q:
            text, fmt = q["goal"], "a Lean proof goal"
        elif "latex" in q:
            text, fmt = q["latex"], "LaTeX"
        else:
            text, fmt = q["text"], "LaTeX" if item["style"].endswith("/latex") else "Lean notation"
        yield {"id": item["id"], "text": text, "format": fmt, "answers": item["answers"]}


def describe(item, key):
    body = json.dumps({
        "model": MODEL,
        "max_tokens": 1024,
        "system": SYSTEM,
        "messages": [{"role": "user", "content": f"Format: {item['format']}\n<query>\n{item['text']}\n</query>"}],
        "output_config": {"effort": "low"},
    }).encode()
    for attempt in range(6):
        req = urllib.request.Request(
            "https://api.anthropic.com/v1/messages", data=body, method="POST",
            headers={"x-api-key": key, "anthropic-version": "2023-06-01", "content-type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=120) as r:
                out = json.load(r)
            text = "".join(b.get("text", "") for b in out["content"] if b["type"] == "text").strip()
            return {"id": item["id"], "description": text, "usage": out["usage"]}
        except urllib.error.HTTPError as e:
            if e.code in (429, 500, 502, 503, 529) and attempt < 5:
                time.sleep(2 ** attempt)
                continue
            raise RuntimeError(f"{item['id']}: HTTP {e.code}: {e.read()[:300]!r}") from None
    raise RuntimeError(f"{item['id']}: gave up")


def mentions_answer(text, answers):
    """Whether `text` names an answer as Lean would: its full name, or its
    last component when that is a Lean-style name (with an underscore), as
    a whole token. Plain words such as `comp` or `inter` don't count."""
    tokens = set(re.findall(r"[\w.'₀-₉]+", text))
    return any(a in tokens or ("_" in a.rsplit(".", 1)[-1] and a.rsplit(".", 1)[-1] in tokens) for a in answers)


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--mathlibqr", help="MathlibQR.json")
    p.add_argument("--mathlibqr-styles", default="q1a_lean,q1b_latex")
    p.add_argument("--select", action="append", default=[], help="SETFILE:STYLEGLOB[,GLOB], repeatable")
    p.add_argument("--out", required=True)
    p.add_argument("--concurrency", type=int, default=16)
    p.add_argument("--limit", type=int, help="describe at most this many (a pilot)")
    args = p.parse_args()

    items = []
    if args.mathlibqr:
        items += mathlib_qr(args.mathlibqr, args.mathlibqr_styles.split(","))
    for sel in args.select:
        path, _, globs = sel.rpartition(":")
        items += eval_set(path, globs.split(","))
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    log = out / "descriptions.jsonl"
    done = {}
    if log.exists():
        for line in open(log):
            r = json.loads(line)
            done[r["id"]] = r
    todo = [i for i in items if i["id"] not in done][: args.limit]
    print(f"{len(items)} queries selected, {len(done)} already described, {len(todo)} to describe", file=sys.stderr)

    key = os.environ["ANTHROPIC_API_KEY"]
    failed = 0
    with open(log, "a") as f, cf.ThreadPoolExecutor(args.concurrency) as pool:
        for fut in cf.as_completed([pool.submit(describe, i, key) for i in todo]):
            try:
                r = fut.result()
            except RuntimeError as e:
                failed += 1
                print(e, file=sys.stderr)
                continue
            done[r["id"]] = r
            f.write(json.dumps(r) + "\n")
            f.flush()

    by_id = {i["id"]: i for i in items}
    kept = {k: v["description"] for k, v in done.items() if k in by_id and v["description"]}
    (out / "descriptions.json").write_text(json.dumps(kept, indent=1, ensure_ascii=False) + "\n")
    inp = sum(v["usage"]["input_tokens"] for v in done.values())
    outp = sum(v["usage"]["output_tokens"] for v in done.values())
    empty = sum(1 for k in by_id if k in done and not done[k]["description"])
    q_named = sum(1 for i in items if mentions_answer(i["text"], i["answers"]))
    d_named = sum(1 for i in items if i["id"] in kept and mentions_answer(kept[i["id"]], i["answers"]))
    print(
        f"{len(kept)} described, {empty} empty, {failed} failed; {inp} input and {outp} output tokens, "
        f"${(inp * PRICE[0] + outp * PRICE[1]) / 1e6:.3f}; an answer's name appears in "
        f"{q_named} queries and {d_named} descriptions",
        file=sys.stderr,
    )


if __name__ == "__main__":
    main()
