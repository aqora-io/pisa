# /// script
# requires-python = ">=3.11"
# ///
"""Paired comparisons of per-query evaluation records.

Reads the JSONL that `pisa-search eval --per-query` writes (one record per
query and configuration: set, config, id, style, split, answers, exclude,
ranks, hits) and prints markdown: each configuration's metrics, then each
compared configuration against its base, query by query.

A FILE may be given as FILE=LABEL. With several files, configurations are
named LABEL:CONFIG (the label defaults to the file's stem), so two indices
evaluated alike can be paired: --pair lsv2:fused=haiku:fused.

Ranks past --cutoff count as not found, so a 100-hit dump scores like the
published 50-hit tables.
"""

import argparse
import fnmatch
import json
import math
import random
import sys
from collections import defaultdict
from pathlib import Path

METRICS = ["r1", "r5", "r10", "r50", "mrr", "ndcg10"]


def per_query(ranks, cutoff):
    """One query's metrics, as `Metrics::add` in crates/pisa-search/src/eval.rs."""
    ranks = [r if r is not None and r <= cutoff else None for r in ranks]
    n = max(len(ranks), 1)
    found = [r for r in ranks if r is not None]

    def within(k):
        return sum(1 for r in found if r <= k) / n

    def gain(r):
        return 1 / math.log2(r + 1)

    ideal = sum(gain(i) for i in range(1, min(len(ranks), 10) + 1))
    dcg = sum(gain(r) for r in found if r <= 10)
    return {
        "r1": within(1),
        "r5": within(5),
        "r10": within(10),
        "r50": within(50),
        "mrr": 1 / min(found) if found else 0.0,
        "ndcg10": dcg / ideal if ideal > 0 else 0.0,
    }


def mean(xs):
    return sum(xs) / len(xs) if xs else 0.0


def sign_test(wins, losses):
    """Two-sided exact binomial p of wins against losses, ties dropped."""
    n = wins + losses
    if n == 0:
        return 1.0
    k = min(wins, losses)
    tail = sum(math.comb(n, i) for i in range(k + 1)) / 2**n
    return min(1.0, 2 * tail)


def cluster_ci(pairs, metric, rounds, seed):
    """95% bootstrap interval of the mean difference, resampling targets
    (a query's answers) rather than queries: the styles of one target are
    not independent."""
    by_cluster = defaultdict(list)
    for key, base, other in pairs:
        by_cluster[key].append(other[metric] - base[metric])
    clusters = list(by_cluster.values())
    rng = random.Random(seed)
    means = []
    for _ in range(rounds):
        total, count = 0.0, 0
        for _ in clusters:
            c = clusters[rng.randrange(len(clusters))]
            total += sum(c)
            count += len(c)
        means.append(total / count)
    means.sort()
    return means[int(0.025 * rounds)], means[int(0.975 * rounds) - 1]


def load(specs):
    records = []
    for spec in specs:
        path, _, label = spec.partition("=")
        label = label or Path(path).stem
        with open(path) as f:
            for line in f:
                if line.strip():
                    r = json.loads(line)
                    if len(specs) > 1:
                        r["config"] = f"{label}:{r['config']}"
                    records.append(r)
    return records


def keep(r, args, only):
    if args.split and r["split"] != args.split:
        return False
    if args.sets and r["set"] not in args.sets:
        return False
    if args.styles and not any(fnmatch.fnmatch(r["style"], g) for g in args.styles):
        return False
    if only is not None and r["id"] not in only:
        return False
    return True


def groups(r, by_style):
    yield (r["set"], "all")
    if by_style:
        yield (r["set"], r["style"])


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("files", nargs="+", help="per-query JSONL, as FILE or FILE=LABEL")
    p.add_argument("--base", help="compare every other configuration against this one")
    p.add_argument("--pair", action="append", default=[], help="BASE=OTHER, repeatable")
    p.add_argument("--configs", help="comma-separated configurations to show (default: all)")
    p.add_argument("--sets", type=lambda s: s.split(","), help="comma-separated sets")
    p.add_argument("--styles", type=lambda s: s.split(","), help="comma-separated style globs")
    p.add_argument("--split", choices=["dev", "test"])
    p.add_argument("--only-ids", help="file of query ids, one a line: only these")
    p.add_argument("--by-style", action="store_true", help="a row per style as well as per set")
    p.add_argument("--cutoff", type=int, default=50)
    p.add_argument("--rounds", type=int, default=2000)
    p.add_argument("--seed", type=int, default=1)
    args = p.parse_args()

    only = None
    if args.only_ids:
        only = {l.strip() for l in open(args.only_ids) if l.strip()}
    records = [r for r in load(args.files) if keep(r, args, only)]
    if not records:
        sys.exit("no records left after filtering")
    configs = sorted({r["config"] for r in records})
    if args.configs:
        configs = [c for c in args.configs.split(",") if c in configs]

    # (set, style) -> config -> id -> record
    table = defaultdict(lambda: defaultdict(dict))
    for r in records:
        r["m"] = per_query(r["ranks"], args.cutoff)
        for g in groups(r, args.by_style):
            table[g][r["config"]][r["id"]] = r

    out = ["| Set | Style | Config | Queries | " + " | ".join(METRICS) + " |",
           "| --- | --- | --- | ---: | " + " | ".join("---:" for _ in METRICS) + " |"]
    for g in sorted(table):
        for c in configs:
            rs = table[g].get(c)
            if not rs:
                continue
            ms = [r["m"] for r in rs.values()]
            vals = " | ".join(f"{mean([m[k] for m in ms]):.3f}" for k in METRICS)
            out.append(f"| {g[0]} | {g[1]} | {c} | {len(ms)} | {vals} |")
    print("\n".join(out))

    pairs = [tuple(x.split("=", 1)) for x in args.pair]
    if args.base:
        pairs += [(args.base, c) for c in configs if c != args.base]
    if not pairs:
        return
    print()
    print("| Set | Style | Base → other | Queries | ΔR@1 | ΔR@10 | ΔMRR | W/L/T at R@10 | sign p | 95% CI ΔR@10 | 95% CI ΔMRR |")
    print("| --- | --- | --- | ---: | ---: | ---: | ---: | --- | ---: | --- | --- |")
    for g in sorted(table):
        for base, other in pairs:
            b, o = table[g].get(base, {}), table[g].get(other, {})
            ids = sorted(set(b) & set(o))
            if not ids:
                continue
            matched = [("|".join(sorted(b[i]["answers"])), b[i]["m"], o[i]["m"]) for i in ids]
            d = {k: mean([om[k] - bm[k] for _, bm, om in matched]) for k in METRICS}
            wins = sum(1 for _, bm, om in matched if om["r10"] > bm["r10"])
            losses = sum(1 for _, bm, om in matched if om["r10"] < bm["r10"])
            ties = len(matched) - wins - losses
            lo10, hi10 = cluster_ci(matched, "r10", args.rounds, args.seed)
            lom, him = cluster_ci(matched, "mrr", args.rounds, args.seed)
            print(
                f"| {g[0]} | {g[1]} | {base} → {other} | {len(ids)} | {d['r1']:+.3f} | {d['r10']:+.3f} | "
                f"{d['mrr']:+.3f} | {wins}/{losses}/{ties} | {sign_test(wins, losses):.3f} | "
                f"[{lo10:+.3f}, {hi10:+.3f}] | [{lom:+.3f}, {him:+.3f}] |"
            )


if __name__ == "__main__":
    main()
