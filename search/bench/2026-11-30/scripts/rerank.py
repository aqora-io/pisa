# /// script
# requires-python = ">=3.11"
# dependencies = ["zstandard"]
# ///
"""Rescores each query's first --top fused candidates with a cross-encoder
served by llama.cpp (`/v1/rerank`, e.g. Qwen3-Reranker-0.6B), for
experiment B.

Reads the dump of `pisa-search eval --fused-only --limit 100 --per-query`,
the sets it came from (for the query texts) and the index's bundle (for the
candidates' texts, built as `document_view` in crates/pisa-search/src/dense.rs
builds what is embedded). Scores are kept in OUT/scores.jsonl as they come,
so a rerun resumes. Then writes OUT/reranked.jsonl with three records per
scored query, for paired.py:

- fused: the dump's record;
- rerank: the first --top candidates in the reranker's order, the rest as
  they were;
- blend: the first --top candidates by reciprocal-rank fusion of the two
  orders, equally weighted (k = 20, as the engine's fusion), untuned.
"""

import argparse
import concurrent.futures as cf
import io
import json
import random
import sys
import time
import urllib.request
from pathlib import Path

import zstandard

VIEW_CHARS = 2000
RRF_K = 20


def lines(path):
    with open(path, "rb") as f:
        reader = io.TextIOWrapper(zstandard.ZstdDecompressor().stream_reader(f), encoding="utf-8")
        for line in reader:
            if line.strip():
                yield line


def document_view(d):
    """`document_view` in crates/pisa-search/src/dense.rs."""
    head = f"{d['kind']} {d['name']}\n"
    informal = d.get("informal")
    if informal:
        description = f"{informal['informal_name']}\n{informal['statement_nl']}\n"
    elif d.get("docstring"):
        description = d["docstring"] + "\n"
    else:
        description = ""
    signature = d["signature"]
    room = max(0, VIEW_CHARS - (len(head) + len(signature)))
    s = head
    if len(description) <= room:
        s += description
    elif room > 0:
        s += description[: room - 1] + "\n"
    s += signature
    return s[:VIEW_CHARS]


def query_texts(mathlibqr, sets):
    """(set, id) -> the query's text, its fields joined as the engine reads them."""
    out = {}
    styles = ["q1a_lean", "q1b_latex", "q1c_natural", "q2_slogan", "q3_nickname", "q4_special_case"]
    for item in json.load(open(mathlibqr)):
        for style in styles:
            text = (item.get(style) or "").strip()
            if text:
                out[("MathlibQR", f"{item['full_name']}#{style}")] = text
    for path in sets:
        s = json.load(open(path))
        for item in s["items"]:
            q = item["query"]
            fields = [q.get(k) for k in ("description", "text", "latex", "pattern", "goal", "name")]
            out[(s["name"], item["id"])] = "\n".join(f.strip() for f in fields if f and f.strip())
    return out


def ranks(answers, hits, exclude):
    """`ranks` in crates/pisa-search/src/eval.rs."""
    kept = [h for h in hits if h["name"] not in exclude]
    out = []
    for a in answers:
        at = next((i for i, h in enumerate(kept) if h["name"] == a or h.get("sibling") == a), None)
        out.append(None if at is None else at + 1)
    return out


