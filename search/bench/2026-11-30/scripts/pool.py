# /// script
# requires-python = ">=3.11"
# dependencies = ["zstandard"]
# ///
"""Builds experiment C's pool: a corpus of about 20,000 declarations in which
MathlibQR's targets compete with their module neighbours and random Mathlib
declarations, written twice under two env_ids so that two bundles of it can
be loaded side by side.

The pool holds MathlibQR's targets present in the index, the declarations
they are deprecated to and their `to_additive` counterparts, every
declaration in those declarations' modules, and then random Mathlib
declarations that have a description, until --size.

Writes to OUT: pool.txt, targets.txt (the targets and their replacements),
lsv2.txt (pool declarations whose description is LeanSearch v2's), and
corpus-<arm>/ for each --arm, a corpus that `pisa-search build` reads.
"""

import argparse
import io
import json
import random
import shutil
from collections import Counter
from pathlib import Path

import zstandard


def lines(path):
    with open(path, "rb") as f:
        reader = io.TextIOWrapper(zstandard.ZstdDecompressor().stream_reader(f), encoding="utf-8")
        for line in reader:
            if line.strip():
                yield line


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--corpus", required=True)
    p.add_argument("--bundle", required=True, help="the index's bundle, for description sources")
    p.add_argument("--mathlibqr", required=True)
    p.add_argument("--size", type=int, default=20000)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--arm", action="append", default=[], help="env_id of a copy of the pool corpus")
    p.add_argument("--out", required=True)
    args = p.parse_args()
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)

    info = {}  # name -> (module, library, source, deprecated_to, additive_sibling)
    for line in lines(Path(args.bundle) / "decls.ndjson.zst"):
        d = json.loads(line)
        source = (d.get("informal") or {}).get("source")
        info[d["name"]] = (d["module"], d["library"], source, d.get("deprecated_to"), d.get("additive_sibling"))

    asked = [item["full_name"] for item in json.load(open(args.mathlibqr))]
    targets = [t for t in dict.fromkeys(asked) if t in info]
    related = set(targets)
    for t in targets:
        for other in info[t][3:5]:
            if other and other in info:
                related.add(other)
    modules = {info[n][0] for n in related}
    pool = {n for n, i in info.items() if i[0] in modules} | related
    rng = random.Random(args.seed)
    fill = sorted(n for n, i in info.items() if i[1] == "Mathlib" and i[2] and n not in pool)
    rng.shuffle(fill)
    pool |= set(fill[: max(0, args.size - len(pool))])

    corpus = Path(args.corpus)
    kept, libraries = [], Counter()
    for line in lines(corpus / "decls.ndjson.zst"):
        name = json.loads(line)["name"]
        if name in pool:
            kept.append(line)
            libraries[info[name][1]] += 1
    names = [json.loads(l)["name"] for l in kept]
    (out / "pool.txt").write_text("\n".join(names) + "\n")
    (out / "targets.txt").write_text("\n".join(sorted(related)) + "\n")
    lsv2 = [n for n in names if (info[n][2] or "").startswith("lsv2")]
    (out / "lsv2.txt").write_text("\n".join(lsv2) + "\n")

    manifest = json.load(open(corpus / "manifest.json"))
    for arm in args.arm:
        d = out / f"corpus-{arm}"
        d.mkdir(exist_ok=True)
        with open(d / "decls.ndjson.zst", "wb") as f:
            f.write(zstandard.ZstdCompressor(level=3).compress("".join(kept).encode()))
        shutil.copyfile(corpus / "modules.ndjson.zst", d / "modules.ndjson.zst")
        m = dict(manifest, env_id=arm, decls=len(kept), libraries=dict(sorted(libraries.items())))
        (d / "manifest.json").write_text(json.dumps(m, indent=2) + "\n")

    sources = Counter((info[n][2] or "none").split("-")[0] for n in names)
    print(f"{len(asked)} MathlibQR targets asked, {len(targets)} in the index, {len(related)} with "
          f"replacements and counterparts, {len(modules)} modules; pool {len(names)} "
          f"({dict(libraries)}); description sources {dict(sources)}; "
          f"{sum(1 for t in related if (info[t][2] or '').startswith('lsv2'))} of the targets are LeanSearch v2's")


if __name__ == "__main__":
    main()
