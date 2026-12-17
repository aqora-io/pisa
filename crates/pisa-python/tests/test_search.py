"""Tests the client's search against a real pisa-server searching a tiny corpus,
loaded into the Qdrant at PISA_TEST_QDRANT_URL (skipped when unset). Build
the binaries first:

    cargo build -p pisa-server -p pisa-search
"""

import json
import os
import socket
import subprocess
import time
import urllib.request
from pathlib import Path

import pytest

from pisa_client import BadRequestError, Client, ForbiddenError, NotFoundError, PisaError

ROOT = Path(__file__).parents[3]
BIN = Path(os.environ.get("PISA_BIN_DIR", ROOT / "target" / "debug"))
# The version of the test's index.
ENV_ID = f"pytest-{os.getpid()}"

DECLS = [
    {"name": "Matrix", "kind": "def", "signature": "Matrix (m n α : Type) : Type", "type_refs": []},
    {
        "name": "Matrix.trace",
        "kind": "def",
        "signature": "Matrix.trace {n R} [Fintype n] [AddCommMonoid R] (A : Matrix n n R) : R",
        "type_refs": ["Matrix"],
        "value": "∑ i, A i i",
        "docstring": "The trace of a square matrix: the sum of its diagonal entries.",
    },
    {
        "name": "Matrix.trace_one",
        "kind": "theorem",
        "signature": "Matrix.trace_one [Fintype n] [DecidableEq n] : Matrix.trace (1 : Matrix n n R) = Fintype.card n",
        "type_refs": ["Matrix.trace", "Matrix"],
        "concl_keys": ["Eq", "*", "Matrix.trace", "*", "*", "*", "1", "Fintype.card", "*"],
        "docstring": "The trace of the identity matrix is the dimension.",
    },
    {
        "name": "Real.sqrt_mul_self",
        "kind": "theorem",
        "signature": "Real.sqrt_mul_self {a : ℝ} (h : 0 ≤ a) : √(a * a) = a",
        "type_refs": [],
    },
]


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@pytest.fixture(scope="module")
def url(tmp_path_factory):
    qdrant = os.environ.get("PISA_TEST_QDRANT_URL")
    if not qdrant:
        pytest.skip("PISA_TEST_QDRANT_URL is unset")
    tmp = tmp_path_factory.mktemp("search")
    export = tmp / "export.ndjson"
    export.write_text(
        "".join(
            json.dumps({"record": "decl", "module": "Mathlib.Fixture", "library": "Mathlib",
                        "type_pp_full": d["signature"], **d}) + "\n"
            for d in DECLS
        )
    )
    exe = BIN / "pisa-search"
    env = {**os.environ, "RUST_LOG": "warn"}
    subprocess.run([exe, "ingest", "--export", export, "--project", ROOT / "docker" / "lean-project",
                    "--out", tmp / "corpus"], check=True, env=env, stdout=subprocess.DEVNULL)
    subprocess.run([exe, "build", "--corpus", tmp / "corpus", "--out", tmp / "bundle"],
                   check=True, env=env, stdout=subprocess.DEVNULL)
    # An environment of the test's own, so loading touches nothing else.
    env_id = ENV_ID
    manifest = json.loads((tmp / "bundle" / "manifest.json").read_text())
    manifest["env_id"] = env_id
    (tmp / "bundle" / "manifest.json").write_text(json.dumps(manifest))
    subprocess.run([exe, "load", "--bundle", tmp / "bundle", "--qdrant", qdrant, "--min-coverage", "0"],
                   check=True, env=env, stdout=subprocess.DEVNULL)
    port = free_port()
    server = subprocess.Popen([BIN / "pisa-server", "--http", f"127.0.0.1:{port}",
                               "--database-url", tmp / "pisa.db", "--qdrant", qdrant,
                               "--version", env_id, "--snapshots", "false"], env=env)
    url = f"http://127.0.0.1:{port}"
    for _ in range(100):
        try:
            with urllib.request.urlopen(f"{url}/health") as r:
                if json.load(r)["search"]["ready"]:
                    break
        except Exception:
            pass
        time.sleep(0.05)
    else:
        pytest.fail("pisa-server did not start searching")
    yield url
    server.terminate()
    for collection in [f"pisa-{env_id}", f"pisa-{env_id}-entries"]:
        req = urllib.request.Request(f"{qdrant}/collections/{collection}", method="DELETE")
        urllib.request.urlopen(req).close()