def rerank(url, query, docs):
    body = json.dumps({"query": query, "documents": docs, "top_n": len(docs)}).encode()
    req = urllib.request.Request(f"{url}/v1/rerank", data=body, headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=3600) as r:
        results = json.load(r)["results"]
    scores = [0.0] * len(docs)
    for x in results:
        scores[x["index"]] = x["relevance_score"]
    return scores


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--dump", required=True)
    p.add_argument("--bundle", required=True)
    p.add_argument("--mathlibqr", required=True)
    p.add_argument("--set", action="append", default=[])
    p.add_argument("--url", default="http://localhost:8094")
    p.add_argument("--top", type=int, default=30)
    p.add_argument("--take", action="append", default=[],
                   help="SET[:SPLIT][=N]: queries to score, in this order; N samples, seeded")
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--concurrency", type=int, default=2)
    p.add_argument("--report-only", action="store_true",
                   help="score nothing: write records for the queries scored so far")
    p.add_argument("--weights", type=lambda s: [float(w) for w in s.split(",")], default=[],
                   help="also write blend@W for each reranker weight W (comma-separated), to tune on dev")
    p.add_argument("--out", required=True)
    args = p.parse_args()
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)

    dump = [json.loads(l) for l in open(args.dump)]
    dump = [r for r in dump if r["config"] == "fused"]
    chosen = []
    rng = random.Random(args.seed)
    for take in args.take:
        spec, _, n = take.partition("=")
        name, _, split = spec.partition(":")
        rs = [r for r in dump if r["set"] == name and (not split or r["split"] == split)]
        if n:
            rs = rng.sample(rs, min(int(n), len(rs)))
        chosen += rs
    texts = query_texts(args.mathlibqr, args.set)
    needed = {h["name"] for r in chosen for h in r["hits"][: args.top]}
    views = {}
    for line in lines(Path(args.bundle) / "decls.ndjson.zst"):
        d = json.loads(line)
        if d["name"] in needed:
            views[d["name"]] = document_view(d)
    missing = needed - views.keys()
    if missing:
        sys.exit(f"{len(missing)} candidates are not in the bundle, e.g. {sorted(missing)[:3]}")

    log = out / "scores.jsonl"
    done = {}
    if log.exists():
        for line in open(log):
            try:
                s = json.loads(line)
            except json.JSONDecodeError:  # a line still being written
                continue
            done[(s["set"], s["id"])] = s
    todo = [] if args.report_only else [r for r in chosen if (r["set"], r["id"]) not in done]
    pairs = sum(min(args.top, len(r["hits"])) for r in todo)
    print(f"{len(chosen)} queries chosen, {len(done)} already scored, {len(todo)} to score ({pairs} pairs)",
          file=sys.stderr)

    def score(r):
        names = [h["name"] for h in r["hits"][: args.top]]
        t = time.time()
        scores = rerank(args.url, texts[(r["set"], r["id"])], [views[n] for n in names])
        return {"set": r["set"], "id": r["id"], "names": names, "scores": scores, "seconds": time.time() - t}

    start, n = time.time(), 0
    with open(log, "a") as f, cf.ThreadPoolExecutor(args.concurrency) as pool:
        futures = {pool.submit(score, r): r for r in todo}
        for fut in cf.as_completed(futures):
            try:
                s = fut.result()
            except Exception as e:  # one query's failure must not stop the others
                r = futures[fut]
                print(f"failed {r['set']} {r['id']}: {e!r}", file=sys.stderr)
                continue
            done[(s["set"], s["id"])] = s
            f.write(json.dumps(s) + "\n")
            f.flush()
            n += 1
            if n % 25 == 0:
                rate = n / (time.time() - start)
                print(f"{n}/{len(todo)} queries, {rate * 3600:.0f} an hour", file=sys.stderr)

    name = "reranked-partial.jsonl" if args.report_only else "reranked.jsonl"
    with open(out / name, "w") as f:
        for r in chosen:
            s = done.get((r["set"], r["id"]))
            if s is None:
                continue
            head, tail = r["hits"][: len(s["names"])], r["hits"][len(s["names"]):]
            assert [h["name"] for h in head] == s["names"], r["id"]
            by_rerank = sorted(range(len(head)), key=lambda i: -s["scores"][i])
            rerank_rank = {i: n + 1 for n, i in enumerate(by_rerank)}
            fused_rank = {i: i + 1 for i in range(len(head))}

            def blend(w):
                return sorted(range(len(head)),
                              key=lambda i: -(w / (RRF_K + rerank_rank[i]) + (1 - w) / (RRF_K + fused_rank[i])))

            f.write(json.dumps(r) + "\n")
            orders = [("rerank", by_rerank), ("blend", blend(0.5))] + [(f"blend@{w:g}", blend(w)) for w in args.weights]
            for config, order in orders:
                hits = [head[i] for i in order] + tail
                f.write(json.dumps(dict(r, config=config, hits=hits, ranks=ranks(r["answers"], hits, r["exclude"]))) + "\n")
    secs = [s["seconds"] for s in done.values()]
    print(f"wrote {out / name}: {len(done)} of {len(chosen)} queries; mean {sum(secs) / len(secs):.1f} s per "
          f"query of {args.top} candidates", file=sys.stderr)


if __name__ == "__main__":
    main()
