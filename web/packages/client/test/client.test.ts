import { describe, expect, it } from "vitest";

import {
  PisaClient,
  isCapacityError,
  isLimitError,
  isPisaError,
  type ClientOptions,
  type RebuildCreated,
  type RebuildItem,
  type Replaces,
} from "../src/index.ts";

/** A key the client made for a create that had none. */
const KEY = expect.stringMatching(/^client:[0-9a-f]{32}$/);

interface Sent {
  url: string;
  method: string;
  body: unknown;
  headers: Record<string, string>;
}

/** A client whose fetch records each request and answers with `reply`. It
 *  sends each request once, unless `retry` says otherwise. */
function recording(
  reply: (sent: Sent) => Response | Promise<Response>,
  url = "/api/",
  retry: ClientOptions["retry"] = false,
) {
  const sent: Sent[] = [];
  const client = new PisaClient({
    url,
    version: "v1",
    retry,
    fetch: async (input, init) => {
      const s: Sent = {
        url: String(input),
        method: init?.method ?? "GET",
        body: init?.body === undefined ? undefined : JSON.parse(String(init.body)),
        headers: (init?.headers ?? {}) as Record<string, string>,
      };
      sent.push(s);
      return reply(s);
    },
  });
  return { client, sent };
}

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });

describe("PisaClient", () => {
  it("joins paths to a relative base and encodes each segment", async () => {
    const { client, sent } = recording(() => json({ version: "v1", declaration: { name: "x" } }));
    await client.getDeclaration("Real.sqrt/x y");
    await client.getDeclaration("double_eq", { module: "PisaSnap.sa1", version: "v2" });
    await client.getSnapshot("v2~abc");
    expect(sent.map((s) => s.url)).toEqual([
      "/api/declarations/Real.sqrt%2Fx%20y?version=v1",
      "/api/declarations/double_eq?version=v2&module=PisaSnap.sa1",
      "/api/snapshots/v2~abc",
    ]);
  });

  it("flags a description with its reason, and returns the flags on it", async () => {
    const { client, sent } = recording(() => json({ version: "v1", description_flags: 2 }));
    expect(await client.flagDescription("Real.logb/x", "leaves out `1 < b`", { module: "PisaSnap.sa1" })).toBe(2);
    expect(sent).toMatchObject([
      {
        url: "/api/declarations/Real.logb%2Fx/flags?version=v1&module=PisaSnap.sa1",
        method: "POST",
        body: { reason: "leaves out `1 < b`" },
      },
    ]);
  });

  it("keeps, lists and forgets references by their library", async () => {
    const { client, sent } = recording((s) =>
      s.method === "GET" ? json({ references: [{ id: "a/1", rev: "2" }] }) : new Response(null, { status: 204 }),
    );
    const reference = { id: "a/1", rev: "2", title: "Sharp right theorem", names: ["Palomar.sharp_right"] };
    expect(await client.putReferences("palomar", [reference])).toBeUndefined();
    expect(await client.listReferences("palomar")).toEqual([{ id: "a/1", rev: "2" }]);
    expect(await client.deleteReference("palomar", "a/1")).toBeUndefined();
    expect(sent).toMatchObject([
      { url: "/api/references/palomar", method: "PUT", body: { references: [reference] } },
      { url: "/api/references/palomar", method: "GET" },
      { url: "/api/references/palomar/a%2F1", method: "DELETE" },
    ]);
  });

  it("a scope's change to references is a forbidden error", async () => {
    const error = { kind: "forbidden", message: "references are changed outside any scope" };
    const { client } = recording(() => json({ error }, 403));
    for (const refused of [client.putReferences("palomar", []), client.deleteReference("palomar", "a")]) {
      await expect(refused).rejects.toSatisfy((e) => isPisaError(e, "forbidden"));
    }
  });

  it("sends positions only when there are some", async () => {
    const { client, sent } = recording(() => json({ results: [] }));
    await client.check("x", { detail: ["terms"], at: [{ line: 2, column: 4 }] });
    await client.checkBatch(["x"], { at: [] });
    expect(sent[0]?.body).toEqual({ code: "x", version: "v1", detail: ["terms"], at: [{ line: 2, column: 4 }] });
    expect(sent[1]?.body).toEqual({ items: [{ code: "x" }], version: "v1" });
  });

  it("puts the version in the body or the query, as the server reads it", async () => {
    const { client, sent } = recording(() => json({ snapshots: [], results: [] }));
    await client.check("#check Nat", { detail: ["tactics"], timeout: 5 });
    await client.checkBatch(["x"], { version: "v2" });
    await client.listSnapshots({ labels: { run: "a b", "k.x": "1:2" }, limit: 1, after: "c" });
    await client.applyTactic("v1~h~s", "simp");
    expect(sent[0]?.body).toEqual({ code: "#check Nat", version: "v1", timeout: 5, detail: ["tactics"] });
    expect(sent[0]?.headers["content-type"]).toBe("application/json");
    expect(sent[1]?.body).toEqual({ items: [{ code: "x" }], version: "v2" });
    const list = new URL(sent[2]?.url ?? "", "http://h");
    expect(list.searchParams.getAll("label")).toEqual(["run:a b", "k.x:1:2"]);
    expect([list.searchParams.get("version"), list.searchParams.get("limit"), list.searchParams.get("after")]).toEqual([
      "v1",
      "1",
      "c",
    ]);
    // A state's id carries its version, and so does a snapshot's.
    expect(sent[3]).toMatchObject({ url: "/api/states/v1~h~s/tactic", body: { tactic: "simp" } });
  });

  it("sends no version with a snapshot id, which carries its own", async () => {
    const { client, sent } = recording((s) =>
      s.headers["prefer"] ? json({ id: "j", kind: "verify_snapshot", status: "queued" }, 202) : json({}),
    );
    await client.getSnapshot("v2~e1");
    await client.updateSnapshot("v2~e1", { labels: {} });
    await client.deleteSnapshot("v2~e1");
    await client.verifySnapshot("v2~e1");
    await client.submitVerifySnapshot("v2~e1");
    await client.listDependents("v2~e1");
    expect(sent.map((s) => s.url)).toEqual([
      "/api/snapshots/v2~e1",
      "/api/snapshots/v2~e1",
      "/api/snapshots/v2~e1",
      "/api/snapshots/v2~e1/verify",
      "/api/snapshots/v2~e1/verify",
      "/api/snapshots/v2~e1/dependents",
    ]);
  });

  it("asks for declarations in full", async () => {
    const { client, sent } = recording(() => json({ check: {} }));
    await client.getSnapshot("v2~e1", { detail: ["declarations"] });
    await client.createSnapshot("def f := 1", { detail: ["declarations"] });
    await client.checkSession("v2~h~s", "def f := 1", { detail: ["declarations"] });
    expect(sent[0]?.url).toBe("/api/snapshots/v2~e1?detail=declarations");
    expect(sent[1]?.body).toMatchObject({ detail: ["declarations"] });
    expect(sent[2]?.body).toMatchObject({ detail: ["declarations"] });
  });

  it("asks a session check as a job for declarations in full", async () => {
    const { client, sent } = recording(() => json({ id: "j", kind: "check_session", status: "queued" }, 202));
    await client.submitCheckSession("v2~h~s", "def f := 1", { detail: ["declarations"] });
    expect(sent[0]?.body).toEqual({ code: "def f := 1", detail: ["declarations"] });
  });

  it("sends what a snapshot replaces", async () => {
    const { client, sent } = recording(() => json({ check: {} }));
    await client.createSnapshot("theorem t : 1 = 1 := rfl", { replaces: { snapshot_id: "v1~e1" }, key: "k" });
    await client.createSnapshot("def f := 2", { replaces: { snapshot_id: "v1~e2", allow: { definitions: ["f"] } } });
    await client.createSnapshot("theorem t : 1 = 1 := by simp", { replaces: { snapshot_id: "v1~e1" }, fork: true });
    await client.createSnapshot("def f := sorry", { holes: ["f"] });
    expect(sent.map((s) => s.body)).toEqual([
      // A replacement runs on the replaced snapshot's version unless asked.
      { code: "theorem t : 1 = 1 := rfl", key: "k", replaces: { snapshot_id: "v1~e1" } },
      { code: "def f := 2", key: KEY, replaces: { snapshot_id: "v1~e2", allow: { definitions: ["f"] } } },
      { code: "theorem t : 1 = 1 := by simp", key: KEY, replaces: { snapshot_id: "v1~e1" }, fork: true },
      { code: "def f := sorry", version: "v1", key: KEY, holes: ["f"] },
    ]);
  });

  it("sends a replacement's version only when asked", async () => {
    const { client, sent } = recording(() => json({ id: "j", kind: "create_snapshot", status: "queued" }, 202));
    await client.submitCreateSnapshot("def f := 3", { replaces: { snapshot_id: "w~e" } });
    await client.submitCreateSnapshot("def f := 3", { replaces: { snapshot_id: "w~e" }, version: "w" });
    expect(sent.map((s) => s.body)).toEqual([
      { code: "def f := 3", key: KEY, replaces: { snapshot_id: "w~e" } },
      { code: "def f := 3", version: "w", key: KEY, replaces: { snapshot_id: "w~e" } },
    ]);
  });

  it("asks a delete to take the snapshots that replace the snapshot", async () => {
    const { client, sent } = recording(() => json({ removed: [], deleted: ["v1~e1", "v1~e2"] }));
    await client.deleteSnapshot("v1~e1");
    await client.deleteSnapshot("v1~e1", { withReplacers: false });
    const dropped = await client.deleteSnapshot("v1~e1", { withReplacers: true });
    expect(sent.map((s) => [s.method, s.url])).toEqual([
      ["DELETE", "/api/snapshots/v1~e1"],
      ["DELETE", "/api/snapshots/v1~e1"],
      ["DELETE", "/api/snapshots/v1~e1?with_replacers=true"],
    ]);
    expect(dropped.deleted).toEqual(["v1~e1", "v1~e2"]);
  });

  it("asks a listing for heads only", async () => {
    const { client, sent } = recording(() => json({ snapshots: [] }));
    await client.listSnapshots({ heads: false });
    await client.listSnapshots({ labels: { run: "a" }, heads: true });
    expect(sent.map((s) => new URL(s.url, "http://h").searchParams.get("heads"))).toEqual([null, "true"]);
  });

  it("updates labels with a merge patch", async () => {
    const { client, sent } = recording(() => json({ id: "v1~e1", labels: { stage: "done" } }));
    await client.updateSnapshot("v1~e1", { labels: { stage: "done", draft: null } });
    expect(sent[0]).toMatchObject({
      url: "/api/snapshots/v1~e1",
      method: "PATCH",
      body: { labels: { stage: "done", draft: null } },
    });
  });

  it("asks for dependents and rebuild plans", async () => {
    const { client, sent } = recording(() => json({ snapshots: [], ok: true, changes: [], plan: [] }));
    await client.listDependents("v1~e1", { labels: { p: "1" } });
    await client.auditSnapshots({ labels: { p: "1" } });
    await client.rebuildSnapshots("v1~e1", "v1~e2", { p: "1" }, { dryRun: true, allowChanges: true });
    expect(sent[0]?.url).toBe("/api/snapshots/v1~e1/dependents?label=p%3A1");
    expect(sent[1]?.url).toBe("/api/snapshots/audit?version=v1&label=p%3A1");
    expect(sent[2]).toMatchObject({
      url: "/api/snapshots/rebuild",
      body: { from: "v1~e1", to: "v1~e2", labels: { p: "1" }, dry_run: true, allow_changes: true },
    });
  });

  it("audits a run against its spec, in the ids' version", async () => {
    const { client, sent } = recording(() =>
      json({ summary: {}, assumptions: [], not_proved: [], clean: false, heads: ["v2~p", "v2~q"], forks: [{ snapshot_id: "v2~s0", replaced_by: ["v2~p", "v2~q"] }] }),
    );
    const audit = await client.auditSnapshots({ against: ["v2~s0", "v2~s1"] });
    expect(sent[0]?.url).toBe("/api/snapshots/audit?against=v2%7Es0&against=v2%7Es1");
    expect(audit.clean).toBe(false);
    expect(audit.forks?.[0]?.replaced_by).toEqual(["v2~p", "v2~q"]);
    // No ids would be a label audit: it isn't sent.
    await expect(client.auditSnapshots({ against: [] })).rejects.toMatchObject({ name: "PisaError", kind: "bad_request" });
    expect(sent).toHaveLength(1);
  });

  it("asks an audit against a spec for its review list", async () => {
    const { client, sent } = recording(() => json({ summary: {}, assumptions: [], not_proved: [], clean: true }));
    await client.auditSnapshots({ against: ["v2~s0"], review: true });
    await client.auditSnapshots({ against: ["v2~s0"], review: false });
    await client.auditSnapshots({ against: ["v2~s0"], review: true, reviewLimit: 50 });
    expect(sent.map((s) => s.url)).toEqual([
      "/api/snapshots/audit?against=v2%7Es0&review=true",
      "/api/snapshots/audit?against=v2%7Es0",
      "/api/snapshots/audit?against=v2%7Es0&review=true&review_limit=50",
    ]);
  });

  it("sends the definitions an audit against a spec allows to change", async () => {
    const { client, sent } = recording(() => json({ summary: {}, assumptions: [], not_proved: [], clean: true }));
    await client.auditSnapshots({ against: ["v2~s0"], allow: ["f", "_private.h"] });
    expect(sent[0]?.url).toBe("/api/snapshots/audit?against=v2%7Es0&allow=f&allow=_private.h");
  });

  it("asks an audit against a spec for its review list, and refuses one for labels", async () => {
    const { client, sent } = recording(() => json({ summary: {}, assumptions: [], not_proved: [], clean: true, review: [] }));
    await client.auditSnapshots({ against: ["v2~s0"], review: true });
    expect(sent[0]?.url).toBe("/api/snapshots/audit?against=v2%7Es0&review=true");
    await expect(client.auditSnapshots({ labels: { run: "a" }, review: true })).rejects.toMatchObject({ kind: "bad_request" });
    expect(sent).toHaveLength(1);
  });

  it("downloads a run's export as bytes, and throws the server's error", async () => {
    let reply = new Response(new Uint8Array([0x1f, 0x8b, 8]), { headers: { "content-type": "application/gzip" } });
    const { client, sent } = recording(() => reply);
    const bytes = await client.exportRun(["v2~s0"], { allow: ["f"] });
    expect([...new Uint8Array(bytes)]).toEqual([0x1f, 0x8b, 8]);
    expect(sent[0]?.url).toBe("/api/snapshots/export?against=v2%7Es0&allow=f");
    reply = json({ error: { kind: "not_found", message: "no snapshot v2~s0" } }, 404);
    expect(await client.exportRun(["v2~s0"]).catch((e: unknown) => e)).toMatchObject({ kind: "not_found", status: 404 });
  });

  it("asks for a run's pair as a Palomar package", async () => {
    const { client, sent } = recording(() => new Response(new Uint8Array([0x1f, 0x8b])));
    await client.exportRun(["v2~s0"], {
      profile: "palomar",
      pair: 2,
      challengeModule: "Erdos.Spec",
      solutionModule: "Erdos.Proof",
    });
    expect(sent[0]?.url).toBe(
      "/api/snapshots/export?against=v2%7Es0&profile=palomar&pair=2&challenge_module=Erdos.Spec&solution_module=Erdos.Proof",
    );
  });

  it("accepts a run, at once or as a job, and reads an acceptance back", async () => {
    const accepted = { id: "v2~a", accepted: true, clean: true, pairs: [] };
    const { client, sent } = recording((s) =>
      s.headers["prefer"] ? json({ id: "j", kind: "accept_run", status: "queued" }, 202) : json(accepted),
    );
    expect((await client.acceptRun(["v2~s0"])).accepted).toBe(true);
    await client.submitAcceptRun(["v2~s0"], { allow: ["f"], paranoid: false }, { timeout: 60 });
    await client.getAcceptance("v2~a");
    await client.listAcceptances("v2~s0");
    expect(sent.map((s) => [s.method, s.url, s.body])).toEqual([
      ["POST", "/api/snapshots/accept", { against: ["v2~s0"] }],
      ["POST", "/api/snapshots/accept", { against: ["v2~s0"], allow: ["f"], paranoid: false, timeout: 60 }],
      ["GET", "/api/snapshots/accept/v2~a", undefined],
      ["GET", "/api/snapshots/accept?against=v2%7Es0", undefined],
    ]);
  });

  it("lists the environments", async () => {
    const { client, sent } = recording(() => json({ environments: [] }));
    expect((await client.listEnvironments()).environments).toEqual([]);
    expect(sent.map((s) => [s.method, s.url])).toEqual([["GET", "/api/environments"]]);
  });

  it("sends an acceptance only the limits its call names", async () => {
    const sent: unknown[] = [];
    const client = new PisaClient({
      url: "/api",
      version: "v1",
      timeout: 60,
      fetch: async (_input, init) => {
        sent.push(JSON.parse(String(init?.body)));
        return json({ id: "v2~a", accepted: true, pairs: [] });
      },
    });
    await client.acceptRun(["v2~s0"]);
    await client.acceptRun(["v2~s0"], {}, { timeout: 900 });
    expect(sent).toEqual([{ against: ["v2~s0"] }, { against: ["v2~s0"], timeout: 900 }]);
  });

  it("amends, refutes and resubmits", async () => {
    const { client, sent } = recording((s) =>
      s.headers["prefer"] ? json({ id: "j", kind: "resubmit_snapshots", status: "queued" }, 202) : json({ ok: true, items: [] }),
    );
    await client.createSnapshot("x", { amends: { snapshot_id: "v2~s", reason: "w is false" } });
    await client.createSnapshot("y", { refutes: { snapshot_id: "v2~s", target: "w" } });
    await client.resubmitSnapshots("v2~s", "v2~t", { dryRun: true, labels: { run: "b" } });
    await client.submitResubmitSnapshots("v2~s", "v2~t", { verify: true, timeout: 30 });
    expect(sent.map((s) => [s.url, s.body])).toEqual([
      ["/api/snapshots", { code: "x", key: KEY, amends: { snapshot_id: "v2~s", reason: "w is false" } }],
      ["/api/snapshots", { code: "y", key: KEY, refutes: { snapshot_id: "v2~s", target: "w" } }],
      ["/api/snapshots/resubmit", { from: "v2~s", to: "v2~t", dry_run: true, labels: { run: "b" } }],
      ["/api/snapshots/resubmit", { from: "v2~s", to: "v2~t", timeout: 30, verify: true }],
    ]);
  });

  it("sends its scope with every request", async () => {
    const sent: Record<string, string>[] = [];
    const client = new PisaClient({
      url: "/api/",
      scope: { user: "42", org: "7" },
      fetch: async (_input, init) => {
        sent.push((init?.headers ?? {}) as Record<string, string>);
        return json({ snapshots: [] });
      },
    });
    await client.listSnapshots();
    expect(sent[0]?.["pisa-scope"]).toBe("user=42,org=7");
  });

  it("refuses a scope label with a ';' or a ','", () => {
    const sent: unknown[] = [];
    const fetch = async () => {
      sent.push(1);
      return json({ snapshots: [] });
    };
    for (const value of ["a;b", "a,b"]) {
      expect(() => new PisaClient({ url: "/api/", scope: { user: value }, fetch })).toThrow(/user/);
    }
    for (const key of ["a=1;b", "a;b", "a,b", "a=b", ""]) {
      expect(() => new PisaClient({ url: "/api/", scope: { [key]: "x" }, fetch })).toThrow(`"${key}"`);
    }
    expect(sent).toEqual([]);
  });

  it("sends a scope given as the header's text as it is", async () => {
    const sent: Record<string, string>[] = [];
    const client = new PisaClient({
      url: "/api/",
      scope: "user=a; readonly public=true",
      fetch: async (_input, init) => {
        sent.push((init?.headers ?? {}) as Record<string, string>);
        return json({ snapshots: [] });
      },
    });
    await client.listSnapshots();
    expect(sent[0]?.["pisa-scope"]).toBe("user=a; readonly public=true");
  });

  it("names each kind of create", async () => {
    const { client, sent } = recording(() => json({ check: {} }));
    await client.createSpec("s", { holes: ["f"], name: "n" });
    await client.amendSpec("v1~s", "w is false", "a", { holes: [] });
    await client.refute("v1~s", "w", "r");
    expect(sent.map((s) => s.body)).toEqual([
      { code: "s", version: "v1", key: KEY, holes: ["f"], name: "n" },
      { code: "a", key: KEY, holes: [], amends: { snapshot_id: "v1~s", reason: "w is false" } },
      { code: "r", key: KEY, refutes: { snapshot_id: "v1~s", target: "w" } },
    ]);
  });

  it("sends a proof again onto the one head a conflict names, with one key", async () => {
    const replies = [
      json({ check: {}, refused: "conflict", heads: ["v1~h"] }),
      json({ check: {}, snapshot: { id: "v1~p" } }),
    ];
    const { client, sent } = recording(() => replies.shift() ?? json({ check: {} }));
    const made = await client.createProof("v1~s", "proof", { allow: ["f"] });
    expect(made.snapshot?.id).toBe("v1~p");
    const allow = { definitions: ["f"] };
    expect(sent.map((s) => s.body)).toEqual([
      { code: "proof", key: KEY, replaces: { snapshot_id: "v1~s", allow } },
      { code: "proof", key: KEY, replaces: { snapshot_id: "v1~h", allow } },
    ]);
    const keys = sent.map((s) => (s.body as { key: string }).key);
    expect(keys[1]).toBe(keys[0]);

    // Two heads, or a fork: the caller chooses.
    const two = recording(() => json({ check: {}, refused: "conflict", heads: ["v1~a", "v1~b"] }));
    expect((await two.client.createProof("v1~s", "proof")).heads).toEqual(["v1~a", "v1~b"]);
    expect(two.sent).toHaveLength(1);
    const fork = recording(() => json({ check: {}, refused: "conflict", heads: ["v1~a"] }));
    await fork.client.createProof("v1~s", "proof", { fork: true });
    expect(fork.sent).toHaveLength(1);
  });

  it("names the run a create starts", async () => {
    const { client, sent } = recording(() => json({ check: { ok: true } }));
    await client.createSnapshot("x", { name: "proj.lemma", holes: ["f"] });
    expect(sent.map((s) => s.body)).toEqual([{ code: "x", version: "v1", key: KEY, holes: ["f"], name: "proj.lemma" }]);
  });

  it("reads a run by its name, and names one", async () => {
    const run = { name: "proj.lemma", root: "v1~a", heads: ["v1~b"], module: "PisaSnap.sb", snapshot_id: "v1~b" };
    const { client, sent } = recording(() => json(run));
    expect((await client.getRun("proj.lemma")).snapshot_id).toBe("v1~b");
    await client.getRun("proj.lemma", { version: "v2" });
    await client.nameRun("proj.lemma", "v1~b");
    expect(sent.map((s) => [s.method, s.url, s.body])).toEqual([
      ["GET", "/api/runs/proj.lemma?version=v1", undefined],
      ["GET", "/api/runs/proj.lemma?version=v2", undefined],
      ["PUT", "/api/runs/proj.lemma", { snapshot_id: "v1~b" }],
    ]);
  });

  it("settles a run and verifies again", async () => {
    const { client, sent } = recording((s) =>
      s.headers["prefer"] ? json({ id: "j", kind: "rebuild_snapshots", status: "queued" }, 202) : json({ ok: true, plan: [] }),
    );
    await client.settleRun(["v2~s", "v2~t"], { dryRun: true, allow: ["f"] });
    await client.submitSettleRun(["v2~s"], { verify: true, timeout: 30 });
    await client.verifySnapshot("v2~s", { again: true, timeout: 9 });
    expect(sent.map((s) => [s.url, s.body])).toEqual([
      ["/api/snapshots/settle", { against: ["v2~s", "v2~t"], allow: ["f"], dry_run: true }],
      ["/api/snapshots/settle", { against: ["v2~s"], timeout: 30, verify: true }],
      ["/api/snapshots/v2~s/verify", { timeout: 9, again: true }],
    ]);
  });

  it("opens, edits, asks and closes a document", async () => {
    const { client, sent } = recording((s) =>
      s.method === "DELETE" ? new Response(null, { status: 204 }) : json({ id: "d", revision: 1, sorries: [], at: [], results: [] }),
    );
    await client.openDocument("theorem t : True := by sorry", { timeout: 9 });
    await client.editDocument("d", 1, "theorem t : True := trivial");
    await client.documentGoals("d", [{ line: 2 }], { revision: 2, mode: "after" });
    await client.probeDocument("d", { sorry: 0 }, ["rfl", "simp"], { revision: 2 });
    expect(await client.closeDocument("d")).toBeUndefined();
    expect(sent.map((s) => [s.method, s.url, s.body])).toEqual([
      ["POST", "/api/documents", { code: "theorem t : True := by sorry", version: "v1", timeout: 9 }],
      ["PATCH", "/api/documents/d", { code: "theorem t : True := trivial", revision: 1 }],
      ["POST", "/api/documents/d/goals", { at: [{ line: 2 }], revision: 2, mode: "after" }],
      ["POST", "/api/documents/d/probes", { at: { sorry: 0 }, candidates: ["rfl", "simp"], revision: 2 }],
      ["DELETE", "/api/documents/d", undefined],
    ]);
  });

  it("reads a plan's links, each to the snapshot its item copies, and the runs it left out", async () => {
    const proof: RebuildItem = {
      level: 1,
      snapshot_id: "v1~p1",
      module: "PisaSnap.sa",
      new_module: "PisaSnap.sb",
      new_header: "import PisaSnap.sb",
      code: "theorem s : 2 = 2 := rfl",
      labels: { p: "1" },
      key: "rebuild:a:b:p1",
      replaces: { snapshot_id: "v1~p1", allow: { definitions: ["f"] } },
    };
    const unlinked = { ...proof, snapshot_id: "v1~q1", key: "rebuild:a:b:q1", replaces: undefined };
    const replaced = [{ snapshot_id: "v1~s0", replaced_by: ["v1~r1"] }];
    const { client } = recording(() => json({ ok: true, changes: [], plan: [proof, unlinked], replaced }));
    const r = await client.rebuildSnapshots("v1~e1", "v1~e2", { p: "1" }, { dryRun: true });
    const links: (Replaces | undefined)[] = r.plan.map((i) => i.replaces);
    expect(links).toEqual([{ snapshot_id: "v1~p1", allow: { definitions: ["f"] } }, undefined]);
    expect(r.replaced?.[0]?.replaced_by).toEqual(["v1~r1"]);
  });

  it("reads a support item, which has no labels and, once made, no snapshot", async () => {
    const support: RebuildItem = {
      level: 1,
      module: "PisaSnap.sm",
      new_module: "PisaSnap.sn",
      new_header: "import PisaSnap.sn",
      code: "theorem m : 2 = 2 := rfl",
      labels: {},
      key: "rebuild:a:b:m",
    };
    const made: RebuildCreated = { module: support.module, new_module: support.new_module };
    const { client } = recording(() => json({ ok: true, changes: [], plan: [support], created: [made] }));
    const r = await client.rebuildSnapshots("v1~e1", "v1~e2", { p: "1" });
    expect(r.plan[0]?.snapshot_id).toBeUndefined();
    expect(r.plan[0]?.labels).toEqual({});
    expect(r.created?.[0]?.new_snapshot_id).toBeUndefined();
  });

  it("runs a rebuild, at once or as a job", async () => {
    const { client, sent } = recording((s) =>
      s.headers["prefer"] ? json({ id: "j", kind: "rebuild_snapshots", status: "running" }, 202) : json({ ok: true, changes: [], plan: [] }),
    );
    await client.rebuildSnapshots("v1~e1", "v1~e2", { p: "1" }, { retire: true, verify: false, timeout: 30 });
    const job = await client.submitRebuildSnapshots("v1~e1", "v1~e2", { p: "1" });
    expect(sent[0]?.body).toEqual({
      from: "v1~e1",
      to: "v1~e2",
      labels: { p: "1" },
      dry_run: false,
      timeout: 30,
      retire: true,
      verify: false,
    });
    expect(sent[1]?.headers["prefer"]).toBe("respond-async");
    expect(job).toMatchObject({ id: "j", kind: "rebuild_snapshots" });
  });

  it("searches the client's version, or the call's", async () => {
    const { client, sent } = recording(() => json({ version: "v1", results: [{ hits: [] }] }));
    expect(await client.search({ description: "x" })).toEqual({ hits: [] });
    await client.resolve(["x"], { version: "w" });
    await client.resolve(["y"], { snapshots: "all" });
    expect(sent.map((s) => [s.url, s.body])).toEqual([
      ["/api/search", { queries: [{ description: "x" }], version: "v1" }],
      ["/api/resolve", { names: ["x"], version: "w" }],
      ["/api/resolve", { names: ["y"], snapshots: "all", version: "v1" }],
    ]);
  });

  it("throws the server's error, a gateway's as unavailable, or bad_response for one that isn't pisa's", async () => {
    let reply = json({ error: { kind: "capacity", message: "No available REPLs" } }, 429);
    const { client } = recording(() => reply);
    const busy = await client.check("x").catch((e: unknown) => e);
    expect(isCapacityError(busy)).toBe(true);
    expect(busy).toMatchObject({ kind: "capacity", status: 429, message: "No available REPLs" });

    reply = new Response("<html>Bad Gateway</html>", { status: 502, statusText: "Bad Gateway" });
    expect(await client.check("x").catch((e: unknown) => e)).toMatchObject({ kind: "unavailable", status: 502 });
    reply = new Response("not json", { status: 200 });
    expect(await client.check("x").catch((e: unknown) => e)).toMatchObject({ kind: "bad_response", status: 200 });
  });

  it("throws a gateway's refusal as unauthorized or forbidden, and sends it once", async () => {
    for (const [kind, status] of [
      ["unauthorized", 401],
      ["forbidden", 403],
    ] as const) {
      const { client, sent } = recording(() => json({ error: { kind, message: "no" } }, status), "/api/", true);
      const e = await client.check("x").catch((e: unknown) => e);
      expect(e).toMatchObject({ kind, status, message: "no" });
      expect(isPisaError(e, kind)).toBe(true);
      expect(sent).toHaveLength(1);
    }
  });

  it("keeps a recursion or heartbeat limit's kind and message", async () => {
    let kind = "recursion_limit";
    const { client } = recording(() =>
      json({ error: { kind, message: "maximum recursion depth", limit: { option: "maxRecDepth", value: 512 } } }, 422),
    );
    for (kind of ["recursion_limit", "heartbeat_limit"]) {
      const e = await client.check("x").catch((e: unknown) => e);
      expect(e).toMatchObject({ kind, status: 422, message: "maximum recursion depth" });
      expect(isLimitError(e)).toBe(true);
    }
  });

  it("tells a network failure from an abort", async () => {
    const { client } = recording(() => {
      throw new TypeError("fetch failed");
    });
    const down = await client.check("x").catch((e: unknown) => e);
    expect(isPisaError(down, "network")).toBe(true);

    const abort = new AbortController();
    const slow = recording(
      (s) =>
        new Promise((_, reject) => {
          abort.signal.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")));
          void s;
        }),
    );
    const pending = slow.client.check("x", { signal: abort.signal }).catch((e: unknown) => e);
    abort.abort();
    expect(isPisaError(await pending, "aborted")).toBe(true);
  });

  it("returns a draining server's health, and throws a proxy's 503", async () => {
    let reply = json({ status: "draining", workers: 2, search: null }, 503);
    const { client } = recording(() => reply);
    expect(await client.health()).toEqual({ status: "draining", workers: 2, search: null });
    reply = new Response("Service Unavailable", { status: 503 });
    expect(await client.health().catch((e: unknown) => e)).toMatchObject({ kind: "unavailable", status: 503 });
  });

  it("submits a request as a job, and waits for its answer", async () => {
    const job = { id: "a".repeat(32), kind: "check", status: "queued" };
    let looks = 0;
    const { client, sent } = recording((s) => {
      if (s.method === "POST") return json(job, 202);
      if (s.method === "DELETE") return json({ ...job, status: "cancelled" });
      looks += 1;
      const done = { ...job, status: "done", http_status: 200, body: { ok: true } };
      return looks < 3 ? json({ ...job, status: "running" }, 202) : json(done);
    });
    const submitted = await client.submitCheck("#check Nat", { detail: ["tactics"] });
    expect(submitted).toEqual(job);
    expect(sent[0]?.headers["prefer"]).toBe("respond-async");
    expect(sent[0]?.body).toEqual({ code: "#check Nat", version: "v1", detail: ["tactics"] });

    expect(await client.pollJob(submitted)).toEqual({ done: false, job: { ...job, status: "running" } });
    expect((await client.waitJob(submitted)).ok).toBe(true);
    expect(sent.slice(1).map((s) => s.url)).toEqual([
      `/api/jobs/${job.id}`,
      `/api/jobs/${job.id}?wait=25`,
      `/api/jobs/${job.id}?wait=25`,
    ]);
    expect((await client.cancelJob(submitted)).status).toBe("cancelled");
  });

  it("doesn't submit a dry run as a job: the server answers one at once", async () => {
    const { client, sent } = recording(() => json({ ok: true, changes: [], plan: [] }));
    const dry = { dryRun: true } as Parameters<typeof client.submitRebuildSnapshots>[3];
    await expect(client.submitRebuildSnapshots("v2~a", "v2~b", { p: "1" }, dry)).rejects.toMatchObject({
      kind: "bad_request",
    });
    const drySettle = { dryRun: true } as Parameters<typeof client.submitSettleRun>[1];
    await expect(client.submitSettleRun(["v2~a"], drySettle)).rejects.toMatchObject({ kind: "bad_request" });
    const dryResubmit = { dryRun: true } as Parameters<typeof client.submitResubmitSnapshots>[2];
    await expect(client.submitResubmitSnapshots("v2~a", "v2~b", dryResubmit)).rejects.toMatchObject({
      kind: "bad_request",
    });
    expect(sent).toHaveLength(0);
  });

  it("reports a job's progress while it waits, as often as asked", async () => {
    const job = { id: "c".repeat(32), kind: "rebuild_snapshots" as const, status: "queued" as const };
    const statuses = ["queued", "running"];
    const { client, sent } = recording(() => {
      const status = statuses.shift();
      const done = { ...job, status: "done", http_status: 200, body: { ok: true } };
      return status === undefined ? json(done) : json({ ...job, status }, 202);
    });
    const seen: string[] = [];
    await client.waitJob(job, { wait: 5, onPending: (j) => seen.push(j.status) });
    expect(seen).toEqual(["queued", "running"]);
    expect(sent.map((s) => s.url)).toEqual([
      `/api/jobs/${job.id}?wait=5`,
      `/api/jobs/${job.id}?wait=5`,
      `/api/jobs/${job.id}?wait=5`,
    ]);
  });

  it("throws a job's error as its request would have, and a server that won't queue it", async () => {
    const job = { id: "b".repeat(32), kind: "apply_tactic", status: "queued" };
    // The look answers 200, with the request's 422 in its envelope.
    const failed = { ...job, status: "done", http_status: 422, body: { error: { kind: "lean", message: "no" } } };
    const { client } = recording((s) => (s.method === "POST" ? json(job, 202) : json(failed)));
    const submitted = await client.submitApplyTactic("v~h~s", "fail");
    const thrown = await client.waitJob(submitted).catch((e: unknown) => e);
    expect(isPisaError(thrown, "lean")).toBe(true);

    const { client: old } = recording(() => json({ ok: true }));
    const refused = await old.submitCheck("#check Nat").catch((e: unknown) => e);
    expect(isPisaError(refused, "bad_response")).toBe(true);
  });
});