def test_search(url):
    client = Client(url)
    hits = client.search(description="trace of the identity matrix")["hits"]
    assert hits[0]["name"] == "Matrix.trace_one"
    assert isinstance(hits[0]["score"], float)
    assert "status" not in hits[0] and "verified" not in hits[0]
    # Without a description, the summary is the docstring's.
    assert hits[0]["description_source"] == "docstring"
    assert hits[0]["summary"] == "The trace of the identity matrix is the dimension."
    assert "description_flags" not in hits[0]["flags"]

    by_consts = client.search(consts=["Matrix.trace"], kinds=["theorem"])["hits"]
    assert by_consts[0]["name"] == "Matrix.trace_one", by_consts

    as_text = client.search(name="Matrix.trace", limit=2, format="text")
    assert as_text["hits"] == [] and as_text["text"].startswith("1. Matrix.trace"), as_text
    assert "\n   := ∑ i, A i i" in as_text["text"], as_text
    with pytest.raises(ValueError, match="format"):
        client.search("trace", format="markdown")

    by_name = client.search(name="Real.sqrt_mul_sefl", limit=1)["hits"]
    assert [h["name"] for h in by_name] == ["Real.sqrt_mul_self"]
    assert "description_source" not in by_name[0] and "summary" not in by_name[0]
    assert client.search("Real.sqrt_mul_sefl", libraries=["Mathlib"], kinds=["theorem"])["hits"]

    results = client.search_batch(
        [{"text": "Matrix.trace"}, {"description": "sqrt of a product", "kinds": ["theorem"]}]
    )
    assert results[0]["hits"][0]["name"] == "Matrix.trace"
    assert results[1]["hits"][0]["name"] == "Real.sqrt_mul_self"
    with pytest.raises(ValueError, match="invalid query"):
        client.search_batch([{"limit": "five"}])


def test_resolve_and_get_declaration(url):
    client = Client(url)
    missing, found = client.resolve(["Real.sqrt_mul_sefl", "Matrix.trace"])
    assert not missing["exists"] and missing["suggestions"][0]["name"] == "Real.sqrt_mul_self"
    assert found["exists"]

    declaration = client.get_declaration("Matrix.trace")
    assert declaration["dependencies"] == ["Matrix"] and "Matrix.trace_one" in declaration["used_by"]
    assert declaration["value"] == "∑ i, A i i"
    # No snapshot module has it, so it is the bundle's.
    assert client.get_declaration("Matrix.trace", module="PisaSnap.s0")["library"] == "Mathlib"
    with pytest.raises(NotFoundError, match="did you mean Real.sqrt_mul_self"):
        client.get_declaration("Real.sqrt_mul_sefl")


def test_flag_description(url):
    client = Client(url)
    # The test's index has no descriptions, only docstrings, which aren't flagged.
    with pytest.raises(NotFoundError, match="Matrix.trace_one has no description"):
        client.flag_description("Matrix.trace_one", "too vague")
    with pytest.raises(NotFoundError, match="did you mean Real.sqrt_mul_self"):
        client.flag_description("Real.sqrt_mul_sefl", "wrong", module="PisaSnap.s0")
    with pytest.raises(PisaError, match="a reason is 1 to 2000 characters"):
        client.flag_description("Matrix.trace_one", " ")


def test_references(url):
    client = Client(url)
    reference = {"id": "e 1/2", "rev": "3", "title": "Euler's number is irrational",
                 "names": ["Registry.e_irrational"], "url": "https://registry.example/e"}
    assert client.put_references("registry", [reference]) is None
    assert client.list_references("registry") == [{"id": "e 1/2", "rev": "3"}]

    assert all(h["kind"] != "reference" for h in client.search(name="e 1/2")["hits"])
    hit = client.search(name="e 1/2", references=True)["hits"][0]
    assert (hit["kind"], hit["library"], hit["name"]) == ("reference", "registry", "e 1/2")
    assert hit["title"] == "Euler's number is irrational"
    assert hit["source_url"] == "https://registry.example/e"
    assert client.search_batch([{"name": "e 1/2", "references": True}])[0]["hits"][0] == hit

    with pytest.raises(BadRequestError, match="a library of declarations"):
        client.put_references("Mathlib", [reference])
    with pytest.raises(ValueError, match="invalid reference"):
        client.put_references("registry", [{"id": "e"}])
    # A client with a scope reads them and changes none.
    scoped = Client(url, scope={"user": "py"})
    assert scoped.list_references("registry") == [{"id": "e 1/2", "rev": "3"}]
    with pytest.raises(ForbiddenError):
        scoped.put_references("registry", [reference])
    with pytest.raises(ForbiddenError):
        scoped.delete_reference("registry", "e 1/2")

    assert client.delete_reference("registry", "e 1/2") is None
    assert client.list_references("registry") == []


def test_version(url):
    assert Client(url, version=ENV_ID).search("trace")["hits"]
    with pytest.raises(NotFoundError, match="no index for version other"):
        Client(url, version="other").search("trace")


def test_snapshot_scopes(url):
    client = Client(url)
    assert client.search(description="trace of the identity matrix", snapshots="none")["hits"]
    # This server doesn't search snapshots, so asking for them is refused.
    for scope in ["all", {"labels": {"run": "1"}}]:
        with pytest.raises(PisaError, match="doesn't search snapshots") as e:
            client.search(description="trace", snapshots=scope)
        assert e.value.status == 400
    with pytest.raises(ValueError, match="invalid snapshots"):
        client.search(description="trace", snapshots="some")
    # Resolving takes the same scopes, and is refused the same way.
    assert client.resolve(["Matrix.trace"], snapshots="none")[0]["exists"]
    for scope in ["all", {"labels": {"run": "1"}}]:
        with pytest.raises(PisaError, match="doesn't search snapshots") as e:
            client.resolve(["Matrix.trace"], snapshots=scope)
        assert e.value.status == 400
    with pytest.raises(ValueError, match="invalid snapshots"):
        client.resolve(["Matrix.trace"], snapshots="some")
