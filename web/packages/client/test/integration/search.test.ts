// Search over a tiny corpus, loaded into the Qdrant at PISA_TEST_QDRANT_URL
// (skipped without one), as crates/pisa-python/tests/test_search.py does.

import { execFileSync } from "node:child_process";
import type { ChildProcess } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";

import { afterAll, beforeAll, describe, expect, it } from "vitest";

import { PisaClient } from "../../src/index.ts";
import { binary, freePort, health, start, tempDir, until } from "./cluster.ts";

const qdrant = process.env["PISA_TEST_QDRANT_URL"];
const ROOT = join(import.meta.dirname, "../../../../..");

const DECLS = [
  { name: "Matrix", kind: "def", signature: "Matrix (m n α : Type) : Type", type_refs: [] },
  {
    name: "Matrix.trace",
    kind: "def",
    signature: "Matrix.trace {n R} [Fintype n] [AddCommMonoid R] (A : Matrix n n R) : R",
    type_refs: ["Matrix"],
    docstring: "The trace of a square matrix: the sum of its diagonal entries.",
  },
  {
    name: "Matrix.trace_one",
    kind: "theorem",
    signature: "Matrix.trace_one [Fintype n] [DecidableEq n] : Matrix.trace (1 : Matrix n n R) = Fintype.card n",
    type_refs: ["Matrix.trace", "Matrix"],
    docstring: "The trace of the identity matrix is the dimension.",
  },
  {
    name: "Real.sqrt_mul_self",
    kind: "theorem",
    signature: "Real.sqrt_mul_self {a : ℝ} (h : 0 ≤ a) : √(a * a) = a",
    type_refs: [],
  },
];

describe.skipIf(qdrant === undefined)("search", () => {
  const envId = `vitest-${process.pid}`;
  let dir: string | undefined;
  let server: ChildProcess | undefined;
  let client: PisaClient;

  beforeAll(async () => {
    dir = tempDir();
    const exe = binary("pisa-search");
    const run = (...args: string[]) => execFileSync(exe, args, { env: { ...process.env, RUST_LOG: "warn" } });
    const exportFile = join(dir, "export.ndjson");
    const records = DECLS.map((d) =>
      JSON.stringify({ record: "decl", module: "Mathlib.Fixture", library: "Mathlib", type_pp_full: d.signature, ...d }),
    );
    writeFileSync(exportFile, `${records.join("\n")}\n`);
    run("ingest", "--export", exportFile, "--project", join(ROOT, "docker/lean-project"), "--out", join(dir, "corpus"));
    run("build", "--corpus", join(dir, "corpus"), "--out", join(dir, "bundle"));
    // An environment of the test's own, so loading touches nothing else.
    const manifestFile = join(dir, "bundle/manifest.json");
    const manifest = JSON.parse(readFileSync(manifestFile, "utf8")) as Record<string, unknown>;
    writeFileSync(manifestFile, JSON.stringify({ ...manifest, env_id: envId }));
    run("load", "--bundle", join(dir, "bundle"), "--qdrant", qdrant ?? "", "--min-coverage", "0");

    const port = await freePort();
    const url = `http://127.0.0.1:${port}`;
    server = start("pisa-server", [
      "--http",
      `127.0.0.1:${port}`,
      "--database-url",
      join(dir, "pisa.db"),
      "--qdrant",
      qdrant ?? "",
      "--version",
      envId,
      "--snapshots",
      "false",
    ]);
    await until("search", async () => (await health(url)).search?.ready === true);
    client = new PisaClient({ url });
  });

  afterAll(async () => {
    server?.kill();
    for (const collection of [`pisa-${envId}`, `pisa-${envId}-entries`]) {
      await fetch(`${qdrant}/collections/${collection}`, { method: "DELETE" }).catch(() => undefined);
    }
    if (dir !== undefined) rmSync(dir, { recursive: true, force: true });
  });

  it("finds declarations by description, name and batch", async () => {
    const { hits } = await client.search({ description: "trace of the identity matrix" });
    expect(hits[0]?.name).toBe("Matrix.trace_one");
    const byName = await client.search({ name: "Real.sqrt_mul_sefl", limit: 1 });
    expect(byName.hits.map((h) => h.name)).toEqual(["Real.sqrt_mul_self"]);
    const [trace, sqrt] = await client.searchBatch([
      { text: "Matrix.trace" },
      { description: "sqrt of a product", kinds: ["theorem"] },
    ]);
    expect(trace?.hits[0]?.name).toBe("Matrix.trace");
    expect(sqrt?.hits[0]?.name).toBe("Real.sqrt_mul_self");
  });

  it("resolves names and details declarations", async () => {
    const [missing, found] = await client.resolve(["Real.sqrt_mul_sefl", "Matrix.trace"]);
    expect(missing).toMatchObject({ exists: false, suggestions: [{ name: "Real.sqrt_mul_self" }] });
    expect(found?.exists).toBe(true);
    const declaration = await client.getDeclaration("Matrix.trace");
    expect(declaration.dependencies).toEqual(["Matrix"]);
    expect(declaration.used_by).toContain("Matrix.trace_one");
    expect(await client.getDeclaration("Real.sqrt_mul_sefl").catch((e: unknown) => e)).toMatchObject({ kind: "not_found" });
  });

  it("flags only descriptions, which this index has none of", async () => {
    expect(await client.flagDescription("Matrix.trace_one", "too vague").catch((e: unknown) => e)).toMatchObject({
      kind: "not_found",
      message: expect.stringContaining("Matrix.trace_one has no description"),
    });
    expect(await client.flagDescription("Matrix.trace_one", " ").catch((e: unknown) => e)).toMatchObject({
      kind: "bad_request",
      status: 400,
    });
  });

  it("keeps references, which a query finds when it asks", async () => {
    const reference = { id: "e 1/2", rev: "3", title: "Euler's number is irrational" };
    await client.putReferences("registry", [reference]);
    expect(await client.listReferences("registry")).toEqual([{ id: "e 1/2", rev: "3" }]);
    expect((await client.search({ name: "e 1/2" })).hits.map((h) => h.kind)).not.toContain("reference");
    const { hits } = await client.search({ name: "e 1/2", references: true });
    expect(hits[0]).toMatchObject({ kind: "reference", library: "registry", name: "e 1/2", title: reference.title });
    const scoped = new PisaClient({ url: client.url, scope: { user: "ts" } });
    expect(await scoped.deleteReference("registry", "e 1/2").catch((e: unknown) => e)).toMatchObject({ kind: "forbidden" });
    await client.deleteReference("registry", "e 1/2");
    expect(await client.listReferences("registry")).toEqual([]);
  });

  it("searches only its version, and refuses snapshots it doesn't search", async () => {
    expect(await client.search({ description: "trace" }, { version: envId }).then((r) => r.hits.length > 0)).toBe(true);
    expect(await client.search({ description: "trace" }, { version: "other" }).catch((e: unknown) => e)).toMatchObject({
      kind: "not_found",
    });
    expect(await client.search({ description: "trace", snapshots: "all" }).catch((e: unknown) => e)).toMatchObject({
      kind: "bad_request",
      status: 400,
    });
  });
});
