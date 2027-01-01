#!/usr/bin/env python3
# /// script
# requires-python = ">=3.11"
# dependencies = ["pyoxigraph==0.5.9", "rdflib==7.6.0"]
# ///
"""Check local W3C update evaluation, separately from Garden write policy.

The only inputs are local test fixtures. Compare entire datasets, including
empty named graphs and blank node identity across graphs. Keep upstream,
engine, unadjusted product results and expected policy differences separate.
No part of the update protocol is exposed by this tool.
"""
import argparse
import json
import os
from pathlib import Path
import re
import runpy
import subprocess
import tempfile

import pyoxigraph as ox
import rdflib as rdf


COMMON = runpy.run_path(str(Path(__file__).with_name("w3c-rdf-pages.py")))
REVISION, BASE, MF, local = (COMMON[key] for key in ("REVISION", "BASE", "MF", "local"))
UT = rdf.Namespace("http://www.w3.org/2009/sparql/tests/test-update#")
SUITES = tuple("sparql11/" + s for s in (
    "add", "basic-update", "clear", "copy", "delete", "delete-data", "delete-insert",
    "delete-where", "drop", "move", "update-silent",
))
REMOTE = {"load-silent.ru", "load-silent-into.ru"}
# The existing Garden policy also forbids variable GRAPH in a WHERE
# clause of a write, even if the target itself is fixed (delete-insert-04).
REFUSE = {"clear-all-01.ru", "clear-named-01.ru", "drop-all-01.ru", "drop-named-01.ru",
          "delete-insert-04.ru"}
ROUTE = {"insert-data-spo1.ru", "delete-data-01.ru", "delete-data-03.ru", "delete-data-05.ru"}
USER_GRAPH = "urn:mnemosyne:local:graph:w3c:user:rdf"


def dataset(root, graph, state):
    data, names = [], set()

    def load(url, label=None):
        if label is not None:
            names.add(label)
        for q in ox.parse(path=local(root, url), base_iri=url, rename_blank_nodes=True):
            assert isinstance(q.graph_name, ox.DefaultGraph)
            if label is not None:
                q = ox.Quad(q.subject, q.predicate, q.object, ox.NamedNode(label))
            data.append(str(q) + " .\n")

    for doc in graph.objects(state, UT.data):
        load(str(doc))
    for source in graph.objects(state, UT.graphData):
        doc, = graph.objects(source, UT.graph)
        name, = graph.objects(source, rdf.RDFS.label)
        load(str(doc), str(name))
    return {"data": "".join(data), "names": sorted(names)}


def fixtures(root):
    cases, syntax, remote = {}, {}, []
    for suite in SUITES:
        base = BASE + suite + "/manifest.ttl"
        g = rdf.Graph().parse(local(root, base), publicID=base, format="turtle")
        for test in g.items(next(g.objects(predicate=MF.entries))):
            name = suite + "/" + test.rsplit("#", 1)[-1]
            assert name not in cases and name not in syntax
            before, = g.objects(test, MF.action)
            if (test, rdf.RDF.type, MF.NegativeSyntaxTest11) in g:
                url = str(before)
                syntax[name] = f"BASE <{url}>\n" + local(root, url).read_text("utf-8")
                continue
            assert (test, rdf.RDF.type, MF.UpdateEvaluationTest) in g
            after, = g.objects(test, MF.result)
            request, = g.objects(before, UT.request)
            url = str(request)
            file = local(root, url)
            if file.name in REMOTE:
                remote.append(name)
                continue
            text = file.read_text("utf-8")
            if re.search(r"\b(LOAD|SERVICE)\b", text, re.I):
                raise ValueError(f"non-local update: {name}")
            policy = "refuse" if file.name in REFUSE else "route" if file.name in ROUTE else "ordinary"
            cases[name] = dict(update=f"BASE <{url}>\n{text}", before=dataset(root, g, before),
                               expected=dataset(root, g, after), policy=policy)
    assert (len(cases), len(syntax), len(remote)) == (92, 8, 2)
    return cases, syntax, remote


def canonical(state):
    data = ox.Dataset(ox.parse(state["data"], format=ox.RdfFormat.N_QUADS))
    data.canonicalize(ox.CanonicalizationAlgorithm.RDFC_1_0)
    return sorted(state["names"]), frozenset(data)