describe("retries", () => {
  const busy = () => json({ error: { kind: "capacity", message: "no worker took it" } }, 429);
  const checked = { ok: true, time: 0, messages: [], sorries: [], reasons: [], declarations: [] };
  /** A client that sends again at once, answered by `replies` in turn. */
  const scripted = (...replies: (() => Response)[]) =>
    recording((s) => {
      const reply = replies.shift();
      if (reply === undefined) throw new Error(`no reply left for ${s.method} ${s.url}`);
      return reply();
    }, "/api/", { baseDelayMs: 1 });

  it("sends again what is safe to, waiting as the server says", async () => {
    const lost = () =>
      new Response(JSON.stringify({ error: { kind: "unavailable", message: "lost" } }), {
        status: 503,
        headers: { "retry-after": "0" },
      });
    const { client, sent } = scripted(lost, () => json(checked));
    expect((await client.check("x")).ok).toBe(true);
    expect(sent).toHaveLength(2);
  });

  it("sends again what may have run only on a 429, and nothing when told not to", async () => {
    const gateway = () => new Response("<html>bad gateway</html>", { status: 502 });
    let { client, sent } = scripted(gateway);
    expect(await client.acceptRun(["v1~s"]).catch((e: unknown) => e)).toMatchObject({ kind: "unavailable", status: 502 });
    expect(sent).toHaveLength(1);
    ({ client, sent } = scripted(busy, () => json({ id: "v1~a", accepted: true, pairs: [] })));
    expect((await client.acceptRun(["v1~s"])).accepted).toBe(true);
    expect(sent).toHaveLength(2);
    const off = recording(busy);
    expect(await off.client.check("x").catch((e: unknown) => e)).toMatchObject({ kind: "capacity" });
    expect(off.sent).toHaveLength(1);
    expect(off.client.retry).toBeUndefined();
  });

  it("sends a create again with the key it made", async () => {
    const { client, sent } = scripted(busy, () => json({ check: checked }));
    await client.createSnapshot("def x := 1");
    expect(sent).toHaveLength(2);
    expect(sent[0]?.body).toMatchObject({ key: KEY });
    expect((sent[1]?.body as { key: string }).key).toBe((sent[0]?.body as { key: string }).key);
  });

  it("sends a batch's items that no worker took again, alone", async () => {
    const failed = { ...checked, ok: false, error: { kind: "capacity", message: "" } };
    const { client, sent } = scripted(
      () => json({ results: [checked, failed] }),
      () => json({ results: [checked] }),
    );
    const results = await client.checkBatch(["a", "b"]);
    expect(results.map((r) => r.ok)).toEqual([true, true]);
    expect(sent.map((s) => (s.body as { items: unknown }).items)).toEqual([[{ code: "a" }, { code: "b" }], [{ code: "b" }]]);
  }, 10_000);

  it("keeps a lost job's kind, and sends a batch's lost items again", async () => {
    const lost = { kind: "worker_lost", message: "job failed on 1 worker that disconnected", resend_safe: true };
    const { client } = recording(() => json({ error: lost }, 503));
    const e = await client.check("x").catch((e: unknown) => e);
    expect(e).toMatchObject({ kind: "worker_lost", status: 503, resendSafe: true });
    expect(isCapacityError(e)).toBe(true);
    const unsafe = { ...lost, resend_safe: false };
    const { client: unsafeClient } = recording(() => json({ error: unsafe }, 503));
    const u = await unsafeClient.check("x").catch((e: unknown) => e);
    expect(u).toMatchObject({ kind: "worker_lost", resendSafe: false });
    // Any other error doesn't say.
    const { client: busy } = recording(() => json({ error: { kind: "lean", message: "no" } }, 422));
    const b = await busy.check("x").catch((e: unknown) => e);
    expect(b).toMatchObject({ kind: "lean", resendSafe: undefined });
    const failed = { ...checked, ok: false, error: lost };
    const { client: batching, sent } = scripted(
      () => json({ results: [checked, failed] }),
      () => json({ results: [checked] }),
    );
    const results = await batching.checkBatch(["a", "b"]);
    expect(results.map((r) => r.ok)).toEqual([true, true]);
    expect(sent).toHaveLength(2);
  }, 10_000);

  it("stops waiting when the request is aborted", async () => {
    const controller = new AbortController();
    const { client } = recording(
      () => {
        setTimeout(() => controller.abort(), 10);
        return new Response("<html>bad gateway</html>", { status: 502 });
      },
      "/api/",
      { baseDelayMs: 60_000 },
    );
    const thrown = await client.check("x", { signal: controller.signal }).catch((e: unknown) => e);
    expect(thrown).toMatchObject({ kind: "aborted" });
  });

  it("sends a read again after a network failure, and a write that may have run not", async () => {
    let failures = 1;
    const { client, sent } = recording(
      () => {
        if (failures-- > 0) throw new TypeError("fetch failed");
        return json({ snapshots: [] });
      },
      "/api/",
      { baseDelayMs: 1 },
    );
    expect((await client.listSnapshots()).snapshots).toEqual([]);
    expect(sent).toHaveLength(2);
    failures = 1;
    expect(await client.openDocument("x").catch((e: unknown) => e)).toMatchObject({ kind: "network" });
  });
});
