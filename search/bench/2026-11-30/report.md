# Three ideas from "Semantic Search over 9 Million Mathematical Theorems", tested on pisa search, 2026-11-30

The paper ([arXiv 2602.05216](https://arxiv.org/abs/2602.05216), TheoremSearch) finds that natural-language descriptions embed far better than raw LaTeX, that the model writing them matters, and that a small cross-encoder reranker over the top 100 helps. pisa already embeds descriptions, with the same embedder (Qwen3-Embedding-8B). Three of its ideas were untested here:

- **A. Describe queries first:** embed a plain-English description of a LaTeX or Lean query instead of, or with, the query itself.
- **B. Rerank:** rescore the fused candidates with Qwen3-Reranker-0.6B.
- **C. Re-describe:** replace LeanSearch v2's descriptions with Claude Haiku 5.5's, measured fairly this time (every competitor re-described, not only the targets).

Index `v4.36.0-54500a67` on the live Qdrant, read-only, for A and B; a 20,000-declaration pool in a throwaway Qdrant for C. Spend: about $0.45 of Haiku for A, $7.48 for C, under €1 of Scaleway embeddings, and about €4 of Scaleway GPU for B.

## Summary

| Idea | Result | Decision |
| --- | --- | --- |
| A. Describe LaTeX and Lean queries before embedding | MathlibQR `q1a_lean` + `q1b_latex` fused R@10 0.625 → 0.753 (+0.129 [+0.093, +0.165]); physics-papers LaTeX +0.21; no set loses | **Go** |
| B. Rerank the top 100 with Qwen3-Reranker-0.6B | MathlibQR test, blended (weight tuned on dev): R@1 +0.049, MRR +0.029, R@10 +0.009 [−0.024, +0.044]; alone: R@10 −0.090; hurts premise search alone | **No-go** for now |
| C. Replace LeanSearch v2 descriptions with Haiku's | In a 20k pool with every competitor re-described: fused R@10 0.866 → 0.916 (+0.051 [+0.024, +0.081]), MRR +0.078 | **Go** (about $125 for the full index) |

## Before anything: the baseline moves between runs

Two runs of the same, unmodified binary give MathlibQR fused R@10 0.657 and 0.656, and dense R@10 0.658 and 0.662; the lexical lane is identical (0.435). Scaleway returns slightly different vectors for identical requests (cosine 0.99996 between two identical calls, 0.99994 between a text alone and in a batch), which is enough to swap near-ties. The published 0.666 (`search/eval/v4.36.0-54500a67-qdrant.md`) is not reproduced; why it is 0.009 higher is not settled here.

So every comparison below is paired, query by query, against a baseline run in the same session, mostly in the same process (which embeds each query text once). The code change for these experiments was checked without the dense lane, which is deterministic: the old and new binaries write byte-identical reports over all four sets.

## A. Describe queries first

Claude Haiku 5.5 (effort low) wrote one or two plain-English sentences for each query written in LaTeX or Lean, from the query text alone (never its id, answers or source). 2,240 queries, $0.21. The prompt asks for the statement itself; 17% of the descriptions still mention "the query" or "the goal" (from 45% with a first prompt that was discarded). Three ways of using the description, against the query as sent today:

- `+desc`: the dense lane embeds the description instead of the query; the other lanes keep the query.
- `+desc+orig`: the dense lane embeds the description, then the query.
- `+desc-field`: the description goes in the query's existing `description` field, as any caller can do today. Its dense text is nearly that of `+desc+orig`; it also feeds the lexical lane.

Fused R@10, and its change with a 95% interval (bootstrap over targets) and wins/losses at R@10:

| Set (queries) | Today | `+desc` | `+desc+orig` | `+desc-field` |
| --- | ---: | --- | --- | --- |
| MathlibQR `q1a_lean` + `q1b_latex` (389) | 0.625 | 0.738, +0.113 [+0.075, +0.154], 54/10 | **0.753, +0.129 [+0.093, +0.165], 54/4** | 0.748, +0.123 [+0.087, +0.162], 54/6 |
| — `q1a_lean` (194) | 0.603 | 0.763 | 0.768 | 0.763 |
| — `q1b_latex` (195) | 0.646 | 0.713 | 0.738 | 0.733 |
| physics-papers `*/latex` (41) | 0.618 | 0.825, 12/0 | 0.825, 12/0 | 0.809, 12/0 |
| physics-premises, goals (885) | 0.199 | 0.204, 67/51 | 0.210, 54/31 | 0.210, 69/42 |
| physics-synthetic `*/latex` (836) | 0.903 | 0.899, 40/43 | 0.923, 39/22 | 0.929, 49/27 |

MRR moves with R@10: MathlibQR 0.403 → 0.514 / 0.502 / 0.502. The dense lane alone gains about as much as fused (MathlibQR 0.622 → 0.748 with `+desc+orig`).

- **The gain is large and consistent** on MathlibQR and on the physics papers' formulas. It is largest for MathlibQR's `q1a_lean` queries, which are backticked pseudo-Lean that `classify` already sends down the natural-language branch: the description adds the words (poset, lattice, Galois connection) that the symbols stand for.
- **Keep the query.** The description alone loses a little on physics-synthetic (−0.004, not significant), whose queries Haiku wrote from the indexed descriptions themselves; with the query kept, no set loses.
- **Callers can get it today.** Sending a description in `description` alongside `latex` or `goal` recovers almost all of the gain (+0.123 against +0.129) with no server change.
- **Premise search barely moves** (+0.012): describing a goal says what it states, not which lemmas close it.

**Decision rule** (fixed before the run): go if `+desc` or `+desc+orig` gains at least 0.03 fused R@10 on MathlibQR `q1a_lean` + `q1b_latex` with an interval excluding 0, and physics-papers LaTeX does not lose. **Met: go.**

Caveats: MathlibQR's queries come from the LeanSearch v2 authors; the description prompt was settled on five MathlibQR queries; physics-papers has only 41 answerable LaTeX queries; there is no true Lean-statement query set.

## B. Reranker

Qwen3-Reranker-0.6B (the paper's choice, `ggml-org/Qwen3-Reranker-0.6B-Q8_0-GGUF`) served by llama.cpp's `/v1/rerank` on a rented Scaleway GPU (RENDER-S, a Tesla P100, about €4 for the run). It rescored each query's fused top 100, read as the text that is embedded (`document_view`). Two orders were compared with today's:

- `rerank`: the reranker's order alone.
- `blend`: a weighted reciprocal-rank fusion of the two orders (k = 20, as the engine's fusion). The reranker's weight, 0.4, was chosen on MathlibQR's dev split (by R@10 + MRR, from 0.1 to 0.9), then read once on its test split.

The template's built-in instruction (llama.cpp's default, web-search wording) was in effect, not pisa's. A smoke test separated a relevant declaration from unrelated ones cleanly (0.9998 against 0.0001).

Queries: MathlibQR in full (921 of 922; one score was lost), physics-papers in full (78), and 150 sampled queries each from physics-premises and physics-synthetic. About 22 s per query of 100 candidates on the P100.

| Set (queries) | Fused R@1 / R@10 / MRR | `blend` ΔR@1 | `blend` ΔR@10 | `blend` ΔMRR | `rerank` ΔR@10 | `rerank` ΔMRR |
| --- | --- | ---: | --- | --- | --- | --- |
| **MathlibQR test (432)** | 0.308 / 0.644 / 0.448 | +0.049 | +0.009 [−0.024, +0.044], 16/12 | +0.029 [−0.004, +0.061] | −0.090 [−0.146, −0.035], 22/61 | −0.029 |
| MathlibQR dev (489, tuned on) | 0.290 / 0.573 / 0.410 | +0.027 | +0.029 | +0.021 | −0.063 | −0.054 |
| physics-papers (78) | 0.355 / 0.590 / 0.556 | +0.026 | +0.043 [+0.004, +0.082] | +0.025 | +0.019 | +0.019 |
| physics-premises (150) | 0.050 / 0.126 / 0.239 | −0.014 | −0.004 | −0.002 | −0.064 [−0.111, −0.026] | −0.085 |
| physics-synthetic (150) | 0.473 / 0.867 / 0.645 | +0.113 | +0.053 [+0.020, +0.093] | +0.096 | +0.073 | +0.107 |

- **The reranker alone loses recall** on MathlibQR: 22 queries better and 61 worse at R@10. Many candidates are near-twins (`_left`/`_right`, primed variants, a lemma and its `iff`), which a 0.6B model reading one pair at a time does not tell apart better than the fusion does.
- **Blended, it lifts the very top** (MathlibQR R@1 +0.049, MRR +0.029) and leaves R@10 flat. This is the paper's pattern too: Hit@1 0.171 → 0.189 and MRR 0.243 → 0.270, with Hit@20 unchanged.
- **It helps most where queries read like the descriptions it scores.** physics-papers' formulas gain +0.043 R@10. Physics-synthetic gains +0.053, but its queries were written by the model that wrote the descriptions, so that gain is flattering.
- **It hurts premise search** when used alone (MRR −0.085): it scores whether a declaration states the query, and a premise doesn't. The blend is neutral there.

**Cross-check on CPU.** Before the GPU, the same model ran on this machine's CPU over the top 20 of 342 queries (mostly 184 MathlibQR test queries). That run found the same pattern: equal blend R@1 +0.076, R@10 +0.005, MRR +0.047; reranker alone R@10 −0.065. On the pairs both runs scored, the two agree to a median per-query Spearman correlation of 0.9955.

**Decision rule:** go if `rerank` or `blend` gains at least 0.04 in both R@10 and MRR on the MathlibQR test split, intervals excluding 0, and no set loses more than 0.02. **Not met: don't implement now.** If top-1 precision matters enough to try again, try:

- a pisa-specific instruction, which needs a GGUF served for completion rather than rank pooling;
- a larger reranker (4B or 8B);
- keeping it out of goal (premise) searches.

At 22 s per query on a P100, serving it would also need a faster GPU or far fewer candidates.

## C. Re-describing LeanSearch v2's descriptions

October's test re-described only the targets, so a change of style alone could make them stand out, and it flagged its own gain as inflated. This time every competitor is re-described too.

**Pool.** 20,000 Mathlib declarations:

- MathlibQR's 195 targets present in the index, with what they are deprecated to and their `to_additive` counterparts (203 in all);
- every declaration in those 156 modules;
- seeded-random Mathlib declarations that have a description.

17,027 had LeanSearch v2 descriptions, 2,852 Haiku's and 121 none. Each arm is its own corpus, bundle and collection, so the lexical lane and PageRank also see only the pool.

**Arms.**

- `lsv2`: as today.
- `haiku`: every LeanSearch v2 description rewritten by Claude Haiku 5.5 with the production prompt, glossary and hypothesis judge, from the full corpus, so dependencies outside the pool show in the prompts as in production. 15,085 were described for $7.48 (including a 500-declaration pilot and one retry of 103 failures). 1,581 were skipped, as production skips them: instances, `.mk` constructors and generated names. 5 failed twice and kept LeanSearch v2's text.

Same code and session; the two evaluations are separate processes, so their query vectors differ by the Scaleway noise above.

| MathlibQR, 922 queries | R@1 | R@10 | R@50 | MRR |
| --- | ---: | ---: | ---: | ---: |
| `lsv2`, fused | 0.392 | 0.866 | 0.908 | 0.558 |
| `haiku`, fused | 0.474 | 0.916 | 0.956 | 0.636 |
| `lsv2`, dense | 0.358 | 0.864 | 0.908 | 0.539 |
| `haiku`, dense | 0.416 | 0.912 | 0.953 | 0.592 |
| `lsv2`, lexical | 0.230 | 0.657 | 0.771 | 0.365 |
| `haiku`, lexical | 0.282 | 0.789 | 0.888 | 0.448 |

Paired, with 95% intervals over targets:

| Queries | Fused ΔR@10 | Dense ΔR@10 | Fused ΔMRR | Wins/losses (fused R@10) |
| --- | --- | --- | --- | --- |
| All (922) | +0.051 [+0.024, +0.081] | +0.048 [+0.021, +0.077] | +0.078 [+0.047, +0.112] | 67/20 |
| Re-described targets only (878) | +0.056 [+0.028, +0.084] | +0.050 [+0.022, +0.079] | +0.083 | 67/18 |
| Test split (432) | +0.051 [+0.017, +0.090] | +0.039 [+0.007, +0.077] | +0.076 | 29/7 |

Every query style gains, from +0.036 (`q1b_latex`) to +0.073 (`q2_slogan`) fused R@10.

- **The gain is real but a quarter of October's.** October measured fused R@10 0.424 → 0.625 with the dense lane off and only the targets re-described. With the dense lane on and every competitor re-described, the gain is +0.05 R@10 and +0.08 MRR.
- **The lexical lane gains most** (+0.131 R@10): Haiku's descriptions use the words that searches use. The dense lane, which dominates fusion, gains +0.048.
- **The pool is easy** (0.866 against 0.657 for the same queries on the full index), so the full index may gain more or less than this.
- **The bias runs the other way.** MathlibQR's queries come from LeanSearch v2's authors, which, if anything, favours their descriptions.

**Decision rule:** go if fused and dense R@10 both gain at least 0.03 with intervals excluding 0, also without the targets that kept LeanSearch v2's text. **Met: go.**

**Cost of the full run.** The index has 274,528 LeanSearch v2 descriptions. At the pool's rate, about 91% of them get a model call, so about 249,000 descriptions at $0.0005 each: about $125 with the Messages API, plus about €4 of embeddings. At concurrency 24, which the API's rate limit allows, it would take about 20 hours.

## What I'd do

1. **A, the free part now.** Tell callers, in the search API and client docs, to send a plain-English `description` alongside `latex` or `goal`. Agents can already write one, and doing so recovers almost all of A's gain (+0.123 of +0.129) with no server change.
2. **A on the server, optional.** For people typing LaTeX, have the server describe a LaTeX or Lean query that comes without a description and embed "description, then query".
   - Cost: about $0.0001 a query with Haiku.
   - Latency: a median 0.84 s per description call here (0.63–0.96 s over 5 calls), added before the embedding request.
   - Shape: off unless configured, like a reranker would be.
3. **C: run the full re-description** of the 274,528 LeanSearch v2 descriptions.
   - Cost: about $125 with the Messages API, plus about €4 of embeddings, then a new index version. `informalize` has no Batches API support; adding it would halve the cost.
   - A note: on the full index the gain may differ from the pool's +0.05.
4. **B: not now.** It lifts the first hit (R@1 about +0.05) but not the first ten, and serving it needs a GPU. Reconsider only if the first hit matters more than the first ten, and then with a pisa-specific instruction or a larger model.

The published baseline for this index (0.666) is not reproduced by today's runs (0.656–0.657), with the same code and index. The query embeddings from Scaleway vary between runs (by about ±0.004 R@10), but that doesn't explain all of the gap. Worth a look before the next index's numbers are compared with the published ones.

## Reproducing

Scripts are in `search/bench/2026-11-30/scripts/`; data, logs and stores in `search/work/bench-2026-11-30/` (gitignored). `pisa-search eval` gained `--limit` (hits per query past 50), `--per-query` (JSON lines per query and configuration) and `--describe`/`--describe-mode` (experiment A); without them it behaves as before.

```sh
P="env -u PISA_SEARCH_QDRANT -u PISA_SEARCH_EMBEDDER target/release/pisa-search"   # inside `direnv exec .`
EMB="openai+https://api.scaleway.ai/v1?model=qwen3-embedding-8b&key_env=SCW_SECRET_KEY"
LIVE="--qdrant http://localhost:6333 --version v4.36.0-54500a67"
S=search/eval/sets; W=search/work/bench-2026-11-30; B=search/bench/2026-11-30/scripts

# A
uv run $B/describe_queries.py --mathlibqr search/work/MathlibQR.json --select "$S/physics-synthetic.json:*/latex" \
  --select "$S/physics-papers.json:*/latex" --select "$S/physics-premises.json:*" --out $W/a
$P eval $LIVE --embedder "$EMB" --data search/work/MathlibQR.json --set $S/physics-papers.json --set $S/physics-premises.json \
  --set $S/physics-synthetic.json --describe $W/a/descriptions.json --describe-mode dense --describe-mode dense-and-query \
  --describe-mode field --per-query $W/a/pq.jsonl --out $W/a/eval.md
uv run $B/paired.py $W/a/pq.jsonl --pair fused=fused+desc --pair fused=fused+desc+orig --pair fused=fused+desc-field --by-style

# B: dump the fused top 100, serve the reranker on a GPU, rescore, tune the blend on dev, read it on test
$P eval $LIVE --embedder "$EMB" --fused-only --limit 100 --data search/work/MathlibQR.json --set $S/physics-papers.json \
  --set $S/physics-premises.json --set $S/physics-synthetic.json --per-query $W/b/top100.jsonl --out $W/b/base.md
# On the GPU host (Ubuntu Noble GPU OS 12), reached through `ssh -L 8095:127.0.0.1:8080`:
#   docker run -d --gpus all -p 127.0.0.1:8080:8080 ghcr.io/ggml-org/llama.cpp:server-cuda \
#     -hf ggml-org/Qwen3-Reranker-0.6B-Q8_0-GGUF --reranking --pooling rank -c 32768 -np 8 -b 4096 -ub 4096 -ngl 99 --host 0.0.0.0
uv run $B/rerank.py --url http://localhost:8095 --dump $W/b/top100.jsonl --bundle search/bundle \
  --mathlibqr search/work/MathlibQR.json --set $S/physics-papers.json --set $S/physics-premises.json \
  --set $S/physics-synthetic.json --top 100 --concurrency 4 --take MathlibQR --take physics-papers \
  --take physics-premises=150 --take physics-synthetic=150 --out $W/b/rr100
uv run $B/rerank.py ... --report-only --weights 0.1,0.2,0.3,0.4,0.6,0.7,0.8,0.9    # same --take list
uv run $B/paired.py $W/b/rr100/reranked-partial.jsonl --sets MathlibQR --split dev      # choose the weight
uv run $B/paired.py $W/b/rr100/reranked-partial.jsonl --split test --pair fused=blend@0.4 --pair fused=rerank

# C: pool, two stores, re-describe, two bundles in a throwaway Qdrant, compare
docker run -d --rm --name pisa-bench-qdrant -p 127.0.0.1:26334:6333 qdrant/qdrant:v1.20.0
uv run $B/pool.py --corpus search/corpus --bundle search/bundle --mathlibqr search/work/MathlibQR.json --size 20000 --seed 1 \
  --arm bench-c-lsv2 --arm bench-c-haiku --out $W/c
# copy search/store/informal and vectors/qwen3-embedding-8b@scaleway into $W/c/store-lsv2 and $W/c/store-haiku, then
$P informalize --corpus search/corpus --informal $W/c/store-haiku --names $W/c/lsv2.txt --force --model claude-haiku-5-5 --concurrency 24
for arm in lsv2 haiku; do
  $P embed --corpus $W/c/corpus-bench-c-$arm --informal $W/c/store-$arm --names $W/c/pool.txt --embedder "$EMB" \
    --label qwen3-embedding-8b@scaleway --batch 32 --concurrency 8
  $P build --corpus $W/c/corpus-bench-c-$arm --informal $W/c/store-$arm --embedding-model qwen3-embedding-8b@scaleway --out $W/c/bundle-$arm
  $P load --bundle $W/c/bundle-$arm --qdrant http://localhost:26334
  $P eval --qdrant http://localhost:26334 --version bench-c-$arm --embedder "$EMB" --data search/work/MathlibQR.json \
    --per-query $W/c/eval-$arm.jsonl --out $W/c/eval-$arm.md
done
uv run $B/paired.py $W/c/eval-lsv2.jsonl=lsv2 $W/c/eval-haiku.jsonl=haiku --pair lsv2:fused=haiku:fused --pair lsv2:dense=haiku:dense
```