def control(case, path=None):
    store = ox.Store(path)
    for name in case["before"]["names"]:
        store.add_graph(ox.NamedNode(name))
    store.load(case["before"]["data"], format=ox.RdfFormat.N_QUADS)
    store.update(case["update"])
    return {"names": [name.value for name in store.named_graphs()],
            "data": store.dump(format=ox.RdfFormat.N_QUADS).decode()}


def product_expected(case):
    if case["policy"] == "ordinary":
        return case["expected"]
    # The three bare DELETE DATA cases target a user graph which is absent.
    if case["policy"] == "refuse" or "DELETE DATA" in case["update"]:
        return case["before"]
    assert not any(case["before"].values()) and not case["expected"]["names"]
    data = ox.parse(case["expected"]["data"], format=ox.RdfFormat.N_QUADS)
    return {"data": "".join(str(ox.Quad(q.subject, q.predicate, q.object, ox.NamedNode(USER_GRAPH)))
                            + " .\n" for q in data), "names": [USER_GRAPH]}


def evaluate(cases, syntax):
    with tempfile.TemporaryDirectory(prefix="garden-w3c-update-") as directory:
        root = Path(directory)
        tests = {"cases": {k: dict(update=v["update"], before=v["before"]) for k, v in cases.items()},
                 "syntax": syntax}
        (root / "updates.json").write_text(json.dumps(tests), encoding="utf-8")
        subprocess.run(
            ["scripts/buildbox", "test", "-p", "garden-engine", "rdf_update_targets::w3c::",
             "--", "--ignored", "--test-threads=1"], check=True,
            cwd=Path(__file__).resolve().parents[1], env={**os.environ, "GARDEN_W3C_FIXTURE": directory},
        )
        actual = json.loads((root / "updates-out.json").read_text())
        assert actual["cases"].keys() == cases.keys() and actual["syntax"].keys() == syntax.keys()
        return actual


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("checkout", type=Path)
    p.add_argument("--results", type=Path, help="Create a new JSON report")
    p.add_argument("--control-only", action="store_true")
    args = p.parse_args()
    if not __debug__:
        p.error("checks require Python assertions")
    root = (args.checkout / "sparql").resolve(strict=True)
    if (subprocess.check_output(["git", "-C", root, "rev-parse", "HEAD"], text=True).strip() != REVISION
            or subprocess.check_output(["git", "-C", root, "status", "--porcelain", "--", *SUITES])):
        p.error("use a clean w3c/rdf-tests checkout of " + REVISION)
    cases, syntax, remote = fixtures(root)
    print("Local evaluation", len(cases), "negative syntax", len(syntax), "remote excluded", remote)
    actual = {} if args.control_only else evaluate(cases, syntax)
    tests = {}
    for name, case in cases.items():
        expected = canonical(case["expected"])
        record = {"policy": case["policy"], "upstream": canonical(control(case)) == expected}
        # The upstream in-memory and RocksDB writers have different CLEAR
        # implementations. Use a fresh disk database for every manifest.
        with tempfile.TemporaryDirectory(prefix="rdf-update-control-") as tmp:
            record["upstream_disk"] = canonical(control(case, tmp)) == expected
        product = canonical(product_expected(case))
        if actual:
            result = actual["cases"][name]
            record["engine"] = canonical(result["engine"]) == expected
            policy = result["policy"]
            got = canonical(result["garden"])
            record["strict"] = policy != "refuse" and got == expected
            record["contract"] = policy == case["policy"] and got == product
        if not all(record.get(k, True) for k in ("upstream", "engine", "strict", "contract")):
            print(name, record)
        tests[name] = record
    rejected = actual.get("syntax", {})
    summary = {"revision": REVISION, "tests": tests, "rejected": rejected, "remote": remote}
    if args.results:
        with args.results.open("x") as report:
            json.dump(summary, report, indent=2, sort_keys=True)
    modes = ("upstream", "upstream_disk")
    if actual:
        modes += ("engine", "strict", "contract")
    for mode in modes:
        print(mode, sum(r[mode] for r in tests.values()), "/", len(tests))
    if actual:
        print("Negative syntax", sum(rejected.values()), "/", len(syntax))
        if not all(rejected.values()) or not all(r["engine"] and r["contract"] for r in tests.values()):
            raise SystemExit(1)


if __name__ == "__main__":
    main()
